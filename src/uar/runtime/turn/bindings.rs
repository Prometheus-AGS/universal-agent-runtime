//! Model clients resolved once by the trusted run host. Reusing this snapshot
//! never re-reads provider credentials, environment variables, or routing state.

use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};
use tokio::sync::RwLock;

use crate::config::{FailoverConfig, LlmConfig};
use crate::llm::task_classifier::{ModeledAttemptRole, RoutingDestination};
use crate::llm::{LlmDriver, Orchestrator, ProviderHealthMonitor};
use crate::mcp::registry::McpRegistry;
use crate::uar::runtime::native_skill::NativeSkillRegistry;
use crate::uar::runtime::skills::{
    SkillRegistry,
    service::{SkillMatchingSnapshot, SkillService},
};
use crate::uar::runtime::thread::policy_intersection::{
    CredentialGrant, CredentialTarget, ThreadPolicy,
};
use crate::uar::security::credentials::{CredentialSource, CredentialSourceDecision};

/// Apply the one host-issued decision before any provider constructor can read
/// configuration or ambient credential state. A credential-free decision uses
/// an explicit empty key so the existing client builders cannot fall back to an
/// environment variable or provider shortcut.
pub(crate) fn apply_credential_decision(
    mut config: LlmConfig,
    decision: &CredentialSourceDecision,
) -> anyhow::Result<LlmConfig> {
    use secrecy::ExposeSecret;

    let provider = config
        .resolved_provider_id
        .clone()
        .unwrap_or_else(|| crate::llm::registry::split_model_string_pub(&config.model).0);
    anyhow::ensure!(
        decision.provider_id() == provider,
        "credential decision does not match the selected provider"
    );
    config.api_key = Some(
        decision
            .api_key()
            .map(|key| key.expose_secret().to_owned())
            .unwrap_or_default(),
    );
    config.api_key_env = None;
    config.provider_keys.clear();
    config.host_supplied_connection = true;
    Ok(config)
}

pub(crate) fn validate_effective_binding_artifact(
    receipt: &crate::uar::domain::collaboration::EffectiveBindingReceipt,
    artifact: &crate::uar::domain::artifact::AgentArtifact,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        receipt.admitted,
        "effective binding receipt does not admit execution"
    );
    let reference = artifact
        .extensions
        .get("uar.collaboration/definition-ref")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("bound artifact has no canonical definition reference"))?;
    let requested = receipt
        .requested
        .get("definition")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("effective binding receipt has no requested definition"))?;
    for (artifact_field, receipt_field) in
        [("id", "id"), ("version", "version"), ("digest", "digest")]
    {
        anyhow::ensure!(
            reference.get(artifact_field) == requested.get(receipt_field),
            "effective binding receipt does not match the projected definition"
        );
    }
    Ok(())
}

/// Host-only child inputs. The manager must not resolve replacements from its
/// global registries when any inherited binding is unavailable.
pub(crate) struct InheritedRunBindings {
    pub(crate) standalone_tool_admission: bool,
    pub(crate) collaboration_binding: Option<super::CollaborationRunBinding>,
    pub(crate) instance_binding: Option<crate::uar::runtime::instance::InstanceEpochBinding>,
    pub(crate) policy: Arc<ThreadPolicy>,
    pub(crate) presentations: Arc<super::super::presentations::RunPresentationSnapshot>,
    pub(crate) thread: crate::uar::runtime::thread::AgentThread,
    pub(crate) controls: Arc<crate::uar::runtime::thread::control::AgentToolContext>,
    pub(crate) models: RunModelBindings,
    pub(crate) skills: Arc<RunSkillBindings>,
    pub(crate) mcp: Arc<McpRegistry>,
    pub(crate) native: Arc<NativeSkillRegistry>,
    pub(crate) sandbox: Option<Arc<crate::sandbox::bindings::SandboxBinding>>,
    pub(crate) harness: crate::config::HarnessConfig,
    pub(crate) working_directory: std::path::PathBuf,
    pub(crate) approvals: crate::uar::runtime::thread::approvals::RootApprovalChannel,
}

/// Executable resources retained by one live root, not recipes for rebuilding
/// clients. The run index holds only a weak reference to this capture.
pub(crate) struct RunDelegationBindings {
    pub(crate) secret_scrubber: super::host::RunSecretScrubber,
    /// The live root used default admission and no request-owned tool or host resources.
    pub(crate) standalone_tool_admission: bool,
    pub(crate) collaboration_binding: Option<super::CollaborationRunBinding>,
    pub(crate) instance_binding: Option<crate::uar::runtime::instance::InstanceEpochBinding>,
    pub(crate) owner: crate::uar::runtime::actor::messages::ActorOwner,
    pub(crate) run_id: String,
    pub(crate) artifact: crate::uar::domain::artifact::AgentArtifact,
    /// Shared across all captures of this root so tree limits cannot be reset
    /// by attaching a second scheduler before the first child is persisted.
    pub(crate) thread_attachment_claimed: std::sync::atomic::AtomicBool,
    /// The root host commits to installing the built-in turn-local factories.
    /// This is not a user/artifact authorization to spawn.
    pub(crate) thread_controls: bool,
    pub(crate) policy: crate::uar::domain::policy::EffectiveRunPolicy,
    pub(crate) presentations: Arc<super::super::presentations::RunPresentationSnapshot>,
    pub(crate) models: RunModelBindings,
    pub(crate) skills: Arc<RunSkillBindings>,
    pub(crate) native: Arc<NativeSkillRegistry>,
    pub(crate) sandbox: Option<Arc<crate::sandbox::bindings::SandboxBinding>>,
    pub(crate) activation:
        Arc<tokio::sync::Mutex<crate::uar::runtime::skills::activation::ActivationContext>>,
    pub(crate) harness: crate::config::HarnessConfig,
    pub(crate) working_directory: std::path::PathBuf,
    pub(crate) approvals: crate::uar::runtime::thread::approvals::RootApprovalChannel,
    pub(crate) cancellation: tokio_util::sync::CancellationToken,
    pub(crate) run_scoped_mcp: Option<crate::mcp::runtime::McpRuntimeManager>,
    pub(crate) run_mcp_grants: Option<crate::mcp::runtime::RunMcpGrantControl>,
    pub(crate) service_binding:
        Option<crate::uar::service_instance::EffectiveServiceBinding>,
}

impl std::fmt::Debug for RunDelegationBindings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunDelegationBindings")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

/// Only the root kernel owns this lease. Borrowers retaining resource Arcs
/// cannot keep the delegation lifetime open after root completion or unwind.
pub(crate) struct RunDelegationLifetime(pub(crate) Option<Arc<RunDelegationBindings>>);

impl RunDelegationLifetime {
    /// Cancel borrowers and await the run-scoped MCP owner's acknowledged
    /// close. The retained producer calls this after its kernel future settles;
    /// a dropped reply can therefore never turn cleanup into a detached task.
    pub(crate) async fn release(mut self) -> anyhow::Result<()> {
        let Some(bindings) = self.0.take() else {
            return Ok(());
        };
        bindings.cancellation.cancel();
        if let Some(runtime) = bindings.run_scoped_mcp.clone() {
            runtime.shutdown().await?;
        }
        Ok(())
    }
}

impl Drop for RunDelegationLifetime {
    fn drop(&mut self) {
        // This is only the synchronous cancellation request for an unwind path.
        // The owned producer performs the awaited release above and records any
        // incomplete MCP closure in its terminal cleanup result.
        if let Some(bindings) = &self.0 {
            bindings.cancellation.cancel();
        }
    }
}

/// Matching, catalog rendering, and activation share this one captured index.
pub(crate) struct RunSkillBindings {
    pub(crate) registry: Arc<RwLock<SkillRegistry>>,
    pub(crate) matching: Option<SkillMatchingSnapshot>,
}

impl RunSkillBindings {
    pub(crate) async fn capture(
        legacy_registry: &Arc<RwLock<SkillRegistry>>,
        service: Option<&SkillService>,
    ) -> anyhow::Result<Self> {
        Ok(match service {
            Some(service) => {
                let matching = service.matching_snapshot().await?;
                Self {
                    registry: Arc::clone(&matching.registry),
                    matching: Some(matching),
                }
            }
            None => Self {
                registry: Arc::new(RwLock::new(legacy_registry.read().await.clone())),
                matching: None,
            },
        })
    }
}

#[derive(Clone)]
struct BoundModel {
    routing: RoutingDestination,
    protocol: String,
    host_provider_kind: Option<String>,
    model: String,
    pricing_model: String,
    grant: CredentialGrant,
    driver: Arc<dyn LlmDriver>,
    endpoint_profile: Option<crate::llm::EndpointRequestProfile>,
    /// Nonserializable host decision proving this client was admitted before
    /// construction. Descendants select this binding but never resolve again.
    credential: CredentialSourceDecision,
}

impl BoundModel {
    fn capture(
        model: String,
        routing: RoutingDestination,
        protocol: String,
        host_provider_kind: Option<String>,
        driver: Arc<dyn LlmDriver>,
        credential: CredentialSourceDecision,
    ) -> Self {
        let (provider, _) = crate::llm::registry::split_model_string_pub(&model);
        Self {
            routing,
            protocol,
            host_provider_kind,
            pricing_model: model.clone(),
            model,
            driver,
            endpoint_profile: None,
            grant: CredentialGrant {
                target: CredentialTarget::Provider(provider),
                binding_id: uuid::Uuid::new_v4().to_string(),
            },
            credential,
        }
    }
}

pub(crate) struct RoutingClassifier {
    request: crate::llm::LlmRequest,
    driver: Arc<dyn LlmDriver>,
    budget: crate::uar::runtime::cost_budget::ModelCallBudget,
    revision: String,
    fingerprint: String,
    result: tokio::sync::OnceCell<Option<crate::llm::task_classifier::TaskClass>>,
}

impl RoutingClassifier {
    pub(crate) fn new(request: crate::llm::LlmRequest, driver: Arc<dyn LlmDriver>,
        budget: crate::uar::runtime::cost_budget::ModelCallBudget, revision: String, fingerprint: String) -> Self {
        Self { request, driver, budget, revision, fingerprint, result: Default::default() }
    }

    pub(crate) fn project_input(&mut self, scrubber: &super::host::RunSecretScrubber) -> anyhow::Result<()> {
        for message in &mut self.request.messages {
            scrubber.project_canonical_message_json(message)?;
        }
        Ok(())
    }

    pub(crate) async fn classify(&self) -> Option<crate::llm::task_classifier::TaskClass> {
        use futures::StreamExt;
        *self.result.get_or_init(|| async {
            let mut stream = self.driver.stream(self.request.clone()).await.ok()?;
            let mut answer = String::new();
            let mut valid = true;
            let mut complete = false;
            while let Some(event) = stream.next().await {
                use crate::normalized::NormalizedEvent as Event;
                match event {
                    Ok(Event::MessageDelta { text }) if !complete && answer.len().saturating_add(text.len()) <= 256 => answer.push_str(&text),
                    Ok(Event::StreamStart { .. } | Event::Usage { .. } | Event::ThinkingDelta { .. } | Event::ReasoningDelta { .. }) => {}
                    Ok(Event::Custom { source, event_name, .. }) if (source == "uar.request" && event_name == "budget_receipt")
                        || crate::llm::liter_driver::is_served_model_event(&source, &event_name) => {}
                    Ok(Event::Done) if !complete => complete = true,
                    _ => valid = false,
                }
            }
            let class = (complete && valid).then(|| crate::llm::task_classifier::parse_classification(&answer)).flatten();
            if let Some(class) = class {
                self.budget.remember_classification(class, &self.revision, &self.fingerprint);
            }
            tracing::info!(revision = %self.revision, connection_fingerprint = %self.fingerprint, ?class, "Governed task classification");
            class
        }).await
    }
}

#[derive(Clone)]
pub(crate) struct InitialRootRanking {
    pub(crate) registry: Arc<crate::llm::ProviderRegistry>,
    pub(crate) requirements: crate::llm::router::RouteRequirements,
    pub(crate) preferred: String,
    pub(crate) class: Option<crate::llm::task_classifier::TaskClass>,
    pub(crate) fixture: Option<crate::llm::task_classifier::FixtureBenchmark>,
    pub(crate) requested_output_cap: Option<u32>,
    pub(crate) fallback_order: Vec<String>,
    pub(crate) chosen: Arc<std::sync::OnceLock<String>>,
    pub(crate) graph_choice: Arc<tokio::sync::Mutex<()>>,
    pub(crate) connections: BTreeMap<String, (LlmConfig, CredentialSourceDecision)>,
}

impl InitialRootRanking {
    pub(crate) async fn choose(&self, eligible: &BTreeSet<String>, class: Option<crate::llm::task_classifier::TaskClass>) -> Option<String> {
        let class = class.or(self.class);
        let scores = self.fixture.as_ref().zip(class.and_then(|class| class.benchmark_dimension())).map(|(fixture, dimension)|
            eligible.iter().filter_map(|model| {
                let (config, decision) = self.connections.get(model)?;
                Some((model.clone(), fixture.score_for(&RoutingDestination::captured(config, decision), dimension)?))
            }).collect::<BTreeMap<_, _>>());
        let model = crate::llm::ModelRouter::new(Arc::clone(&self.registry)).route_within(
            &self.requirements, &self.preferred, eligible, class, scores.as_ref(),
        ).await?;
        let (config, decision) = self.connections.get(&model)?;
        let destination = RoutingDestination::captured(config, decision);
        let fixture = self.fixture.as_ref().filter(|_| scores.as_ref().is_some_and(|scores| scores.len() == eligible.len()));
        tracing::info!(selected = %model, connection_fingerprint = %destination.connection_fingerprint, ?class,
            benchmark_revision = fixture.map(|fixture| fixture.revision.as_str()),
            benchmark_source_sha256 = fixture.map(|_| crate::llm::task_classifier::FIXTURE_BENCHMARK_SOURCE_SHA256),
            "Selected authorized destination after complete first-request admission");
        Some(model)
    }
}

#[derive(Clone)]
pub(crate) struct RunModelBindings {
    pub(crate) classifier: Option<Arc<RoutingClassifier>>,
    pub(crate) preparations: Option<Arc<crate::llm::DestinationRequestPreparations>>,
    pub(crate) initial_ranking: Option<Arc<InitialRootRanking>>,
    root_alternatives: BTreeMap<String, BoundModel>,
    primary_role: ModeledAttemptRole,
    config: LlmConfig,
    primary: BoundModel,
    fallbacks: Vec<BoundModel>,
    /// All still-granted clients, including providers not selected for this
    /// turn. Descendants may select them only while the policy retains the grant.
    catalog: Vec<BoundModel>,
    failover: FailoverConfig,
    health: Option<Arc<ProviderHealthMonitor>>,
    budget: crate::uar::runtime::cost_budget::ModelCallBudget,
}

impl RunModelBindings {
    /// The orchestrator owns retry admission. A governed transport must submit
    /// at most once per reservation, preserving the outer retry policy.
    pub(crate) fn transport_config<'a>(
        config: &'a LlmConfig, budget: &crate::uar::runtime::cost_budget::ModelCallBudget,
    ) -> std::borrow::Cow<'a, LlmConfig> {
        if budget.has_modeled_limit() {
            let mut transport = config.clone();
            transport.max_retries = 0;
            std::borrow::Cow::Owned(transport)
        } else {
            std::borrow::Cow::Borrowed(config)
        }
    }

    /// Capture at the root host after policy, routing, and credentials resolve.
    /// Child execution must reuse an authorized subset, never call this method.
    ///
    /// # Errors
    /// Returns the primary client's construction failure. Unavailable fallback
    /// clients retain the existing skip-and-report behavior.
    pub(crate) async fn capture(
        config: LlmConfig,
        supplied_primary: Option<Arc<dyn LlmDriver>>,
        primary_decision: CredentialSourceDecision,
        fallback_bindings: std::collections::BTreeMap<
            String,
            (LlmConfig, CredentialSourceDecision),
        >,
        failover: FailoverConfig,
        health: Option<Arc<ProviderHealthMonitor>>,
        budget: crate::uar::runtime::cost_budget::ModelCallBudget,
        run_credentials: Option<&super::host::RunCredentials>,
        endpoint_profiles: std::collections::BTreeMap<String, crate::llm::EndpointRequestProfile>,
        pricing_models: std::collections::BTreeMap<String, String>,
        secret_scrubber: &mut super::host::RunSecretScrubber,
    ) -> anyhow::Result<Self> {
        budget.admit()?;
        let mut config = apply_credential_decision(config, &primary_decision)?;
        let settings_only = !endpoint_profiles.is_empty();
        let selected_profile = if settings_only {
            let selected = if config.resolved_model_id.is_some() {
                endpoint_profiles.get(&config.qualified_model_name())
            } else {
                endpoint_profiles.values().find(|profile| {
                    config.resolved_provider_id.as_deref() == Some(profile.provider_id.as_str())
                        && (config.model == profile.wire_model
                            || config.model == profile.qualified_model)
                })
            }
            .filter(|profile| {
                config.resolved_provider_id.as_deref() == Some(profile.provider_id.as_str())
            })
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("TEAM_ROUTE_PROFILE_MISMATCH"))?;
            let (_, model_id) =
                crate::llm::registry::split_model_string_pub(&selected.qualified_model);
            config.set_qualified_model(&selected.provider_id, &model_id);
            config.reasoning_effort = None;
            config.thinking_budget = None;
            Some(selected)
        } else { None };
        let transport = Self::transport_config(&config, &budget);
        let primary = match supplied_primary {
            Some(_) if budget.has_modeled_limit() => return Err(crate::uar::runtime::cost_budget::BudgetFailureOrigin::ModeledUnavailable.into()),
            Some(_) if settings_only => anyhow::bail!("TEAM_ROUTE_PROFILE_MISMATCH"),
            Some(driver) => driver,
            None => match &selected_profile {
                Some(profile) => {
                    let mut client_config = crate::config::build_client_config(&transport);
                    crate::llm::orchestrator::capture_client_config(&mut client_config, secret_scrubber);
                    Arc::new(crate::llm::LiterLlmDriver::from_endpoint_profile(
                        client_config, config.parallel_tool_calls, profile.clone(),
                    ).map_err(|_| anyhow::anyhow!("TEAM_PROFILE_UNSUPPORTED"))?) as Arc<dyn LlmDriver>
                }
                None => crate::llm::orchestrator::build_driver_captured(&transport, secret_scrubber)?,
            },
        };
        let primary_model = config.qualified_model_name();
        let routing = RoutingDestination::captured(&config, &primary_decision);
        let mut primary = BoundModel::capture(primary_model.clone(), routing, config.protocol.clone(),
            config.host_provider_kind.clone(), primary, primary_decision);
        primary.endpoint_profile = selected_profile;
        if let Some(pricing_model) = &config.catalog_pricing_model {
            primary.pricing_model.clone_from(pricing_model);
        }
        let mut fallbacks = Vec::new();
        if failover.enabled {
            for fallback in &failover.fallback_models {
                if fallback.model == primary_model {
                    continue;
                }
                let (provider, model_id) =
                    crate::llm::registry::split_model_string_pub(&fallback.model);
                if run_credentials.is_none()
                    && let Some(health) = &health
                    && !health.is_available(&provider).await
                {
                    tracing::info!(model = %fallback.model, %provider,
                        "Skipping fallback provider in cooldown while capturing run bindings");
                    continue;
                }
                let fallback_profile = if settings_only {
                    Some(endpoint_profiles.get(&fallback.model).cloned()
                        .ok_or_else(|| anyhow::anyhow!("TEAM_PROFILE_UNSUPPORTED"))?)
                } else { None };
                let (mut fallback_config, fallback_decision) = fallback_bindings
                    .get(&fallback.model)
                    .ok_or_else(|| anyhow::anyhow!("Fallback model lacks credential decision"))?
                    .clone();
                if budget.has_modeled_limit() {
                    fallback_config.max_retries = 0;
                }
                let fallback_pricing_model = fallback_config.catalog_pricing_model.clone();
                let routing = RoutingDestination::captured(&fallback_config, &fallback_decision);
                let protocol = fallback_config.protocol.clone();
                let host_provider_kind = fallback_config.host_provider_kind.clone();
                let driver = match (&fallback_profile, run_credentials) {
                    (Some(profile), _) => {
                        let mut fallback_config = fallback_config;
                        fallback_config.resolved_provider_id = Some(profile.provider_id.clone());
                        fallback_config.resolved_model_id = Some(model_id);
                        let fallback_config =
                            apply_credential_decision(fallback_config, &fallback_decision)?;
                        let mut client_config = crate::config::build_client_config(&fallback_config);
                        crate::llm::orchestrator::capture_client_config(&mut client_config, secret_scrubber);
                        crate::llm::LiterLlmDriver::from_endpoint_profile(
                            client_config, fallback_config.parallel_tool_calls, profile.clone(),
                        ).map(|driver| Arc::new(driver) as Arc<dyn LlmDriver>)
                            .map_err(|_| anyhow::anyhow!("TEAM_PROFILE_UNSUPPORTED"))
                    }
                    (None, Some(_)) => {
                        let fallback_config =
                            apply_credential_decision(fallback_config, &fallback_decision)?;
                        crate::llm::orchestrator::build_driver_captured(
                            &fallback_config,
                            secret_scrubber,
                        )
                    }
                    (None, None) => {
                        let fallback_config =
                            apply_credential_decision(fallback_config, &fallback_decision)?;
                        crate::llm::orchestrator::build_driver_captured(&fallback_config, secret_scrubber)
                    },
                };
                match driver {
                    Ok(driver) => {
                        let mut bound = BoundModel::capture(
                            fallback.model.clone(),
                            routing,
                            protocol,
                            host_provider_kind,
                            driver,
                            fallback_decision,
                        );
                        bound.endpoint_profile = fallback_profile;
                        if let Some(pricing_model) = &fallback_pricing_model {
                            bound.pricing_model.clone_from(pricing_model);
                        }
                        if let Some(pricing_model) = pricing_models.get(&fallback.model) {
                            bound.pricing_model.clone_from(pricing_model);
                        }
                        fallbacks.push(bound)
                    }
                    Err(error) if run_credentials.is_some() || settings_only => return Err(error),
                    Err(_) => tracing::warn!(model = %fallback.model,
                        "Failed to capture fallback driver; continuing with remaining candidates"),
                }
            }
        }
        let catalog = std::iter::once(&primary)
            .chain(fallbacks.iter())
            .cloned()
            .collect();
        Ok(Self {
            primary_role: ModeledAttemptRole::Root,
            preparations: None,
            initial_ranking: None,
            classifier: None,
            root_alternatives: BTreeMap::new(),
            config,
            primary,
            fallbacks,
            catalog,
            failover,
            health,
            budget,
        })
    }

    pub(crate) fn primary(&self) -> Arc<dyn LlmDriver> {
        self.budget.bind_destination(
            self.primary.pricing_model.clone(), self.primary.routing.clone(), Some(self.primary_role),
            Arc::clone(&self.primary.driver),
        )
    }

    pub(crate) fn primary_model(&self) -> &str {
        &self.primary.model
    }

    pub(crate) fn primary_routing(&self) -> &RoutingDestination {
        &self.primary.routing
    }

    pub(crate) fn routing(&self, model: &str) -> Option<&RoutingDestination> {
        self.run_connection(model).map(|binding| &binding.routing)
    }

    fn run_connection(&self, model: &str) -> Option<&BoundModel> {
        if self.initial_ranking.as_ref().is_some_and(|ranking| ranking.connections.contains_key(model)) {
            return self.root_alternatives.get(model);
        }
        self.root_alternatives.get(model).or_else(|| {
            std::iter::once(&self.primary)
                .chain(&self.fallbacks)
                .find(|binding| binding.model == model)
        }).or_else(|| self.catalog.iter().find(|binding| binding.model == model))
    }

    pub(crate) fn install_initial_ranking(&mut self, ranking: InitialRootRanking, scrubber: &mut super::host::RunSecretScrubber) {
        for (model, (config, decision)) in &ranking.connections {
            let expected = RoutingDestination::captured(config, decision);
            if let Some(binding) = self.catalog.iter().find(|binding| binding.routing == expected) {
                self.root_alternatives.insert(model.clone(), binding.clone());
                continue;
            }
            let transport = Self::transport_config(config, &self.budget);
            let Ok(driver) = crate::llm::orchestrator::build_driver_captured(&transport, scrubber) else { continue };
            let mut binding = BoundModel::capture(model.clone(), expected,
                config.protocol.clone(), config.host_provider_kind.clone(), driver, decision.clone());
            if let Some(price) = &config.catalog_pricing_model { binding.pricing_model.clone_from(price); }
            self.root_alternatives.insert(model.clone(), binding);
        }
        self.initial_ranking = Some(Arc::new(ranking));
    }

    pub(crate) fn initial_driver(&self, model: &str) -> Option<Arc<dyn LlmDriver>> {
        let binding = self.run_connection(model)?;
        Some(self.budget.bind_destination(binding.pricing_model.clone(), binding.routing.clone(),
            Some(self.primary_role), Arc::clone(&binding.driver)))
    }

    /// A claim check shares the answer's captured endpoint and budget. It has no grant
    /// to consume a modeled root, retry, or summary reservation.
    pub(crate) fn claim_driver(&self, selected: &str) -> Option<Arc<dyn LlmDriver>> {
        let binding = self.run_connection(selected)?;
        Some(self.budget.bind_destination(binding.pricing_model.clone(), binding.routing.clone(),
            None, Arc::clone(&binding.driver)))
    }

    pub(crate) fn verify_final_wire(&self, model: &str, request: &crate::llm::LlmRequest) -> anyhow::Result<()> {
        let binding = self.run_connection(model)
            .ok_or(crate::llm::router::DestinationAdmissionError::OutsideCapturedScope)?;
        binding.driver.prepared_final_wire_budget(request)?;
        Ok(())
    }

    pub(crate) fn has_bounded_image_binding(&self, model: &str) -> bool {
        self.budget.has_durable_accounting() && self.preparations.as_ref()
            .and_then(|profiles| profiles.budget_contract(model))
            .and_then(|contract| contract.bounded_image_wire_model()).is_some()
    }

    pub(crate) fn verify_bounded_image(&self, model: &str, request: &mut crate::llm::LlmRequest) -> anyhow::Result<()> {
        use crate::llm::router::DestinationAdmissionError::UnprovenImageBoundForFiniteAccounting as Refusal;

        let mut captured = self.preparations.as_ref()
            .and_then(|profiles| profiles.budget_contract(model))
            .filter(|contract| contract.bounded_image_wire_model().is_some())
            .filter(|_| self.budget.has_durable_accounting())
            .cloned().ok_or(Refusal)?;
        let supplied = request.budget_contract.as_mut().ok_or(Refusal)?;
        if let Some(cap) = request.output_token_cap {
            captured.limits.output_tokens = captured.limits.output_tokens.min(i64::from(cap));
            supplied.limits.output_tokens = supplied.limits.output_tokens.min(i64::from(cap));
        }
        anyhow::ensure!(*supplied == captured, Refusal);
        self.verify_final_wire(model, request).map_err(|error| {
            if error.is::<crate::llm::liter_driver::FinalWireOverflow>() { error } else { Refusal.into() }
        })
    }

    /// Auxiliary roles can select only an exact captured model identity.
    pub(crate) fn auxiliary_model(&self, requested: &str) -> anyhow::Result<String> {
        let qualified = if requested.contains('/') { requested.to_owned() } else {
            let (provider, _) = crate::llm::registry::split_model_string_pub(&self.primary.model);
            format!("{provider}/{requested}")
        };
        anyhow::ensure!(self.catalog.iter().any(|binding| binding.model == qualified),
            "auxiliary_model_not_captured");
        Ok(qualified)
    }

    pub(crate) fn auxiliary(&self, requested: &str, role: Option<ModeledAttemptRole>) -> anyhow::Result<Arc<dyn LlmDriver>> {
        let model = self.auxiliary_model(requested)?;
        let binding = self.catalog.iter().find(|binding| binding.model == model)
            .ok_or_else(|| anyhow::anyhow!("auxiliary_model_not_captured"))?;
        Ok(self.budget.bind_destination(binding.pricing_model.clone(), binding.routing.clone(), role, Arc::clone(&binding.driver)))
    }

    pub(crate) async fn check_prepared(&self, model: &str, request: &crate::llm::LlmRequest) -> anyhow::Result<()> {
        let binding = self.run_connection(model)
            .ok_or(crate::llm::router::DestinationAdmissionError::OutsideCapturedScope)?;
        self.budget.check_prepared_charge(&binding.pricing_model, binding.driver.as_ref(), request).await
    }

    /// Classification is optional and can consume shared allowance. Recheck the
    /// same prepared packets against actual accounting before selecting one.
    pub(crate) async fn choose_prepared(
        &self, mut packets: BTreeMap<String, crate::llm::LlmRequest>, mut refusal: Option<anyhow::Error>,
    ) -> anyhow::Result<(String, crate::llm::LlmRequest)> {
        let class = if !packets.is_empty() && let Some(classifier) = &self.classifier {
            classifier.classify().await
        } else { None };
        let mut eligible = BTreeSet::new();
        for (model, packet) in &packets {
            let Some(destination) = self.routing(model) else { continue };
            let fit = async {
                self.budget.check_modeled(destination, self.primary_role)?;
                self.check_prepared(model, packet).await
            }.await;
            match fit {
                Ok(()) => { eligible.insert(model.clone()); }
                Err(error) => { refusal = Some(error); }
            }
        }
        let model = if let Some(ranking) = &self.initial_ranking {
            if let Some(chosen) = ranking.chosen.get() {
                eligible.get(chosen).cloned()
            } else { ranking.choose(&eligible, class).await }
        } else { eligible.get(self.primary_model()).cloned() }
            .ok_or_else(|| refusal.unwrap_or_else(|| anyhow::anyhow!("No authorized destination fits the complete prepared request")))?;
        let packet = packets.remove(&model).ok_or(crate::llm::router::DestinationAdmissionError::OutsideCapturedScope)?;
        Ok((model, packet))
    }

    pub(crate) fn record_root_selection(&self, model: &str) {
        if let Some(ranking) = &self.initial_ranking {
            let _ = ranking.chosen.set(model.to_owned());
        }
    }

    pub(crate) fn config(&self) -> &LlmConfig {
        &self.config
    }

    pub(crate) fn budget(&self) -> &crate::uar::runtime::cost_budget::ModelCallBudget {
        &self.budget
    }

    /// Describe only the concrete clients captured for this run. This is
    /// destination authority, not a credential grant or routing query.
    pub(crate) fn destination_scope(
        &self,
        exact_target: bool,
    ) -> crate::llm::router::DestinationScope {
        if exact_target {
            crate::llm::router::DestinationScope::Exact {
                primary: self.primary.model.clone(),
            }
        } else {
            crate::llm::router::DestinationScope::PrimaryWithFallbacks {
                primary: self.primary.model.clone(),
                fallbacks: self
                    .fallbacks
                    .iter()
                    .map(|binding| binding.model.clone())
                    .chain(self.root_alternatives.keys().cloned())
                    .collect(),
            }
        }
    }

    /// Return only captured destinations whose constructed driver explicitly
    /// supports the ordinary admitted inline-image adapter path. This is not
    /// a model-name or registry capability lookup.
    pub(crate) fn admitted_inline_image_destinations(
        &self,
    ) -> std::collections::BTreeSet<String> {
        std::iter::once(&self.primary)
            .chain(self.fallbacks.iter())
            .chain(self.root_alternatives.values())
            .filter(|binding| binding.driver.supports_admitted_inline_images())
            .map(|binding| binding.model.clone())
            .collect()
    }

    /// Return only captured request-local destinations whose explicit host
    /// credential decision can support a final plaintext send without catalog
    /// metadata. This is destination authority, not a capability declaration.
    pub(crate) fn admitted_run_local_plaintext_destinations(
        &self,
    ) -> std::collections::BTreeSet<String> {
        std::iter::once(&self.primary)
            .chain(self.fallbacks.iter())
            .chain(self.root_alternatives.values())
            .filter(|binding| binding.credential.source() == CredentialSource::ExplicitRequest)
            .map(|binding| binding.model.clone())
            .collect()
    }

    /// Qualified models of the captured failover destinations, in dispatch order.
    pub(crate) fn fallback_models(&self) -> Vec<String> {
        self.fallbacks
            .iter()
            .map(|binding| binding.model.clone())
            .collect()
    }

    /// Opaque grants for root policy capture; no keys or connection recipes.
    pub(crate) fn credential_grants(&self) -> std::collections::BTreeSet<CredentialGrant> {
        self.catalog
            .iter()
            .map(|binding| binding.grant.clone())
            .collect()
    }

    /// Keep all economic scopes rooted in the inherited budget while attributing
    /// observed work to the verified persisted child turn.
    pub(crate) fn bind_child(&mut self, run_id: &str, cancellation: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
        self.budget.bind_child(run_id, cancellation)
    }

    /// Select a child's route only from exact inherited credential bindings.
    /// Rebinding preserves the client and narrows its shared-root budget. Raw
    /// captured clients are wrapped only when used, never doubly charged.
    /// It never invokes a provider constructor or a credential resolver.
    pub(crate) fn for_policy(&self, policy: &ThreadPolicy) -> anyhow::Result<Self> {
        let budget = self.budget.narrowed(&policy.permissions().budgets)?;
        let grants = self.credential_grants();
        if policy.permissions().credentials.iter().any(|grant| {
            matches!(grant.target, CredentialTarget::Provider(_)) && !grants.contains(grant)
        }) {
            anyhow::bail!("Child provider grant is not present in the inherited model catalog");
        }
        let route = policy
            .effective()
            .model
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Child model route is missing"))?;
        let bind = |provider: &str, model: &str| -> anyhow::Result<BoundModel> {
            let qualified = format!("{provider}/{model}");
            let eligible = |binding: &&BoundModel| {
                binding.grant.target == CredentialTarget::Provider(provider.to_string())
                    && policy.permissions().credentials.contains(&binding.grant)
            };
            let bindings = || self.catalog.iter();
            let binding = bindings()
                .filter(eligible)
                .find(|binding| binding.model == qualified)
                .or_else(|| bindings().find(eligible))
                .ok_or_else(|| {
                    anyhow::anyhow!("Child model has no inherited credential binding")
                })?;
            let routing = if binding.model == qualified {
                binding.routing.clone()
            } else {
                let mut config = crate::config::LlmConfig::default();
                config.protocol.clone_from(&binding.protocol);
                config.host_provider_kind.clone_from(&binding.host_provider_kind);
                config.set_qualified_model(provider, model);
                RoutingDestination::captured(&config, &binding.credential)
            };
            Ok(BoundModel {
                routing,
                protocol: binding.protocol.clone(),
                host_provider_kind: binding.host_provider_kind.clone(),
                pricing_model: if binding.model == qualified {
                    binding.pricing_model.clone()
                } else {
                    qualified.clone()
                },
                driver: if binding.model == qualified {
                    Arc::clone(&binding.driver)
                } else {
                    binding.driver.with_bound_model(&qualified)?
                },
                model: qualified,
                grant: binding.grant.clone(),
                endpoint_profile: binding.endpoint_profile.clone(),
                credential: binding.credential.clone(),
            })
        };
        let primary = bind(&route.provider_id, &route.model_id)?;
        let mut fallbacks = Vec::new();
        if self.failover.enabled {
            for fallback in &policy.artifact().policy.provider.fallbacks {
                let binding = bind(&fallback.provider, &fallback.model)?;
                if binding.model != primary.model
                    && !fallbacks
                        .iter()
                        .any(|existing: &BoundModel| existing.model == binding.model)
                {
                    fallbacks.push(binding);
                }
            }
        }
        let mut config = self.config.clone();
        config.set_qualified_model(&route.provider_id, &route.model_id);
        // The selected driver already owns its exact connection. These values
        // must not suggest that reconstructing it from a config is permitted.
        config.api_key = None;
        config.api_key_env = None;
        config.base_url = None;
        config.provider_keys.clear();
        let mut failover = self.failover.clone();
        failover.fallback_models.clear();
        let catalog = self
            .catalog
            .iter()
            .filter(|binding| policy.permissions().credentials.contains(&binding.grant))
            .cloned()
            .collect();
        Ok(Self {
            primary_role: ModeledAttemptRole::Child,
            preparations: self.preparations.clone(),
            initial_ranking: None,
            classifier: None,
            root_alternatives: BTreeMap::new(),
            config,
            primary,
            fallbacks,
            catalog,
            failover,
            health: self.health.clone(),
            budget,
        })
    }

    /// Assemble a tool loop over the exact captured clients, with no provider
    /// construction or credential lookup. Live health may revoke availability;
    /// it cannot introduce an uncaptured driver.
    pub(crate) fn orchestrator(
        &self,
        mcp: Arc<McpRegistry>,
        native: Arc<NativeSkillRegistry>,
    ) -> Orchestrator {
        let orchestrator =
            Orchestrator::from_driver(self.config.clone(), mcp, native, self.primary())
                .with_primary_destination(self.primary_model())
                .with_run_model_bindings(self.clone())
                .with_failovers(
                    self.fallbacks
                        .iter()
                        .map(|binding| {
                            (
                                binding.model.clone(),
                                self.budget.bind_destination(
                                    binding.pricing_model.clone(), binding.routing.clone(), Some(self.primary_role),
                                    Arc::clone(&binding.driver),
                                ),
                            )
                        })
                        .collect(),
                    self.failover.clone(),
                );
        let profiles = std::iter::once(&self.primary).chain(self.fallbacks.iter())
            .filter_map(|binding| binding.endpoint_profile.clone())
            .map(|profile| (profile.qualified_model.clone(), profile)).collect();
        let orchestrator = orchestrator.with_endpoint_settings_profiles(profiles);
        match &self.health {
            Some(health) => orchestrator.with_health_monitor(Arc::clone(health)),
            None => orchestrator,
        }
    }
}
