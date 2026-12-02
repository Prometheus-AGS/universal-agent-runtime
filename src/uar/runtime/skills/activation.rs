//! Host-owned, run-scoped skill activation and dependency admission.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::mcp::binding_cache::McpBindingEnvironment;
use crate::mcp::catalog::McpCatalog;
use crate::mcp::preflight::{McpPreflight, McpPreflightError};
use crate::mcp::projection::{McpProjectionScope, McpServerProjection};
use crate::mcp::registry::McpRegistry;
use crate::mcp::runtime::McpRuntimeManager;
use crate::uar::domain::policy::EffectiveRunPolicy;
use crate::uar::domain::skills::{Skill, SkillScope};
use crate::uar::runtime::actor::messages::ActorOwner;
use crate::uar::tools::descriptor::ToolDescriptor;

use super::registry::SkillRegistry;
use super::current_authority::CurrentSkillAuthority;
use crate::uar::persistence::checkpoint_resume::CheckpointSkillActivation;

/// The source of an activation, independent of the candidate matcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvokeType {
    Attachment,
    Model,
    Implicit,
}

impl InvokeType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attachment => "attachment",
            Self::Model => "model",
            Self::Implicit => "implicit",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("The active skill or its authorization changed")]
pub(crate) struct SkillActivationInvalidated;

impl crate::config::OwnerSkillDefinitions {
    pub(crate) fn body_for(&self, skill: &str, conversation: &str, agent: Option<&str>)
        -> Option<(SkillScope, &crate::config::ScopedSkillBody)>
    {
        self.conversations.get(conversation).and_then(|entries| entries.get(skill))
            .map(|body| (SkillScope::Conversation(conversation.to_owned()), body))
            .or_else(|| {
                let agent = agent?;
                self.agents.get(agent)?.get(skill)
                    .map(|body| (SkillScope::Agent(agent.to_owned()), body))
            })
    }
}

/// A body admitted by the host after all checks succeed.
#[derive(Debug, Clone)]
pub struct ActivatedSkill {
    pub skill: Skill,
    pub scope: SkillScope,
    body_digest: String,
    pub(crate) required_servers: BTreeMap<String, String>,
    /// Exact admitted descriptors retained for observation at executor handoff.
    required_tool_revisions: BTreeMap<String, String>,
    pub binding_config: serde_json::Value,
    pub invoke_type: InvokeType,
    pub sequence: u64,
}

impl ActivatedSkill {
    pub(crate) fn from_definition(
        mut skill: Skill,
        scoped: Option<(SkillScope, &crate::config::ScopedSkillBody)>,
        binding: Option<&serde_json::Value>,
        invoke_type: InvokeType,
        sequence: u64,
    ) -> Result<Self, ActivationFailure> {
        let scope = if let Some((scope, body)) = scoped {
            if body.version.trim().is_empty() || (binding.is_some()
                && (skill.version != body.version || skill.prompt_overlay != body.prompt_overlay))
            {
                return Err(ActivationFailure::DependencyInvalid {
                    skill_id: skill.skill_id, reason: "Invalid scoped skill version or binding".into(),
                });
            }
            skill.version.clone_from(&body.version);
            skill.prompt_overlay.clone_from(&body.prompt_overlay);
            skill.skill_markdown = None;
            skill.installed_location = None;
            scope
        } else { SkillScope::Global };
        let body_digest = super::service::sha256_digest(skill.prompt_overlay.as_bytes());
        if scope != SkillScope::Global {
            skill.artifact_digest = Some(body_digest.clone());
        }
        Ok(Self { skill, scope, body_digest, required_servers: BTreeMap::new(), required_tool_revisions: BTreeMap::new(), invoke_type, sequence,
            binding_config: binding.cloned().unwrap_or_else(|| serde_json::json!({})),
        })
    }

    pub(crate) fn bind_required_tool(&mut self, tool: &ToolDescriptor) -> anyhow::Result<()> {
        if tool.source == crate::uar::tools::descriptor::ToolSource::Mcp {
            let server = tool.server.as_ref().ok_or(SkillActivationInvalidated)?;
            self.required_servers.insert(tool.provider_name.clone(), server.clone());
        }
        self.required_tool_revisions.insert(tool.provider_name.clone(),
            super::super::tool_admission::descriptor_policy_revision(tool));
        Ok(())
    }

    pub(crate) fn required_server_ids(&self) -> BTreeSet<String> {
        self.required_servers.values().cloned().collect()
    }

    fn source(&self) -> &str {
        match self.scope {
            SkillScope::Global => super::catalog::registered_source(&self.skill),
            _ => "harness.scoped_skill_definitions",
        }
    }

    pub(crate) fn identity(&self) -> CheckpointSkillActivation {
        let mut dependencies = serde_json::json!({
            "artifact": self.skill.artifact_digest, "entrypoint": self.skill.entrypoint,
            "required_tools": self.skill.required_tools, "preferred_tools": self.skill.preferred_tools,
            "constraints": self.skill.constraints, "mcp": self.skill.mcp_config,
            "required_tool_servers": self.required_servers,
        });
        dependencies.sort_all_objects();
        CheckpointSkillActivation {
            skill_id: self.skill.skill_id.clone(), scope: self.scope.clone(),
            source: self.source().to_owned(), version: self.skill.version.clone(),
            body_digest: self.body_digest.clone(),
            binding_digest: format!("sha256:{}", crate::uar::runtime::checkpoint::raw_digest(&self.binding_config)),
            dependency_digest: format!("sha256:{}", crate::uar::runtime::checkpoint::raw_digest(&dependencies)),
            rendered_digest: super::service::sha256_digest(self.fragment().marked_content().as_bytes()),
        }
    }

    /// Exact selection identity, without instructions, binding configuration or
    /// private installation paths.
    pub(crate) fn receipt(&self) -> serde_json::Value {
        serde_json::json!({
            "skill_id": self.skill.skill_id,
            "scope": self.scope,
            "source": self.source(),
            "version": self.skill.version,
            "body_digest": self.body_digest,
            "invoke_type": self.invoke_type,
            "sequence": self.sequence,
        })
    }

    pub fn fragment(&self) -> crate::uar::runtime::prompt::PromptFragment {
        use crate::uar::runtime::prompt::{
            Authority, PromptFragment, PromptRole, PromptSection, Retention,
        };
        let config = if self.binding_config == serde_json::json!({}) {
            String::new()
        } else {
            format!("\nbinding config: {}", self.binding_config)
        };
        let scope = match self.scope {
            SkillScope::Conversation(_) => "conversation",
            SkillScope::Agent(_) => "agent",
            SkillScope::Global => "global",
        };
        PromptFragment::new(
            format!("skill.{}", self.skill.skill_id),
            PromptSection::ActiveSkills,
            format!("skill:{}@{}", self.skill.skill_id, crate::uar::runtime::checkpoint::raw_digest(
                &(self.source(), &self.scope, &self.skill.version, &self.body_digest))),
            Authority::Skill,
            PromptRole::System,
            Retention::Reclaimable,
            format!(
                "[SKILL: {}]\nSkill {} version {} ({scope} scope)\n{}{}",
                self.skill.title, self.skill.skill_id, self.skill.version, self.skill.prompt_overlay, config
            ),
        )
    }
}

/// A failure never carries skill content or changes the active set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ActivationFailure {
    #[error("skill '{skill_id}' is missing")]
    Missing { skill_id: String },
    #[error("skill '{skill_id}' is outside the effective eligible set")]
    Ineligible { skill_id: String },
    #[error("skill '{skill_id}' is disabled in this scope")]
    Disabled { skill_id: String },
    #[error("skill '{skill_id}' has an invalid dependency: {reason}")]
    DependencyInvalid { skill_id: String, reason: String },
    #[error("skill '{skill_id}' cannot activate: max_active is {limit}")]
    LimitReached { skill_id: String, limit: u32 },
}

/// Root-host capture reused by every activation in a run. Child activations
/// instead retain their existing frozen binding view and never receive this host.
#[derive(Debug, Clone)]
pub struct ProjectedActivationHost {
    runtime: McpRuntimeManager,
    catalog: Arc<McpCatalog>,
    policy: EffectiveRunPolicy,
    owner: ActorOwner,
    environment: Arc<McpBindingEnvironment>,
    cancellation: tokio_util::sync::CancellationToken,
    events: Option<Arc<crate::mcp::run_events::McpRunEvents>>,
}

impl ProjectedActivationHost {
    /// Capture already-resolved authority, owner and launch inputs. No I/O.
    pub fn new(
        runtime: McpRuntimeManager,
        catalog: Arc<McpCatalog>,
        policy: EffectiveRunPolicy,
        owner: ActorOwner,
        environment: Arc<McpBindingEnvironment>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            runtime,
            catalog,
            policy,
            owner,
            environment,
            cancellation,
            events: None,
        }
    }

    pub(crate) fn with_events(
        mut self,
        run_id: String,
        sink: Arc<dyn crate::uar::domain::events::RuntimeEventSink>,
    ) -> Self {
        self.events = Some(Arc::new(crate::mcp::run_events::McpRunEvents::new(
            run_id,
            self.owner.clone(),
            sink,
        )));
        self
    }

    async fn prepare(
        &self,
        active_skills: BTreeSet<String>,
    ) -> Result<McpPreflight, McpPreflightError> {
        let projection = McpServerProjection::resolve(
            &self.catalog,
            &self.policy,
            &McpProjectionScope { active_skills },
        )?;
        if let Some(events) = &self.events {
            return self
                .runtime
                .preflight_observed(
                    &projection,
                    &self.owner,
                    &self.environment,
                    events,
                    &self.cancellation,
                )
                .await;
        }
        // Applies to both initial globals and later model/attachment activation.
        // Dropping preflight leaves cache refresh cancellation and partial
        // transport cleanup with their existing owned guards/supervisor.
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(McpPreflightError::Cancelled),
            result = self.runtime.preflight(&projection, &self.owner, &self.environment) => result,
        }
    }
}

/// Immutable access envelope plus mutable run-local activation state.
///
/// The manager creates this context from the effective policy. Model callers
/// can supply an id only; they cannot replace its registry, scope, or allowlists.
pub struct ActivationContext {
    registry: Arc<RwLock<SkillRegistry>>,
    eligible: HashSet<String>,
    agent_id: String,
    conversation_id: String,
    max_active: u32,
    allowed_servers: Option<HashSet<String>>,
    native_descriptors: Vec<Arc<ToolDescriptor>>,
    mcp: McpRegistry,
    projected_host: Option<ProjectedActivationHost>,
    mcp_preflight: Option<Arc<McpPreflight>>,
    active: BTreeMap<String, ActivatedSkill>,
    binding_configs: BTreeMap<String, serde_json::Value>,
    scoped_bodies: BTreeMap<String, (SkillScope, crate::config::ScopedSkillBody)>,
    requested_after_refusal: Option<HashSet<String>>,
    pub(crate) current_authority: Option<CurrentSkillAuthority>,
    pub(crate) restored_pins: BTreeMap<String, (CheckpointSkillActivation, BTreeMap<String, String>)>,
    sequence: u64,
    shadow_candidates: Option<(String, HashSet<String>)>,
}

impl std::fmt::Debug for ActivationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivationContext")
            .field("eligible_count", &self.eligible.len())
            .finish_non_exhaustive()
    }
}

impl ActivationContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: Arc<RwLock<SkillRegistry>>,
        eligible: HashSet<String>,
        agent_id: String,
        conversation_id: String,
        max_active: u32,
        mcp: McpRegistry,
        allowed_servers: Option<HashSet<String>>,
        allowed_tools: Option<HashSet<String>>,
        native_descriptors: Vec<Arc<ToolDescriptor>>,
    ) -> Self {
        let mcp = mcp.filtered(allowed_servers.as_ref(), allowed_tools.as_ref());
        Self {
            registry,
            eligible,
            agent_id,
            conversation_id,
            max_active,
            allowed_servers,
            native_descriptors,
            mcp,
            projected_host: None,
            mcp_preflight: None,
            active: BTreeMap::new(),
            binding_configs: BTreeMap::new(),
            scoped_bodies: BTreeMap::new(),
            requested_after_refusal: None,
            current_authority: None,
            restored_pins: BTreeMap::new(),
            sequence: 0,
            shadow_candidates: None,
        }
    }

    /// Build a root activation context whose dependencies use the captured
    /// catalog/cache. Initial global preflight completes before publication.
    ///
    /// # Errors
    /// Rejects a child/frozen view, failed preflight, or native/MCP collisions.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_projected(
        registry: Arc<RwLock<SkillRegistry>>,
        agent_id: String,
        conversation_id: String,
        max_active: u32,
        mcp: McpRegistry,
        native_descriptors: Vec<Arc<ToolDescriptor>>,
        host: ProjectedActivationHost,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !mcp.has_frozen_bindings(),
            "A child must retain its inherited MCP bindings"
        );
        let preflight = Arc::new(host.prepare(BTreeSet::new()).await?);
        let mut context = Self::new(
            registry,
            host.policy.skills.ids.iter().cloned().collect(),
            agent_id,
            conversation_id,
            max_active,
            mcp,
            Some(host.policy.mcp_servers.ids.iter().cloned().collect()),
            Some(host.policy.tools.ids.iter().cloned().collect()),
            native_descriptors,
        );
        context.check_projected_collisions(&preflight)?;
        context.projected_host = Some(host);
        context.mcp_preflight = Some(preflight);
        Ok(context)
    }

    /// Exact current prepared dependencies, committed atomically with activation.
    pub fn mcp_preflight(&self) -> Option<&Arc<McpPreflight>> {
        self.mcp_preflight.as_ref()
    }

    /// Descriptor snapshot paired with the current prepared execution set.
    /// Legacy transport descriptors cannot re-enter a projected run's tool list.
    pub fn mcp_descriptors(&self) -> Vec<Arc<ToolDescriptor>> {
        let mut descriptors = self.mcp.descriptors();
        if let Some(preflight) = &self.mcp_preflight {
            descriptors
                .retain(|tool| tool.source != crate::uar::tools::descriptor::ToolSource::Mcp);
            descriptors.extend(
                preflight
                    .projection()
                    .tools()
                    .values()
                    .map(|tool| Arc::clone(tool.descriptor())),
            );
        }
        descriptors
    }

    /// Capture the current dependency snapshot for a host-authorized child.
    /// Projected roots never fall back to legacy MCP connection recipes.
    /// Already-frozen children can only retain their inherited connections.
    ///
    /// # Errors
    /// Rejects unavailable, changed or revoked bindings without publishing a
    /// partial grant or mutating this context's activation state.
    pub async fn freeze_mcp_bindings(&self) -> anyhow::Result<McpRegistry> {
        match &self.mcp_preflight {
            Some(preflight) => preflight.freeze_bindings(&self.mcp).await,
            None => self.mcp.freeze_bindings().await,
        }
    }

    fn check_projected_collisions(&self, preflight: &McpPreflight) -> anyhow::Result<()> {
        let legacy_native = self
            .mcp
            .descriptors()
            .into_iter()
            .filter(|tool| tool.source != crate::uar::tools::descriptor::ToolSource::Mcp);
        let reserved = self
            .native_descriptors
            .iter()
            .cloned()
            .chain(legacy_native)
            .collect::<Vec<_>>();
        for tool in preflight.projection().tools().values() {
            let descriptor = tool.descriptor();
            if reserved.iter().any(|native| {
                native.provider_name == descriptor.provider_name
                    && !native.equivalent_to(descriptor)
            }) {
                anyhow::bail!(
                    "tool {:?} collides with a native descriptor",
                    descriptor.provider_name
                );
            }
        }
        Ok(())
    }

    /// Latest activation per skill, in activation order rather than map order.
    pub fn active(&self) -> Vec<ActivatedSkill> {
        let mut active = self.active.values().cloned().collect::<Vec<_>>();
        active.sort_by_key(|entry| entry.sequence);
        active
    }

    pub(crate) fn dispatch_binding(&self, call: &super::super::tool_admission::PreparedToolInvocation)
        -> crate::uar::persistence::tool_admission::SkillDispatchEvidence {
        use crate::mcp::catalog::ServerSource;
        use crate::uar::persistence::tool_admission::{SkillDispatchEvidence, ToolSkillBinding};
        if self.active.is_empty() { return SkillDispatchEvidence::Unattributed; }
        let source = self.mcp_preflight.as_ref().and_then(|prepared| prepared.projection().tools().get(&call.provider_tool_name))
            .filter(|tool| tool.server().name() == call.mounted_server_id
                && super::super::tool_admission::descriptor_policy_revision(tool.descriptor()) == call.tool_policy_revision)
            .and_then(|tool| match tool.server().source() {
                ServerSource::Skill { skill_id } => Some(skill_id),
                ServerSource::Global => None,
            });
        let bound = self.active.values().filter(|entry| {
            source == Some(&entry.skill.skill_id) ||
                entry.required_tool_revisions.get(&call.provider_tool_name) == Some(&call.tool_policy_revision)
        }).map(|entry| ToolSkillBinding {
            skill_id: entry.skill.skill_id.clone(), scope: entry.scope.clone(),
            source: entry.source().to_owned(), version: entry.skill.version.clone(),
            body_digest: entry.body_digest.clone(),
        }).collect();
        SkillDispatchEvidence::from_bindings(bound)
    }

    pub fn mcp(&self) -> &McpRegistry {
        &self.mcp
    }

    /// Complete the reserved native set before any activation is attempted.
    pub fn set_native_descriptors(&mut self, descriptors: Vec<Arc<ToolDescriptor>>) {
        self.native_descriptors = descriptors;
    }

    /// The reducer is observational only: it cannot mutate eligibility.
    pub fn set_shadow_candidates(
        &mut self,
        backend: String,
        ranked_ids: impl IntoIterator<Item = String>,
    ) {
        self.shadow_candidates = Some((backend, ranked_ids.into_iter().take(10).collect()));
    }

    pub fn set_binding_configs(
        &mut self,
        configs: impl IntoIterator<Item = (String, serde_json::Value)>,
    ) {
        self.binding_configs = configs.into_iter().collect();
    }

    /// Capture only this verified owner's eligible scoped definitions. An inline
    /// agent must not impersonate a registered agent of the same name.
    pub(crate) fn bind_scoped_bodies(
        &mut self,
        definitions: &crate::config::OwnerSkillDefinitions,
        registered_agent: bool,
    ) {
        for id in &self.eligible {
            if let Some((scope, body)) = definitions.body_for(
                id, &self.conversation_id, registered_agent.then_some(self.agent_id.as_str()),
            ) {
                self.scoped_bodies.insert(id.clone(), (scope, body.clone()));
            }
        }
    }

    /// A model cannot silently choose another skill after an explicit refusal.
    pub(crate) fn retain_requested_after_refusal(&mut self, ids: &[String]) {
        self.requested_after_refusal = Some(ids.iter().cloned().collect());
    }

    pub(crate) fn catalog_entry(&self, skill: &Skill) -> super::catalog::CatalogEntry {
        let mut entry = super::catalog::CatalogEntry::from(skill);
        if let Some((scope, body)) = self.scoped_bodies.get(&skill.skill_id) {
            let label = match scope {
                SkillScope::Conversation(_) => "conversation",
                SkillScope::Agent(_) => "agent",
                SkillScope::Global => "global",
            };
            entry.source = format!("harness.scoped_skill_definitions/{label} {}", body.version);
        }
        entry
    }

    async fn require_current(&self, admitted: &ActivatedSkill) -> anyhow::Result<()> {
        let id = &admitted.skill.skill_id;
        let base = match &self.current_authority {
            Some(authority) => authority.definition_with_servers(id, &admitted.required_server_ids()).await?,
            None => super::service::SkillService::current_activation_skill(
                &self.registry, id, &self.agent_id, &self.conversation_id,
            ).await?,
        };
        let mut current = ActivatedSkill::from_definition(
            base, self.scoped_bodies.get(id).map(|(scope, body)| (scope.clone(), body)),
            self.binding_configs.get(id), admitted.invoke_type, admitted.sequence,
        )?;
        current.required_servers.clone_from(&admitted.required_servers);
        anyhow::ensure!(current.identity() == admitted.identity(), "skill_activation_changed");
        Ok(())
    }

    /// Refresh the exact activation and the generation of each admitted
    /// dependency before a provider send or governed tool effect.
    pub(crate) async fn revalidate(&self) -> anyhow::Result<()> {
        for admitted in self.active.values() {
            self.require_current(admitted).await.map_err(|_| SkillActivationInvalidated)?;
            if let Some(preflight) = &self.mcp_preflight {
                let declared = admitted.skill.mcp_config.iter().flat_map(|config| config.mcp_servers.keys().map(String::as_str));
                let required = admitted.required_servers.values().map(String::as_str);
                for (name, server) in &admitted.required_servers {
                    anyhow::ensure!(preflight.projection().tools().get(name).is_some_and(|tool| tool.server().name() == server)
                        && preflight.servers().get(server).is_some_and(|server| server.is_current()), SkillActivationInvalidated);
                }
                for id in declared.chain(required) {
                    if preflight.servers().get(id).is_some_and(|server| !server.is_current()) {
                        return Err(SkillActivationInvalidated.into());
                    }
                }
            } else if self.mcp.has_frozen_bindings() {
                let servers = admitted.skill.mcp_config.iter().flat_map(|config| config.mcp_servers.keys().map(String::as_str));
                self.mcp.require_bound_servers(servers.chain(admitted.required_servers.values().map(String::as_str))).map_err(|_| SkillActivationInvalidated)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn revalidate_projection(&self, prepared: &[crate::uar::runtime::prompt::PromptFragment]) -> anyhow::Result<()> {
        use crate::uar::runtime::prompt::{PromptSection, Retention};
        let projected = prepared.iter().filter(|fragment|
            fragment.section == PromptSection::ActiveSkills && fragment.retention == Retention::Reclaimable);
        let expected = self.active().into_iter().map(|entry| entry.fragment());
        if !expected.eq(projected.cloned()) {
            return Err(SkillActivationInvalidated.into());
        }
        self.revalidate().await
    }

    /// Graph executions report their terminal outcome for every active skill.
    pub fn record_outcomes(&self, success: bool) {
        for skill_id in self.active.keys() {
            crate::uar::telemetry::metrics::record_skill_activation_outcome(skill_id, success);
        }
    }
}

/// Admit one skill without widening the run's effective policy.
///
/// Dependency startup, filtering, and collision checks precede body admission.
/// The caller serializes this operation so simultaneous activations cannot race
/// the `max_active` limit.
pub async fn activate(
    skill_id: &str,
    ctx: &mut ActivationContext,
    invoke_type: InvokeType,
) -> Result<ActivatedSkill, ActivationFailure> {
    let skill = ctx
        .registry
        .read()
        .await
        .get(skill_id)
        .cloned()
        .ok_or_else(|| ActivationFailure::Missing {
            skill_id: skill_id.to_string(),
        })?;
    if !ctx.eligible.contains(skill_id)
        || ctx.requested_after_refusal.as_ref().is_some_and(|ids| !ids.contains(skill_id))
    {
        return Err(ActivationFailure::Ineligible {
            skill_id: skill_id.to_string(),
        });
    }
    if !skill.enabled_for(Some(&ctx.agent_id), Some(&ctx.conversation_id)) {
        return Err(ActivationFailure::Disabled {
            skill_id: skill_id.to_string(),
        });
    }
    if !ctx.active.contains_key(skill_id) && ctx.active.len() >= ctx.max_active as usize {
        return Err(ActivationFailure::LimitReached {
            skill_id: skill_id.to_string(),
            limit: ctx.max_active,
        });
    }

    let dependency_error = |reason| ActivationFailure::DependencyInvalid {
        skill_id: skill_id.to_string(),
        reason,
    };
    let mut activated = ActivatedSkill::from_definition(
        skill, ctx.scoped_bodies.get(skill_id).map(|(scope, body)| (scope.clone(), body)),
        ctx.binding_configs.get(skill_id), invoke_type, ctx.sequence.saturating_add(1),
    )?;
    // The private grant contains the exact server mapping checked before the
    // durable claim. Validate it before a skill can start any new dependency.
    if let Some((pin, servers)) = ctx.restored_pins.get(skill_id) {
        activated.required_servers.clone_from(servers);
        if activated.identity() != *pin {
            return Err(dependency_error("Checkpoint skill activation changed".into()));
        }
    }
    if ctx.require_current(&activated).await.is_err() {
        return Err(dependency_error("Skill activation is no longer authorized".into()));
    }
    let skill = &activated.skill;
    let mcp = ctx.mcp.clone();
    let mut prepared = ctx.mcp_preflight.clone();
    if let Some(host) = &ctx.projected_host {
        if let Some(config) = &skill.mcp_config {
            for server in config.mcp_servers.keys() {
                if !host.policy.mcp_servers.ids.contains(server) {
                    return Err(dependency_error(format!(
                        "MCP server '{server}' is not eligible"
                    )));
                }
            }
        }
        let active_skills = ctx
            .active
            .keys()
            .cloned()
            .chain(std::iter::once(skill_id.to_owned()))
            .collect();
        let next = host
            .prepare(active_skills)
            .await
            .map_err(|error| dependency_error(error.to_string()))?;
        if let Some(config) = &skill.mcp_config {
            for server in config.mcp_servers.keys() {
                if !next.projection().servers().contains_key(server)
                    && !next
                        .warnings()
                        .iter()
                        .any(|warning| warning.server() == server)
                {
                    return Err(dependency_error(format!(
                        "MCP server '{server}' is absent from the captured catalog"
                    )));
                }
            }
        }
        ctx.check_projected_collisions(&next)
            .map_err(|error| dependency_error(error.to_string()))?;
        prepared = Some(Arc::new(next));
    } else {
        if mcp.has_frozen_bindings() {
            mcp.require_bound_servers(std::iter::empty::<&str>())
                .map_err(|_| dependency_error("Inherited MCP view is closed".to_string()))?;
        }
        if let Some(config) = &skill.mcp_config {
            for server in config.mcp_servers.keys() {
                if ctx
                    .allowed_servers
                    .as_ref()
                    .is_some_and(|allowed| !allowed.contains(server))
                {
                    return Err(dependency_error(format!(
                        "MCP server '{server}' is not eligible"
                    )));
                }
            }
            if mcp.has_frozen_bindings() {
                // Child artifacts declare required identities, not new connection
                // recipes. Never read their URL/auth/env or spawn their commands.
                mcp.require_bound_servers(config.mcp_servers.keys().map(String::as_str))
                    .map_err(|error| {
                        tracing::warn!(skill_id, %error, "Inherited skill dependency unavailable");
                        dependency_error("Inherited MCP binding is unavailable".to_string())
                    })?;
            } else if !ctx.active.contains_key(skill_id) {
                return Err(dependency_error(
                    "Root MCP dependencies require a verified host binding".to_string(),
                ));
            }
        }
    }
    // A first activation may prepare the very MCP tools this skill requires.
    // Validate the prospective set before publishing any activation or binding.
    activated.required_servers.clear();
    activated.required_tool_revisions.clear();
    for required_tool in activated.skill.required_tools.clone() {
        let tool = ctx.native_descriptors.iter().find(|tool| tool.provider_name == required_tool).cloned()
            .or_else(|| mcp.descriptor(&required_tool).filter(|tool| prepared.is_none()
                || tool.source != crate::uar::tools::descriptor::ToolSource::Mcp))
            .or_else(|| prepared.as_ref()?.projection().tools().get(&required_tool).map(|tool| Arc::clone(tool.descriptor())));
        let tool = tool.ok_or_else(|| dependency_error(format!("required tool '{required_tool}' is unavailable")))?;
        activated.bind_required_tool(&tool).map_err(|_| dependency_error("Required tool binding is unavailable".into()))?;
    }
    if ctx.restored_pins.get(skill_id).is_some_and(|(pin, _)| *pin != activated.identity())
        || (!activated.required_servers.is_empty() && ctx.require_current(&activated).await.is_err()) {
        return Err(dependency_error("Skill activation is no longer authorized".into()));
    }
    for descriptor in mcp.descriptors().into_iter().filter(|tool| {
        prepared.is_none() || tool.source != crate::uar::tools::descriptor::ToolSource::Mcp
    }) {
        if ctx.native_descriptors.iter().any(|native| {
            native.provider_name == descriptor.provider_name && !native.equivalent_to(&descriptor)
        }) {
            return Err(dependency_error(format!(
                "tool '{}' collides with a native descriptor",
                descriptor.provider_name,
            )));
        }
    }

    ctx.sequence = activated.sequence;
    ctx.mcp = mcp;
    ctx.mcp_preflight = prepared;
    ctx.active.insert(skill_id.to_string(), activated.clone());
    crate::uar::telemetry::metrics::record_skill_invocation(skill_id, invoke_type.as_str());
    if matches!(invoke_type, InvokeType::Attachment | InvokeType::Model)
        && let Some((backend, top_ten)) = &ctx.shadow_candidates
    {
        let hit = top_ten.contains(skill_id);
        crate::uar::telemetry::metrics::record_skill_shadow_recall(backend, hit);
        tracing::debug!(
            skill_id,
            backend,
            hit,
            "Shadow skill reducer Recall@10 sample"
        );
    }
    Ok(activated)
}
