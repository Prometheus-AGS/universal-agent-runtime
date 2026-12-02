//! Durable transport correlation only. Execution and recovery remain host-owned.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{contract::UarDelegationContract, types::Task};

/// The durable host admits an initial v1 run exactly once at actor dequeue.
/// Historical rows have no such proof and cannot be reclaimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum A2aDispatch {
    Accepted,
    Claimed { attempt_id: String },
    /// An older first turn was positively identified before its continuation.
    /// The historical store did not record a dequeue claim.
    ObservedHistorical,
}

/// Remains bound to the original message after an authorized continuation
/// advances the public task to another native run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aInitialAdmission {
    pub run_id: String,
    pub request_digest: String,
    pub dispatch: A2aDispatch,
}

/// Private mailbox correlation, minted only after current ingress admission.
/// Possession alone never authorizes a run; the actor checks the durable CAS.
#[derive(Debug, Clone)]
pub struct A2aDispatchAttempt {
    pub(crate) task_id: String,
    pub(crate) digest: String,
    pub(crate) process_id: String,
    pub(crate) attempt_id: String,
}

/// Native identity retained when a public task advances to a fresh root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aPriorTurn {
    pub run_id: String,
    pub thread_id: String,
    /// Exact predecessor bytes carried into a queued successor. Old rows
    /// without this proof still require the successor's native run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    carried_output: Option<CarriedOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CarriedOutput {
    transcript_and_artifacts: String,
    metadata: std::collections::BTreeMap<String, String>,
}

impl CarriedOutput {
    fn digest(mut value: serde_json::Value) -> anyhow::Result<String> {
        value.sort_all_objects();
        Ok(Sha256::digest(serde_json::to_vec(&value)?)
            .iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn capture(task: &Task, history: &[super::types::Message]) -> anyhow::Result<Self> {
        let mut metadata = std::collections::BTreeMap::new();
        for key in [super::client_tools::CLIENT_TOOLS_EXTENSION, "uar.approvals", "uar.effect_receipts"] {
            if let Some(value) = task.metadata.get(key) {
                if value.as_array().is_some_and(Vec::is_empty) { continue; }
                metadata.insert(key.to_owned(), Self::digest(value.clone())?);
            }
        }
        Ok(Self { transcript_and_artifacts: Self::digest(serde_json::to_value((history, &task.artifacts))?)?, metadata })
    }
}

#[cfg(feature = "server")]
impl A2aPriorTurn {
    pub(crate) fn carried_into(&self, task: &Task) -> anyhow::Result<bool> {
        let Some(before) = &self.carried_output else { return Ok(false); };
        let Some((input, history)) = task.history.split_last() else { return Ok(false); };
        if input.role != super::types::Role::User || task.status.message.is_some()
            || !matches!(task.status.state, super::types::TaskState::Submitted | super::types::TaskState::Working) {
            return Ok(false);
        }
        let after = CarriedOutput::capture(task, history)?;
        Ok(after.transcript_and_artifacts == before.transcript_and_artifacts
            && after.metadata.iter().all(|(key, digest)| before.metadata.get(key) == Some(digest)))
    }
}

/// A reservation committed before dispatching an exact actor run. The process
/// identity never expires and is not permission to replay after a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aBinding {
    pub schema_version: u32,
    pub owner_key: String,
    pub agent_id: String,
    pub task_id: String,
    pub context_id: String,
    pub revision: u64,
    pub process_id: String,
    /// Trusted host epoch captured before dispatch; legacy absence is not proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_epoch: Option<String>,
    pub run_id: String,
    pub request_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_admission: Option<A2aInitialAdmission>,
    /// Rows written before legacy durability was supported belong to v1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_turns: Vec<A2aPriorTurn>,
    /// Exact run whose cumulative governed usage is present in the projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_run_id: Option<String>,
    #[serde(default)]
    pub cancellation_requested: bool,
    /// Last transport projection; durable thread state takes precedence.
    pub task: Task,
    /// Provenance only. A fresh authenticated request must revalidate it.
    pub contract: Option<UarDelegationContract>,
}

impl A2aBinding {
    pub fn storage_key_for(owner: &str, agent: &str, task: &str) -> String {
        let encoded = format!("{}:{owner}{}:{agent}{}:{task}", owner.len(), agent.len(), task.len());
        Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    }

    pub(crate) fn initial_digest(&self) -> &str {
        self.initial_admission.as_ref().map_or(self.request_digest.as_str(), |initial| initial.request_digest.as_str())
    }

    pub(crate) fn dispatch(&self) -> Option<&A2aDispatch> {
        self.initial_admission.as_ref().filter(|initial| initial.run_id == self.run_id)
            .map(|initial| &initial.dispatch)
    }

    pub(crate) fn unclaimed(&self) -> bool {
        self.dispatch() == Some(&A2aDispatch::Accepted)
    }

    /// Before this protocol, every continuation appended another user
    /// message. Identify only the single original ingress message whose
    /// host-recorded message ID derives this exact principal's task ID.
    pub(crate) fn historical_initial(&self) -> Option<A2aInitialAdmission> {
        if self.legacy || self.initial_admission.is_some() || !Self::historic_digest(&self.request_digest)
            || self.task.metadata.get("run_id").is_some_and(|run| run.as_str() != Some(self.run_id.as_str())) {
            return None;
        }
        let mut users = self.task.history.iter().filter(|message| message.role == super::types::Role::User);
        let original = users.next()?.metadata.get("uar_a2a_message_id")?.as_str()?;
        let expected = Self::storage_key_for(&self.owner_key, &self.agent_id, original);
        if users.next().is_some() || self.task_id.strip_prefix("a2a-")? != expected { return None; }
        Some(A2aInitialAdmission { run_id: self.run_id.clone(), request_digest: self.request_digest.clone(),
            dispatch: A2aDispatch::ObservedHistorical })
    }

    fn historic_digest(digest: &str) -> bool {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    pub fn storage_key(&self) -> String {
        Self::storage_key_for(&self.owner_key, &self.agent_id, &self.task_id)
    }

    /// Only a settled terminal task releases its context's submission slot.
    pub fn context_closed(&self) -> bool {
        matches!(self.task.status.state, super::types::TaskState::Completed
            | super::types::TaskState::Canceled | super::types::TaskState::Failed)
            && !self.task.cleanup_unconfirmed()
            && self.task.metadata.get("context_unconfirmed") != Some(&serde_json::Value::Bool(true))
            && self.task.metadata.get("execution_unconfirmed") != Some(&serde_json::Value::Bool(true))
    }

    pub(crate) fn settled_projection(&self) -> bool {
        if !self.context_closed() { return false; }
        if self.contract.is_none() { return true; }
        let usage = self.task.metadata.get(super::contract::UAR_USAGE_METADATA).cloned()
            .and_then(|value| serde_json::from_value::<super::contract::UarUsageReceipt>(value).ok())
            .is_some_and(|usage| usage.validate().is_ok());
        let exact = self.usage_run_id.as_deref() == Some(self.run_id.as_str())
            || (!self.legacy && self.initial_admission.is_none() && self.usage_run_id.is_none()
                && self.task.metadata.get("run_id").and_then(serde_json::Value::as_str) == Some(self.run_id.as_str()));
        usage && exact && (!(self.cancellation_requested || self.task.status.state == super::types::TaskState::Canceled)
            || self.task.metadata.get(super::contract::UAR_CLEANUP_CLOSED_METADATA) == Some(&serde_json::Value::Bool(true)))
    }

    /// Commit the exact turn's usage once. Prior turn totals are retained on
    /// the same legacy public task, and grant-wide call counts are cumulative.
    pub(crate) fn retain_governed_usage(&mut self, manager: &crate::uar::runtime::manager::RunManager) -> anyhow::Result<()> {
        let Some(contract) = &self.contract else { return Ok(()); };
        if self.usage_run_id.as_deref() == Some(self.run_id.as_str()) { return Ok(()); }
        let key = super::contract::UAR_USAGE_METADATA;
        let mut total: super::contract::UarUsageReceipt = self.task.metadata.get(key).cloned()
            .map(serde_json::from_value).transpose()?.unwrap_or_default();
        let turn = manager.run_usage(&self.run_id);
        let activity = manager.run_usage(&format!("a2a:{}", contract.digest()?));
        total.total_tokens = total.total_tokens.saturating_add(turn.total_tokens);
        total.cost_usd += turn.cost_usd;
        // A host only knows its local grant activity. Retain the exact counts
        // already committed for this task when execution moves to a new host.
        total.model_requests = total
            .model_requests
            .saturating_add(turn.model_requests)
            .max(activity.model_requests);
        total.tool_calls = total
            .tool_calls
            .saturating_add(turn.tool_calls)
            .max(activity.tool_calls);
        total.validate()?;
        self.task.metadata.insert(key.into(), serde_json::to_value(total)?);
        self.usage_run_id = Some(self.run_id.clone());
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.schema_version == 1 && self.revision > 0 && self.revision <= i64::MAX as u64,
            "Invalid A2A binding version or revision");
        for value in [&self.owner_key, &self.agent_id, &self.task_id, &self.context_id, &self.process_id, &self.run_id] {
            anyhow::ensure!(!value.is_empty() && value.trim() == value.as_str() && !value.chars().any(char::is_control),
                "Invalid A2A binding identity");
        }
        anyhow::ensure!(self.runtime_epoch.as_ref().is_none_or(|epoch| !epoch.is_empty()
            && epoch.trim() == epoch && !epoch.chars().any(char::is_control)), "Invalid A2A runtime epoch");
        if let Some(initial) = &self.initial_admission {
            let valid = match &initial.dispatch {
                A2aDispatch::ObservedHistorical => initial.run_id != self.run_id && Self::historic_digest(&initial.request_digest),
                dispatch => initial.request_digest.starts_with("v2:") && (if initial.run_id == self.run_id {
                    initial.request_digest == self.request_digest
                } else { matches!(dispatch, A2aDispatch::Claimed { .. }) }),
            };
            anyhow::ensure!(!self.legacy && !initial.run_id.is_empty() && valid,
                "A2A initial admission mismatch");
        }
        anyhow::ensure!(self.task.id == self.task_id && self.task.context_id.as_deref() == Some(self.context_id.as_str()),
            "A2A task correlation mismatch");
        Ok(())
    }

    /// Only the host projection of this native root can identify the replaced turn.
    pub(crate) fn native_turn(&self) -> anyhow::Result<A2aPriorTurn> {
        anyhow::ensure!(self.legacy || self.task.metadata.get("root_run_id").and_then(serde_json::Value::as_str)
            == Some(self.run_id.as_str()), "A2A predecessor root is unconfirmed");
        let thread = self.task.metadata.get("thread_id").and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty()).ok_or_else(|| anyhow::anyhow!("A2A predecessor thread is unconfirmed"))?;
        Ok(A2aPriorTurn { run_id: self.run_id.clone(), thread_id: thread.to_owned(),
            carried_output: Some(CarriedOutput::capture(&self.task, &self.task.history)?) })
    }

    pub fn validate_transition(&self, next: &Self) -> anyhow::Result<()> {
        self.validate()?;
        next.validate()?;
        anyhow::ensure!(self.owner_key == next.owner_key && self.agent_id == next.agent_id
            && self.task_id == next.task_id && self.context_id == next.context_id
            && self.legacy == next.legacy && self.contract == next.contract && self.revision.checked_add(1) == Some(next.revision),
            "A2A binding identity or revision changed");
        if self.run_id != next.run_id {
            let predecessor = self.native_turn()?;
            anyhow::ensure!(next.prior_turns.split_last() == Some((&predecessor, self.prior_turns.as_slice())),
                "A2A continuation requires its exact predecessor");
            if self.legacy {
                anyhow::ensure!(self.context_closed() && next.task.status.state == super::types::TaskState::Submitted,
                    "A2A legacy continuation requires the settled predecessor");
            }
        } else {
            anyhow::ensure!(next.prior_turns == self.prior_turns, "A2A prior native identities changed");
        }
        if self.run_id == next.run_id && self.usage_run_id.as_deref() == Some(self.run_id.as_str()) {
            anyhow::ensure!(next.usage_run_id == self.usage_run_id
                && next.task.metadata.get(super::contract::UAR_USAGE_METADATA) == self.task.metadata.get(super::contract::UAR_USAGE_METADATA),
                "Committed A2A run usage changed");
        }
        if self.run_id == next.run_id && self.settled_projection() {
            anyhow::ensure!(next.context_closed() && next.task.status.state == self.task.status.state,
                "A settled A2A run cannot regress or change its outcome");
        }
        anyhow::ensure!(!self.cancellation_requested || (self.run_id == next.run_id && next.cancellation_requested),
            "A cancelled task cannot clear its fence or admit another continuation");
        let claim = self.run_id == next.run_id && self.unclaimed() && !self.cancellation_requested
            && !next.cancellation_requested && matches!(next.dispatch(),
                Some(A2aDispatch::Claimed { attempt_id }) if !attempt_id.is_empty());
        if self.run_id != next.run_id && self.initial_admission.is_none() {
            anyhow::ensure!(next.initial_admission == self.historical_initial(), "A2A original historical anchor mismatch");
        } else {
            anyhow::ensure!(claim || self.initial_admission == next.initial_admission, "A2A original admission is immutable");
        }
        if self.run_id == next.run_id {
            anyhow::ensure!(self.request_digest == next.request_digest
                && (claim || (self.process_id == next.process_id && self.runtime_epoch == next.runtime_epoch)),
                "A2A dispatch ownership changed");
        } else {
            anyhow::ensure!(!self.unclaimed(), "A2A continuation cannot replace an unclaimed initial run");
        }
        Ok(())
    }
}
