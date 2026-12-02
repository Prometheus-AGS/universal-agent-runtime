use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Trusted admission ownership; discovery and model input never select it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdmissionOwner {
    UarRuntime,
    #[default]
    PairedHost,
}

/// A skill whose retained dependency or selected server definition bound the
/// exact descriptor committed at the host's executor handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSkillBinding {
    pub skill_id: String,
    pub scope: crate::uar::domain::skills::SkillScope,
    pub source: String,
    pub version: String,
    pub body_digest: String,
}

/// One observation per invocation. Shared dependency bindings do not establish
/// which skill caused the caller to request the tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "attribution", rename_all = "snake_case")]
pub enum SkillDispatchEvidence {
    Unattributed,
    Unique { skill: ToolSkillBinding },
    Shared { skills: Vec<ToolSkillBinding> },
}

impl SkillDispatchEvidence {
    pub(crate) fn from_bindings(mut skills: Vec<ToolSkillBinding>) -> Self {
        match skills.len() {
            0 => Self::Unattributed,
            1 => Self::Unique { skill: skills.remove(0) },
            _ => Self::Shared { skills },
        }
    }
}

/// Append-only, content-free evidence for one exact tool invocation.
///
/// A bound skill's body digest identifies its installed definition. The evidence
/// excludes argument and result data or digests, credentials and authority material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolAdmissionEvidence {
    pub schema_version: u32,
    pub evidence_id: String,
    pub owner_id: String,
    pub root_run_id: String,
    pub run_id: String,
    pub invocation_id: String,
    pub admission_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub admission_owner: AdmissionOwner,
    pub runtime_epoch: String,
    pub host_epoch: String,
    pub state: ToolAdmissionEvidenceState,
    /// Populated only for a committed dispatch with a definitive executor result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_dispatch: Option<SkillDispatchEvidence>,
    pub occurred_at: DateTime<Utc>,
}

impl ToolAdmissionEvidence {
    pub const SCHEMA_VERSION: u32 = 1;

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == Self::SCHEMA_VERSION,
            "Unsupported tool admission evidence schema"
        );
        anyhow::ensure!(self.skill_dispatch.is_none() || self.state.has_executor_result(),
            "Tool dispatch evidence requires a definitive executor result");
        for value in [
            &self.evidence_id,
            &self.owner_id,
            &self.root_run_id,
            &self.run_id,
            &self.invocation_id,
            &self.admission_id,
            &self.tool_name,
            &self.runtime_epoch,
            &self.host_epoch,
        ] {
            anyhow::ensure!(!value.trim().is_empty(), "Tool admission evidence is incomplete");
        }
        Ok(())
    }

    /// Produce sanitized terminal evidence for authority left behind by an old
    /// runtime epoch. This never reconstructs or retries the invocation.
    pub(crate) fn after_runtime_restart(&self) -> Option<Self> {
        let state = match self.state {
            ToolAdmissionEvidenceState::AwaitingApproval => {
                ToolAdmissionEvidenceState::Interrupted
            }
            ToolAdmissionEvidenceState::ClaimIntent => {
                ToolAdmissionEvidenceState::OutcomeUnknown
            }
            _ => return None,
        };
        Some(Self {
            evidence_id: uuid::Uuid::new_v4().to_string(),
            state,
            skill_dispatch: None,
            occurred_at: Utc::now(),
            ..self.clone()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAdmissionEvidenceState {
    AwaitingApproval,
    ClaimIntent,
    Succeeded,
    Failed,
    ApplicationFailed,
    TransportFailed,
    Denied,
    Cancelled,
    Invalidated,
    Interrupted,
    OutcomeUnknown,
}

impl ToolAdmissionEvidenceState {
    const fn has_executor_result(self) -> bool {
        matches!(self, Self::Succeeded | Self::ApplicationFailed)
    }

    pub(crate) fn settled_dispatch(self, committed: Option<&SkillDispatchEvidence>) -> Option<SkillDispatchEvidence> {
        committed.filter(|_| self.has_executor_result()).cloned()
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::AwaitingApproval | Self::ClaimIntent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(id: &str) -> ToolSkillBinding {
        ToolSkillBinding {
            skill_id: id.into(), scope: crate::uar::domain::skills::SkillScope::Global,
            source: "registry".into(), version: "1".into(), body_digest: "body-identity".into(),
        }
    }

    #[test]
    fn shared_bindings_remain_one_ambiguous_dispatch() {
        let skills = vec![binding("alpha"), binding("beta")];
        let evidence = SkillDispatchEvidence::from_bindings(skills.clone());
        assert_eq!(evidence, SkillDispatchEvidence::Shared { skills });
        assert_eq!(ToolAdmissionEvidenceState::ApplicationFailed.settled_dispatch(Some(&evidence)), Some(evidence));
    }

    #[test]
    fn successful_status_without_commit_and_uncertain_dispatch_give_no_contribution() {
        let committed = SkillDispatchEvidence::Unique { skill: binding("alpha") };
        assert_eq!(ToolAdmissionEvidenceState::Succeeded.settled_dispatch(None), None);
        for state in [ToolAdmissionEvidenceState::Denied, ToolAdmissionEvidenceState::ClaimIntent,
            ToolAdmissionEvidenceState::TransportFailed, ToolAdmissionEvidenceState::OutcomeUnknown] {
            assert_eq!(state.settled_dispatch(Some(&committed)), None);
        }
    }
}
