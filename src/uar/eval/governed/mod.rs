//! Local, owner-scoped production evaluation. The fixture supervisor owns the
//! host, isolated peers, capture boundaries and their lifetime.
use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::Score;

mod faults;
mod host;
mod reuse;
mod score;
pub(super) mod strict;

const FULL: &[u8] = include_bytes!("../../../../evals/governed.json");
const TWO_TOOL: &[u8] = include_bytes!("../../../../evals/governed-two-tool.json");

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(super) enum CaseId {
    TwoToolSuccess,
    InvalidArguments,
    ApprovalDenied,
    GraphChildSuccess,
    BudgetExhausted,
    CancelChildDrain,
    RestartAfterReceipt,
    SemanticStreamInterrupt,
}

#[derive(Deserialize)]
struct Suite {
    name: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: CaseId,
    input: String,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub b4_attempt_id: uuid::Uuid,
    pub executor_sha256: String,
    pub candidate_sha256: String,
    pub config_sha256: String,
    pub profile: String,
    pub owner_id: String,
    pub workspace_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReuseBinding {
    pub producer: String,
    pub path: PathBuf,
    pub receipt_root: PathBuf,
    pub sha256: String,
    pub fixture_sha256: String,
    pub oracle_sha256: String,
    pub producer_attempt_id: String,
    pub expected: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveBinding {
    base_url: String,
    agent_revision: String,
    variant: String,
    privacy_marker_sha256: Option<String>,
    provider_url: String,
    provider_control_url: String,
    mcp_control_url: String,
    provider_sha256: String,
    mcp_sha256: String,
    control_sha256: String,
    observer_sha256: String,
    provider_argv_sha256: String,
    mcp_argv_sha256: String,
    agent_id: String,
    session_id: uuid::Uuid,
    child_agent_id: Option<String>,
    mcp_url: String,
    wire_journal: PathBuf,
    tool_journal: PathBuf,
    record_store: PathBuf,
    /// Only independently provisioned synthetic evidence paths under this root.
    capture_root: PathBuf,
    /// The supervisor publishes this after observing drain and closing both
    /// observers' intervals. A still-open file cannot prove zero later effects.
    closed_capture: PathBuf,
    attempt_id: uuid::Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum Source {
    Live(LiveBinding),
    Reuse(ReuseBinding),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    schema_version: u32,
    suite_sha256: String,
    measurement_scope_sha256: String,
    scope: Scope,
    timeout_seconds: u64,
    cases: BTreeMap<CaseId, Source>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseEvidence {
    pub case: CaseId,
    pub run_id: String,
    pub observations: Value,
    pub scores: Vec<Score>,
}

#[derive(Serialize)]
pub(super) struct AttemptFailure {
    case: CaseId,
    attempt_id: Option<uuid::Uuid>,
    session_id: Option<uuid::Uuid>,
    run_id: Option<String>,
    post_attempted: bool,
    terminal_status: Option<String>,
    cause: String,
    cleanup: &'static str,
}

pub(super) struct Collection {
    pub cases: Vec<CaseEvidence>,
    pub failure: Option<AttemptFailure>,
}

fn diagnosis(error: &anyhow::Error) -> String {
    error.chain().filter_map(|e| {
        let text=e.to_string();
        let code=text.split_ascii_whitespace().next()?;
        (code.starts_with("governed_") && code.bytes().all(|c| c.is_ascii_lowercase() || c==b'_')).then(|| code.to_owned())
    }).next().unwrap_or_else(|| "governed_host_readback_unavailable".to_owned())
}

impl CaseEvidence {
    /// Recompute from retained observations after a private evidence mutation.
    /// A seeded variant never participates in collection or authorizes effects.
    pub(super) fn rescore(&self) -> anyhow::Result<Vec<Score>> {
        score::score(self.case, &self.observations)
    }
}

pub(super) fn required_metrics(suite_bytes: &[u8]) -> anyhow::Result<Vec<&'static str>> {
    ensure!(suite_bytes == FULL || suite_bytes == TWO_TOOL, "governed_dataset_identity");
    let suite: Suite = serde_json::from_slice(suite_bytes)?;
    Ok(suite.cases.iter().flat_map(|case| score::metrics(case.id).iter().copied()).collect())
}

pub(super) fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn selected(name: &str) -> bool {
    matches!(name, "governed" | "governed-two-tool")
}

/// The strict gate admits the reviewed suite and scope before calling this
/// method. A completed response may contain zero-valued product predicates.
pub(super) async fn run(bytes: &[u8], binding_bytes: &[u8]) -> anyhow::Result<Collection> {
    required_metrics(bytes)?;
    let suite: Suite = serde_json::from_slice(bytes)?;
    let binding: Binding = serde_json::from_slice(binding_bytes)?;
    ensure!(binding.schema_version == 1 && binding.suite_sha256 == digest(bytes), "governed_suite_binding");
    ensure!(!binding.scope.b4_attempt_id.is_nil() && valid_digest(&binding.scope.executor_sha256) && valid_digest(&binding.scope.candidate_sha256) && valid_digest(&binding.scope.config_sha256)
        && !binding.scope.owner_id.is_empty() && !binding.scope.workspace_id.is_empty() && !binding.scope.profile.is_empty(), "governed_scope");
    ensure!((1..=1800).contains(&binding.timeout_seconds), "governed_deadline");
    ensure!(binding.cases.len() == suite.cases.len() && suite.cases.iter().all(|c| binding.cases.contains_key(&c.id)), "governed_case_scope");
    let mut hosts = BTreeMap::new();
    let mut retained = BTreeMap::new();
    let mut captures = std::collections::BTreeSet::new();
    let mut sessions = std::collections::BTreeSet::new();
    for case in &suite.cases {
        match (&binding.cases[&case.id], case.id) {
            (Source::Reuse(receipt), CaseId::RestartAfterReceipt | CaseId::SemanticStreamInterrupt) => {
                retained.insert(case.id, reuse::collect(case.id, receipt, &binding.scope)?);
            }
            (Source::Live(_), CaseId::RestartAfterReceipt | CaseId::SemanticStreamInterrupt) | (Source::Reuse(_), _) => anyhow::bail!("governed_wrong_producer"),
            (Source::Live(live), _) => {
                let host = host::Host::new(&live.base_url, binding.timeout_seconds)?;
                host::validate(live, case.id)?;
                hosts.insert(case.id, host);
                ensure!(captures.insert(live.capture_root.canonicalize()?) && sessions.insert(live.session_id), "governed_case_isolation");
            }
        }
    }
    let mut results = Vec::with_capacity(suite.cases.len());
    for case in &suite.cases {
        let source=&binding.cases[&case.id];
        let evidence=match source {
            Source::Reuse(_) => retained.remove(&case.id).context("governed_admitted_receipt_missing")?,
            Source::Live(live) => match hosts[&case.id].collect(case,live,&binding.scope).await {
                Ok(evidence) => evidence,
                Err(failure) if !failure.post_attempted && results.is_empty() => anyhow::bail!("{}",failure.cause),
                Err(failure) => return Ok(Collection {cases:results,failure:Some(failure)}),
            }
        };
        if !evidence.rescore().is_ok_and(|scores| scores==evidence.scores) {
            let failure=AttemptFailure {
                case:case.id, attempt_id:match source { Source::Live(live)=>Some(live.attempt_id), Source::Reuse(_)=>None },
                session_id:match source { Source::Live(live)=>Some(live.session_id), Source::Reuse(_)=>None },
                run_id:Some(evidence.run_id.clone()),post_attempted:matches!(source,Source::Live(_)),
                terminal_status:evidence.observations["status"].as_str().map(str::to_owned),
                cause:"governed_unreproducible_observation".into(),cleanup:"capture_already_closed",
            };
            results.push(evidence);
            return Ok(Collection {cases:results,failure:Some(failure)});
        }
        results.push(evidence);
    }
    Ok(Collection {cases:results,failure:None})
}
