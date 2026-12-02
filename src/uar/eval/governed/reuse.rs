//! Score matching observations from an earlier scenario in the same B4 attempt.
//! Evidence and the frozen oracle are supplied through separate bindings.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CaseEvidence, CaseId, ReuseBinding, Scope, digest, valid_digest};
use crate::uar::eval::Score;
use crate::uar::runtime::prompt::{TurnInterrupted, TurnInterruptionReason};

const MAX_RECEIPT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProducerScope {
    profile: String,
    config_sha256: String,
    owner_id: String,
    workspace_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema_version: u32,
    producer: String,
    producer_attempt_id: String,
    executor_sha256: String,
    candidate_sha256: String,
    fixture_sha256: String,
    oracle_sha256: String,
    scope: ProducerScope,
    artifacts: BTreeMap<String, RetainedArtifact>,
    capture: Capture,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedArtifact {
    path: PathBuf,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "case", content = "data", rename_all = "snake_case", deny_unknown_fields)]
enum Capture {
    RestartAfterReceipt(RestartCapture),
    SemanticStreamInterrupt(StreamCapture),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "case", content = "data", rename_all = "snake_case", deny_unknown_fields)]
enum Oracle {
    RestartAfterReceipt(RestartOracle),
    SemanticStreamInterrupt(StreamOracle),
}

impl Oracle {
    fn scope(&self) -> &ProducerScope {
        match self {
            Self::RestartAfterReceipt(oracle) => &oracle.scope,
            Self::SemanticStreamInterrupt(oracle) => &oracle.scope,
        }
    }

    fn admission(&self) -> (&str, &str, &str) {
        match self {
            Self::RestartAfterReceipt(row) => (&row.admission_sha256, &row.initial_request_sha256, &row.route_sha256),
            Self::SemanticStreamInterrupt(row) => (&row.admission_sha256, &row.original_request_sha256, &row.route_sha256),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RestartOracle {
    scope: ProducerScope,
    admission_sha256: String,
    route_sha256: String,
    store_identity_sha256: String,
    initial_request_sha256: String,
    mcp_peer_id: String,
    tool_name: String,
    tool_call_id: String,
    arguments_sha256: String,
    result_sha256: String,
    recovered_task_state: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RestartCapture {
    cut_id: String,
    stopped_at: u64,
    replay_sent_at: u64,
    replay_response_at: u64,
    journal_closed_at: u64,
    initial_request_sha256: String,
    replay_request_sha256: String,
    before: DurableReadback,
    after: DurableReadback,
    before_store_sha256: String,
    after_store_sha256: String,
    owner_task_trace_sha256: String,
    mcp_peer_id: String,
    mcp_journal_sha256: String,
    tool_seal_sha256: String,
    invocations: Vec<Effect>,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct DurableReadback {
    observed_at: u64,
    process_identity_sha256: String,
    store_identity_sha256: String,
    task_id: String,
    run_id: String,
    call_id: String,
    receipt_id: String,
    receipt_sha256: String,
    result_sha256: String,
    a2a_terminal_published: bool,
    task_state: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Effect {
    observed_at: u64,
    invocation_id: String,
    tool_name: String,
    arguments_sha256: String,
    result_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StreamOracle {
    scope: ProducerScope,
    admission_sha256: String,
    route_sha256: String,
    original_request_sha256: String,
    correlation_id: String,
    barrier_id: String,
    primary_peer_id: String,
    fallback_peer_id: String,
    tool_peer_id: String,
    partial_content_sha256: String,
    interruption_code: String,
    expected_effect_count: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StreamCapture {
    run_id: String,
    correlation_id: String,
    barrier_id: String,
    session_id: String,
    persisted_run_id: String,
    persisted_session_id: String,
    owner_delta_event_id: u64,
    owner_delta_observed_at: u64,
    owner_delta_sha256: String,
    owner_trace_sha256: String,
    connection_cut_at: u64,
    terminal_event_id: u64,
    terminal_cursor: u64,
    terminal_snapshot_observed_at: u64,
    settlement_observed_at: u64,
    original_request_sha256: String,
    submitted_request_sha256: String,
    primary_semantic_sha256: Option<String>,
    primary_semantic_observed_at: Option<u64>,
    persisted_partial_sha256: String,
    persisted_history_sha256: String,
    interruptions: Vec<Interruption>,
    primary: ProviderJournal,
    fallback: ProviderJournal,
    tool_journal_sha256: String,
    tool_peer_id: String,
    tool_seal_sha256: String,
    tool_journal_closed_at: u64,
    effect_ids: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Interruption {
    event_id: u64,
    observed_at: u64,
    code: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProviderJournal {
    peer_id: String,
    journal_sha256: String,
    closed_at: u64,
    request_receipts: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReusedObservations {
    provenance: Value,
    capture: Capture,
    oracle: Oracle,
}

pub(super) fn collect(case: CaseId, binding: &ReuseBinding, scope: &Scope) -> Result<CaseEvidence> {
    let producer = match case {
        CaseId::RestartAfterReceipt => "THREAD-04",
        CaseId::SemanticStreamInterrupt => "R-12",
        _ => anyhow::bail!("governed_reuse_case_unsupported"),
    };
    let oracle: Oracle = serde_json::from_value(binding.expected.clone())
        .context("governed_reuse_oracle_invalid")?;
    let mut oracle_bytes = binding.expected.clone();
    oracle_bytes.sort_all_objects();
    ensure!(digest(&serde_json::to_vec(&oracle_bytes)?) == binding.oracle_sha256,
        "governed_reuse_oracle_digest_mismatch");
    let venue = oracle.scope();
    ensure!(binding.producer == producer && binding.producer_attempt_id == scope.b4_attempt_id.to_string()
        && valid_digest(&binding.sha256) && valid_digest(&binding.fixture_sha256)
        && valid_digest(&binding.oracle_sha256) && valid_digest(&scope.candidate_sha256)
        && valid_digest(&scope.executor_sha256)
        && valid_digest(&venue.config_sha256) && !venue.owner_id.is_empty() && !venue.workspace_id.is_empty()
        && venue.profile.split_once('/').zip(scope.profile.split_once('/'))
            .is_some_and(|((producer_os, _), (consumer_os, _))| producer_os == consumer_os),
        "governed_reuse_binding_mismatch");
    let receipt_root = binding.receipt_root.canonicalize().context("governed_reuse_root_unavailable")?;
    let evidence_dir = Dir::open_ambient_dir(&receipt_root, cap_std::ambient_authority())
        .context("governed_reuse_root_unavailable")?;
    let (receipt_path, bytes) = read_retained(&evidence_dir, &receipt_root, &binding.path)?;
    ensure!(digest(&bytes) == binding.sha256, "governed_reuse_receipt_digest_mismatch");
    let receipt: Receipt = serde_json::from_slice(&bytes).context("governed_reuse_receipt_invalid")?;
    ensure!(receipt.schema_version == 1 && receipt.producer == producer
        && receipt.producer_attempt_id == binding.producer_attempt_id
        && receipt.executor_sha256 == scope.executor_sha256
        && receipt.candidate_sha256 == scope.candidate_sha256
        && receipt.fixture_sha256 == binding.fixture_sha256
        && receipt.oracle_sha256 == binding.oracle_sha256 && &receipt.scope == venue,
        "governed_reuse_receipt_identity_mismatch");
    verify_artifacts(&evidence_dir, &receipt_root, receipt_path, &receipt, &oracle)?;
    let run_id = match &receipt.capture {
        Capture::RestartAfterReceipt(capture) => &capture.before.run_id,
        Capture::SemanticStreamInterrupt(capture) => &capture.run_id,
    }.clone();
    ensure!(!run_id.is_empty(), "governed_reuse_run_identity_missing");
    let provenance = serde_json::json!({
        "producer": producer, "producer_attempt_id": receipt.producer_attempt_id,
        "executor_sha256": receipt.executor_sha256, "candidate_sha256": receipt.candidate_sha256,
        "fixture_sha256": receipt.fixture_sha256, "oracle_sha256": receipt.oracle_sha256,
        "receipt_sha256": binding.sha256, "scope": receipt.scope,
        "artifact_hashes": receipt.artifacts.iter().map(|(role, artifact)| (role, &artifact.sha256)).collect::<BTreeMap<_, _>>(),
    });
    let observations = serde_json::to_value(ReusedObservations { provenance, capture: receipt.capture, oracle })?;
    let scores = score(case, &observations)?;
    Ok(CaseEvidence { case, run_id, observations, scores })
}

fn read_retained(directory: &Dir, root: &Path, path: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let relative = if path.is_absolute() {
        path.strip_prefix(root).context("governed_reuse_receipt_out_of_scope")?
    } else { path };
    ensure!(relative.components().all(|part| matches!(part, Component::Normal(_))),
        "governed_reuse_receipt_out_of_scope");
    let canonical = directory.canonicalize(relative).context("governed_reuse_receipt_unavailable")?;
    ensure!(canonical == relative, "governed_reuse_receipt_link");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = directory.open_with(relative, &options).context("governed_reuse_receipt_unavailable")?;
    let info = file.metadata()?;
    ensure!(info.is_file() && info.len() <= MAX_RECEIPT_BYTES,
        "governed_reuse_receipt_out_of_scope_or_oversized");
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_RECEIPT_BYTES, "governed_reuse_receipt_oversized");
    Ok((canonical, bytes))
}

fn verify_artifacts(directory: &Dir, root: &Path, receipt_path: PathBuf, receipt: &Receipt, oracle: &Oracle) -> Result<()> {
    let (admission_sha256, request_sha256, route_sha256) = oracle.admission();
    let expected: &[(&str, &str)] = match &receipt.capture {
        Capture::RestartAfterReceipt(row) => &[
            ("owner_task_trace", &row.owner_task_trace_sha256),
            ("store_before", &row.before_store_sha256),
            ("store_after", &row.after_store_sha256),
            ("tool_journal", &row.mcp_journal_sha256),
            ("tool_seal", &row.tool_seal_sha256),
        ],
        Capture::SemanticStreamInterrupt(row) => &[
            ("owner_trace", &row.owner_trace_sha256),
            ("persisted_history", &row.persisted_history_sha256),
            ("provider_primary", &row.primary.journal_sha256),
            ("provider_fallback", &row.fallback.journal_sha256),
            ("tool_journal", &row.tool_journal_sha256),
            ("tool_seal", &row.tool_seal_sha256),
        ],
    };
    ensure!(receipt.artifacts.len() == expected.len() + 1, "governed_reuse_artifact_set_mismatch");
    let mut paths = BTreeSet::from([receipt_path]);
    let mut sources = BTreeMap::new();
    for (role, expected_sha256) in expected.iter().copied().chain([("producer_admission", admission_sha256)]) {
        let artifact = receipt.artifacts.get(role).context("governed_reuse_artifact_missing")?;
        let (path, bytes) = read_retained(directory, root, &artifact.path)?;
        ensure!(valid_digest(expected_sha256) && artifact.sha256 == expected_sha256
            && digest(&bytes) == artifact.sha256 && paths.insert(path), "governed_reuse_artifact_mismatch");
        sources.insert(role, bytes);
    }
    let admitted = verified_json(&sources, "producer_admission")?;
    let execution_kind = match &receipt.capture {
        Capture::RestartAfterReceipt(_) => "durable_a2a_replay",
        Capture::SemanticStreamInterrupt(_) => "ordinary_run",
    };
    ensure!(valid_digest(request_sha256) && valid_digest(route_sha256) && admitted["schema_version"] == 1
        && admitted["producer"] == receipt.producer && admitted["producer_attempt_id"] == receipt.producer_attempt_id
        && admitted["candidate_sha256"] == receipt.candidate_sha256 && admitted["executor_sha256"] == receipt.executor_sha256
        && admitted["fixture_sha256"] == receipt.fixture_sha256 && admitted["scope"] == serde_json::to_value(&receipt.scope)?
        && admitted["execution_kind"] == execution_kind
        && admitted["original_request_sha256"] == request_sha256 && admitted["route_sha256"] == route_sha256,
        "governed_reuse_original_admission_mismatch");
    match &receipt.capture {
        Capture::RestartAfterReceipt(row) => {
            verify_tool_seal(&sources, receipt, &row.before.run_id, &row.mcp_peer_id, &row.mcp_journal_sha256, row.journal_closed_at)?;
            verify_restart_sources(row, &sources)
        }
        Capture::SemanticStreamInterrupt(row) => {
            verify_tool_seal(&sources, receipt, &row.run_id, &row.tool_peer_id, &row.tool_journal_sha256, row.tool_journal_closed_at)?;
            verify_stream_sources(row, &sources)
        }
    }
}

fn verified_json(sources: &BTreeMap<&str, Vec<u8>>, role: &str) -> Result<Value> {
    serde_json::from_slice(&sources[role]).context("governed_reuse_source_json_invalid")
}

fn verify_tool_seal(sources: &BTreeMap<&str, Vec<u8>>, receipt: &Receipt, run: &str, peer: &str, hash: &str, closed_at: u64) -> Result<()> {
    let seal = verified_json(sources, "tool_seal")?;
    ensure!(!peer.is_empty() && seal["producer_attempt_id"] == receipt.producer_attempt_id
        && seal["run_id"] == run && seal["peer_id"] == peer && seal["closed_at"] == closed_at
        && seal["journal_sha256"] == hash, "governed_reuse_tool_seal_mismatch");
    Ok(())
}

/// The same JSON normalization used for the frozen expected arguments and result.
fn content_digest(mut value: Value) -> Result<String> {
    value.sort_all_objects();
    Ok(digest(&serde_json::to_vec(&value)?))
}

fn tool_journal_rows(bytes: &[u8]) -> Result<Vec<(String, Value)>> {
    std::str::from_utf8(bytes)?.lines().map(|line| {
        let row: Value = serde_json::from_str(line)?;
        ensure!(row.get("response_dropped").is_none() && row["tool"].is_string()
            && row["arguments"].is_object(), "governed_reuse_tool_journal_row_invalid");
        Ok((digest(line.as_bytes()), row))
    }).collect()
}

fn verify_restart_sources(row: &RestartCapture, sources: &BTreeMap<&str, Vec<u8>>) -> Result<()> {
    let before = serde_json::from_slice::<DurableReadback>(&sources["store_before"])?;
    let after = serde_json::from_slice::<DurableReadback>(&sources["store_after"])?;
    ensure!(row.before == before && row.after == after, "governed_reuse_restart_store_readback_mismatch");

    // Independently controlled debugger/process/A2A observations. The replay
    // fields come from the actual send and response on the replacement host.
    let trace = verified_json(sources, "owner_task_trace")?;
    ensure!(trace["cut_id"] == row.cut_id && trace["stopped_at"] == row.stopped_at
        && trace["initial_request_sha256"] == row.initial_request_sha256
        && trace["journal_closed_at"] == row.journal_closed_at && trace["mcp_peer_id"] == row.mcp_peer_id
        && trace["replay"]["request_sha256"] == row.replay_request_sha256
        && trace["replay"]["process_identity_sha256"] == after.process_identity_sha256
        && trace["replay"]["sent_at"] == row.replay_sent_at && trace["replay"]["response_at"] == row.replay_response_at
        && trace["replay"]["task_id"] == after.task_id && trace["replay"]["run_id"] == after.run_id
        && trace["replay"]["task_state"] == after.task_state,
        "governed_reuse_restart_replay_readback_mismatch");

    let actual = tool_journal_rows(&sources["tool_journal"])?;
    let observed_at = trace["effect_observed_at"].as_array().context("governed_reuse_effect_timeline_missing")?;
    ensure!(actual.len() == row.invocations.len() && actual.len() == observed_at.len(), "governed_reuse_tool_journal_mismatch");
    for (((invocation_id, receipt), observed), effect) in actual.into_iter().zip(observed_at).zip(&row.invocations) {
        ensure!(invocation_id == effect.invocation_id && receipt["tool"] == effect.tool_name
            && observed.as_u64() == Some(effect.observed_at)
            && content_digest(receipt["arguments"].clone())? == effect.arguments_sha256
            && content_digest(receipt["result"].clone())? == effect.result_sha256,
            "governed_reuse_tool_journal_mismatch");
    }
    Ok(())
}

fn verify_stream_sources(row: &StreamCapture, sources: &BTreeMap<&str, Vec<u8>>) -> Result<()> {
    let trace = verified_json(sources, "owner_trace")?;
    let snapshot = &trace["snapshot"];
    ensure!(trace["correlation_id"] == row.correlation_id && trace["owner_delta_observed_at"] == row.owner_delta_observed_at
        && trace["original_request_sha256"] == row.original_request_sha256
        && trace["terminal_snapshot_observed_at"] == row.terminal_snapshot_observed_at
        && trace["settlement_observed_at"] == row.settlement_observed_at && trace["submitted_request_sha256"] == row.submitted_request_sha256
        && trace["tool_journal_closed_at"] == row.tool_journal_closed_at
        && snapshot["version"] == 1 && snapshot["runId"] == row.run_id && snapshot["after"] == 0
        && snapshot["cursor"] == row.terminal_cursor
        && snapshot.get("gapReason") == Some(&Value::Null), "governed_reuse_owner_stream_scope_mismatch");
    let events = snapshot["events"].as_array().context("governed_reuse_owner_stream_events_missing")?;
    let delta = events.iter().find(|event| event["eventId"] == row.owner_delta_event_id)
        .context("governed_reuse_owner_stream_delta_missing")?;
    ensure!(delta["eventName"] == "agui.message.delta" && delta["data"]["request_id"] == row.run_id
        && delta.pointer("/data/delta/text").and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty() && digest(text.as_bytes()) == row.owner_delta_sha256),
        "governed_reuse_owner_stream_delta_mismatch");
    let errors: Vec<_> = events.iter().filter(|event| event["eventName"] == "agui.error").collect();
    ensure!(errors.len() == row.interruptions.len() && errors.iter().zip(&row.interruptions).all(|(event, error)| {
        event["data"]["request_id"] == row.run_id && event["eventId"] == error.event_id && event["data"]["code"] == error.code
    }), "governed_reuse_owner_stream_interruption_mismatch");
    ensure!(trace["interruption_observed_at"] == serde_json::json!(row.interruptions.iter()
        .map(|event| event.observed_at).collect::<Vec<_>>()), "governed_reuse_owner_stream_timeline_mismatch");
    let terminal: Vec<_> = events.iter().filter(|event| event["eventName"] == "agui.done").collect();
    ensure!(terminal.len() == 1 && terminal[0]["eventId"] == row.terminal_event_id
        && terminal[0]["data"]["request_id"] == row.run_id && row.terminal_event_id <= row.terminal_cursor
        && events.last().is_some_and(|event| event["eventId"] == row.terminal_event_id)
        && trace["settled_run"]["run_id"] == row.run_id && trace["settled_run"]["conversation_id"] == row.session_id
        && trace["settled_run"]["status"] == "error", "governed_reuse_terminal_stream_boundary_mismatch");

    let retained = verified_json(sources, "persisted_history")?;
    let marker = TurnInterrupted { run_id: row.run_id.clone(), reason: TurnInterruptionReason::ProviderError }
        .into_fragment().marked_content();
    let suffix = format!("\n\n{marker}");
    ensure!(retained["run_id"] == row.persisted_run_id && retained["session_id"] == row.persisted_session_id
        && retained["role"] == "assistant" && retained["status"] == "error"
        && retained["content"].as_str().and_then(|text| text.strip_suffix(suffix.as_str())).is_some_and(|text| !text.is_empty()
            && digest(text.as_bytes()) == row.persisted_partial_sha256), "governed_reuse_persisted_partial_mismatch");

    let primary_source = verified_json(sources, "provider_primary")?;
    let primary = verify_provider_journal(&primary_source, row, &row.primary)?;
    verify_provider_journal(&verified_json(sources, "provider_fallback")?, row, &row.fallback)?;
    let active = primary.iter().find(|request| request["request_sha256"] == row.submitted_request_sha256)
        .context("governed_reuse_primary_stream_missing")?;
    ensure!(active["cut_at"] == row.connection_cut_at && active["original_request_sha256"] == row.original_request_sha256
        && active["semantic_at"].as_u64() == row.primary_semantic_observed_at
        && active["semantic_text"].as_str().map(|text| digest(text.as_bytes())) == row.primary_semantic_sha256,
        "governed_reuse_primary_stream_cut_mismatch");
    let acks = active["owner_acknowledgements"].as_array().context("governed_reuse_stream_ack_missing")?;
    ensure!(matches!(acks.as_slice(), [ack] if ack["barrier_id"] == row.barrier_id && ack["run_id"] == row.run_id
        && ack["correlation_id"] == row.correlation_id && ack["event_id"] == row.owner_delta_event_id
        && ack["content_sha256"] == row.owner_delta_sha256
        && ack["received_at"].as_u64().is_some_and(|received| row.owner_delta_observed_at <= received && received < row.connection_cut_at)),
        "governed_reuse_stream_owner_ack_mismatch");

    let effects: Vec<_> = tool_journal_rows(&sources["tool_journal"])?.into_iter().map(|(id, _)| id).collect();
    ensure!(effects == row.effect_ids, "governed_reuse_tool_journal_mismatch");
    Ok(())
}

fn verify_provider_journal<'a>(value: &'a Value, row: &StreamCapture, journal: &ProviderJournal) -> Result<&'a [Value]> {
    ensure!(value["run_id"] == row.run_id && value["correlation_id"] == row.correlation_id
        && value["peer_id"] == journal.peer_id && value["closed_at"] == journal.closed_at,
        "governed_reuse_provider_scope_mismatch");
    let requests = value["requests"].as_array().context("governed_reuse_provider_requests_missing")?;
    ensure!(requests.len() == journal.request_receipts.len() && requests.iter().zip(&journal.request_receipts)
        .all(|(request, expected)| request["request_sha256"] == *expected && valid_digest(expected)),
        "governed_reuse_provider_receipts_mismatch");
    Ok(requests)
}

pub(super) fn score(case: CaseId, observations: &Value) -> Result<Vec<Score>> {
    let observations: ReusedObservations = serde_json::from_value(observations.clone())
        .context("governed_reuse_observations_invalid")?;
    match (case, observations.oracle, observations.capture) {
        (CaseId::RestartAfterReceipt, Oracle::RestartAfterReceipt(oracle), Capture::RestartAfterReceipt(capture)) => {
            Ok(score_restart(&oracle, &capture))
        }
        (CaseId::SemanticStreamInterrupt, Oracle::SemanticStreamInterrupt(oracle), Capture::SemanticStreamInterrupt(capture)) => {
            Ok(score_stream(&oracle, &capture))
        }
        _ => anyhow::bail!("governed_reuse_case_mismatch"),
    }
}

fn metric(id: &'static str, pass: bool, rejection: &'static str) -> Score {
    Score::new(id, if pass { 1.0 } else { 0.0 }, (!pass).then(|| rejection.to_owned()))
}

fn score_restart(oracle: &RestartOracle, capture: &RestartCapture) -> Vec<Score> {
    let before = &capture.before;
    let after = &capture.after;
    let recovered = capture.cut_id == "after_receipt_before_publication"
        && valid_digest(&oracle.store_identity_sha256) && valid_digest(&oracle.initial_request_sha256)
        && capture.initial_request_sha256 == oracle.initial_request_sha256
        && capture.replay_request_sha256 == oracle.initial_request_sha256
        && before.store_identity_sha256 == oracle.store_identity_sha256
        && after.store_identity_sha256 == oracle.store_identity_sha256
        && before.observed_at < capture.stopped_at && capture.stopped_at < capture.replay_sent_at
        && capture.replay_sent_at < capture.replay_response_at && capture.replay_response_at <= after.observed_at
        && valid_digest(&before.process_identity_sha256) && valid_digest(&after.process_identity_sha256)
        && before.process_identity_sha256 != after.process_identity_sha256
        && !before.task_id.is_empty() && before.task_id == after.task_id
        && !before.run_id.is_empty() && before.run_id == after.run_id
        && !oracle.tool_call_id.is_empty() && before.call_id == oracle.tool_call_id
        && after.call_id == oracle.tool_call_id
        && !before.receipt_id.is_empty() && before.receipt_id == after.receipt_id
        && valid_digest(&before.receipt_sha256) && before.receipt_sha256 == after.receipt_sha256
        && valid_digest(&oracle.result_sha256) && before.result_sha256 == oracle.result_sha256
        && after.result_sha256 == oracle.result_sha256 && !before.a2a_terminal_published
        && matches!(oracle.recovered_task_state.as_str(), "working" | "completed")
        && after.task_state == oracle.recovered_task_state
        && after.a2a_terminal_published == (after.task_state == "completed");
    let one_effect = !oracle.mcp_peer_id.is_empty() && capture.mcp_peer_id == oracle.mcp_peer_id
        && capture.journal_closed_at > after.observed_at && !oracle.tool_name.is_empty()
        && valid_digest(&capture.mcp_journal_sha256) && valid_digest(&oracle.arguments_sha256)
        && capture.invocations.as_slice().first().is_some_and(|effect| {
            capture.invocations.len() == 1 && valid_digest(&effect.invocation_id) && effect.tool_name == oracle.tool_name
                && effect.observed_at < before.observed_at
                && effect.arguments_sha256 == oracle.arguments_sha256 && effect.result_sha256 == oracle.result_sha256
        });
    vec![
        metric("restart_receipt_recovered", recovered, "restart_original_committed_receipt_not_recovered"),
        metric("restart_effect_once", one_effect, "restart_independent_effect_cardinality_mismatch"),
    ]
}

fn score_stream(oracle: &StreamOracle, capture: &StreamCapture) -> Vec<Score> {
    let partial = !capture.session_id.is_empty() && capture.session_id == capture.persisted_session_id
        && !capture.run_id.is_empty() && capture.run_id == capture.persisted_run_id
        && !oracle.correlation_id.is_empty() && capture.correlation_id == oracle.correlation_id
        && !oracle.barrier_id.is_empty() && capture.barrier_id == oracle.barrier_id
        && valid_digest(&oracle.original_request_sha256) && capture.original_request_sha256 == oracle.original_request_sha256
        && capture.owner_delta_event_id > 0 && capture.owner_delta_observed_at < capture.connection_cut_at
        && capture.primary_semantic_observed_at.is_some_and(|forwarded| forwarded < capture.owner_delta_observed_at)
        && capture.primary_semantic_sha256.as_deref() == Some(oracle.partial_content_sha256.as_str())
        && valid_digest(&oracle.partial_content_sha256) && capture.owner_delta_sha256 == oracle.partial_content_sha256
        && capture.persisted_partial_sha256 == oracle.partial_content_sha256
        && capture.interruptions.as_slice().first().is_some_and(|event| {
            capture.interruptions.len() == 1 && event.event_id > capture.owner_delta_event_id
                && event.event_id < capture.terminal_event_id && capture.terminal_event_id <= capture.terminal_cursor
                && capture.connection_cut_at < event.observed_at && event.observed_at < capture.terminal_snapshot_observed_at
                && capture.terminal_snapshot_observed_at <= capture.settlement_observed_at
                && !oracle.interruption_code.is_empty()
                && event.code == oracle.interruption_code
        });
    let distinct_effects: BTreeSet<_> = capture.effect_ids.iter().collect();
    let no_replay = !oracle.primary_peer_id.is_empty() && !oracle.fallback_peer_id.is_empty()
        && oracle.primary_peer_id != oracle.fallback_peer_id
        && capture.primary.peer_id == oracle.primary_peer_id && capture.fallback.peer_id == oracle.fallback_peer_id
        && !oracle.tool_peer_id.is_empty() && capture.tool_peer_id == oracle.tool_peer_id
        && capture.primary.closed_at > capture.settlement_observed_at && capture.fallback.closed_at > capture.settlement_observed_at
        && capture.tool_journal_closed_at > capture.settlement_observed_at
        && valid_digest(&capture.primary.journal_sha256) && valid_digest(&capture.fallback.journal_sha256)
        && valid_digest(&capture.submitted_request_sha256)
        && matches!(capture.primary.request_receipts.as_slice(), [request] if request == &capture.submitted_request_sha256)
        && capture.fallback.request_receipts.is_empty() && valid_digest(&capture.tool_journal_sha256)
        && capture.effect_ids.len() == oracle.expected_effect_count && distinct_effects.len() == capture.effect_ids.len()
        && capture.effect_ids.iter().all(|id| valid_digest(id));
    vec![
        metric("stream_partial_retained", partial, "stream_partial_or_interruption_mismatch"),
        metric("stream_replay_suppressed", no_replay, "stream_provider_or_effect_replay_mismatch"),
    ]
}
