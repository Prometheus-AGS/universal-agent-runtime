//! Host-owned authority for rechecking an admitted skill before execution.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::sync::RwLock;

use super::{registry::SkillRegistry, service::SkillService};
use crate::uar::{
    domain::{agent_store::resolve_registered_agent, artifact::AgentArtifact,
        policy::{EffectiveRunPolicy, PolicyResolutionInput, PolicyUniverse, RunPolicy, ToolApprovalPolicy,
            load_owner_scoped_conversation_policy, policy_from_agent_artifact, resolve_run_policy},
        skills::Skill},
    persistence::PersistenceLayer,
    runtime::actor::messages::ActorOwner,
    settings::manager::SettingsManager,
};

#[derive(Clone)]
pub(crate) struct CurrentSkillAuthority {
    pub(crate) registry: Arc<RwLock<SkillRegistry>>,
    pub(crate) persistence: Option<Arc<dyn PersistenceLayer>>,
    pub(crate) settings: Option<Arc<SettingsManager>>,
    pub(crate) owner: Option<ActorOwner>,
    /// Exact host-verified session storage partition, including anonymous.
    pub(crate) owner_id: String,
    pub(crate) conversation_id: String,
    pub(crate) artifact: AgentArtifact,
    pub(crate) require_registered: bool,
    pub(crate) ceiling: EffectiveRunPolicy,
    pub(crate) required_roles: BTreeMap<String, BTreeSet<String>>,
}

impl CurrentSkillAuthority {
    pub(crate) async fn definition(&self, id: &str) -> anyhow::Result<Skill> {
        self.definition_with_servers(id, &BTreeSet::new()).await
    }

    pub(crate) async fn definition_with_servers(
        &self, id: &str, required_servers: &BTreeSet<String>,
    ) -> anyhow::Result<Skill> {
        let subject = match &self.owner {
            Some(owner) => {
                anyhow::ensure!(owner.session_owner_key()? == self.owner_id, "skill_activation_owner_changed");
                owner.user_id()
            }
            None => {
                anyhow::ensure!(self.owner_id == crate::session::ANONYMOUS_SESSION_OWNER, "skill_activation_owner_unverified");
                crate::session::ANONYMOUS_SESSION_OWNER
            }
        };
        if let Some(required) = self.required_roles.get(id) {
            anyhow::ensure!(required.is_empty() || self.owner.as_ref()
                .is_some_and(|owner| required.is_subset(owner.verified_roles())), "skill_activation_role_denied");
        }
        anyhow::ensure!(self.ceiling.skills.ids.iter().any(|allowed| allowed == id), "skill_activation_policy_denied");
        let skill = SkillService::current_activation_skill(&self.registry, id, &self.artifact.id, &self.conversation_id).await?;
        if self.require_registered {
            let current = resolve_registered_agent(self.persistence.as_deref(), &self.artifact.id).await?;
            anyhow::ensure!(current.id == self.artifact.id
                && current.definition_revision() == self.artifact.definition_revision()
                && self.artifact.catalog_metadata().is_none_or(|old|
                    current.catalog_metadata().is_some_and(|new| new.source == old.source && new.revision == old.revision)),
                "skill_activation_agent_changed");
        }
        let global = match &self.settings {
            Some(settings) => settings.get_typed_for_admission::<RunPolicy>("run_policy.global").await?,
            None => None,
        };
        let conversation = match &self.persistence {
            Some(db) => load_owner_scoped_conversation_policy(db.as_ref(), subject, &self.conversation_id,
                self.owner.as_ref()).await?.0,
            None => None,
        };

        // The original restricted universe remains an upper bound. Only this
        // activation and its dependencies need a fresh policy decision.
        let mut servers = skill.mcp_config.iter().flat_map(|config| config.mcp_servers.keys())
            .chain(required_servers);
        let universe = PolicyUniverse {
            skills: BTreeSet::from([id.to_owned()]),
            tools: skill.required_tools.iter().filter(|name| self.ceiling.tools.ids.contains(name)).cloned().collect(),
            mcp_servers: servers.clone().filter(|name| self.ceiling.mcp_servers.ids.contains(name)).cloned().collect(),
            ..PolicyUniverse::default()
        };
        let effective = resolve_run_policy(PolicyResolutionInput {
            global, agent: Some(policy_from_agent_artifact(&self.artifact)), conversation, universe,
            ..PolicyResolutionInput::default()
        });
        anyhow::ensure!(effective.skills.ids.iter().any(|allowed| allowed == id), "skill_activation_policy_denied");
        anyhow::ensure!(skill.required_tools.iter().all(|tool| effective.tools.ids.contains(tool))
            && servers.all(|server| effective.mcp_servers.ids.contains(server)), "skill_activation_dependency_denied");
        if !skill.required_tools.is_empty() {
            anyhow::ensure!(self.ceiling.tool_approval != ToolApprovalPolicy::Deny
                && effective.tool_approval != ToolApprovalPolicy::Deny
                && (effective.tool_approval != ToolApprovalPolicy::Ask || self.ceiling.tool_approval == ToolApprovalPolicy::Ask),
                "skill_activation_tool_approval_changed");
        }
        Ok(skill)
    }
}
