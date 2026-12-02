//! Trusted-host checkpoint writer. Graph nodes emit intent and never receive it.

use std::sync::Arc;

use crate::uar::domain::runs::Run;
use crate::uar::persistence::{PersistenceLayer, checkpoint_resume::CheckpointResumeEnvelope};
use crate::uar::runtime::{checkpoint::Checkpoint, graph::GraphState};

/// Host-only checkpoint capability bound to an admitted source run and epoch.
/// Its private constructor prevents graph input from minting runnable authority.
pub struct CheckpointHost {
    persistence: Option<Arc<dyn PersistenceLayer>>,
    graph_dialogue: Option<crate::session::Session>,
    skill_activations: std::sync::Weak<tokio::sync::Mutex<super::skills::activation::ActivationContext>>,
    source: Run,
    owner_key: Option<String>,
    runtime_epoch: String,
    authorization_digest: String,
    cancellation: tokio_util::sync::CancellationToken,
    scrubber: super::turn::host::RunSecretScrubber,
    binding: Option<super::turn::CollaborationRunBinding>,
}

impl std::fmt::Debug for CheckpointHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CheckpointHost").finish_non_exhaustive()
    }
}

impl CheckpointHost {
    pub(crate) fn new(
        persistence: Option<Arc<dyn PersistenceLayer>>,
        mut source: Run,
        owner: Option<&super::actor::messages::ActorOwner>,
        runtime_epoch: String,
        authorization_digest: String,
        cancellation: tokio_util::sync::CancellationToken,
        scrubber: super::turn::host::RunSecretScrubber,
        binding: Option<super::turn::CollaborationRunBinding>,
    ) -> Self {
        // Display diagnostics and raw input do not become resume authority.
        let mut protected = serde_json::Map::new();
        for key in ["agent_snapshot", "effective_run_policy", "effective_target", "host_resources",
            "effective_service_binding", "effective_collaboration_binding", "host_context", "checkpoint_execution", "a2a_delegation"] {
            if let Some(value) = source.context.get(key) {
                protected.insert(key.to_owned(), value.clone());
            }
        }
        protected.insert("checkpoint_authorization_digest".into(), authorization_digest.clone().into());
        source.context = protected.into();
        Self {
            persistence, source, graph_dialogue: None, skill_activations: std::sync::Weak::new(),
            owner_key: owner.and_then(|owner| owner.credential_principal()).map(|principal| principal.storage_key()),
            runtime_epoch, authorization_digest, cancellation, scrubber, binding,
        }
    }

    pub(crate) fn with_graph_dialogue(mut self, dialogue: Option<crate::session::Session>) -> Self {
        self.graph_dialogue = dialogue;
        self
    }

    pub(crate) fn with_skill_activations(mut self, context: Arc<tokio::sync::Mutex<super::skills::activation::ActivationContext>>) -> Self {
        self.skill_activations = Arc::downgrade(&context);
        self
    }

    /// Whether this host can mint resume authority at all. Anonymous runs have
    /// no verified checkpoint principal, so no envelope they produce could ever
    /// be resumed; callers must skip the write instead of failing the run.
    pub(crate) fn has_resume_authority(&self) -> bool {
        self.owner_key.is_some()
    }

    /// Handle a checkpoint intent on the host, preserving exact projected bytes.
    /// # Errors
    /// Refuses absent owner/durability, revoked bindings, cancellation, or a
    /// failed atomic save. None of those can claim a resumable checkpoint.
    pub(crate) async fn persist(&self, node_id: &str, state: &GraphState) -> anyhow::Result<()> {
        self.persist_envelope(node_id, state).await.map(|_| ())
    }

    /// Seal this host's completed child only when canonical durable receipts
    /// establish the effect cut. Graph state alone never qualifies a resume.
    pub(crate) async fn persist_delivery_cut(&self, state: &GraphState) -> anyhow::Result<Option<CheckpointResumeEnvelope>> {
        use crate::uar::persistence::checkpoint_resume::{CheckpointExecutionKind, CheckpointResumeError};
        let Some(store) = self.persistence.as_deref().filter(|store|
            store.supports_durable_checkpoint_resume() && store.supports_durable_tool_receipts()) else {
            return Ok(None);
        };
        let Some(principal) = self.owner_key.as_deref() else { return Ok(None); };
        if self.source.context.pointer("/checkpoint_execution/kind") != Some(&serde_json::json!(CheckpointExecutionKind::HostGraph)) {
            return Ok(None);
        }
        let cut = match delivery_cut(store, &self.source, principal, &self.runtime_epoch, state, true).await {
            Ok(Some(cut)) => cut,
            Ok(None) => return Ok(None),
            // A definitive denial can still be reported by a successful child.
            Err(error) if matches!(error.downcast_ref::<CheckpointResumeError>(),
                Some(CheckpointResumeError::AdmissionDenied)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let dialogue = self.graph_dialogue.as_ref().ok_or(CheckpointResumeError::Invalid)?;
        let mut canonical = state.clone();
        canonical.messages = dialogue.messages().iter().map(serde_json::to_value).collect::<Result<_, _>>()?;
        self.persist_at("selected-agent", &canonical, Some(cut), None).await.map(Some)
    }

    /// The source executor records attempted delivery before its first node event.
    /// Only exclusion of this executor plus absence of this durable marker can
    /// qualify the original cut for a new continuation.
    pub(crate) async fn fence_delivery(&self, cut: &CheckpointResumeEnvelope) -> anyhow::Result<()> {
        self.persist_at(DELIVERY_ATTEMPT, &GraphState::default(), None, Some(cut)).await?;
        Ok(())
    }

    /// Return the committed protected identity for a host-owned pending approval.
    pub(crate) async fn persist_envelope(&self, node_id: &str, state: &GraphState) -> anyhow::Result<CheckpointResumeEnvelope> {
        self.persist_at(node_id, state, None, None).await
    }

    async fn persist_at(&self, node_id: &str, state: &GraphState,
        cut: Option<crate::uar::persistence::checkpoint_resume::GraphCheckpointCut>,
        attempt: Option<&CheckpointResumeEnvelope>,
    ) -> anyhow::Result<CheckpointResumeEnvelope> {
        anyhow::ensure!(!self.cancellation.is_cancelled(), "checkpoint executor is cancelled");
        let persistence = self.persistence.as_ref()
            .ok_or(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported)?;
        let owner_key = self.owner_key.as_ref()
            .ok_or_else(|| anyhow::anyhow!("verified checkpoint principal required"))?;
        if let Some(binding) = &self.binding {
            let artifact = crate::uar::domain::artifact::AgentArtifactSnapshot::from_run_context(&self.source.context)
                .map_err(|_| crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid)?;
            binding.revalidate(&artifact.artifact).await?;
        }
        // Generic graph state remains secret-projected. Canonical message
        // history is projected separately so a previously admitted inline
        // image survives checkpoint protection only when it still satisfies
        // the shared strict inline-image grammar.
        let mut state = state.clone();
        let data = self.scrubber.project_value(serde_json::to_value(&state.data)?);
        state.data = serde_json::from_value(data)?;
        for message in &mut state.messages {
            self.scrubber.project_canonical_message_json(message)?;
        }
        let checkpoint = Checkpoint::new(
            &self.source.run_id,
            self.source.conversation_id.as_deref().ok_or_else(|| anyhow::anyhow!("checkpoint session required"))?,
            node_id, &state, &self.authorization_digest,
        );
        let mut source = self.source.clone();
        // A model can activate another skill after assembly. Read the actual
        // source activation set at this cut and release its lock before I/O.
        let context = self.skill_activations.upgrade()
            .ok_or(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::ExecutionUnavailable)?;
        let active = context.lock().await.active().iter().map(|entry| entry.identity()).collect();
        crate::uar::persistence::checkpoint_resume::seal_skill_activations(&mut source, active)?;
        if let Some(attempt) = attempt {
            source.context["graph_delivery_attempt"] = serde_json::json!([attempt.checkpoint_id, attempt.checkpoint_revision, "deliver-answer"]);
        }
        let qualified = cut.is_some();
        if let Some(cut) = cut {
            source.context["graph_checkpoint_cut"] = serde_json::to_value(cut)?;
        }
        let envelope = CheckpointResumeEnvelope::new(owner_key.clone(), self.runtime_epoch.clone(), &source, &checkpoint)
            .map_err(|error| {
                tracing::warn!(checkpoint_stage = "envelope_validation", checkpoint_error_class = "resume_metadata_error",
                    "Checkpoint persistence operation reported an error");
                error
            })?;
        if qualified { envelope.graph_cut()?.ok_or(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid)?; }
        persistence.save_resumable_checkpoint(&envelope).await.map_err(|error| {
            let class = match error.downcast_ref::<crate::uar::persistence::checkpoint_resume::CheckpointResumeError>() {
                Some(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported) => "unsupported",
                Some(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid) => "protected_metadata_invalid",
                _ => "persistence_error",
            };
            tracing::warn!(checkpoint_stage = "host_save", checkpoint_error_class = class,
                "Checkpoint persistence operation reported an error");
            error
        })?;
        Ok(envelope)
    }
}


pub(crate) const DELIVERY_ATTEMPT: &str = "delivery-attempt";

/// Independently resolve the original tree and qualified pre-format receipts.
/// A stale child revision, changed receipt set, or indeterminate tool outcome
/// prevents continuation even if the database still holds the checkpoint.
pub(crate) async fn delivery_cut(
    store: &dyn PersistenceLayer, source: &Run, principal: &str, epoch: &str, state: &GraphState, capture: bool,
) -> anyhow::Result<Option<crate::uar::persistence::checkpoint_resume::GraphCheckpointCut>> {
    use crate::uar::persistence::{agent_threads::CanonicalReceiptCompleteness, checkpoint_resume::{CheckpointResumeError, GraphCheckpointCut, GraphEffectReference}};
    use super::thread::{AgentThreadResult, AgentThreadStatus};
    let owner = source.user_id.as_deref().ok_or(CheckpointResumeError::Invalid)?;
    let child_id = state.get::<String>("_agent_thread_id_selected-agent").ok_or(CheckpointResumeError::Invalid)?;
    let tree = store.list_agent_threads(owner, &source.run_id).await?;
    let child = tree.iter().find(|row| row.thread.thread_id == child_id).ok_or(CheckpointResumeError::Invalid)?;
    child.validate(owner)?;
    let child_run = child.thread.run_id.as_deref().ok_or(CheckpointResumeError::Invalid)?;
    anyhow::ensure!(child.thread.root_run_id == source.run_id
        && child.thread.parent_thread_id.as_ref() == Some(&child.thread.root_thread_id)
        && child.thread.status == AgentThreadStatus::Completed
        && matches!(child.thread.result, Some(AgentThreadResult::Completed { .. }))
        && state.get::<String>("_route").as_deref() == Some(child.thread.artifact_id.as_str()),
        CheckpointResumeError::Invalid);
    if capture {
        let observed = state.data.get("_agent_result_selected-agent").and_then(|turn| turn.get("result"));
        anyhow::ensure!(observed == Some(&serde_json::to_value(&child.thread.result)?), CheckpointResumeError::Invalid);
    }
    let mut receipts = Vec::new();
    let mut ineligible = false;
    let mut acquired = std::collections::BTreeMap::new();
    let mut runs = std::collections::BTreeSet::new();
    for row in &tree {
        row.validate(owner)?;
        anyhow::ensure!(row.thread.root_run_id == source.run_id && row.thread.root_thread_id == child.thread.root_thread_id,
            CheckpointResumeError::Invalid);
        if store.supports_durable_approvals() && row.thread.parent_thread_id.is_none() {
            for approval in store.list_approval_records(principal, &source.run_id).await? {
                ineligible |= approval.state != crate::uar::persistence::approval_decisions::ApprovalState::Approved;
            }
        }
        if row.thread.parent_thread_id.is_some() {
            anyhow::ensure!(row.thread.status == AgentThreadStatus::Completed && row.thread.remote.is_none(),
                CheckpointResumeError::PredecessorUncertain);
        }
        let run = row.thread.run_id.as_deref().ok_or(CheckpointResumeError::PredecessorUncertain)?;
        anyhow::ensure!(runs.insert(run.to_owned()), CheckpointResumeError::Invalid);
        for receipt in store.list_canonical_tool_receipts(owner, run).await? {
            receipt.validate()?;
            anyhow::ensure!(receipt.owner_id == owner && receipt.principal_key.as_deref() == Some(principal)
                && receipt.run_id == run, CheckpointResumeError::Invalid);
            if matches!(receipt.outcome, Some(crate::mcp::outcome::ToolOutcome::ApplicationFailed
                | crate::mcp::outcome::ToolOutcome::TransportFailed)) { ineligible = true; continue; }
            anyhow::ensure!(receipt.outcome == Some(crate::mcp::outcome::ToolOutcome::Succeeded)
                && receipt.completeness == CanonicalReceiptCompleteness::Complete,
                CheckpointResumeError::PredecessorUncertain);
            if run != source.run_id {
                *acquired.entry((run.to_owned(), receipt.tool.clone())).or_insert(0usize) += 1;
            }
            use sha2::{Digest, Sha256};
            let mut call = Sha256::new();
            call.update(run.as_bytes());
            call.update([0]);
            call.update(receipt.call_id.as_bytes());
            receipts.push(GraphEffectReference {
                run_id: run.into(), sequence: receipt.sequence,
                call_digest: call.finalize().iter().map(|byte| format!("{byte:02x}")).collect(),
                value_digest: receipt.typed_value_sha256.strip_prefix("sha256:")
                    .ok_or(CheckpointResumeError::Invalid)?.to_owned(),
                receipt_digest: super::checkpoint::raw_digest(&receipt),
            });
        }
    }
    anyhow::ensure!(runs.contains(&source.run_id), CheckpointResumeError::Invalid);
    let admitted = require_resolved_invocations(store, owner, &source.run_id, epoch, &runs, None).await?;
    if ineligible || !receipts.iter().any(|effect| effect.run_id == child_run) { return Ok(None); }
    // Internal spawn/wait controls at the root have no ToolLoop receipt. Each
    // successful invocation in a contributing child must have its original row.
    let mut child_admissions = admitted;
    child_admissions.retain(|(run, _), _| run != &source.run_id);
    anyhow::ensure!(child_admissions == acquired, CheckpointResumeError::PredecessorUncertain);
    receipts.sort();
    Ok(Some(GraphCheckpointCut {
        definition: super::graph::engine::DELIVERY_GRAPH_VERSION.into(),
        completed_node: "selected-agent".into(), next_node: "deliver-answer".into(), iteration: state.iteration,
        child_thread_id: child_id, child_run_id: child_run.into(), child_revision: child.revision,
        child_artifact: child.thread.artifact_id.clone(), child_digest: super::checkpoint::raw_digest(&child.thread), effects: receipts,
    }))
}

/// Each departed invocation needs a definitive terminal observation. A denied
/// source action or an uncertain transport cannot be restarted via an old cut.
pub(crate) async fn require_resolved_invocations(
    store: &dyn PersistenceLayer, owner: &str, root: &str, epoch: &str,
    runs: &std::collections::BTreeSet<String>, pending: Option<&crate::uar::persistence::approval_decisions::ApprovalRecord>,
) -> anyhow::Result<std::collections::BTreeMap<(String, String), usize>> {
    use crate::uar::persistence::{checkpoint_resume::CheckpointResumeError, tool_admission::ToolAdmissionEvidenceState as State};
    let mut settled = std::collections::BTreeMap::<(String, String, String), bool>::new();
    let mut ineligible = false;
    let mut pending_invocation = None;
    let mut pending_prepared = false;
    for event in store.list_tool_admission_evidence(owner).await? {
        if event.root_run_id != root && !runs.contains(&event.run_id) { continue; }
        event.validate()?;
        anyhow::ensure!(event.owner_id == owner && event.runtime_epoch == epoch && event.root_run_id == root
            && runs.contains(&event.run_id), CheckpointResumeError::PredecessorUncertain);
        if let Some(record) = pending.filter(|record| record.admission_id.as_deref() == Some(event.admission_id.as_str())) {
            anyhow::ensure!(record.state == crate::uar::persistence::approval_decisions::ApprovalState::Pending
                && record.issuer_id == epoch && record.expires_at > chrono::Utc::now() && record.root_run_id == root
                && event.run_id == root && event.tool_name == record.tool_name
                && event.admission_owner == record.admission_owner
                && pending_invocation.get_or_insert_with(|| event.invocation_id.clone()).as_str() == event.invocation_id.as_str()
                && (matches!(event.state, State::AwaitingApproval | State::Interrupted)
                    || (event.state == State::Cancelled && record.shutdown_preserved_at.is_some())),
                CheckpointResumeError::PredecessorUncertain);
            pending_prepared |= event.state == State::AwaitingApproval;
            continue;
        }
        let done = settled.entry((event.run_id, event.tool_name, event.invocation_id)).or_default();
        match event.state {
            State::AwaitingApproval | State::ClaimIntent => {}
            State::Succeeded => *done = true,
            State::Denied | State::ApplicationFailed | State::TransportFailed | State::Cancelled | State::Invalidated =>
                { *done = true; ineligible = true; }
            State::Failed if event.admission_owner == crate::uar::persistence::tool_admission::AdmissionOwner::UarRuntime =>
                { *done = true; ineligible = true; }
            _ => return Err(CheckpointResumeError::PredecessorUncertain.into()),
        }
    }
    anyhow::ensure!(pending.is_none() || pending_prepared, CheckpointResumeError::PredecessorUncertain);
    anyhow::ensure!(settled.values().all(|done| *done), CheckpointResumeError::PredecessorUncertain);
    anyhow::ensure!(!ineligible, CheckpointResumeError::AdmissionDenied);
    let mut counts = std::collections::BTreeMap::new();
    for ((run, tool, _), _) in settled { *counts.entry((run, tool)).or_insert(0) += 1; }
    Ok(counts)
}

/// Compare the original source's actual effect ledger with this ToolEnd or
/// pending-approval history. A newer result cannot be redispatched from an
/// older cut, even when the predecessor process exited normally.
pub(crate) async fn verify_resume_effects(
    store: &dyn PersistenceLayer,
    envelope: &CheckpointResumeEnvelope,
    approval: Option<&crate::uar::persistence::approval_decisions::ApprovalRecord>,
) -> anyhow::Result<()> {
    use crate::uar::persistence::{approval_decisions::ApprovalState, checkpoint_resume::CheckpointResumeError};
    let source = envelope.source_run()?;
    let owner = source.user_id.as_deref().ok_or(CheckpointResumeError::Invalid)?;
    let checkpoint = envelope.checkpoint()?;
    if let Some(cut) = envelope.graph_cut()? {
        let saved = store.load_session(&envelope.owner_key, &checkpoint.thread_id).await?
            .ok_or(CheckpointResumeError::AdmissionDenied)?;
        anyhow::ensure!(saved.owner_id() == envelope.owner_key && saved.id() == checkpoint.thread_id
            && serde_json::to_value(saved.messages())? == serde_json::to_value(&checkpoint.messages)?,
            CheckpointResumeError::AdmissionDenied);
        for row in store.list_checkpoint_resumes(&envelope.owner_key, &envelope.source_run_id).await? {
            row.validate()?;
            if let Some((id, revision)) = row.delivery_attempt()? {
                anyhow::ensure!(row.source_runtime_epoch == envelope.source_runtime_epoch
                    && !(id == envelope.checkpoint_id && revision == envelope.checkpoint_revision),
                    CheckpointResumeError::PredecessorUncertain);
            }
        }
        let current = delivery_cut(store, &source, &envelope.owner_key,
            &envelope.source_runtime_epoch, &checkpoint.try_restore_state()?, false).await?;
        anyhow::ensure!(current.as_ref() == Some(&cut), CheckpointResumeError::PredecessorUncertain);
        return Ok(());
    }
    let history = super::checkpoint::history_from_checkpoint(&checkpoint)?;
    let results: std::collections::BTreeSet<_> = history.iter().filter(|message| message.role == crate::llm::MessageRole::Tool)
        .filter_map(|message| message.tool_call_id.as_deref()).collect();
    let receipts = store.list_canonical_tool_receipts(owner, &source.run_id).await?;
    let mut acquired = std::collections::BTreeMap::new();
    for receipt in &receipts {
        receipt.validate()?;
        *acquired.entry((receipt.run_id.clone(), receipt.tool.clone())).or_insert(0usize) += 1;
        anyhow::ensure!(receipt.owner_id == owner && receipt.run_id == source.run_id
            && receipt.principal_key.as_deref() == Some(envelope.owner_key.as_str())
            && receipt.outcome == Some(crate::mcp::outcome::ToolOutcome::Succeeded)
            && receipt.completeness == crate::uar::persistence::agent_threads::CanonicalReceiptCompleteness::Complete
            && results.contains(receipt.call_id.as_str())
            && history.iter().flat_map(|msg| msg.tool_calls.iter().flatten())
                .any(|call| call.id == receipt.call_id && call.function.name == receipt.tool),
            CheckpointResumeError::PredecessorUncertain);
    }
    if checkpoint.node_id.starts_with("tool_loop_") {
        anyhow::ensure!(checkpoint.node_id == format!("tool_loop_{}", checkpoint.iteration)
            && receipts.len() == checkpoint.iteration as usize, CheckpointResumeError::PredecessorUncertain);
    }
    if store.supports_durable_approvals() {
        for row in store.list_approval_records(&envelope.owner_key, &source.run_id).await? {
            if row.state == ApprovalState::Approved && results.contains(row.tool_call_id.as_str()) { continue; }
            anyhow::ensure!(Some(&row) == approval && row.state == ApprovalState::Pending,
                CheckpointResumeError::AdmissionDenied);
        }
    }
    let admitted = require_resolved_invocations(store, owner, &source.run_id, &envelope.source_runtime_epoch,
        &std::collections::BTreeSet::from([source.run_id.clone()]), approval).await?;
    anyhow::ensure!(admitted == acquired, CheckpointResumeError::PredecessorUncertain);
    Ok(())
}
