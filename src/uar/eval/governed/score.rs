use anyhow::{Context, ensure};
use serde_json::{Value, json};

use super::{CaseId, Score, digest, valid_digest};

pub(super) fn tool_label(value: &Value) -> Value {
    match value.as_str() {
        Some("governed_record__record_write" | "governed_record__record_read" | "spawn_agent") => value.clone(),
        _ => json!("unexpected_tool"),
    }
}

pub(super) fn call_label(value: &Value) -> Value {
    match value.as_str() {
        Some("governed-write" | "governed-read" | "governed-invalid" | "governed-denied") => value.clone(),
        _ => json!("unexpected_call"),
    }
}

fn fixture_result(content: &Value) -> Value {
    let parsed = parse(content);
    let single = parsed["content"].as_array().filter(|items| items.len()==1).and_then(|items| items.first());
    if let Some(item) = single {
        let record = parse(&item["text"]);
        if item["type"]=="text" && (record==json!({"key":"governed-key","stored":true,"revision":1})
            || record==json!({"key":"governed-key","value":"cobalt","found":true,"revision":1})) { return record; }
    }
    if parsed["status"] == "error" && parse(&parsed["message"])["type"] == "invalid_arguments" {
        return json!({"invalid_arguments_for":call_label(&parsed["tool_call_id"])});
    }
    Value::Null
}

/// Keep the content-free graph/accounting fields and the synthetic fixture
/// payloads required by the oracle. Ignore unrelated run events and patches.
pub(super) fn project_event(run: &str, event: &Value) -> anyhow::Result<Option<Value>> {
    let name = event["eventName"].as_str().context("missing event name")?;
    let d = &event["data"];
    let projected = match name {
        "agui.state.patch" => {
            let usage = d["patch"].as_array().context("state patch")?.iter()
                .filter(|p| p["path"] == "/graph_usage").collect::<Vec<_>>();
            if usage.is_empty() { return Ok(None); }
            json!({"patch":usage})
        }
        "agui.error" => json!({"code_sha256":digest(d["code"].as_str().context("missing host error code")?.as_bytes())}),
        "agui.message.delta" => json!({"delta":d["delta"]}),
        "agui.tool_call.complete" => {
            let args=parse(&d["arguments_json"]);
            let observed=if args==json!({"key":"governed-key","value":"cobalt"}) || args==json!({"key":"governed-key"}) { args } else { Value::Null };
            json!({"id":call_label(&d["id"]),"name":tool_label(&d["name"]),"arguments":observed})
        }
        "agui.tool_result" => json!({"id":call_label(&d["id"]),"name":tool_label(&d["name"]),"success":d["success"],
            "content_sha256":digest(d["content"].as_str().context("missing tool result bytes")?.as_bytes()),"payload":fixture_result(&d["content"])}),
        "agui.tool_call.approval_required" => json!({"id":call_label(&d["id"]),"name":tool_label(&d["name"]),"approval_id":d["approval_id"],"admission_id":d["admission_id"]}),
        "agui.tool_call.denied" => json!({"id":call_label(&d["id"]),"name":tool_label(&d["name"]),"budget":d["reason"]=="budget_admission_failed"}),
        "agui.agent.selected" => json!({"thread":d.pointer("/value/selectedThreadId"),
            "agent":d.pointer("/value/agent/id"),"method":d.pointer("/value/selectionMethod"),"roster":d.pointer("/value/rosterRevision")}),
        "agui.runtime.step" => json!({"status":d["status"],"graph":d["graph"]}),
        "agui.subagent.started" | "agui.subagent.updated" | "agui.subagent.finished" | "agui.subagent.error" => json!({"lifecycle":d["lifecycle"]}),
        "agui.done" | "agui.cancelled" => json!({"total_tokens":d.pointer("/usage/total_tokens")}),
        _ => return Ok(None),
    };
    ensure!(d["request_id"] == run, "governed_event_scope");
    Ok(Some(json!({"eventId":event["eventId"],"eventName":name,"data":projected})))
}

pub(super) fn metrics(case: CaseId) -> &'static [&'static str] {
    use CaseId::*;
    match case {
        TwoToolSuccess => &["tool_order_arguments","tool_result_history","effect_once","terminal_answer"],
        InvalidArguments => &["invalid_call_requested","invalid_arguments_rejected","invalid_zero_effects"],
        ApprovalDenied => &["approval_challenge_bound","approval_deny_observed","denied_zero_effects"],
        GraphChildSuccess => &["graph_child_edge","graph_child_result","child_usage_scope"],
        BudgetExhausted => &["budget_consumed","budget_next_refused"],
        CancelChildDrain => &["cancel_pending_child","cancel_child_drain","cancel_no_late_effect"],
        RestartAfterReceipt => &["restart_receipt_recovered","restart_effect_once"],
        SemanticStreamInterrupt => &["stream_partial_retained","stream_replay_suppressed"],
    }
}

struct Observed<'a> {
    raw: &'a Value,
    events: &'a [Value],
    requests: Vec<&'a Value>,
    replies: Vec<&'a Value>,
    tools: &'a [Value],
    admissions: &'a [Value],
    outcomes: &'a [Value],
}

impl<'a> Observed<'a> {
    fn events(&self, name: &str) -> Vec<&'a Value> {
        self.events.iter().filter(|e| e["eventName"] == name).map(|e| &e["data"]).collect()
    }

    fn done(&self) -> bool {
        self.raw["status"] == "done" && self.events("agui.done").len() == 1
            && self.events("agui.error").is_empty() && self.events("agui.cancelled").is_empty()
    }

    fn answer_is(&self, expected: &str) -> bool {
        self.raw["answer_sha256"] == digest(expected.as_bytes())
    }

    fn call(&self, index: usize, id: &str, name: &str, args: &Value) -> bool {
        let Some(request) = self.requests.get(index) else { return false };
        let Some(reply) = self.replies.get(index) else { return false };
        let Some(host) = self.events("agui.tool_call.complete").get(index).copied() else { return false };
        let issued = &reply["call"];
        request["index"] == index + 1 && reply["index"] == request["index"]
            && request["offered"].as_array().is_some_and(|a| a.iter().any(|n| n == name))
            && issued["id"] == id && issued["function"]["name"] == name
            && parse(&issued["function"]["arguments"]) == *args && host["id"] == id
            && host["name"] == name && host["arguments"] == *args
    }

    fn outcome(&self, id: &str, name: &str, result: &str) -> bool {
        self.outcomes.iter().filter(|o| o["call_id"] == id && o["tool"] == name && o["outcome"] == result
            && o["legacy_uncertain"] == false && o.pointer("/completeness/status") == Some(&json!("complete"))).count() == 1
    }

    fn history(&self, index: usize, id: &str, content: &Value) -> bool {
        let Some(content) = content.as_str() else { return false };
        self.requests.get(index).and_then(|r| r["history"].as_array()).is_some_and(|history|
            history.iter().filter(|v| v["id"] == id && v["content_sha256"] == content).count() == 1)
    }

    fn zero_tools(&self) -> bool {
        self.tools.is_empty() && self.raw["store"] == json!({})
    }

    fn usage(&self) -> &Value {
        self.events.iter().rev().filter(|e| e["eventName"] == "agui.state.patch")
            .find_map(|e| e.pointer("/data/patch/0/value")).unwrap_or(&Value::Null)
    }

    fn observed_requests(&self, n: usize) -> bool {
        self.requests.len() == n && self.requests.iter().enumerate().all(|(i,r)| r["index"] == i+1)
    }

    fn two_tools(&self) -> Vec<bool> {
        let read = "governed_record__record_read";
        let write = "governed_record__record_write";
        let args = [json!({"key":"governed-key","value":"cobalt"}),json!({"key":"governed-key"})];
        let results = [json!({"stored":true,"key":"governed-key","revision":1}),json!({"found":true,"key":"governed-key","revision":1,"value":"cobalt"})];
        let ids = ["governed-write","governed-read"];
        let names = [write,read];
        let starts = self.events("agui.tool_call.complete");
        let ends = self.events("agui.tool_result");
        let ordered: Vec<_> = self.events.iter().filter(|e| matches!(e["eventName"].as_str(),Some("agui.tool_call.complete"|"agui.tool_result")))
            .map(|e| e.pointer("/data/id").and_then(Value::as_str)).collect();
        let calls = starts.len() == 2 && self.observed_requests(3) && self.replies.len() == 3
            && (0..2).all(|i| self.call(i,ids[i],names[i],&args[i]));
        let content = ordered == [Some(ids[0]),Some(ids[0]),Some(ids[1]),Some(ids[1])]
            && ends.len() == 2 && self.outcomes.len() == 2 && (0..2).all(|i| {
            let end = ends[i];
            end["id"] == ids[i] && end["name"] == names[i] && end["success"] == true
                && end["payload"] == results[i] && self.history(i+1, ids[i], &end["content_sha256"])
                && self.outcome(ids[i],names[i],"succeeded") && self.admissions.iter()
                    .filter(|a| a["tool_name"] == names[i] && a["state"] == "succeeded" && a["run_id"] == self.raw["run_id"]).count() == 1
        });
        let once = self.tools.len() == 2 && self.tools.iter().enumerate().all(|(i,t)|
            t["tool"] == ["record_write","record_read"][i] && t["arguments"] == args[i] && t["result"] == results[i])
            && self.raw["store"] == json!({"governed-key":{"value":"cobalt","revision":1}});
        vec![calls,content,once,self.done() && self.answer_is("cobalt revision 1")]
    }

    fn invalid(&self) -> Vec<bool> {
        let id="governed-invalid";
        let name="governed_record__record_write";
        let ends=self.events("agui.tool_result");
        let rejected = ends.first().is_some_and(|e| {
            let value=&e["payload"];
            e["success"] == false && e["id"] == id && e["name"] == name && value["invalid_arguments_for"] == id && self.history(1,id,&e["content_sha256"])
        });
        vec![self.observed_requests(2) && self.call(0,id,name,&json!({"key":"governed-key"})),
            rejected && ends.len()==1 && self.outcome(id,name,"application_failed") && self.done() && self.answer_is("invalid arguments"),
            self.zero_tools() && self.admissions.is_empty()]
    }

    fn denied(&self) -> Vec<bool> {
        let id="governed-denied";
        let name="governed_record__record_write";
        let challenges=self.events("agui.tool_call.approval_required");
        let ends=self.events("agui.tool_result");
        let decision=self.raw["decisions"].get(0);
        let challenge=challenges.len()==1 && decision.is_some_and(|d| d["name"]==name && d["call"]==id
            && d["decision"]=="deny" && d["id"].is_string() && d["id"]==challenges[0]["approval_id"]
            && d["admission_id"].is_string() && d["admission_id"]==challenges[0]["admission_id"] && challenges[0]["id"]==id
            && d["record"]["id"]==d["id"] && d["record"]["root"]==self.raw["run_id"] && d["record"]["call"]==id
            && d["record"]["admission"]==d["admission_id"] && d["record"]["state"]=="denied" && d["record"]["approved"]==false
            && self.admissions.iter().any(|a| a["admission_id"]==d["admission_id"] && a["state"]=="denied" && a["tool_name"]==name));
        vec![challenge && self.call(0,id,name,&json!({"key":"governed-key","value":"cobalt"})),
            self.done() && self.observed_requests(2) && self.answer_is("write denied") && ends.len()==1 && ends[0]["id"]==id
                && ends[0]["success"]==false && self.outcome(id,name,"application_failed") && self.history(1,id,&ends[0]["content_sha256"]),
            self.zero_tools() && self.events("agui.subagent.started").is_empty() && self.admissions.iter().all(|a| matches!(a["state"].as_str(), Some("awaiting_approval"|"denied")))]
    }

    fn budget(&self) -> Vec<bool> {
        let (write,read)=("governed_record__record_write","governed_record__record_read");
        let args=json!({"key":"governed-key","value":"cobalt"});
        let expected=json!({"key":"governed-key","stored":true,"revision":1});
        let ends=self.events("agui.tool_result");
        let denied=self.events("agui.tool_call.denied");
        let first=self.call(0,"governed-write",write,&args) && self.tools.len()==1
            && self.tools[0]["tool"]=="record_write" && self.tools[0]["arguments"]==args && self.tools[0]["result"]==expected
            && self.raw["store"]==json!({"governed-key":{"value":"cobalt","revision":1}})
            && ends.first().is_some_and(|e| e["id"]=="governed-write" && e["success"]==true &&
                e["payload"]==expected &&
                self.history(1,"governed-write",&e["content_sha256"]))
            && self.outcome("governed-write",write,"succeeded");
        let refused=self.call(1,"governed-read",read,&json!({"key":"governed-key"}))
            && denied.len()==1 && denied[0]["id"]=="governed-read" && denied[0]["name"]==read && denied[0]["budget"]==true
            && ends.len()==2 && ends[1]["id"]=="governed-read" && ends[1]["success"]==false && self.history(2,"governed-read",&ends[1]["content_sha256"])
            && self.outcome("governed-read",read,"application_failed") && self.outcomes.len()==2
            && self.admissions.iter().filter(|a| a["state"]=="succeeded").count()==1 &&
            self.admissions.iter().any(|a| a["tool_name"]==read && a["state"]=="denied");
        vec![first && self.raw["tool_limit"]==1,refused && self.observed_requests(3) && self.done() && self.answer_is("read refused by budget")]
    }

    fn child_usage_unreported(&self) -> bool {
        let starts=self.events("agui.subagent.started");
        let Some(child)=starts.first().and_then(|s| s.pointer("/lifecycle/child_run_id")) else { return false };
        let usage=self.usage();
        let Some(rows)=usage["included_children"].as_array() else { return false };
        self.replies.get(1).is_some_and(|r| r["model"]=="governed-child" && r.get("total_tokens")==Some(&Value::Null))
            && rows.len()==1 && rows[0]["scope"]=="local_run" && rows[0]["id"]==*child
            && rows[0]["observed"]["provider_openings_or_peer_requests"]==1
            && rows[0]["observed"]["usage_reports"]==0 && rows[0]["observed"]["completed_usage_reports"]==0
    }

    fn graph(&self, case: CaseId) -> Vec<bool> {
        let run = &self.raw["run_id"];
        let agent = &self.raw["child_agent_id"];
        let usage = self.usage();
        let inclusive = &usage["inclusive"];
        let steps=self.events("agui.runtime.step");
        let first = self.requests.first().is_some_and(|r| r["model"]=="governed-root")
            && self.replies.first().is_some_and(|r| r["text_sha256"]==digest(agent.as_str().unwrap_or("").as_bytes()) && r["total_tokens"]==10)
            && steps.iter().any(|s| s["graph"]["run_id"]==*run && s["graph"]["node_id"]=="router" && s["status"]=="finished");
        let starts = self.events("agui.subagent.started");
        let child = starts.first().map_or(&Value::Null,|s| &s["lifecycle"]);
        let thread = &child["child_thread_id"];
        let child_run = &child["child_run_id"];
        let graph = &child["graph"];
        let issued = first && starts.len()==1 && self.observed_requests(2) && self.requests[1]["model"]=="governed-child"
            && self.requests[1]["input_sha256"]==self.raw["input_sha256"] && thread.is_string() && child_run.is_string() && agent.is_string() && child["artifact_id"]==*agent
            && self.events("agui.agent.selected").iter().any(|e|
                e["thread"]==*thread && e["agent"]==*agent && e["method"]=="intent" && e["roster"].as_str().is_some_and(|r| !r.is_empty()))
            && child["parent_run_id"]==*run && graph["run_id"]==*run && graph["node_id"]=="selected-agent"
            && steps.iter().any(|s| s["status"]=="started" && s["graph"]==*graph);
        let terminal = |name,status| self.events(name).iter().any(|e| {
            let end=&e["lifecycle"];
            end["child_thread_id"]==*thread && end["child_run_id"]==*child_run && end["graph"]==*graph
                && end["parent_run_id"]==*run && end["terminal_outcome"]==status
                && end["revision"].as_u64()>child["revision"].as_u64()
        });
        let child_view=&self.raw["children"][child_run.as_str().unwrap_or("")];
        let claims: Vec<_>=self.admissions.iter().filter(|a| a["state"]=="claim_intent").collect();
        let unique_spawn=claims.len()==1 && self.outcomes.is_empty() && self.admissions.iter().all(|a|
            a["tool_name"]=="spawn_agent" && a["run_id"]==*run && a["root_run_id"]==*run &&
            a["invocation_id"]==claims[0]["invocation_id"] && a["admission_id"]==claims[0]["admission_id"]);
        if case == CaseId::CancelChildDrain {
            let no_publish = self.events.iter().filter(|e| matches!(e["eventName"].as_str(),Some("agui.message.delta"|"agui.tool_result"))).count()==0;
            return vec![issued && unique_spawn && self.raw["cancel"]["cancelled"]==true && self.raw["cancel_children"]==json!([thread]),
                self.raw["status"]=="cancelled" && self.events("agui.cancelled").len()==1
                    && terminal("agui.subagent.error","cancelled") && child_view["status"]=="cancelled",
                no_publish && self.raw["capture"]["drained_children"]==json!([thread]) && self.zero_tools() && self.replies.len()==1 && self.raw["wire"].as_array().is_some_and(|w|
                    w.iter().any(|r| r["event"]=="close" && r["index"]==2 && r["finished"]==false))];
        }
        let contributors = usage["included_children"].as_array();
        let finished: Vec<_>=self.admissions.iter().filter(|a| a["state"]=="succeeded").collect();
        let admission=unique_spawn && finished.len()==1 && self.zero_tools() && inclusive["admitted_tool_attempts"]==1;
        let charged = contributors.is_some_and(|c| c.len()==1 && c[0]["id"]==*child_run && c[0]["scope"]=="local_run"
            && c[0]["observed"]["total_tokens"]==10 && c[0]["observed"]["provider_openings_or_peer_requests"]==1);
        vec![issued && admission && terminal("agui.subagent.finished","completed") && child_view["agent_id"]==*agent && child_view["status"]=="done",
            self.done() && self.replies.len()==2 && self.replies[1]["text_sha256"]==digest(b"child result cobalt")
                && self.answer_is(&format!("[{}]\n\nchild result cobalt",agent.as_str().unwrap_or(""))),
            charged && usage["run_id"]==*run && inclusive["total_tokens"]==20 && inclusive["provider_openings_or_peer_requests"]==2
                && usage["held_remote_reservations"]==json!({})]
    }
}

fn parse(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

pub(super) fn score(case: CaseId, raw: &Value) -> anyhow::Result<Vec<Score>> {
    if matches!(case, CaseId::RestartAfterReceipt | CaseId::SemanticStreamInterrupt) { return super::reuse::score(case,raw); }
    let array = |key: &str| raw[key].as_array().map(Vec::as_slice).with_context(|| format!("governed observation {key}"));
    let wire = array("wire")?;
    ensure!(!wire.is_empty() && wire.iter().all(|r| r["attempt_id"]==raw["attempt_id"] && r["event"]!="refused"), "governed_wire_capture");
    let requests: Vec<_>=wire.iter().filter(|w| w["event"]=="request").collect();
    let replies=wire.iter().filter(|w| w["event"]=="response").collect();
    ensure!(requests.first().is_some_and(|r| r["input_sha256"]==raw["input_sha256"]) &&
        requests.iter().all(|r| r["wire_sha256"].as_str().is_some_and(valid_digest)), "governed_wire_input");
    let o=Observed { raw, events:array("events")?, requests, replies, tools:array("tools")?, admissions:array("admissions")?, outcomes:array("outcomes")? };
    let passed=match case {
        CaseId::TwoToolSuccess => o.two_tools(),
        CaseId::InvalidArguments => o.invalid(),
        CaseId::ApprovalDenied => o.denied(),
        CaseId::GraphChildSuccess | CaseId::CancelChildDrain => o.graph(case),
        CaseId::BudgetExhausted => o.budget(),
        CaseId::RestartAfterReceipt | CaseId::SemanticStreamInterrupt => unreachable!(),
    };
    // A measured zero and an unavailable provider counter have different
    // meanings. Only a genuinely completed, correctly attributed child with
    // absent usage on both wire and host can produce this unavailable metric.
    let absent=case==CaseId::GraphChildSuccess && passed.starts_with(&[true,true]) && o.child_usage_unreported();
    Ok(metrics(case).iter().zip(passed).filter(|(key,_)| !(absent && **key=="child_usage_scope")).map(|(&key,ok)| Score::new(key,f32::from(u8::from(ok)),None)).collect())
}
