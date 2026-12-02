//! Protected checkpoint metadata and single-use continuation ownership.
//! Persisted identity is evidence, never a credential or executable capability.

use serde::{Deserialize, Serialize};

use crate::uar::domain::runs::Run;
use crate::uar::runtime::checkpoint::{Checkpoint, raw_digest};

/// Explicit resume failures. Backend outages remain errors as well.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointResumeError {
    #[error("durable checkpoint resume is unsupported by this backend")]
    Unsupported,
    #[error("protected checkpoint resume metadata is invalid")]
    Invalid,
    #[error("checkpoint continuation already has an executor")]
    Conflict,
    #[error("predecessor execution or effects have not been safely excluded")]
    PredecessorUncertain,
    #[error("checkpoint executor is closed")]
    ExecutorClosed,
    #[error("current checkpoint admission denied execution")]
    AdmissionDenied,
    #[error("the captured host execution definition cannot be reconstructed")]
    ExecutionUnavailable,
}

/// The actual host execution path, separate from the agent artifact identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointExecutionKind { ToolLoop, A2aToolLoop, HostGraph, HostDriver, HostResources }

/// Opaque graph closures are inspectable checkpoints, never restorable authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointExecutionDefinition {
    pub schema_version: u32,
    pub kind: CheckpointExecutionKind,
}

/// Host-sealed boundary of the installed, versioned orchestrator. The
/// immutable source envelope binds this cut to its exact protected state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GraphCheckpointCut {
    pub definition: String,
    pub completed_node: String,
    pub next_node: String,
    pub iteration: u32,
    pub child_thread_id: String,
    pub child_run_id: String,
    pub child_revision: u64,
    pub child_artifact: String,
    pub child_digest: String,
    pub effects: Vec<GraphEffectReference>,
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Identity of an admitted rendering, captured from the source host. It
/// contains neither the rendered instructions nor the private binding values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckpointSkillActivation {
    pub(crate) skill_id: String,
    pub(crate) scope: crate::uar::domain::skills::SkillScope,
    pub(crate) source: String,
    pub(crate) version: String,
    pub(crate) body_digest: String,
    pub(crate) binding_digest: String,
    pub(crate) dependency_digest: String,
    pub(crate) rendered_digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointSkills {
    version: u32,
    active: Vec<CheckpointSkillActivation>,
}

const CHECKPOINT_SKILLS_KEY: &str = "checkpoint_skill_activations";

impl CheckpointSkills {
    fn validate(&self, run: &Run) -> anyhow::Result<()> {
        use crate::uar::domain::skills::SkillScope;
        anyhow::ensure!(self.version == 1, CheckpointResumeError::Invalid);
        let mut ids = std::collections::BTreeSet::new();
        for row in &self.active {
            let scoped = match &row.scope {
                SkillScope::Global => true,
                SkillScope::Agent(id) => id == &run.agent_id,
                SkillScope::Conversation(id) => Some(id) == run.conversation_id.as_ref(),
            };
            anyhow::ensure!(scoped && !row.skill_id.trim().is_empty() && ids.insert(&row.skill_id)
                && !row.source.trim().is_empty() && !row.version.trim().is_empty()
                && [&row.body_digest, &row.binding_digest, &row.dependency_digest, &row.rendered_digest]
                    .into_iter().all(|digest| digest.strip_prefix("sha256:").is_some_and(|hex|
                        valid_digest(hex) && !hex.bytes().any(|byte| byte.is_ascii_uppercase()))),
                CheckpointResumeError::Invalid);
        }
        Ok(())
    }

    fn read(run: &Run) -> anyhow::Result<Option<Self>> {
        let Some(value) = run.context.get(CHECKPOINT_SKILLS_KEY) else { return Ok(None); };
        let skills: Self = serde_json::from_value(value.clone()).map_err(|_| CheckpointResumeError::Invalid)?;
        skills.validate(run)?;
        Ok(Some(skills))
    }
}

pub(crate) fn seal_skill_activations(source: &mut Run, active: Vec<CheckpointSkillActivation>) -> anyhow::Result<()> {
    let seal = CheckpointSkills { version: 1, active };
    seal.validate(source)?;
    source.context[CHECKPOINT_SKILLS_KEY] = serde_json::to_value(seal)?;
    Ok(())
}

/// Public-safe join keys into the original protected canonical receipt. No
/// tool output, provider-supplied call ID or arbitrary label is republished.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GraphEffectReference {
    pub run_id: String,
    pub sequence: u64,
    pub call_digest: String,
    pub value_digest: String,
    pub receipt_digest: String,
}

/// Complete immutable resume evidence, created only from admitted host state.
/// Raw JSON preserves exact artifact/history bytes across database normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointResumeEnvelope {
    pub schema_version: u32,
    pub owner_key: String,
    pub source_run_id: String,
    pub checkpoint_id: String,
    pub source_runtime_epoch: String,
    pub checkpoint_revision: String,
    pub source_json: String,
    pub checkpoint_json: String,
}

impl CheckpointResumeEnvelope {
    pub(crate) fn new(
        owner_key: String,
        source_runtime_epoch: String,
        source: &Run,
        checkpoint: &Checkpoint,
    ) -> anyhow::Result<Self> {
        checkpoint.validate_integrity()?;
        let source_json = serde_json::to_string(source)?;
        let checkpoint_json = serde_json::to_string(checkpoint)?;
        let mut envelope = Self {
            schema_version: 1,
            owner_key,
            source_run_id: source.run_id.clone(),
            checkpoint_id: checkpoint.id.clone(),
            source_runtime_epoch,
            checkpoint_revision: String::new(),
            source_json,
            checkpoint_json,
        };
        envelope.checkpoint_revision = envelope.revision();
        envelope.validate()?;
        Ok(envelope)
    }

    fn revision(&self) -> String {
        raw_digest(&(
            self.schema_version,
            &self.owner_key,
            &self.source_run_id,
            &self.checkpoint_id,
            &self.source_runtime_epoch,
            &self.source_json,
            &self.checkpoint_json,
        ))
    }

    /// Validate complete owner, artifact and exact checkpoint/history identity.
    /// # Errors
    /// Refuses incomplete legacy metadata or changed protected bytes.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.schema_version != 1
            || self.owner_key.is_empty()
            || self.source_runtime_epoch.is_empty()
            || self.checkpoint_revision != self.revision()
        {
            return Err(CheckpointResumeError::Invalid.into());
        }
        let source = self.source_run()?;
        let checkpoint = self.checkpoint()?;
        if source.run_id != self.source_run_id
            || checkpoint.run_id != self.source_run_id
            || checkpoint.id != self.checkpoint_id
            || source.conversation_id.as_deref() != Some(checkpoint.thread_id.as_str())
            || source.user_id.as_deref().is_none_or(str::is_empty)
        {
            return Err(CheckpointResumeError::Invalid.into());
        }
        crate::uar::domain::artifact::AgentArtifactSnapshot::from_run_context(&source.context)
            .map_err(|_| CheckpointResumeError::Invalid)?;
        serde_json::from_value::<crate::uar::runtime::turn::host::HostResourcesMarker>(
            source.context.get("host_resources").cloned().ok_or(CheckpointResumeError::Invalid)?)
            .map_err(|_| CheckpointResumeError::Invalid)?;
        self.execution_definition()?;
        CheckpointSkills::read(&source)?;
        let authorization = source.context.get("checkpoint_authorization_digest")
            .and_then(serde_json::Value::as_str)
            .ok_or(CheckpointResumeError::Invalid)?;
        if checkpoint.validate_integrity()?.authorization_sha256.as_deref()
            != Some(authorization)
        {
            return Err(CheckpointResumeError::Invalid.into());
        }
        Ok(())
    }

    /// Read protected source metadata without reconstructing authentication.
    pub fn source_run(&self) -> anyhow::Result<Run> {
        Ok(serde_json::from_str(&self.source_json)?)
    }

    /// Source identities supply required checks, never a new authorization.
    /// A pre-seal source can prove an empty active set when its *resolved*
    /// policy allowed no skills. A missing row or receipt alone cannot.
    pub(crate) fn skill_activations(&self) -> anyhow::Result<Vec<CheckpointSkillActivation>> {
        let source = self.source_run()?;
        if let Some(seal) = CheckpointSkills::read(&source)? {
            return Ok(seal.active);
        }
        let selection = source.context.pointer("/effective_run_policy/skills")
            .and_then(|selection| serde_json::from_value::<crate::uar::domain::policy::EffectiveResourceSelection>(
                selection.clone()).ok());
        anyhow::ensure!(selection.is_some_and(|skills| skills.ids.is_empty()), CheckpointResumeError::AdmissionDenied);
        Ok(Vec::new())
    }

    /// Inspect the admitted host path; an artifact alone does not identify it.
    pub fn execution_definition(&self) -> anyhow::Result<CheckpointExecutionDefinition> {
        let source = self.source_run()?;
        let definition: CheckpointExecutionDefinition = serde_json::from_value(
            source.context.get("checkpoint_execution").cloned().ok_or(CheckpointResumeError::Invalid)?)
            .map_err(|_| CheckpointResumeError::Invalid)?;
        if definition.schema_version != 1 { return Err(CheckpointResumeError::Invalid.into()); }
        Ok(definition)
    }

    /// Internal source-delivery reservation. Ordinary graph state cannot mint it.
    pub(crate) fn delivery_attempt(&self) -> anyhow::Result<Option<(String, String)>> {
        let source = self.source_run()?;
        let Some(value) = source.context.get("graph_delivery_attempt") else { return Ok(None); };
        let (id, revision, node): (String, String, String) = serde_json::from_value(value.clone())?;
        anyhow::ensure!(self.execution_definition()?.kind == CheckpointExecutionKind::HostGraph
            && self.checkpoint()?.node_id == crate::uar::runtime::checkpoint_host::DELIVERY_ATTEMPT
            && uuid::Uuid::parse_str(&id).is_ok() && valid_digest(&revision) && node == "deliver-answer",
            CheckpointResumeError::Invalid);
        Ok(Some((id, revision)))
    }

    /// Only the host-written graph cut can make a HostGraph envelope runnable.
    pub(crate) fn graph_cut(&self) -> anyhow::Result<Option<GraphCheckpointCut>> {
        if self.execution_definition()?.kind != CheckpointExecutionKind::HostGraph {
            return Ok(None);
        }
        let source = self.source_run()?;
        let cut: GraphCheckpointCut = serde_json::from_value(source.context.get("graph_checkpoint_cut")
            .cloned().ok_or(CheckpointResumeError::ExecutionUnavailable)?)
            .map_err(|_| CheckpointResumeError::Invalid)?;
        let checkpoint = self.checkpoint()?;
        anyhow::ensure!(cut.definition == crate::uar::runtime::graph::engine::DELIVERY_GRAPH_VERSION
            && cut.completed_node == "selected-agent" && cut.next_node == "deliver-answer"
            && checkpoint.node_id == cut.completed_node && checkpoint.iteration == cut.iteration
            && cut.iteration == 2 && !cut.effects.is_empty() && valid_digest(&cut.child_digest)
            && cut.effects.windows(2).all(|adjacent| adjacent[0] < adjacent[1])
            && cut.effects.iter().all(|effect| uuid::Uuid::parse_str(&effect.run_id).is_ok()
                && [&effect.call_digest, &effect.value_digest, &effect.receipt_digest].iter()
                    .all(|digest| valid_digest(digest)))
            && checkpoint.state.get("_agent_thread_id_selected-agent").and_then(serde_json::Value::as_str) == Some(cut.child_thread_id.as_str())
            && checkpoint.state.get("_route").and_then(serde_json::Value::as_str) == Some(cut.child_artifact.as_str())
            && checkpoint.state.pointer("/_agent_result_selected-agent/agent/run_id").and_then(serde_json::Value::as_str) == Some(cut.child_run_id.as_str())
            && checkpoint.state.get("_graph_trace") == Some(&serde_json::json!(["router", "selected-agent"])),
            CheckpointResumeError::Invalid);
        Ok(Some(cut))
    }

    /// Reject historical opaque graphs and host resources without renewable authority.
    pub fn require_restorable_execution(&self) -> anyhow::Result<()> {
        match self.execution_definition()?.kind {
            CheckpointExecutionKind::ToolLoop => Ok(()),
            CheckpointExecutionKind::HostGraph => self.graph_cut().map(|_| ()),
            _ => Err(CheckpointResumeError::ExecutionUnavailable.into()),
        }
    }

    /// The calling host revalidates the installed graph, retained evidence and
    /// current authority before the backend serializes the single-use claim.
    pub(crate) fn require_claimable_execution(&self) -> anyhow::Result<()> {
        if self.execution_definition()?.kind == CheckpointExecutionKind::A2aToolLoop {
            Ok(())
        } else {
            self.require_restorable_execution()
        }
    }

    /// A verified peer must renew the exact contract through current host
    /// admission. Protected provenance alone cannot call this execution path.
    pub(crate) fn require_restorable_a2a(
        &self, fresh: &crate::uar::api::a2a::contract::UarDelegationContract,
    ) -> anyhow::Result<()> {
        fresh.validate()?;
        let source = self.source_run()?;
        let saved: crate::uar::api::a2a::contract::UarDelegationContract = serde_json::from_value(
            source.context.get("a2a_delegation").cloned().ok_or(CheckpointResumeError::Invalid)?)?;
        if self.execution_definition()?.kind != CheckpointExecutionKind::A2aToolLoop
            || &saved != fresh || source.agent_id != fresh.target_agent_id
            || source.user_id.as_deref() != Some(fresh.owner_id.as_str()) {
            return Err(CheckpointResumeError::ExecutionUnavailable.into());
        }
        Ok(())
    }

    /// Read the exact immutable checkpoint and validate its protected history.
    pub fn checkpoint(&self) -> anyhow::Result<Checkpoint> {
        let checkpoint: Checkpoint = serde_json::from_str(&self.checkpoint_json)?;
        checkpoint.validate_integrity()?;
        Ok(checkpoint)
    }
}

/// Durable single continuation identity. No expiry or implicit takeover exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointContinuationClaim {
    pub schema_version: u32,
    pub owner_key: String,
    pub source_run_id: String,
    pub checkpoint_id: String,
    pub checkpoint_revision: String,
    pub source_runtime_epoch: String,
    pub executor_runtime_epoch: String,
    pub continuation_run_id: String,
}

impl CheckpointContinuationClaim {
    /// Validate the source revision and host-reserved executor identity.
    pub fn validate(&self, envelope: &CheckpointResumeEnvelope) -> anyhow::Result<()> {
        envelope.validate()?;
        if self.schema_version != 1
            || self.owner_key != envelope.owner_key
            || self.source_run_id != envelope.source_run_id
            || self.checkpoint_id != envelope.checkpoint_id
            || self.checkpoint_revision != envelope.checkpoint_revision
            || self.source_runtime_epoch != envelope.source_runtime_epoch
            || self.executor_runtime_epoch.is_empty()
            || self.executor_runtime_epoch == self.source_runtime_epoch
            || uuid::Uuid::parse_str(&self.continuation_run_id).is_err()
        {
            return Err(CheckpointResumeError::Invalid.into());
        }
        Ok(())
    }
}

/// A successful CAS owns execution; an existing claim is inspection only.
#[derive(Debug)]
pub enum CheckpointClaimOutcome {
    Acquired(CheckpointContinuationClaim),
    Existing(CheckpointContinuationClaim),
}
