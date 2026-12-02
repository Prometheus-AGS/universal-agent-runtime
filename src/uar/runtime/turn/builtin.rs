//! The seven built-in stages compose the primitives extracted by changes 1–5.

use std::sync::Arc;

use crate::llm::{LlmDriver, Message, MessageContent, MessageRole};
use crate::uar::domain::{artifact::AgentArtifact, events::MemoryItem, policy::EffectiveRunPolicy};
use crate::uar::runtime::prompt::{
    Authority, PromptFragment, PromptRole, PromptSection, RenderOptions, Retention,
    render_with_options,
};

use super::contributors::*;

pub fn artifact_fragments(artifact: &AgentArtifact) -> Vec<PromptFragment> {
    let mut fragments = vec![PromptFragment::new(
        "agent.identity",
        PromptSection::AgentIdentity,
        format!("artifact:{}", artifact.id),
        Authority::System,
        PromptRole::System,
        Retention::Session,
        artifact.prompt.system.clone(),
    )];
    fragments.extend(artifact.prompt.instructions.iter().enumerate().map(
        |(index, instruction)| {
            PromptFragment::new(
                format!("host.instruction.{index:04}"),
                PromptSection::HostInstructions,
                format!("artifact:{}", artifact.id),
                Authority::Host,
                PromptRole::System,
                Retention::Session,
                instruction.clone(),
            )
        },
    ));
    fragments
}

/// Fragment-id prefix of host-trusted, run-scoped instructions.
pub const RUN_HOST_INSTRUCTION_PREFIX: &str = "host.run_instruction.";

/// Run-scoped instructions admitted from a registered host. They are trusted
/// system-level guidance placed after the artifact's standing instructions,
/// never untrusted context.
pub fn run_instruction_fragments(instructions: &[String]) -> Vec<PromptFragment> {
    instructions
        .iter()
        .enumerate()
        .map(|(index, instruction)| {
            PromptFragment::new(
                format!("{RUN_HOST_INSTRUCTION_PREFIX}{index:04}"),
                PromptSection::HostInstructions,
                "host.run_instructions",
                Authority::Host,
                PromptRole::System,
                Retention::Turn,
                instruction.clone(),
            )
        })
        .collect()
}

pub fn policy_fragment(policy: &EffectiveRunPolicy) -> PromptFragment {
    PromptFragment::new(
        "policy.effective",
        PromptSection::EnforcedPolicy,
        "effective_run_policy",
        Authority::Policy,
        PromptRole::System,
        Retention::Turn,
        format!("[EFFECTIVE RUN POLICY]\n{}", serde_json::json!(policy)),
    )
}

pub fn memory_fragment(policy: &EffectiveRunPolicy, hits: &[MemoryItem]) -> Option<PromptFragment> {
    if !policy.memory_enabled || hits.is_empty() {
        return None;
    }
    let content = hits
        .iter()
        .map(|hit| {
            format!(
                "[{}/{}] {}",
                hit.scope.as_deref().unwrap_or("memory"),
                hit.memory_type.as_deref().unwrap_or("context"),
                hit.value
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(PromptFragment::new(
        "retrieved.memory",
        PromptSection::MemoryAndRetrieval,
        "run.memory_hits",
        Authority::Retrieved,
        PromptRole::System,
        Retention::Turn,
        format!("[MEMORY CONTEXT]\n{content}"),
    ))
}

struct ArtifactStage;
#[async_trait::async_trait]
impl ArtifactInstructionsContributor for ArtifactStage {
    fn name(&self) -> &str {
        "artifact_instructions"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        _: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        Ok(Contribution {
            fragments: artifact_stage_fragments(&inputs.artifact, &inputs.prepared_fragments),
            ..Contribution::default()
        })
    }
}

/// The artifact's identity and standing instructions, followed by the
/// host-prepared run instructions and presentation guidance in prepared order.
fn artifact_stage_fragments(artifact: &AgentArtifact, prepared: &[PromptFragment]) -> Vec<PromptFragment> {
    let mut fragments = artifact_fragments(artifact);
    fragments.extend(
        prepared
            .iter()
            .filter(|fragment| {
                (fragment.id == "presentation.output"
                    || fragment.id.starts_with(RUN_HOST_INSTRUCTION_PREFIX))
                    && fragment.section == PromptSection::HostInstructions
            })
            .cloned(),
    );
    fragments
}

struct PolicyStage;
#[async_trait::async_trait]
impl EffectivePolicyContributor for PolicyStage {
    fn name(&self) -> &str {
        "effective_policy"
    }
    async fn contribute(
        &self,
        _: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        Ok(Contribution {
            fragments: vec![policy_fragment(&state.policy)],
            ..Contribution::default()
        })
    }
}

struct MemoryStage;
#[async_trait::async_trait]
impl MemoryRetrievalContributor for MemoryStage {
    fn name(&self) -> &str {
        "memory_and_retrieval"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        let mut fragments = inputs
            .prepared_fragments
            .iter()
            .filter(|fragment| {
                fragment.section == PromptSection::MemoryAndRetrieval
                    && fragment.id != "retrieved.memory"
            })
            .cloned()
            .collect::<Vec<_>>();
        fragments.extend(memory_fragment(&state.policy, &inputs.memory_hits));
        Ok(Contribution {
            fragments,
            ..Contribution::default()
        })
    }
}

struct SkillsStage;
#[async_trait::async_trait]
impl SkillsContributor for SkillsStage {
    fn name(&self) -> &str {
        "skills"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        _: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        Ok(Contribution {
            fragments: inputs
                .prepared_fragments
                .iter()
                .filter(|fragment| fragment.section == PromptSection::SkillCatalog)
                .cloned()
                .collect(),
            active_skills: inputs.active_skills.clone(),
            ..Contribution::default()
        })
    }
}

struct ToolsStage;
#[async_trait::async_trait]
impl McpToolsContributor for ToolsStage {
    fn name(&self) -> &str {
        "mcp_and_tools"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        _: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        Ok(Contribution {
            tools: inputs.authorized_tools.values().cloned().collect(),
            ..Contribution::default()
        })
    }
}

pub struct ContextStage {
    pub model: String,
    pub context_limit: usize,
    /// Input allowance after the host-reviewed output/reasoning reserves and
    /// independent input caps, or the explicitly approximate legacy allowance.
    pub input_allowance: usize,
    /// Host context reinserted after reduction, including a possible full world state.
    pub reserved_tokens: usize,
    pub strategy: crate::uar::context::ContextStrategy,
    pub options: RenderOptions,
    pub skill_budget: crate::config::SkillReattachmentBudget,
    pub driver: Option<Arc<dyn LlmDriver>>,
    /// Proven final-wire allowance for governed summary requests. Without it,
    /// marked prose remains unchanged.
    pub summary_budget_contract:
        Option<crate::uar::runtime::context::budget::RequestBudgetContract>,
    /// Host-captured auxiliary allowance; approximate quality stays explicit.
    pub summary_auxiliary_allowance:
        Option<crate::uar::runtime::context::budget::AuxiliaryRequestAllowance>,
    /// Trusted-host marks over `AssemblyInputs::history`. Empty means every
    /// history record is protected from summarization.
    pub eligible_prose: Vec<crate::uar::runtime::context::summarizer::HostMarkedProseSpan>,
}

struct GovernedContextStage {
    stage: ContextStage,
    history: crate::uar::runtime::context::reduce::GovernedHistory,
}

impl std::fmt::Debug for ContextStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextStage")
            .field("model", &self.model)
            .field("context_limit", &self.context_limit)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl ContextContributor for ContextStage {
    fn name(&self) -> &str {
        "context"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        self.prepare(inputs, state, None).await
    }
}

#[async_trait::async_trait]
impl ContextContributor for GovernedContextStage {
    fn name(&self) -> &str {
        self.stage.name()
    }

    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        self.stage.prepare(inputs, state, Some(&self.history)).await
    }
}

impl ContextStage {
    async fn prepare(
        &self,
        inputs: &AssemblyInputs,
        state: &AssemblyState,
        governed: Option<&crate::uar::runtime::context::reduce::GovernedHistory>,
    ) -> Result<Contribution, AssemblyError> {
        let system = Message {
            role: MessageRole::System,
            content: MessageContent::text(render_with_options(&state.fragments, self.options)),
            tool_call_id: None,
            tool_calls: None,
        };
        let (history, report) = if let Some(prepared) = &inputs.prepared_history {
            let mut history = prepared.clone();
            if history
                .first()
                .is_some_and(|message| message.role == MessageRole::System)
            {
                history[0] = system;
            } else {
                history.insert(0, system);
            }
            if let Some(constraint) = governed {
                constraint.verify_prepared(&history[1..]).map_err(|error|
                    AssemblyError::ContributorFailed {
                        name: self.name().to_string(),
                        message: crate::uar::runtime::context::reduce::tag_assembly_failure(
                            &error, self.reserved_tokens,
                        ),
                    })?;
            }
            (history, None)
        } else {
            let mut history = vec![system];
            history.extend(inputs.history.clone());
            let exact = self.summary_budget_contract.clone()
                .map(crate::uar::runtime::context::budget::AuxiliaryRequestAllowance::Exact);
            let summary_allowance = exact.as_ref().or(self.summary_auxiliary_allowance.as_ref());
            let (history, report) =
                crate::uar::runtime::context::reduce::reduce_history_with_governance(
                    history,
                    &self.strategy,
                    &self.model,
                    self.input_allowance.saturating_sub(self.reserved_tokens),
                    self.driver.as_deref(),
                    summary_allowance,
                    &self.eligible_prose,
                    governed,
                )
                .await
                .map_err(|error| AssemblyError::ContributorFailed {
                    name: self.name().to_string(),
                    // The stable reduction code and liability text survive the
                    // codeless `AssemblyError`; the manager restores the code.
                    message: crate::uar::runtime::context::reduce::tag_assembly_failure(
                        &error,
                        self.reserved_tokens,
                    ),
                })?;
            (history, Some(report))
        };
        let mut budgets = inputs.budgets.clone();
        budgets.context_window_tokens = Some(self.context_limit);
        Ok(Contribution {
            history: Some(history),
            budgets: Some(budgets),
            reduce_report: report,
            ..Contribution::default()
        })
    }
}

struct SkillBodiesStage {
    model: String,
    context_limit: usize,
    budget: crate::config::SkillReattachmentBudget,
    options: RenderOptions,
}

#[async_trait::async_trait]
impl ContextContributor for SkillBodiesStage {
    fn name(&self) -> &str {
        "active_skill_bodies"
    }
    async fn contribute(
        &self,
        inputs: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        let bodies = inputs
            .prepared_fragments
            .iter()
            .filter(|fragment| {
                fragment.section == PromptSection::ActiveSkills
                    && fragment.retention == Retention::Reclaimable
            })
            .cloned()
            .collect::<Vec<_>>();
        let (_, fragments, receipt) = crate::uar::runtime::skills::retention::reattach_fragments_with_receipt(
            &state.history,
            &bodies,
            &self.model,
            self.context_limit,
            self.budget,
            self.options,
        ).map_err(|error| AssemblyError::ContributorFailed {
            name: self.name().to_owned(), message: error.to_string(),
        })?;
        let mut report = state.reduce_report.clone().unwrap_or_default();
        let structural = report.structural_receipt.get_or_insert_with(|| serde_json::json!({}));
        if let Some(structural) = structural.as_object_mut() {
            structural.insert("skill_reattachment".into(), serde_json::json!(receipt));
        }
        Ok(Contribution {
            fragments,
            reduce_report: Some(report),
            ..Contribution::default()
        })
    }
}

struct LifecycleStage;
#[async_trait::async_trait]
impl LifecycleContributor for LifecycleStage {
    fn name(&self) -> &str {
        "lifecycle"
    }
    async fn contribute(
        &self,
        _: &AssemblyInputs,
        state: &AssemblyState,
    ) -> Result<Contribution, AssemblyError> {
        tracing::debug!(
            fragments = state.fragments.len(),
            tools = state.tools.len(),
            "Typed assembly complete"
        );
        Ok(Contribution::default())
    }
}

pub fn registry(context: ContextStage) -> ContributorRegistry {
    registry_with_tool_tokens(context, 0)
}

/// As [`registry`], with the run's tool-definition tokens withheld from the
/// skill-body window. World state is not subtracted: it is already in history.
pub fn registry_with_tool_tokens(context: ContextStage, tool_tokens: usize) -> ContributorRegistry {
    registry_with_governed_history(context, tool_tokens, None)
}

pub(crate) fn registry_with_governed_history(
    context: ContextStage,
    tool_tokens: usize,
    governed: Option<crate::uar::runtime::context::reduce::GovernedHistory>,
) -> ContributorRegistry {
    let bodies = SkillBodiesStage {
        model: context.model.clone(),
        context_limit: context.context_limit.saturating_sub(tool_tokens),
        budget: context.skill_budget,
        options: context.options,
    };
    let context: Arc<dyn ContextContributor> = match governed {
        Some(history) => Arc::new(GovernedContextStage { stage: context, history }),
        None => Arc::new(context),
    };
    ContributorRegistry {
        artifact_instructions: vec![Arc::new(ArtifactStage)],
        effective_policy: vec![Arc::new(PolicyStage)],
        memory_retrieval: vec![Arc::new(MemoryStage)],
        skills: vec![Arc::new(SkillsStage)],
        mcp_tools: vec![Arc::new(ToolsStage)],
        context: vec![context, Arc::new(bodies)],
        lifecycle: vec![Arc::new(LifecycleStage)],
    }
}

#[cfg(test)]
mod run_instruction_tests {
    use super::*;

    #[test]
    fn run_instructions_follow_artifact_instructions_as_host_system_guidance() {
        let mut artifact = crate::uar::defaults::default_agent();
        artifact.prompt.instructions = vec!["standing rule".to_owned()];
        let mut prepared = artifact_fragments(&artifact);
        prepared.extend(run_instruction_fragments(&["host rule one".to_owned(), "host rule two".to_owned()]));
        prepared.push(policy_fragment_placeholder());

        let fragments = artifact_stage_fragments(&artifact, &prepared);
        let ids = fragments.iter().map(|fragment| fragment.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["agent.identity", "host.instruction.0000",
            "host.run_instruction.0000", "host.run_instruction.0001"]);
        let run = &fragments[2];
        assert_eq!(run.authority, Authority::Host);
        assert_eq!(run.role, PromptRole::System);
        assert_eq!(run.section, PromptSection::HostInstructions);
        assert_eq!(run.content, "host rule one");
    }

    #[test]
    fn no_run_instructions_leaves_artifact_stage_unchanged() {
        let artifact = crate::uar::defaults::default_agent();
        assert!(run_instruction_fragments(&[]).is_empty());
        let fragments = artifact_stage_fragments(&artifact, &artifact_fragments(&artifact));
        assert_eq!(fragments.len(), artifact_fragments(&artifact).len());
        assert!(fragments.iter().all(|fragment| !fragment.id.starts_with(RUN_HOST_INSTRUCTION_PREFIX)));
    }

    fn policy_fragment_placeholder() -> PromptFragment {
        PromptFragment::new("policy.effective", PromptSection::EnforcedPolicy, "effective_run_policy",
            Authority::Policy, PromptRole::System, Retention::Turn, "policy")
    }
}
