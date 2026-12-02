use std::{path::{Path, PathBuf}, time::Duration};
use anyhow::{Context, ensure};
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};
use super::{AttemptFailure, Case, CaseEvidence, CaseId, LiveBinding, Scope, digest, score};

pub(super) struct Host {
    client: Client,
    base: Url,
    timeout: Duration,
}

fn local_url(raw: &str, path: &str) -> anyhow::Result<Url> {
    let url = Url::parse(raw)?;
    ensure!(url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some_and(|port| port > 0)
        && url.username().is_empty() && url.password().is_none() && url.path() == path
        && url.query().is_none() && url.fragment().is_none(), "governed_loopback_endpoint");
    Ok(url)
}

fn owned(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let root = root.canonicalize()?;
    ensure!(path.is_absolute() && path.parent().context("capture parent")?.canonicalize()? == root, "governed_capture_path");
    if path.try_exists()? {
        ensure!(path.symlink_metadata()?.is_file() && path.canonicalize()?.parent() == Some(root.as_path()), "governed_capture_leaf");
    }
    Ok(path.to_owned())
}

pub(super) fn validate(live: &LiveBinding, case: CaseId) -> anyhow::Result<()> {
    let settle = format!("/settle/{}",live.attempt_id);
    let mut ports = std::collections::BTreeSet::new();
    for (address,path) in [(&live.base_url,"/"),(&live.provider_url,"/v1"),(&live.mcp_url,"/mcp"),
        (&live.provider_control_url,settle.as_str()),(&live.mcp_control_url,settle.as_str())] {
        let url = local_url(address,path)?;
        ensure!(ports.insert((url.host_str().unwrap_or_default().to_owned(),url.port())), "governed_fixture_endpoint_alias");
    }
    ensure!(live.provider_sha256 == digest(include_bytes!("../../../../evals/governed/provider.mjs"))
        && live.mcp_sha256 == digest(include_bytes!("../../../../scripts/behaviors/support/record-mcp-peer.mjs"))
        && live.control_sha256 == digest(include_bytes!("../../../../evals/governed/capture.mjs"))
        && live.observer_sha256 == digest(include_bytes!("../../../../evals/governed/observer.mjs"))
        && super::valid_digest(&live.provider_argv_sha256) && super::valid_digest(&live.mcp_argv_sha256)
        && (live.variant == "healthy" || (case == CaseId::TwoToolSuccess && live.variant == "wrong-answer") || (case == CaseId::GraphChildSuccess && live.variant == "child-usage-omitted")), "governed_unbound_peer_source");
    if let Some(marker)=&live.privacy_marker_sha256 {
        ensure!(case==CaseId::TwoToolSuccess && marker==&digest(format!("UAR-EVAL06-PRIVATE:{}",live.attempt_id).as_bytes()),"governed_privacy_binding");
    }
    let graph = matches!(case, CaseId::GraphChildSuccess | CaseId::CancelChildDrain);
    let clean_id = |id: &str| !id.is_empty() && id.len() <= 160 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ensure!(clean_id(&live.agent_id) && live.agent_revision.strip_prefix("sha256:").is_some_and(super::valid_digest)
        && (live.agent_id == "orchestrator-agent") == graph && (!graph || live.child_agent_id.as_deref().is_some_and(clean_id)), "governed_agent_binding");
    let mut unique = std::collections::BTreeSet::new();
    for file in [&live.wire_journal, &live.tool_journal, &live.record_store, &live.closed_capture] {
        ensure!(unique.insert(owned(&live.capture_root, file)?), "governed_observer_alias");
    }
    let mut ready = live.closed_capture.clone().into_os_string();
    ready.push(".ready");
    let readiness: Value = serde_json::from_slice(&std::fs::read(owned(&live.capture_root, Path::new(&ready))?)?)?;
    ensure!(readiness["attempt_id"] == live.attempt_id.to_string() && readiness["observer_sha256"] == live.observer_sha256
        && readiness["ready"].as_array().is_some_and(|peers| peers.len()==2 &&
            peer_identity(&peers[0],live,true) && peer_identity(&peers[1],live,false)), "governed_observer_readiness");
    ensure!(!live.closed_capture.try_exists()? && std::fs::read(&live.wire_journal)?.is_empty()
        && std::fs::read(&live.tool_journal)?.is_empty()
        && serde_json::from_slice::<Value>(&std::fs::read(&live.record_store)?)? == json!({}), "governed_observer_not_fresh");
    Ok(())
}

fn peer_identity(row: &Value, live: &LiveBinding, provider: bool) -> bool {
    let (role,source,argv,variant)=if provider {
        ("provider",&live.provider_sha256,&live.provider_argv_sha256,live.variant.as_str())
    } else { ("mcp",&live.mcp_sha256,&live.mcp_argv_sha256,"record") };
    row["role"] == role && row["attempt_id"] == live.attempt_id.to_string() && row["source_sha256"] == *source
        && row["argv_sha256"] == *argv && row["control_sha256"] == live.control_sha256 && row["variant"] == variant
}

fn rows(bytes: &[u8]) -> anyhow::Result<Vec<Value>> {
    std::str::from_utf8(bytes)?.lines().map(|line| Ok(serde_json::from_str(line)?)).collect()
}

impl Host {
    pub(super) fn new(raw: &str, seconds: u64) -> anyhow::Result<Self> {
        let timeout = Duration::from_secs(seconds);
        Ok(Self { client: Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(timeout).build()?,
            base: local_url(raw, "/")?, timeout })
    }

    async fn request(&self, method: Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        let mut req = self.client.request(method, self.base.join(path)?);
        if let Some(body) = body { req = req.json(body); }
        let response = req.send().await?.error_for_status()?;
        Ok(response.json().await?)
    }

    pub(super) async fn collect(&self, case: &Case, live: &LiveBinding, scope: &Scope) -> Result<CaseEvidence,AttemptFailure> {
        let mut progress=AttemptFailure { case:case.id,attempt_id:Some(live.attempt_id),session_id:Some(live.session_id),
            run_id:None,post_attempted:false,terminal_status:None,cause:String::new(),cleanup:"not_started" };
        let result=tokio::time::timeout(self.timeout, self.collect_inner(case,live,scope,&mut progress))
            .await.context("governed_case_deadline").and_then(|r| r);
        match result {
            Ok(evidence) => Ok(evidence),
            Err(error) => {
                progress.cause=super::diagnosis(&error);
                if progress.terminal_status.is_none() && let Some(id)=&progress.run_id {
                    let path=format!("/api/uar/runs/{id}/cancel");
                    let cancel=self.request(Method::POST,&path,None).await;
                    progress.cleanup=match cancel {
                        Ok(body) if body["cancelled"]==true => "cancel_accepted_drain_unconfirmed",
                        Ok(_) => "cancel_not_accepted_drain_unconfirmed",
                        Err(_) => "cancel_response_unavailable",
                    };
                }
                Err(progress)
            }
        }
    }

    async fn collect_inner(&self, case: &Case, live: &LiveBinding, scope: &Scope, progress: &mut AttemptFailure) -> anyhow::Result<CaseEvidence> {
        // Recheck just before creating this run, since another arm may have
        // consumed its supposedly exclusive fixture since suite admission.
        validate(live, case.id)?;
        let artifact = self.request(Method::GET, &format!("/api/agents/{}",live.agent_id), None).await?;
        ensure!(artifact["id"] == live.agent_id && artifact.pointer("/extensions/uar.catalog/revision") == Some(&json!(live.agent_revision)), "governed_agent_revision");
        let tool_limit = artifact.pointer("/extensions/budgets/max_tool_calls_per_turn");
        if case.id == CaseId::BudgetExhausted { ensure!(tool_limit == Some(&json!(1)), "governed_budget_fixture"); }
        let input = format!("{}\nUAR_GOVERNED:{}", case.input, live.attempt_id);
        let request = json!({"agent_id":live.agent_id,"session_id":live.session_id,"input":input,
            "mcp_servers":[{"name":"governed_record","url":live.mcp_url}]});
        progress.post_attempted=true;
        progress.cleanup="create_disposition_unconfirmed";
        let created = self.request(Method::POST, "/api/uar/runs", Some(&request)).await?;
        let run = created["run_id"].as_str().context("missing created run")?;
        ensure!(uuid::Uuid::parse_str(run).is_ok(), "invalid created run id");
        progress.run_id=Some(run.to_owned());
        let path = format!("/api/uar/runs/{run}");
        let mut decisions = Vec::new();
        let mut cancelled = Value::Null;
        let mut cancel_children = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut cursor = 0;
        let mut events = Vec::new();
        let mut children = serde_json::Map::new();
        let (inspection, seal) = loop {
            let run_view = self.request(Method::GET, &path, None).await?;
            ensure!(run_view["run_id"] == run && run_view["agent_id"] == live.agent_id
                && run_view["conversation_id"] == live.session_id.to_string(), "governed_run_identity");
            if let Some(status @ ("done"|"error"|"cancelled"))=run_view["status"].as_str() {
                progress.terminal_status=Some(status.to_owned());
                progress.cleanup="terminal_seen_peer_drain_unconfirmed";
            }
            let page = self.request(Method::GET, &format!("{path}/events?after={cursor}"), None).await?;
            ensure!(page["version"] == 1 && page["runId"] == run && page["after"] == cursor
                && page.get("gapReason") == Some(&Value::Null), "governed_event_gap");
            let next = page["cursor"].as_u64().context("missing event cursor")?;
            ensure!(next >= cursor, "governed_cursor_reversed");
            for e in page["events"].as_array().context("missing events")? {
                let id = e["eventId"].as_u64().context("missing event id")?;
                ensure!(id > cursor && id <= next, "governed_event_order");
                cursor = id;
                if let Some(projected) = score::project_event(run, e)? { events.push(projected); }
            }
            cursor = next;
            if !matches!(run_view["status"].as_str(), Some("done" | "error" | "cancelled")) {
                if matches!(case.id, CaseId::TwoToolSuccess | CaseId::ApprovalDenied | CaseId::InvalidArguments | CaseId::BudgetExhausted) {
                    let pending = self.request(Method::GET, &format!("{path}/tool-approval/pending"), None).await?;
                    ensure!(pending["runId"] == run, "governed_pending_scope");
                    if let Some(p) = pending["pending"].as_object() {
                        let p = Value::Object(p.clone());
                        let id = p["approvalId"].as_str().context("missing approval id")?;
                        ensure!(p["rootRunId"] == run && matches!(p["name"].as_str(),
                            Some("governed_record__record_write" | "governed_record__record_read")), "governed_unexpected_approval");
                        let approved = matches!(case.id, CaseId::TwoToolSuccess | CaseId::BudgetExhausted);
                        if approved {
                            let args: Value = serde_json::from_str(p["argumentsJson"].as_str().context("missing approval arguments")?)?;
                            let exact = match p["toolCallId"].as_str() {
                                Some("governed-write") => p["name"] == "governed_record__record_write" && args == json!({"key":"governed-key","value":"cobalt"}),
                                Some("governed-read") => p["name"] == "governed_record__record_read" && args == json!({"key":"governed-key"}),
                                _ => false,
                            };
                            ensure!(exact, "governed_approval_outside_fixture");
                        }
                        if seen.insert(id.to_owned()) {
                            let decision = self.request(Method::POST, &format!("{path}/tool-approval"),
                                Some(&json!({"approval_id":id,"approved":approved}))).await?;
                            ensure!(decision["resolved"] == true, "governed_approval_not_delivered");
                            decisions.push(json!({"id":id,"admission_id":p["admissionId"],"call":score::call_label(&p["toolCallId"]),
                                "name":score::tool_label(&p["name"]),"decision":decision["decision"],"record":{
                                    "root":decision.pointer("/record/rootRunId"),"id":decision.pointer("/record/challengeId"),
                                    "call":score::call_label(&decision["record"]["toolCallId"]),"admission":decision.pointer("/record/admissionId"),
                                    "state":decision.pointer("/record/state"),"approved":decision.pointer("/record/decision/approved")}}));
                        }
                    }
                }
                if case.id == CaseId::CancelChildDrain && cancelled.is_null() {
                    let pending: Vec<_> = events.iter().filter(|e| e["eventName"] == "agui.subagent.started")
                        .filter_map(|e| e.pointer("/data/lifecycle/child_thread_id").and_then(Value::as_str)).collect();
                    let selected = pending.len()==1 && events.iter().any(|e| e["eventName"]=="agui.agent.selected" &&
                        e["data"]["thread"]==pending[0] && e["data"]["agent"]==json!(live.child_agent_id));
                    if selected && !events.iter().any(|e| matches!(e["eventName"].as_str(), Some("agui.subagent.finished"|"agui.subagent.error")))
                        && rows(&std::fs::read(&live.wire_journal)?)?.iter().any(|r| r["event"] == "request" && r["model"] == "governed-child") {
                        cancel_children = pending.into_iter().map(str::to_owned).collect();
                        cancelled = self.request(Method::POST, &format!("{path}/cancel"), None).await?;
                    }
                }
            } else if live.closed_capture.try_exists()? {
                ensure!(run_view["agent_revision"] == live.agent_revision, "governed_admitted_agent_revision");
                let seal: Value = serde_json::from_slice(&std::fs::read(owned(&live.capture_root, &live.closed_capture)?)?)?;
                ensure!(seal["observer_sha256"] == live.observer_sha256
                    && peer_identity(&seal["provider"],live,true) && peer_identity(&seal["mcp"],live,false)
                    && seal["provider"]["listener_closed"]==true && seal["mcp"]["listener_closed"]==true
                    && seal["mcp"]["unbound_closes"]==0 && seal["mcp"]["open_sessions"]==0
                    && seal["mcp"]["initialized"].is_u64() && seal["mcp"]["initialized"]==seal["mcp"]["retired"]
                    && seal["provider"]["wire_sha256"]==seal["wire_sha256"] && seal["mcp"]["tool_sha256"]==seal["tool_sha256"]
                    && seal["mcp"]["store_sha256"]==seal["store_sha256"], "governed_peer_drain");
                let seal_cursor = seal["terminal_cursor"].as_u64().context("governed_observer_cursor")?;
                if cursor < seal_cursor { continue; }
                let terminal = match run_view["status"].as_str() {
                    Some("done") => "agui.done",
                    Some("cancelled") => "agui.cancelled",
                    Some("error") => "agui.error",
                    _ => anyhow::bail!("governed_observer_status"),
                };
                ensure!(seal["terminal_event_name"] == terminal && events.iter().any(|e|
                    e["eventName"] == terminal && e["eventId"] == seal["terminal_event_id"] &&
                    (terminal != "agui.error" || e["data"]["code_sha256"] == seal["terminal_error_sha256"])), "governed_observer_terminal");
                ensure!(seal["run_id"] == run && seal["attempt_id"] == live.attempt_id.to_string()
                    && seal["candidate_sha256"] == scope.candidate_sha256 && seal["config_sha256"] == scope.config_sha256
                    && seal["owner_id"] == scope.owner_id && seal["workspace_id"] == scope.workspace_id
                    && seal["profile"] == scope.profile && seal["executor_sha256"] == scope.executor_sha256 && seal["b4_attempt_id"] == scope.b4_attempt_id.to_string()
                    && seal["terminal_status"] == run_view["status"] && seal["terminal_cursor"] == cursor
                    && seal["case"] == serde_json::to_value(case.id)?, "governed_observer_identity");
                progress.cleanup="capture_closed";
                break (run_view, seal);
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        for e in &events {
            if let Some(child) = e.pointer("/data/lifecycle/child_run_id").and_then(Value::as_str) {
                ensure!(uuid::Uuid::parse_str(child).is_ok() && child != run, "governed_child_id");
                if !children.contains_key(child) {
                    let view = self.request(Method::GET, &format!("/api/uar/runs/{child}"), None).await?;
                    ensure!(view["run_id"] == child, "governed_child_scope");
                    children.insert(child.to_owned(), json!({"agent_id":view["agent_id"],"status":view["status"]}));
                }
            }
        }
        let admission = self.request(Method::GET, &format!("{path}/tool-admission-evidence"), None).await?;
        let outcomes = self.request(Method::GET, &format!("{path}/tool-outcomes"), None).await?;
        ensure!(admission["runId"] == run && outcomes["run_id"] == run, "governed_receipt_scope");
        let read = |path: &Path, key: &str| -> anyhow::Result<Vec<u8>> {
            let bytes = std::fs::read(owned(&live.capture_root, path)?)?;
            ensure!(seal[key] == digest(&bytes), "governed_observer_changed {key}");
            Ok(bytes)
        };
        let wire = rows(&read(&live.wire_journal, "wire_sha256")?)?;
        let tool = rows(&read(&live.tool_journal, "tool_sha256")?)?;
        let state: Value = serde_json::from_slice(&read(&live.record_store, "store_sha256")?)?;
        ensure!(admission["records"].as_array().context("missing admission records")?.iter()
            .all(|a| a["owner_id"] == scope.owner_id && a["root_run_id"] == run &&
                a["admission_id"].as_str().is_some_and(|v| !v.is_empty()) &&
                a["invocation_id"].as_str().is_some_and(|v| !v.is_empty())), "governed_admission_owner");
        let privacy=seal.get("privacy_projection").filter(|v| !v.is_null());
        match (&live.privacy_marker_sha256,privacy) {
            (Some(marker),Some(projection)) => ensure!(projection["marker_sha256"]==*marker &&
                projection["source_event_id"].is_u64() && projection["source_content_sha256"].as_str().is_some_and(super::valid_digest) &&
                events.iter().any(|e| e["eventId"]==projection["source_event_id"] && e["eventName"]=="agui.tool_result" &&
                    e["data"]["id"]=="governed-write" && e["data"]["success"]==true &&
                    e["data"]["content_sha256"]==projection["source_content_sha256"]), "governed_privacy_projection_unobserved"),
            (None,None) => (),
            _ => anyhow::bail!("governed_privacy_projection_scope"),
        }
        let privacy_projection=privacy.map(|p| json!({"marker_sha256":p["marker_sha256"],"source_event_id":p["source_event_id"],
            "source_content_sha256":p["source_content_sha256"]}));
        let capture=json!({"attempt_id":live.attempt_id,"profile":scope.profile,"variant":live.variant,
            "provider_sha256":live.provider_sha256,"mcp_sha256":live.mcp_sha256,"observer_sha256":live.observer_sha256,
            "control_sha256":live.control_sha256,"provider_argv_sha256":live.provider_argv_sha256,"mcp_argv_sha256":live.mcp_argv_sha256,
            "wire_sha256":seal["wire_sha256"],"tool_sha256":seal["tool_sha256"],"store_sha256":seal["store_sha256"],
            "terminal_cursor":seal["terminal_cursor"],"terminal_event_id":seal["terminal_event_id"],"terminal_event_name":seal["terminal_event_name"],
            "drained_children":seal["drained_children"],"initialized_mcp_sessions":seal["mcp"]["initialized"],
            "retired_mcp_sessions":seal["mcp"]["retired"],"privacy_projection":privacy_projection});
        let mut answer_bytes = Vec::new();
        for event in &mut events {
            if event["eventName"]=="agui.message.delta" {
                let text = event.pointer("/data/delta/text").and_then(Value::as_str).context("governed_answer_delta")?;
                answer_bytes.extend_from_slice(text.as_bytes());
                event["data"] = json!({"sha256":digest(text.as_bytes())});
            }
        }
        let admissions:Vec<_>=admission["records"].as_array().context("missing admission records")?.iter().map(|a|
            json!({"state":a["state"],"run_id":a["run_id"],"root_run_id":a["root_run_id"],"admission_id":a["admission_id"],
            "invocation_id":a["invocation_id"],"tool_name":score::tool_label(&a["tool_name"]),"occurred_at":a["occurred_at"]})).collect();
        let outcomes:Vec<_>=outcomes["receipts"].as_array().context("missing outcome records")?.iter().map(|o|
            json!({"sequence":o["sequence"],"call_id":score::call_label(&o["call_id"]),"tool":score::tool_label(&o["tool"]),
            "outcome":o["outcome"],"legacy_uncertain":o["legacy_uncertain"],"completeness":o["completeness"]})).collect();
        let observations = json!({"run_id":run,"attempt_id":live.attempt_id,"input_sha256":digest(input.as_bytes()),
            "status":inspection["status"],"agent_revision":live.agent_revision,"tool_limit":tool_limit,"events":events,"decisions":decisions,"cancel":cancelled,"cancel_children":cancel_children,
            "child_agent_id":live.child_agent_id,"children":children,"admissions":admissions,"outcomes":outcomes,"answer_sha256":digest(&answer_bytes),
            "wire":wire,"tools":tool,"store":state,"capture":capture});
        let scores = score::score(case.id, &observations)?;
        Ok(CaseEvidence { case:case.id, run_id:run.to_owned(), observations, scores })
    }
}
