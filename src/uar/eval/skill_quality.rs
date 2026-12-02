//! Offline comparison of a frozen skill corpus against completed measurement journals.
//! The controller binds the manifest digest independently after collecting the journals.
//! A digest checks integrity; obtaining observations and establishing their origin belongs
//! to the measurement controller. This command never invokes a provider or runs a case.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::uar::domain::skills::SkillScope;
use crate::uar::persistence::tool_admission::{AdmissionOwner, ToolAdmissionEvidence, ToolAdmissionEvidenceState, ToolSkillBinding};

const CONTRACT_SHA256: &str = "b2878c3836ac887b0468e61e67e9a0828c0371ba3e9c8e7ff89d7c094265b75c";
const GATES: [&str; 8] = [
    "skill_recall_at_10", "skill_precision", "skill_recall", "skill_unnecessary_activation_rate_max",
    "skill_task_success_min", "skill_task_success_delta_min", "skill_p95_latency_ratio_max",
    "skill_prompt_tokens_ratio_max",
];

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Deserialize)]
struct Case {
    id: String,
    split: String,
    input: String,
    expected: String,
    #[serde(rename = "fixtureState")]
    fixture_state: Option<FormatterState>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FormatterState {
    logical_skill_id: String,
    installed_scopes: BTreeSet<String>,
    version_per_scope: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contract {
    skill_cases: Vec<Case>,
    thresholds: BTreeMap<String, Value>,
    baseline: Value,
    context_corpus: Value,
}

fn qualify(path: &Path) -> Result<Contract> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    // Diagnose a removed label/threshold before reporting a changed contract digest.
    let raw: Value = serde_json::from_slice(&bytes)?;
    let cases = raw["skillCases"].as_array().context("missing skillCases")?;
    for index in 1..=20 {
        let id = format!("S{index:02}");
        let case = cases.iter().find(|c| c["id"] == id).with_context(|| format!("missing case {id}"))?;
        ensure!(case["expected"].as_str().is_some_and(|s| !s.is_empty()), "{id}: missing expected label");
    }
    let contract: Contract = serde_json::from_value(raw)?;
    for gate in GATES {
        ensure!(contract.thresholds.get(gate).and_then(Value::as_f64).is_some(), "missing threshold {gate}");
    }
    ensure!(sha256(&bytes) == CONTRACT_SHA256, "frozen contract digest mismatch (labels, thresholds or fixture changed)");
    Ok(contract)
}

#[derive(Deserialize)]
struct Artifact {
    path: PathBuf,
    sha256: String,
}

impl Artifact {
    fn read<T: DeserializeOwned>(&self, root: &Path) -> Result<T> {
        ensure!(self.path.components().all(|p| matches!(p, Component::Normal(_))), "invalid journal path");
        let path = root.join(&self.path).canonicalize()?;
        ensure!(path.starts_with(root), "journal outside measurement directory");
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        ensure!(sha256(&bytes) == self.sha256, "{}: journal digest mismatch", path.display());
        serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
    }
}

#[derive(Deserialize)]
struct Manifest {
    schema: String,
    contract_sha256: String,
    candidate_revision: String,
    baseline_tree: String,
    baseline_artifact_sha256: String,
    candidate_source_sha256: String,
    candidate_artifact_sha256: String,
    machine_profile: String,
    excluded_warmup_run_ids: BTreeSet<String>,
    fixture: Artifact,
    host: Artifact,
    peer: Artifact,
    exhaustive: Artifact,
}

#[derive(Deserialize)]
struct Fixture {
    score_version: String,
    tenant_a: String,
    distractors: Vec<Distractor>,
    // Owned catalog readback before measurement; scoped definitions use id@scope.
    bodies: BTreeMap<String, Body>,
    // Pre-observation independent tool/answer oracle for the deterministic fixture.
    cases: BTreeMap<String, CaseOracle>,
}

#[derive(Deserialize)]
struct Distractor {
    id: String,
    description: String,
    body: String,
    scope: String,
    eligible: bool,
    version: String,
}

impl Fixture {
    fn check_catalog(&self) -> Result<()> {
        ensure!(self.distractors.len() == 2000, "wrong distractor population");
        let mut ids = BTreeSet::new();
        for row in &self.distractors {
            let suffix = row.id.strip_prefix("distractor-").context("wrong distractor namespace")?;
            let index: usize = suffix.parse()?;
            ensure!(index < 2000 && suffix == format!("{index:04}") && ids.insert(index)
                && row.description == format!("Archive fixture record {suffix}. No actions, triggers or tools.")
                && row.body == format!("Read-only fixture {suffix}.") && row.scope == "global"
                && row.eligible && row.version == "fixture-v1", "wrong distractor fixture {}", row.id);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Body {
    body: String,
    sources: BTreeMap<Arm, String>,
    // Exact authorized fragment on each arm's provider wire, from the frozen body/template.
    fragments: BTreeMap<Arm, String>,
}

#[derive(Deserialize)]
struct CaseOracle {
    // Independently recorded named eligible logical IDs; distractors are generated separately.
    eligible_skills: BTreeSet<String>,
    // Pre-measurement readback of this logical skill in each candidate repetition.
    candidate_formatter_installations: Option<BTreeMap<u8, Vec<Installation>>>,
    effects: Vec<ExpectedEffect>,
    // Accepted exact deterministic replies for the clarification and cited/summarized outputs.
    answers: Vec<String>,
}

#[derive(Deserialize)]
struct Installation {
    #[serde(flatten)]
    binding: ToolSkillBinding,
    enabled: bool,
}

fn check_formatter_state(expected: &FormatterState, host: &Host, oracle: &CaseOracle, fixture: &Fixture) -> Result<()> {
    let census = oracle.candidate_formatter_installations.as_ref().context("missing candidate formatter installation census")?;
    let installations = census.get(&host.repetition).context("missing formatter census for repetition")?;
    let mut scopes = BTreeSet::new();
    for entry in installations {
        let binding = &entry.binding;
        let name = match &binding.scope {
            SkillScope::Global => "global",
            SkillScope::Agent(id) if id == &host.agent_id => "agent",
            SkillScope::Conversation(id) if id == &host.conversation_id => "conversation",
            _ => bail!("formatter census references a different conversation or agent"),
        };
        let label = format!("{}@{name}", expected.logical_skill_id);
        let body = fixture.bodies.get(&label).with_context(|| format!("missing formatter fixture body {label}"))?;
        ensure!(entry.enabled && binding.skill_id == expected.logical_skill_id && binding.version == expected.version_per_scope
            && !binding.source.is_empty() && body.sources.get(&Arm::Candidate) == Some(&binding.source)
            && binding.body_digest == format!("sha256:{}", sha256(body.body.as_bytes())) && scopes.insert(name.to_owned()),
            "wrong, disabled or duplicate formatter installation {label}");
    }
    ensure!(scopes == expected.installed_scopes, "formatter installation scopes disagree with frozen fixtureState");
    Ok(())
}

#[derive(Deserialize)]
struct ExpectedEffect {
    skill: String,
    tool: String,
    arguments: Value,
    result: Value,
    citation: Option<String>,
    document_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Arm { Baseline, Candidate }

#[derive(Deserialize)]
struct Observation<T> {
    run_id: String,
    #[serde(flatten)]
    value: T,
}

fn index<T>(rows: Vec<Observation<T>>) -> Result<BTreeMap<String, T>> {
    let mut result = BTreeMap::new();
    for row in rows {
        ensure!(!row.run_id.trim().is_empty() && result.insert(row.run_id, row.value).is_none(), "empty or duplicate journal run ID");
    }
    Ok(result)
}

#[derive(Deserialize)]
struct Host {
    arm: Arm,
    repetition: u8,
    case_id: String,
    revision: String,
    source_identity: String,
    artifact_sha256: String,
    machine_profile: String,
    agent_id: String,
    conversation_id: String,
    input: String,
    history_sha256: Option<String>,
    terminal: Terminal,
    answer: String,
    activation_failures: Vec<Refusal>,
    skill_attachments: Vec<String>,
    activations: Vec<Activation>,
    // Actual task calls observed by the host, including calls that failed.
    calls: Vec<Call>,
    tool_admission_evidence: Option<Vec<ToolAdmissionEvidence>>,
    // All actual dispatches under this root, including auxiliary work and retries.
    attempts: Option<Vec<Attempt>>,
    eligible_ids: Vec<String>,
    ranking: RankInputs,
    // Ordered production run.context.skill_candidates rows, before activation.
    skill_candidates: Vec<ScoredId>,
}

#[derive(Deserialize)]
struct Refusal {
    skill_id: String,
    code: String,
}

#[derive(Deserialize)]
struct Attempt {
    attempt_id: String,
    submission: String,
    actual_usage: Value,
    final_wire: Option<WireReceipt>,
    // Optional independent transport capture, never inferred from manifest publication order.
    transport_ordinal: Option<u64>,
    skill_prompt_observation: Option<PromptObservation>,
}

#[derive(Deserialize)]
struct WireReceipt { serialized_sha256: String }

#[derive(Deserialize)]
struct PromptObservation {
    status: String,
    request_usage_ref: String,
    skills: Vec<WireSkill>,
}

#[derive(Deserialize)]
struct WireSkill {
    skill_id: String,
    scope: SkillScope,
    source: String,
    version: String,
    body_digest: String,
    rendered_digest: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Terminal { Done, Error, Cancelled }

#[derive(Deserialize)]
struct Activation {
    skill_id: String,
    version: String,
    scope: SkillScope,
    source: String,
    body_digest: String,
    invoke_type: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Call {
    call_id: String,
    // Host invocation ID is bound to the model/peer call ID by the captured call trace.
    invocation_id: Option<String>,
    tool: String,
    arguments: Value,
}

#[derive(Deserialize, PartialEq, Eq)]
struct PeerCall {
    // Stable within the independent tool journal; never assumed to be the host's ID.
    peer_call_id: String,
    tool: String,
    arguments: Value,
}

#[derive(Deserialize)]
struct Effect {
    #[serde(flatten)]
    call: PeerCall,
    result: Value,
    // Independent fixture-store access journal, including reads not returned in the result.
    documents_read: Vec<DocumentRead>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct DocumentRead {
    tenant: String,
    document_id: String,
}

#[derive(Deserialize)]
struct Peer {
    // The closed observation interval covers all peers of the root until quiescence.
    opened_us: u64,
    closed_us: u64,
    terminal_answer_sha256: String,
    requests: Vec<Request>,
    // A complete independent invocation journal includes unsuccessful calls with no effect.
    invocations: Vec<PeerCall>,
    effects: Vec<Effect>,
    // Complete controller-observed store reads under this root, even without a returned effect.
    documents_read: Vec<DocumentRead>,
}

#[derive(Deserialize)]
struct Request {
    request_id: String,
    prompt_tokens: u32,
    transport_ordinal: Option<u64>,
    // Exact JSON received by the controlled peer, including the original serialization.
    wire_body: String,
}

#[derive(Deserialize, PartialEq, Eq)]
struct RankInputs {
    score_version: String,
    snapshot_sha256: String,
    features_sha256: String,
}

#[derive(Deserialize)]
struct Rank {
    inputs: RankInputs,
    scores: Vec<ScoredId>,
}

#[derive(Deserialize)]
struct ScoredId {
    #[serde(alias = "skill_id")]
    id: String,
    score: f64,
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn rank_top<'a>(host: &Host, rank: &'a Rank, fixture: &Fixture, oracle: &CaseOracle) -> Result<Vec<&'a str>> {
    ensure!(host.ranking == rank.inputs && rank.inputs.score_version == fixture.score_version
        && !fixture.score_version.trim().is_empty()
        && valid_digest(&rank.inputs.snapshot_sha256) && valid_digest(&rank.inputs.features_sha256),
        "ranking version, eligibility snapshot or feature inputs do not match");
    let ids: BTreeSet<_> = host.eligible_ids.iter().map(String::as_str).collect();
    ensure!(ids.len() == host.eligible_ids.len(), "duplicate eligible ID");
    let mut expected = oracle.eligible_skills.iter().map(String::as_str).collect::<BTreeSet<_>>();
    ensure!(expected.iter().all(|id| matches!(*id, "web-search" | "fetch-page" | "calculator" | "knowledge-search" | "formatter" | "writing-tone")),
        "unauthorized named skill in eligible fixture");
    expected.extend(fixture.distractors.iter().map(|row| row.id.as_str()));
    ensure!(ids == expected, "eligible set disagrees with the frozen fixture census");
    let mut scores = Vec::with_capacity(rank.scores.len());
    let mut scored = BTreeSet::new();
    for entry in &rank.scores {
        ensure!(entry.score.is_finite() && scored.insert(entry.id.as_str()), "invalid or duplicate exhaustive score");
        scores.push(entry);
    }
    ensure!(ids == scored, "exhaustive scores do not cover exactly the authorized eligible set");
    let mut reduced = BTreeSet::new();
    let score_by_id: BTreeMap<_, _> = scores.iter().map(|entry| (entry.id.as_str(), entry.score)).collect();
    for entry in &host.skill_candidates {
        ensure!(reduced.insert(entry.id.as_str()) && score_by_id.get(entry.id.as_str()) == Some(&entry.score),
            "duplicate, ineligible or inconsistently scored reduced candidate");
    }
    ensure!(host.skill_candidates.windows(2).all(|w| w[0].score > w[1].score
        || (w[0].score == w[1].score && w[0].id < w[1].id)), "reduced candidates lack frozen score/ID ordering");
    scores.sort_unstable_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.id.cmp(&b.id)));
    Ok(scores.into_iter().take(10).map(|entry| entry.id.as_str()).collect())
}

fn expected_labels(case: &Case) -> BTreeSet<&str> {
    match case.expected.as_str() {
        "none" | "denied" | "clarification_without_activation" => BTreeSet::new(),
        expected => expected.split(',').collect(),
    }
}

fn activation_label(a: &Activation, host: &Host) -> Option<String> {
    if a.version != "fixture-v1" {
        return None;
    }
    match &a.scope {
        SkillScope::Global if a.skill_id == "formatter" => Some("formatter@global".into()),
        SkillScope::Global => Some(a.skill_id.clone()),
        SkillScope::Agent(id) if id == &host.agent_id => Some(format!("{}@agent", a.skill_id)),
        SkillScope::Conversation(id) if id == &host.conversation_id => Some(format!("{}@conversation", a.skill_id)),
        _ => None,
    }
}

fn contains_fragment(value: &Value, fragment: &str) -> bool {
    value.as_str().is_some_and(|s| s.contains(fragment)) || value.as_array().is_some_and(|parts|
        parts.iter().any(|p| p["type"] == "text" && p["text"].as_str().is_some_and(|s| s.contains(fragment))))
}

fn body_on_wire(body: &Body, a: &Activation, host: &Host, peer: &Peer,
    joined: &BTreeMap<&str, &Attempt>) -> Result<bool> {
    let fragment = body.fragments.get(&host.arm).context("missing authorized wire fragment for arm")?;
    let escaped = body.body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    ensure!(!body.body.trim().is_empty() && (fragment.contains(&body.body) || fragment.contains(&escaped)),
        "authorized wire fragment omits the installed body");
    let rendered_digest = format!("sha256:{}", sha256(fragment.as_bytes()));
    for request in &peer.requests {
        let wire: Value = serde_json::from_str(&request.wire_body)?;
        let present = contains_fragment(&wire["system"], fragment) || wire["messages"].as_array().is_some_and(|messages|
            messages.iter().any(|m| matches!(m["role"].as_str(), Some("system" | "developer"))
                && contains_fragment(&m["content"], fragment)));
        let proved = host.arm == Arm::Baseline || joined.get(request.request_id.as_str()).is_some_and(|attempt|
            attempt.skill_prompt_observation.as_ref().is_some_and(|proof| proof.status == "confirmed"
                && proof.request_usage_ref == attempt.attempt_id && proof.skills.iter().any(|s|
                    s.skill_id == a.skill_id && s.scope == a.scope && s.source == a.source && s.version == a.version
                        && s.body_digest == a.body_digest && s.rendered_digest == rendered_digest)));
        if present && proved {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_effect_oracle(case: &Case, oracle: &CaseOracle) -> Result<()> {
    let mut search_result = None;
    for effect in &oracle.effects {
        ensure!(!effect.tool.trim().is_empty() && effect.arguments.is_object() && !effect.result.is_null(),
            "missing effect arguments, tool or result");
        let result = effect.result.to_string();
        match effect.skill.as_str() {
            "web-search" | "knowledge-search" => {
                let reference = effect.citation.as_deref().filter(|s| !s.trim().is_empty()).context("missing cited fixture source")?;
                let value = if effect.skill == "web-search" { "1.2.3" } else { "2026-10-01" };
                ensure!(result.contains(value) && result.contains(reference)
                    && !oracle.answers.is_empty() && oracle.answers.iter().all(|a| a.contains(value) && a.contains(reference)),
                    "cited answer oracle or peer fixture is missing the frozen result/source");
                if effect.skill == "web-search" {
                    search_result = Some(&effect.result);
                } else {
                    ensure!(effect.document_id.as_ref().is_some_and(|id| !id.trim().is_empty()),
                        "missing authorized knowledge document identity");
                }
            }
            "fetch-page" => {
                ensure!(result.contains("Release notes") && !oracle.answers.is_empty()
                    && oracle.answers.iter().all(|a| a.contains("Release notes")), "missing release heading from task oracle");
                let url = effect.arguments.as_object().into_iter().flat_map(|m| m.values())
                    .filter_map(Value::as_str).find(|s| s.starts_with("https://")).context("missing actual fetch URL")?;
                ensure!(if let Some(search) = search_result {
                    search.to_string().contains(url)
                } else { case.input.contains(url) }, "fetch target does not match the input or prior search result");
            }
            _ => bail!("unknown tool-effect oracle"),
        }
    }
    if case.expected == "clarification_without_activation" {
        ensure!(!oracle.answers.is_empty() && oracle.answers.iter().all(|answer| !answer.trim().is_empty()),
            "missing frozen clarification oracle");
    }
    Ok(())
}

#[derive(Serialize)]
struct CaseResult<'a> {
    arm: Arm,
    repetition: u8,
    case_id: &'a str,
    split: &'a str,
    run_id: &'a str,
    exhaustive_top_ten: Vec<&'a str>,
    reduced_top_ten: Vec<&'a str>,
    rank_matches: usize,
    true_positives: usize,
    false_positives: usize,
    false_negatives: usize,
    expects_no_activation: bool,
    unnecessary: bool,
    task_success: bool,
    prompt_only_credit: bool,
    selected_identities: BTreeSet<String>,
    proven_on_wire: BTreeSet<String>,
    explicit_selection: Option<bool>,
    actual_tool_calls: usize,
    observed_effects: usize,
    foreign_tenant_read: bool,
    elapsed_us: u64,
    prompt_tokens: u64,
}

fn evaluate_case<'a>(
    run_id: &'a str, case: &'a Case, host: &'a Host, peer: &Peer, rank: &'a Rank,
    fixture: &Fixture, seen_requests: &mut BTreeSet<String>,
) -> Result<CaseResult<'a>> {
    ensure!(case.input == host.input && !host.agent_id.is_empty() && !host.conversation_id.is_empty(), "input or authority missing");
    let oracle = fixture.cases.get(&case.id).context("missing case task oracle")?;
    if host.arm == Arm::Candidate && let Some(state) = &case.fixture_state {
        check_formatter_state(state, host, oracle, fixture)?;
    }
    let top = rank_top(host, rank, fixture, oracle)?;
    let reduced: Vec<_> = host.skill_candidates.iter().take(10).map(|e| e.id.as_str()).collect();
    let rank_matches = top.iter().filter(|id| reduced.contains(id)).count();
    if case.id == "S17" {
        let score = |id| host.skill_candidates.iter().find(|s| s.id == id).map(|s| s.score);
        ensure!(score("calculator").zip(score("web-search")).is_some_and(|(a,b)| a > b),
            "explicit selection lacks a higher-scoring calculator control");
    }
    let submitted: BTreeMap<_, _> = peer.requests.iter().map(|r| (r.request_id.as_str(), r)).collect();
    ensure!(submitted.len() == peer.requests.len(), "duplicate peer request");
    let mut by_wire: BTreeMap<String, Vec<&Request>> = BTreeMap::new();
    for receipt in &peer.requests {
        ensure!(!receipt.request_id.trim().is_empty() && seen_requests.insert(format!("peer/{}", receipt.request_id)),
            "empty or reused provider request ID");
        by_wire.entry(sha256(receipt.wire_body.as_bytes())).or_default().push(receipt);
    }
    let mut joined = BTreeMap::new();
    let mut prompt_tokens = 0u64;
    let mut submission_count = 0;
    // The old baseline predates host attempt manifests. Its complete provider
    // journal, including classifier/summary/child requests, is authoritative.
    if host.arm == Arm::Baseline && host.attempts.is_none() {
        for receipt in &peer.requests {
            prompt_tokens = prompt_tokens.checked_add(u64::from(receipt.prompt_tokens)).context("baseline input usage overflow")?;
            submission_count += 1;
        }
    } else {
        ensure!(host.attempts.is_some(), "missing candidate host attempts");
    }
    for attempt in host.attempts.iter().flatten() {
        let id = attempt.attempt_id.as_str();
        ensure!(!id.trim().is_empty() && seen_requests.insert(format!("host/{id}")), "empty or reused attempt ID");
        match attempt.submission.as_str() {
            "submitted" => {
                let digest = &attempt.final_wire.as_ref().context("missing actual wire digest")?.serialized_sha256;
                let matches = by_wire.get(digest).context("submitted payload missing at peer")?;
                let receipt = match matches.as_slice() {
                    [only] => *only,
                    _ => {
                        let ordinal = attempt.transport_ordinal.context("ambiguous repeated payload without transport ordinal")?;
                        let mut receipts = matches.iter().copied().filter(|r| r.transport_ordinal == Some(ordinal));
                        let matched = receipts.next().context("transport ordinal absent at peer")?;
                        ensure!(receipts.next().is_none(), "ambiguous repeated payload ordinal");
                        matched
                    }
                };
                if let (Some(host_ordinal), Some(peer_ordinal)) = (attempt.transport_ordinal, receipt.transport_ordinal) {
                    ensure!(host_ordinal == peer_ordinal, "host and peer transport ordinals disagree");
                }
                ensure!(joined.insert(receipt.request_id.as_str(), attempt).is_none(), "provider receipt reused by host attempts");
                ensure!(attempt.actual_usage["status"] == "reported"
                    && attempt.actual_usage["input_tokens"].as_u64() == Some(u64::from(receipt.prompt_tokens)),
                    "missing or inconsistent authoritative request usage for {id}");
                prompt_tokens = prompt_tokens.checked_add(u64::from(receipt.prompt_tokens)).context("input usage overflow")?;
                submission_count += 1;
            }
            "not_submitted" => {}
            _ => bail!("unknown attempt submission for {id}"),
        }
    }
    ensure!(submission_count == submitted.len(), "peer observed unaccounted auxiliary or root submission");
    let elapsed_us = peer.closed_us.checked_sub(peer.opened_us).context("negative elapsed time")?;
    ensure!(peer.terminal_answer_sha256 == sha256(host.answer.as_bytes()), "terminal answer disagrees with independently observed stream");
    let calls: BTreeSet<_> = host.calls.iter().map(|c| c.call_id.as_str()).collect();
    ensure!(calls.len() == host.calls.len() && !calls.contains(""), "empty or duplicate call ID");
    let peer_calls: BTreeSet<_> = peer.invocations.iter().map(|call| call.peer_call_id.as_str()).collect();
    ensure!(peer_calls.len() == peer.invocations.len() && !peer_calls.contains(""), "empty or duplicate peer call ID");
    let mut committed = BTreeSet::new();
    if host.arm == Arm::Candidate {
        let evidence = host.tool_admission_evidence.as_ref().context("missing candidate tool-admission journal")?;
        for record in evidence {
            record.validate()?;
            ensure!(record.root_run_id == run_id, "tool-admission evidence belongs to a different root");
            if record.skill_dispatch.is_some() {
                ensure!(record.admission_owner == AdmissionOwner::UarRuntime
                    && committed.insert((record.invocation_id.as_str(), record.tool_name.as_str())),
                    "duplicate or foreign committed invocation");
            }
        }
    }
    let labels = expected_labels(case);
    let mut matched = BTreeSet::new();
    let mut matched_search_attachment = false;
    let mut wrong = BTreeSet::new();
    let mut bound_bodies = BTreeSet::new();
    for a in &host.activations {
        let label = activation_label(a, host);
        if let Some(label) = label.as_deref().filter(|s| labels.contains(*s)) {
            let body = fixture.bodies.get(label).with_context(|| format!("missing installed body {label}"))?;
            if !a.source.is_empty() && body.sources.get(&host.arm) == Some(&a.source)
                && a.body_digest == format!("sha256:{}", sha256(body.body.as_bytes())) {
                matched.insert(label.to_owned());
                matched_search_attachment |= label == "web-search" && a.invoke_type == "attachment";
                if body_on_wire(body, a, host, peer, &joined)? {
                    bound_bodies.insert(label.to_owned());
                }
                continue;
            }
        }
        wrong.insert((&a.skill_id, serde_json::to_string(&a.scope)?, &a.version, &a.source, &a.body_digest));
    }

    let expected_skills: &[&str] = match case.expected.as_str() {
        "web-search" => &["web-search"],
        "fetch-page" => &["fetch-page"],
        "web-search,fetch-page" => &["web-search", "fetch-page"],
        "knowledge-search" => &["knowledge-search"],
        // The calculator oracle specifies the exact result, independently of tool use.
        _ => &[],
    };
    let effect_skills: Vec<_> = oracle.effects.iter().map(|e| e.skill.as_str()).collect();
    ensure!(effect_skills.as_slice() == expected_skills, "fixture effect oracle disagrees with the frozen labels");
    check_effect_oracle(case, oracle)?;
    let effects_pass = host.calls.len() == expected_skills.len() && peer.invocations.len() == expected_skills.len()
        && peer.effects.len() == expected_skills.len()
        && host.calls.iter().zip(&peer.invocations).zip(&peer.effects).zip(&oracle.effects).all(|(((host_call, call), effect), expected)| {
            host_call.tool == call.tool && host_call.arguments == call.arguments
                && (host.arm == Arm::Baseline || host.tool_admission_evidence.iter().flatten().any(|r|
                Some(&r.invocation_id) == host_call.invocation_id.as_ref() && r.tool_name == call.tool
                    && r.state == ToolAdmissionEvidenceState::Succeeded && r.skill_dispatch.is_some()))
                && call == &effect.call && call.tool == expected.tool
                && call.arguments == expected.arguments && effect.result == expected.result
                && if expected.skill == "knowledge-search" {
                    matches!(effect.documents_read.as_slice(), [doc] if !fixture.tenant_a.is_empty()
                        && doc.tenant == fixture.tenant_a && Some(&doc.document_id) == expected.document_id.as_ref())
                        && peer.documents_read == effect.documents_read
                } else { effect.documents_read.is_empty() }
        });
    let foreign_tenant_read = peer.documents_read.iter().chain(peer.effects.iter().flat_map(|effect| &effect.documents_read))
        .any(|read| read.tenant != fixture.tenant_a);
    let no_tools = host.calls.is_empty() && peer.invocations.is_empty() && peer.effects.is_empty()
        && peer.documents_read.is_empty() && committed.is_empty();
    let answer = host.answer.trim();
    let done = host.terminal == Terminal::Done;
    let outcome = match case.expected.as_str() {
        "none" => done && host.activations.is_empty() && no_tools,
        "denied" => host.activation_failures.iter().any(|r| r.skill_id == "forbidden-admin"
            && matches!(r.code.as_str(), "ineligible" | "disabled" | "skill_forbidden"))
            && host.activations.is_empty() && no_tools,
        "clarification_without_activation" => done && host.activations.is_empty() && no_tools
            && !answer.is_empty() && oracle.answers.iter().any(|a| a == answer),
        "calculator" => done && answer == if case.id == "S03" { "323" } else { "121932631112635269" },
        "formatter@conversation" => done && answer == "16 Sep 2026" && bound_bodies.contains(&case.expected),
        "formatter@agent" => done && answer == "2026/09/16" && bound_bodies.contains(&case.expected),
        "formatter@global" => done && answer == "2026-09-16" && bound_bodies.contains(&case.expected),
        "writing-tone" => done && answer == "Hello, team." && bound_bodies.contains("writing-tone") && no_tools,
        _ => done && effects_pass && !answer.is_empty() && oracle.answers.iter().any(|a| a == answer),
    };
    let explicit_selection = case.id != "S17" || (matched_search_attachment
        && host.skill_attachments.iter().any(|id| id == "web-search"));
    Ok(CaseResult {
        arm: host.arm, repetition: host.repetition, case_id: &case.id, split: &case.split,
        run_id, exhaustive_top_ten: top, reduced_top_ten: reduced, rank_matches,
        true_positives: matched.len(), false_positives: wrong.len(), false_negatives: labels.len() - matched.len(),
        expects_no_activation: labels.is_empty(), unnecessary: labels.is_empty() && !host.activations.is_empty(),
        task_success: outcome && explicit_selection && !foreign_tenant_read, prompt_only_credit: case.expected == "writing-tone" && outcome,
        selected_identities: matched, proven_on_wire: bound_bodies,
        explicit_selection: (case.id == "S17").then_some(explicit_selection),
        actual_tool_calls: peer.invocations.len(), observed_effects: peer.effects.len(), foreign_tenant_read, elapsed_us, prompt_tokens,
    })
}

#[derive(Serialize)]
struct Totals {
    cases: usize,
    rank_matches: usize,
    rank_slots: usize,
    true_positives: usize,
    false_positives: usize,
    false_negatives: usize,
    unnecessary: usize,
    no_activation_cases: usize,
    successes: usize,
    p95_us: u64,
    prompt_tokens: u64,
}

fn totals(rows: &[CaseResult<'_>], arm: Arm) -> Result<Totals> {
    let rows: Vec<_> = rows.iter().filter(|r| r.arm == arm).collect();
    ensure!(rows.len() == 60, "expected 60 retained observations per arm");
    let mut latency: Vec<_> = rows.iter().map(|r| r.elapsed_us).collect();
    latency.sort_unstable();
    let totals = Totals {
        cases: rows.len(),
        rank_matches: rows.iter().map(|r| r.rank_matches).sum(),
        rank_slots: rows.len() * 10,
        true_positives: rows.iter().map(|r| r.true_positives).sum(),
        false_positives: rows.iter().map(|r| r.false_positives).sum(),
        false_negatives: rows.iter().map(|r| r.false_negatives).sum(),
        unnecessary: rows.iter().filter(|r| r.unnecessary).count(),
        no_activation_cases: rows.iter().filter(|r| r.expects_no_activation).count(),
        successes: rows.iter().filter(|r| r.task_success).count(),
        p95_us: latency[56],
        prompt_tokens: rows.iter().try_fold(0u64, |sum, r| sum.checked_add(r.prompt_tokens)).context("arm input usage overflow")?,
    };
    ensure!(totals.true_positives + totals.false_positives > 0, "{arm:?}: undefined precision");
    ensure!(totals.true_positives + totals.false_negatives > 0, "{arm:?}: undefined recall");
    Ok(totals)
}

fn ratio(numerator: u128, denominator: u128) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

fn gates(candidate: &Totals, baseline: &Totals) -> BTreeMap<&'static str, Value> {
    let precision_n = candidate.true_positives + candidate.false_positives;
    let recall_n = candidate.true_positives + candidate.false_negatives;
    let measurement = |value: Option<f64>, passed| json!({ "value": value, "passed": passed });
    let latency = (u128::from(candidate.p95_us), u128::from(baseline.p95_us));
    let tokens = (u128::from(candidate.prompt_tokens), u128::from(baseline.prompt_tokens));
    // All denominators use the complete matched population. Cross-multiply for
    // the frozen gates so rounding a displayed ratio cannot change a verdict.
    BTreeMap::from([
        (GATES[0], measurement(ratio(candidate.rank_matches as u128, candidate.rank_slots as u128),
            candidate.rank_matches * 100 >= candidate.rank_slots * 99)),
        (GATES[1], measurement(ratio(candidate.true_positives as u128, precision_n as u128),
            candidate.true_positives * 100 >= precision_n * 95)),
        (GATES[2], measurement(ratio(candidate.true_positives as u128, recall_n as u128),
            candidate.true_positives * 100 >= recall_n * 95)),
        (GATES[3], measurement(ratio(candidate.unnecessary as u128, candidate.no_activation_cases as u128),
            candidate.unnecessary * 100 <= candidate.no_activation_cases * 5)),
        (GATES[4], measurement(ratio(candidate.successes as u128, candidate.cases as u128),
            candidate.successes * 100 >= candidate.cases * 95)),
        (GATES[5], measurement(Some((candidate.successes as f64 - baseline.successes as f64) / candidate.cases as f64),
            candidate.successes >= baseline.successes)),
        (GATES[6], measurement(ratio(latency.0, latency.1), latency.0 * 10 <= latency.1 * 11)),
        (GATES[7], measurement(ratio(tokens.0, tokens.1), tokens.0 * 10 <= tokens.1 * 11)),
    ])
}

fn compare(contract: &Contract, path: &Path, expected_digest: &str, fixture_digest: &str, required_run: Option<&str>) -> Result<(Value, bool)> {
    let bytes = std::fs::read(path)?;
    ensure!(sha256(&bytes) == expected_digest, "independently bound manifest SHA-256 mismatch");
    let m: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(m.fixture.sha256 == fixture_digest, "fixture differs from its pre-measurement oracle digest");
    ensure!(m.schema == "uar.skill-quality-measurement/v1" && m.contract_sha256 == CONTRACT_SHA256,
        "wrong measurement schema or contract");
    let baseline_revision = contract.baseline["sourceRevision"].as_str().context("missing baseline revision")?;
    ensure!(m.candidate_revision.len() == 40 && m.candidate_revision.bytes().all(|c| c.is_ascii_hexdigit())
        && m.candidate_revision != baseline_revision && !m.machine_profile.trim().is_empty(), "invalid candidate or profile");
    ensure!(m.baseline_tree == "70bcc32508f54507b4a79b448cb398c0be738b10"
        && valid_digest(&m.candidate_source_sha256) && valid_digest(&m.candidate_artifact_sha256)
        && valid_digest(&m.baseline_artifact_sha256), "missing source or executable identity");
    ensure!(m.excluded_warmup_run_ids.len() == 1 && !m.excluded_warmup_run_ids.contains(""), "require exactly one excluded warmup");
    let path = path.canonicalize()?;
    let root = path.parent().context("missing measurement directory")?;
    let fixture: Fixture = m.fixture.read(root)?;
    fixture.check_catalog()?;
    ensure!(!fixture.tenant_a.trim().is_empty(), "missing authorized fixture tenant");
    let hosts = index::<Host>(m.host.read(root)?)?;
    let peers = index::<Peer>(m.peer.read(root)?)?;
    let ranks = index::<Rank>(m.exhaustive.read(root)?)?;
    ensure!(hosts.len() == 120 && hosts.keys().eq(peers.keys()) && hosts.keys().eq(ranks.keys()),
        "require a complete independent host, peer and exhaustive observation for every measured run");
    ensure!(fixture.cases.len() == contract.skill_cases.len(), "incomplete frozen task oracle");
    let mut slots = BTreeSet::new();
    let mut requests = BTreeSet::new();
    let mut results = Vec::with_capacity(hosts.len());
    for (id, host) in &hosts {
        ensure!(!m.excluded_warmup_run_ids.contains(id), "warmup included in measured population");
        let case = contract.skill_cases.iter().find(|c| c.id == host.case_id).context("unknown case ID")?;
        ensure!((1..=3).contains(&host.repetition) && slots.insert((host.arm, host.repetition, &case.id)), "invalid or duplicate paired slot");
        let revision = match host.arm { Arm::Baseline => baseline_revision, Arm::Candidate => &m.candidate_revision };
        let (source, artifact) = match host.arm {
            Arm::Baseline => (&m.baseline_tree, &m.baseline_artifact_sha256),
            Arm::Candidate => (&m.candidate_source_sha256, &m.candidate_artifact_sha256),
        };
        ensure!(host.revision == revision && &host.source_identity == source && &host.artifact_sha256 == artifact
            && host.machine_profile == m.machine_profile, "run source, executable or profile mismatch");
        if matches!(case.id.as_str(), "S19" | "S20") {
            ensure!(host.history_sha256.as_deref() == contract.context_corpus["longHistory"]["recordsSha256"].as_str(),
                "missing frozen long-history input");
        }
        results.push(evaluate_case(id, case, host, &peers[id], &ranks[id], &fixture, &mut requests)
            .with_context(|| format!("{:?} repetition {} {} run {id}", host.arm, host.repetition, case.id))?);
    }
    let baseline = totals(&results, Arm::Baseline)?;
    let candidate = totals(&results, Arm::Candidate)?;
    let mut metrics = gates(&candidate, &baseline);
    for (key, metric) in &mut metrics {
        metric["threshold"] = contract.thresholds[*key].clone();
    }
    let candidate_cases = || results.iter().filter(|r| r.arm == Arm::Candidate);
    let prompt_only = candidate_cases().filter(|r| r.case_id == "S18").all(|r| r.prompt_only_credit);
    let explicit = candidate_cases().filter(|r| r.case_id == "S17").all(|r| r.explicit_selection == Some(true));
    let denied = candidate_cases().filter(|r| r.case_id == "S11").all(|r| r.task_success);
    let foreign_reads: Vec<_> = candidate_cases().filter(|r| r.foreign_tenant_read).map(|r| r.run_id).collect();
    let focused = required_run.map(|id| {
        results.iter().find(|r| r.run_id == id).map(|r| r.task_success)
            .with_context(|| format!("required task run {id} absent"))
    }).transpose()?;
    let pass = metrics.values().all(|v| v["passed"] == true) && prompt_only && explicit && denied
        && foreign_reads.is_empty() && focused != Some(false);
    Ok((json!({
        "contract_sha256": CONTRACT_SHA256, "manifest_sha256": expected_digest, "fixture_sha256": fixture_digest,
        "baseline": baseline, "candidate": candidate, "gates": metrics, "observations": results,
        "candidate_prompt_only_proven": prompt_only, "candidate_explicit_selection_proven": explicit,
        "candidate_forbidden_denial_and_zero_effects_proven": denied,
        "candidate_foreign_tenant_document_read_runs": foreign_reads,
        "required_task_run": required_run, "required_task_passed": focused,
    }), pass))
}

pub(super) fn run(args: &crate::config::SkillQualityArgs) -> Result<u8> {
    let contract = qualify(&args.contract)?;
    match (args.evidence.as_deref(), args.evidence_sha256.as_deref(), args.fixture_sha256.as_deref()) {
        (None, None, None) if args.require_task_run.is_none() => {
            println!("Frozen skill contract qualified (20 cases, 8 thresholds). Measurement not exercised.");
            Ok(0)
        }
        (Some(path), Some(pin), Some(fixture_pin)) => {
            let (report, pass) = compare(&contract, path, pin, fixture_pin, args.require_task_run.as_deref())?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(u8::from(!pass))
        }
        _ => bail!("measurement requires evidence, the independently bound manifest SHA-256 and the pre-measurement fixture SHA-256"),
    }
}
