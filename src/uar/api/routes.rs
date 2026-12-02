use crate::uar::security::credential_capture::AuthenticatedCredentialCapture;
use crate::uar::{
    api::sse::{build_agui_replay_snapshot, build_sse_response},
    domain::artifact::AgentArtifact,
    runtime::{
        checkpoint::Checkpoint,
        manager::{RunManager, StreamEvent},
    },
    security::{claims::UserContext, sidecar_guard::HostAuthenticated},
    rag::authority::KnowledgeBlocked,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio_stream::StreamExt;

#[derive(Debug, Clone)]
pub struct RunApiState {
    pub manager: Arc<RunManager>,
    pub collaboration_catalog:
        Arc<crate::uar::compiler::collaboration::CollaborationCatalogService>,
    pub service_instance: Arc<crate::uar::service_instance::ServiceInstanceAuthority>,
}

#[derive(Clone)]
struct RunManagerState(Arc<RunManager>);

impl axum::extract::FromRef<Arc<RunApiState>> for RunManagerState {
    fn from_ref(state: &Arc<RunApiState>) -> Self {
        Self(Arc::clone(&state.manager))
    }
}

pub fn build_router() -> Router<Arc<RunApiState>> {
    Router::new()
        .route("/runs", get(list_runs).post(create_run))
        .route(
            "/chat-turns/{client_turn_id}",
            get(super::chat_turns::lookup),
        )
        .route("/runs/{id}", get(read_run))
        .route("/runs/{id}/stream", get(stream_run))
        .route("/runs/{id}/events", get(super::run_events::snapshot))
        .route(
            "/runs/{run_id}/tool-approval",
            get(api_approval_records).post(api_tool_approval),
        )
        .route(
            "/runs/{run_id}/tool-approval/pending",
            get(api_pending_tool_approval),
        )
        .route(
            "/runs/{run_id}/tool-admission-evidence",
            get(api_tool_admission_evidence),
        )
        .route("/runs/{run_id}/cancel", post(api_cancel_run))
        .route(
            "/runs/{run_id}/mcp-grants/{server}/revoke",
            post(api_revoke_run_mcp_grant),
        )
        .route(
            "/sessions/{session_id}/cancel",
            post(api_cancel_session_run),
        )
        .route("/runs/{run_id}/checkpoints", get(list_checkpoints))
        .route("/runs/{run_id}/resume", post(resume_run))
        .route(
            "/runs/{run_id}/resume/{checkpoint_id}",
            post(resume_run_from_checkpoint),
        )
        .route("/resolve-model", get(resolve_model))
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CreateRunRequest {
    #[serde(default)]
    pub(crate) response_format: Option<crate::llm::response_format::ResponseFormat>,
    /// Constructed by authenticated protocol adapters, never from raw JSON.
    #[serde(skip)]
    pub(crate) client_tools: Option<crate::uar::runtime::turn::client_tools::ClientToolInput>,
    #[serde(default)]
    pub(crate) artifact: Option<AgentArtifact>,
    #[serde(default)]
    pub(crate) agent_id: Option<String>,
    #[serde(default)]
    pub(crate) deployment_binding_id: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) service_placement: Option<crate::uar::service_instance::ServicePlacementExpectation>,
    pub(crate) input: String,
    pub(crate) session_id: Option<String>,
    #[serde(default)]
    pub(crate) run_credentials: Option<Vec<crate::uar::runtime::turn::host::RunCredentialInput>>,
    #[serde(default)]
    pub(crate) mcp_servers: Option<Vec<crate::uar::runtime::turn::host::RunMcpServerInput>>,
    #[serde(default)]
    pub(crate) tool_admission: Option<crate::uar::runtime::tool_admission::RunToolAdmissionInput>,
    #[serde(default)]
    pub(crate) working_directory: Option<std::path::PathBuf>,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) history: Option<crate::uar::runtime::turn::host::HostHistoryInput>,
    #[serde(default)]
    pub(crate) skill_attachments: Vec<String>,
    /// Host-trusted run instructions. Set only by the AG-UI adapter after it
    /// has verified a registered host; never read from request JSON.
    #[serde(skip)]
    pub(crate) host_instructions: Vec<String>,
    #[serde(flatten)]
    pub(crate) presentation_negotiation:
        crate::uar::a2ui::presentation_selection::PresentationNegotiation,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct CreateRunResponse {
    pub(crate) run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effective_target: Option<super::targets::TargetReceipt>,
    pub(crate) stream_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effective_service_binding:
        Option<crate::uar::service_instance::EffectiveServiceBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) activation_failures: Vec<crate::uar::runtime::skills::activation::ActivationFailure>,
    pub(crate) history: crate::uar::runtime::turn::host::HistorySeedStatus,
    pub(crate) seeded_messages: usize,
}

#[derive(Serialize)]
struct RunInspection {
    run_id: String,
    agent_id: String,
    conversation_id: Option<String>,
    status: crate::uar::domain::runs::RunStatus,
    agent_revision: Option<String>,
    effective_model: Option<serde_json::Value>,
    effective_run_policy: Option<serde_json::Value>,
    presentation_selection: Option<serde_json::Value>,
    host_resources: Option<serde_json::Value>,
    effective_service_binding: Option<serde_json::Value>,
    skill_matching: Option<serde_json::Value>,
    activated_skills: Option<serde_json::Value>,
    skill_activation_receipts: Option<serde_json::Value>,
    context_reduction: Option<serde_json::Value>,
}

impl From<crate::uar::domain::runs::Run> for RunInspection {
    fn from(run: crate::uar::domain::runs::Run) -> Self {
        Self {
            skill_matching: run.context.get("skill_matching").cloned(),
            activated_skills: run.context.get("activated_skills").cloned(),
            skill_activation_receipts: run.context.get("skill_activation_receipts").cloned(),
            context_reduction: run.context.get("context_reduction").cloned(),
            run_id: run.run_id,
            agent_id: run.agent_id,
            conversation_id: run.conversation_id,
            status: run.status,
            agent_revision: run
                .context
                .pointer("/agent_snapshot/revision")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            effective_model: run.context.pointer("/effective_run_policy/model").cloned(),
            effective_run_policy: run.context.get("effective_run_policy").cloned(),
            presentation_selection: run.context.get("presentation_selection").cloned(),
            host_resources: run.context.get("host_resources").cloned(),
            effective_service_binding: run
                .context
                .get("effective_service_binding")
                .filter(|value| !value.is_null())
                .cloned(),
        }
    }
}

async fn list_runs(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
) -> axum::response::Response {
    let mut visible = Vec::new();
    let mut sources = Vec::new();
    let mut lease = None;
    for run in manager.list_runs_for_context(&user).await {
        if manager.authorize_knowledge_batch_item(&user, &run, false, &mut lease).await.is_ok() {
            if RunManager::run_uses_knowledge(&run) { sources.push(run.clone()); }
            visible.push(RunInspection::from(run));
        }
    }
    super::run_events::guard_run_json(Json(visible).into_response(), manager, user, sources, lease)
}

async fn read_run(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
) -> Result<axum::response::Response, super::run_events::PublicRunReadError> {
    let (run, lease) = super::run_events::checked_public_run(&manager, &user, &run_id).await?;
    let sources = lease.is_some().then(|| run.clone()).into_iter().collect();
    Ok(super::run_events::guard_run_json(Json(RunInspection::from(run)).into_response(), manager, user, sources, lease))
}

pub(crate) fn knowledge_blocked() -> RunApiError {
    RunApiError {
        status: StatusCode::FORBIDDEN,
        code: KnowledgeBlocked::CODE,
        message: KnowledgeBlocked.to_string(),
    }
}

#[derive(Debug)]
pub(crate) struct RunApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl RunApiError {
    pub(crate) fn delegated_context(
        status: StatusCode,
        code: &'static str,
        message: String,
    ) -> Self {
        Self {
            status,
            code,
            message,
        }
    }
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl From<crate::uar::runtime::turn::host::HostInputError> for RunApiError {
    fn from(error: crate::uar::runtime::turn::host::HostInputError) -> Self {
        Self {
            status: if error.code == "run_mcp_grant_authentication_required" {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            },
            code: error.code,
            message: error.message.to_string(),
        }
    }
}

impl IntoResponse for RunApiError {
    fn into_response(self) -> axum::response::Response {
        (
            self.status,
            Json(serde_json::json!({ "code": self.code, "error": self.message })),
        )
            .into_response()
    }
}

fn canonical_working_directory(
    requested: Option<std::path::PathBuf>,
) -> Result<Option<std::path::PathBuf>, RunApiError> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if !requested.is_absolute() {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "working_directory_invalid",
            "working_directory must name an absolute non-root directory",
        )
        .into());
    }
    let canonical = std::fs::canonicalize(requested).map_err(|_| {
        RunApiError::from(crate::uar::runtime::turn::host::HostInputError::new(
            "working_directory_invalid",
            "working_directory must name an existing directory",
        ))
    })?;
    if !canonical.is_dir() || canonical.parent().is_none() {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "working_directory_invalid",
            "working_directory must name an absolute non-root directory",
        )
        .into());
    }
    Ok(Some(canonical))
}

pub(crate) async fn attach_host_resources(
    manager: &RunManager,
    user: &UserContext,
    request: &mut crate::uar::runtime::turn::RunExecutionRequest,
    run_credentials: Option<Vec<crate::uar::runtime::turn::host::RunCredentialInput>>,
    mcp_servers: Option<Vec<crate::uar::runtime::turn::host::RunMcpServerInput>>,
    working_directory: Option<std::path::PathBuf>,
    reasoning_effort: Option<String>,
    history: Option<crate::uar::runtime::turn::host::HostHistoryInput>,
) -> Result<(), RunApiError> {
    manager
        .authorize_preferred_skills(user, &request.artifact)
        .await
        .map_err(|error| {
            use crate::uar::security::skill_roles::SkillAdmissionError;
            match error {
                SkillAdmissionError::Forbidden => RunApiError {
                    status: StatusCode::FORBIDDEN,
                    code: "skill_forbidden",
                    message: "the verified principal cannot use a selected skill".to_owned(),
                },
                SkillAdmissionError::Unavailable => RunApiError {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "skill_unavailable",
                    message: "a selected protected skill is unavailable".to_owned(),
                },
            }
        })?;
    if working_directory.is_some() {
        request.working_directory = canonical_working_directory(working_directory)?;
    }
    if let Some(reasoning_effort) = reasoning_effort {
        request.reasoning_effort = Some(match reasoning_effort.as_str() {
            "none" => crate::config::ReasoningEffort::None,
            "low" => crate::config::ReasoningEffort::Low,
            "medium" => crate::config::ReasoningEffort::Medium,
            "high" => crate::config::ReasoningEffort::High,
            "max" => crate::config::ReasoningEffort::Max,
            _ => {
                return Err(crate::uar::runtime::turn::host::HostInputError::new(
                    "reasoning_effort_invalid",
                    "reasoning_effort must be none, low, medium, high, or max",
                )
                .into());
            }
        });
    }
    if let Some(history) = history {
        request.host_history = Some(history.validate(request.session_id.as_deref())?);
    }
    if let Some(credentials) = run_credentials {
        let credentials =
            crate::uar::runtime::turn::host::RunCredentials::from_inputs(credentials)?;
        if !credentials.contains(&request.artifact.policy.provider.default.provider) {
            return Err(crate::uar::runtime::turn::host::HostInputError::new(
                "run_credential_provider_unavailable",
                "agent default provider has no run credential",
            )
            .into());
        }
        if request
            .artifact
            .policy
            .provider
            .fallbacks
            .iter()
            .any(|fallback| !credentials.contains(&fallback.provider))
        {
            return Err(crate::uar::runtime::turn::host::HostInputError::new(
                "run_credential_provider_unavailable",
                "agent fallback provider has no run credential",
            )
            .into());
        }
        request.host_resources_marker.credential_providers =
            credentials.provider_ids().into_iter().collect();
        request.host_secret_scrubber.extend(credentials.scrubber());
        request.run_credentials = Some(credentials);
    }
    if let Some(servers) = mcp_servers {
        let server_names = servers
            .iter()
            .map(|server| server.name.trim().to_owned())
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(value) = request.artifact.extensions.get("mcp_servers")
            && !value.is_null()
        {
            let declared = serde_json::from_value::<crate::uar::compiler::ir::McpServersSection>(
                value.clone(),
            )
            .map_err(|_| {
                RunApiError::from(crate::uar::runtime::turn::host::HostInputError::new(
                    "mcp_server_not_run_scoped",
                    "agent MCP selection is invalid",
                ))
            })?;
            if declared
                .servers
                .iter()
                .any(|server| !server_names.contains(&server.id))
            {
                return Err(crate::uar::runtime::turn::host::HostInputError::new(
                    "mcp_server_not_run_scoped",
                    "agent selects an MCP server outside this run",
                )
                .into());
            }
        }
        let owner = request.verified_owner.clone().ok_or_else(|| RunApiError {
            status: StatusCode::UNAUTHORIZED,
            code: "run_mcp_server_invalid",
            message: "run-scoped MCP requires a verified principal".to_string(),
        })?;
        let cwd = request
            .working_directory
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| {
                RunApiError::from(crate::uar::runtime::turn::host::HostInputError::new(
                    "working_directory_invalid",
                    "working directory is unavailable",
                ))
            })?;
        let (servers, resources) = manager
            .admit_run_mcp_servers(
                servers,
                user,
                owner,
                cwd,
                (!request.host_resources_marker.artifact_inline
                    && request.collaboration_binding.is_none())
                .then_some(&request.artifact),
            )
            .await?;
        request.host_resources_marker.mcp_servers = server_names.into_iter().collect();
        request.host_resources_marker.mcp_grants = servers.grant_markers();
        request.host_secret_scrubber.extend(servers.scrubber());
        request.mcp_resources = Some(resources);
    }
    Ok(())
}

pub(crate) fn require_matching_host_resources(
    marker: &crate::uar::runtime::turn::host::HostResourcesMarker,
    request: &crate::uar::runtime::turn::RunExecutionRequest,
) -> Result<(), RunApiError> {
    if marker.artifact_inline != request.host_resources_marker.artifact_inline {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "run_artifact_required",
            "continuation must reattach the source run artifact",
        )
        .into());
    }
    if marker.credential_providers != request.host_resources_marker.credential_providers {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "run_credential_required",
            "resume must reattach the source run provider credentials",
        )
        .into());
    }
    if marker.mcp_servers != request.host_resources_marker.mcp_servers {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "run_mcp_servers_required",
            "resume must reattach the source run MCP servers",
        )
        .into());
    }
    let renewed = &request.host_resources_marker.mcp_grants;
    if marker.mcp_grants.len() != renewed.len()
        || marker.mcp_grants.iter().any(|source| {
            renewed
                .iter()
                .find(|candidate| candidate.server == source.server)
                .is_none_or(|candidate| !source.accepts_renewal(candidate))
        })
    {
        return Err(crate::uar::runtime::turn::host::HostInputError::new(
            "run_mcp_grant_authentication_required",
            "resume requires a same-owner MCP grant for the original destination and scope",
        )
        .into());
    }
    Ok(())
}

fn inherit_host_context(
    source: &crate::uar::domain::runs::Run,
    request: &mut crate::uar::runtime::turn::RunExecutionRequest,
) {
    let Some(context) = source.context.get("host_context") else {
        return;
    };
    request.working_directory = context
        .get("working_directory")
        .and_then(serde_json::Value::as_str)
        .map(std::path::PathBuf::from);
    request.reasoning_effort = context
        .get("reasoning_effort")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
}

#[derive(Deserialize)]
struct StreamParams {
    last_event_id: Option<u64>,
    stream_mode: Option<String>,
}

async fn create_run(
    State(state): State<Arc<RunApiState>>,
    Extension(user): Extension<UserContext>,
    headers: HeaderMap,
    host_authenticated: Option<Extension<HostAuthenticated>>,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    Json(req): Json<CreateRunRequest>,
) -> Result<Json<CreateRunResponse>, RunApiError> {
    admit_run(
        state,
        user,
        headers,
        host_authenticated.is_some(),
        req,
        None,
        None,
        credential_capture.map(|Extension(capture)| capture),
    )
    .await
    .map(Json)
}

// Keep the concrete admission future's construction out of the full-harness
// handler's poll frame. It shares the caller's cancellation and drop behavior.
#[inline(never)]
pub(crate) fn admit_run(
    state: Arc<RunApiState>,
    user: UserContext,
    headers: HeaderMap,
    host_authenticated: bool,
    req: CreateRunRequest,
    reserved_run_id: Option<String>,
    delegated_host_context: Option<Arc<super::full_harness::host_context::DelegatedHostContext>>,
    credential_capture: Option<AuthenticatedCredentialCapture>,
) -> futures::future::BoxFuture<'static, Result<CreateRunResponse, RunApiError>> {
    Box::pin(admit_run_inner(
        state,
        user,
        headers,
        host_authenticated,
        req,
        reserved_run_id,
        delegated_host_context,
        credential_capture,
        None,
    ))
}

/// Capture the resolved native artifact in the immutable wire reservation before dispatch.
pub(crate) async fn admit_agui_run(
    state: Arc<RunApiState>,
    user: UserContext,
    headers: HeaderMap,
    host_authenticated: bool,
    req: CreateRunRequest,
    row: &mut crate::uar::persistence::agui_runs::AguiRunBinding,
    previous: Option<&crate::uar::persistence::agui_runs::AguiRunBinding>,
    credential_capture: Option<AuthenticatedCredentialCapture>,
) -> Result<CreateRunResponse, RunApiError> {
    let run_id = row.native_run_id.clone();
    admit_run_inner(state, user, headers, host_authenticated, req, Some(run_id),
        None, credential_capture, Some((row, previous))).await
}

async fn admit_run_inner(
    state: Arc<RunApiState>,
    user: UserContext,
    headers: HeaderMap,
    host_authenticated: bool,
    req: CreateRunRequest,
    reserved_run_id: Option<String>,
    delegated_host_context: Option<Arc<super::full_harness::host_context::DelegatedHostContext>>,
    credential_capture: Option<AuthenticatedCredentialCapture>,
    agui_reservation: Option<(&mut crate::uar::persistence::agui_runs::AguiRunBinding,
        Option<&crate::uar::persistence::agui_runs::AguiRunBinding>)>,
) -> Result<CreateRunResponse, RunApiError> {
    let CreateRunRequest {
        response_format,
        client_tools,
        artifact,
        agent_id,
        deployment_binding_id,
        model,
        service_placement,
        input,
        session_id,
        run_credentials,
        mcp_servers,
        tool_admission,
        working_directory,
        reasoning_effort,
        history,
        skill_attachments,
        host_instructions,
        presentation_negotiation,
    } = req;
    if let Some(format) = &response_format {
        format.validate().map_err(|error| RunApiError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_response_format",
            message: error.to_string(),
        })?;
    }
    let admitted_service_binding = if let Some(expectation) = service_placement.as_ref() {
        if expectation.binding_id.is_some()
            && expectation.binding_id.as_deref() != deployment_binding_id.as_deref()
        {
            return Err(RunApiError {
                status: StatusCode::CONFLICT,
                code: "service_binding_mismatch",
                message: "service placement bindingId does not match deployment_binding_id"
                    .to_owned(),
            });
        }
        let response = state.service_instance.evaluate(
            expectation,
            crate::uar::service_instance::PlacementIntent::New,
        );
        if !response.compatible {
            return Err(service_placement_error(response));
        }
        response.effective_binding
    } else {
        None
    };
    let bound_selector = deployment_binding_id.is_some();
    let mut effective_target = None;
    let mut request = if let Some(binding_id) = deployment_binding_id {
        if agent_id.is_some() || artifact.is_some() {
            return Err(selector_ambiguous());
        }
        let owner_id =
            super::user_settings::principal_storage_key(&user).ok_or_else(|| RunApiError {
                status: StatusCode::UNAUTHORIZED,
                code: "principal_invalid",
                message: "deployment binding requires a verified principal".to_string(),
            })?;
        let workspace_id = headers
            .get("x-uar-workspace-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RunApiError {
                status: StatusCode::BAD_REQUEST,
                code: "workspace_required",
                message: "deployment binding requires x-uar-workspace-id".to_string(),
            })?;
        let bound = state
            .collaboration_catalog
            .resolve_bound_agent_run(&owner_id, &workspace_id, &binding_id)
            .await
            .map_err(collaboration_run_error)?;
        effective_target = Some(
            state
                .manager
                .target_sources()
                .admit_bound(&bound, model.as_deref(), &workspace_id)
                .await
                .map_err(|message| RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "target_model_unavailable",
                    message,
                })?,
        );
        crate::uar::runtime::turn::RunExecutionRequest::from_bound_agent(
            bound,
            input,
            owner_id,
            workspace_id,
            Arc::clone(&state.collaboration_catalog),
        )
        .with_user_context(&user)
        .map_err(|_| principal_invalid())?
    } else {
        let (artifact, artifact_inline) =
            resolve_run_agent(&state.manager, agent_id, artifact).await?;
        let mut request = crate::uar::runtime::turn::RunExecutionRequest::new(artifact, input)
            .with_user_context(&user)
            .map_err(|_| principal_invalid())?;
        request.host_resources_marker.artifact_inline = artifact_inline;
        request
    };
    if let Some(model) = model.as_deref() {
        if effective_target.is_none() {
            let (route, proof) = state
                .manager
                .target_sources()
                .verified_model(model)
                .await
                .map_err(|message| RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "target_model_unavailable",
                    message,
                })?;
            effective_target = Some(super::targets::TargetReceipt {
                version: 1,
                id: model.to_owned(),
                kind: "model".into(),
                agent_id: request.artifact.id.clone(),
                provider_id: route.provider_id,
                model_id: route.model_id,
                verified_at: proof.verified_at,
                configuration_digest: proof.configuration_digest,
                definition: None,
                binding: None,
                workspace_id: super::targets::workspace(&headers).map(str::to_owned),
                instance_id: Some(state.service_instance.descriptor().instance.id.clone()),
            });
        }
    }
    if let Some(target) = &effective_target {
        request.host_policy_constraint = Some(crate::uar::domain::policy::RunPolicy {
            model: Some(crate::uar::domain::policy::ModelRoute {
                provider_id: target.provider_id.clone(),
                model_id: target.model_id.clone(),
            }),
            ..Default::default()
        });
        request.target_selection = Some(serde_json::json!(target));
    }
    request = request.with_credential_capture(credential_capture);
    request.response_format = response_format;
    let response_service_binding = admitted_service_binding.clone();
    if let Some(admitted) = admitted_service_binding {
        if let Some(bound) = request.service_binding.as_ref() {
            if (admitted.binding_id.is_some() && admitted.binding_id != bound.binding_id)
                || (admitted.binding_revision.is_some()
                    && admitted.binding_revision != bound.binding_revision)
                || (admitted.credential_ref.is_some()
                    && admitted.credential_ref != bound.credential_ref)
            {
                return Err(RunApiError {
                    status: StatusCode::CONFLICT,
                    code: "service_binding_mismatch",
                    message: "service placement does not match the effective deployment binding"
                        .to_owned(),
                });
            }
        } else {
            request.service_binding = Some(admitted);
        }
    }
    request.session_id = session_id;
    request.client_tools = client_tools;
    if let Some(client) = &request.client_tools {
        client.validate().map_err(|error| RunApiError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_client_tools",
            message: error.to_string(),
        })?;
        let store = state
            .manager
            .persistence
            .as_deref()
            .ok_or_else(|| RunApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "durable_client_tools_unsupported",
                message: "caller tools require durable continuation storage".into(),
            })?;
        let owner = user.session_owner_key().map_err(|_| principal_invalid())?;
        let runs = super::client_tools::history_knowledge_runs(
            store,
            &owner,
            user.tenant_id.as_ref().map(|tenant| tenant.as_str()),
            &request.artifact.id,
            client,
        )
        .await
        .map_err(|error| {
            if error.downcast_ref::<KnowledgeBlocked>().is_some() {
                knowledge_blocked()
            } else {
                RunApiError { status: StatusCode::BAD_REQUEST, code: "invalid_client_tool_history", message: error.to_string() }
            }
        })?;
        let _lease = state.manager.lease_client_knowledge_runs(&user, &runs).await.map_err(|_| knowledge_blocked())?;
    }
    request.skill_attachments = skill_attachments;
    request.host_instructions = host_instructions;
    request.presentation_negotiation = presentation_negotiation;
    if let Some(context) = delegated_host_context {
        let run_id = reserved_run_id
            .as_deref()
            .ok_or_else(super::full_harness::host_context::run_mismatch)?;
        context
            .attach(&state, &mut request, run_id)
            .await
            .map_err(super::full_harness::host_context::run_error)?;
    }
    if let Some(input) = tool_admission {
        if !host_authenticated {
            return Err(RunApiError {
                status: StatusCode::FORBIDDEN,
                code: "tool_admission_host_authentication_required",
                message: "paired host tool admission requires authenticated sidecar authority"
                    .to_string(),
            });
        }
        let adapter =
            crate::uar::runtime::tool_admission::HttpHostToolAdmissionPort::from_input(input)
                .map_err(|_| RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "tool_admission_invalid",
                    message: "paired host tool admission is invalid or incompatible".to_string(),
                })?;
        request.host_tool_admission = Some(Arc::new(adapter));
    }
    attach_host_resources(
        &state.manager,
        &user,
        &mut request,
        run_credentials,
        mcp_servers,
        working_directory,
        reasoning_effort,
        history,
    )
    .await?;
    if let Some((row, previous)) = agui_reservation {
        let owner = user.session_owner_key().map_err(|_| principal_invalid())?;
        if row.owner != owner || request.session_id.as_deref() != Some(row.session_id.as_str())
            || reserved_run_id.as_deref() != Some(row.native_run_id.as_str())
        {
            return Err(RunApiError { status: StatusCode::CONFLICT, code: "run_correlation_conflict",
                message: "AG-UI reservation does not match prepared admission".into() });
        }
        row.native_agent_id = Some(request.artifact.id.clone());
        let store = state.manager.persistence.as_deref().ok_or_else(|| RunApiError {
            status: StatusCode::SERVICE_UNAVAILABLE, code: "agui_binding_unavailable",
            message: "AG-UI durable reservation is unavailable".into(),
        })?;
        match store.create_agui_run(row, previous).await {
            Ok(true) => {}
            Ok(false) => return Err(RunApiError { status: StatusCode::CONFLICT,
                code: "thread_run_conflict", message: "AG-UI thread reservation conflicts".into() }),
            Err(_) => return Err(RunApiError { status: StatusCode::SERVICE_UNAVAILABLE,
                code: "agui_binding_unavailable", message: "AG-UI reservation outcome is uncertain".into() }),
        }
    }
    let run_id = if bound_selector {
        if let Some(run_id) = reserved_run_id {
            state
                .manager
                .execute_bound_request_with_run_id(request, run_id)
                .await
                .map_err(collaboration_run_error)?
        } else {
            state
                .manager
                .execute_bound_request(request)
                .await
                .map_err(collaboration_run_error)?
        }
    } else if let Some(run_id) = reserved_run_id {
        state
            .manager
            .execute_request_with_run_id(request, run_id)
            .await
    } else {
        state.manager.execute_request(request).await
    };
    let run_context = state
        .manager
        .get_run(&run_id)
        .await
        .map(|run| run.context)
        .unwrap_or_default();
    let activation_failures = run_context
        .get("activation_failures")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let history = run_context
        .get("history")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or(crate::uar::runtime::turn::host::HistorySeedStatus::None);
    let seeded_messages = run_context
        .get("seeded_messages")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default();
    let effective_service_binding = response_service_binding.or_else(|| {
        run_context
            .get("effective_service_binding")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
    });
    Ok(CreateRunResponse {
        effective_target,
        run_id: run_id.clone(),
        stream_url: format!("/api/uar/runs/{run_id}/stream"),
        effective_service_binding,
        activation_failures,
        history,
        seeded_messages,
    })
}

fn service_placement_error(
    response: crate::uar::service_instance::CompatibilityResponse,
) -> RunApiError {
    RunApiError {
        status: StatusCode::CONFLICT,
        code: if response
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "placement.migration-unsupported")
        {
            "service_migration_unsupported"
        } else {
            "service_instance_incompatible"
        },
        message: response
            .diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>()
            .join("; "),
    }
}

fn selector_ambiguous() -> RunApiError {
    RunApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "run_agent_selector_ambiguous",
        message: "provide exactly one of agent_id, artifact, or deployment_binding_id".to_string(),
    }
}

fn principal_invalid() -> RunApiError {
    RunApiError {
        status: StatusCode::UNAUTHORIZED,
        code: "principal_invalid",
        message: "run principal is invalid".to_string(),
    }
}

fn collaboration_run_error(
    error: crate::uar::compiler::collaboration::CollaborationError,
) -> RunApiError {
    use crate::uar::compiler::collaboration::CollaborationError;
    match error {
        CollaborationError::Invalid(message) => RunApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "run_binding_invalid",
            message,
        },
        CollaborationError::NotFound(message) => RunApiError {
            status: StatusCode::NOT_FOUND,
            code: "run_binding_not_found",
            message,
        },
        CollaborationError::Conflict(message) => RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_conflict",
            message,
        },
        CollaborationError::Storage(message) => {
            tracing::error!(%message, "collaboration catalog unavailable during run admission");
            RunApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "run_binding_unavailable",
                message: "collaboration catalog is unavailable".to_string(),
            }
        }
    }
}

async fn resolve_run_agent(
    manager: &RunManager,
    agent_id: Option<String>,
    artifact: Option<AgentArtifact>,
) -> Result<(AgentArtifact, bool), RunApiError> {
    match (agent_id, artifact) {
        (Some(_), Some(_)) => Err(selector_ambiguous()),
        (None, None) => Err(RunApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "run_agent_selector_required",
            message: "agent_id, artifact, or deployment_binding_id is required".to_string(),
        }),
        (None, Some(artifact)) => {
            crate::uar::domain::agent_store::validate_agent(&artifact).map_err(|error| {
                RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "run_artifact_invalid",
                    message: error.to_string(),
                }
            })?;
            Ok((artifact.with_catalog_metadata("inline"), true))
        }
        (Some(agent_id), None) => manager
            .resolve_registered_agent(&agent_id)
            .await
            .map(|artifact| (artifact, false))
            .map_err(|error| match error {
                crate::uar::domain::agent_store::AgentStoreError::NotFound(id) => RunApiError {
                    status: StatusCode::NOT_FOUND,
                    code: "run_agent_not_found",
                    message: format!("agent '{id}' is not registered"),
                },
                crate::uar::domain::agent_store::AgentStoreError::Invalid(message) => RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "run_agent_invalid",
                    message,
                },
                other => {
                    tracing::error!(%other, "Agent catalog resolution failed");
                    RunApiError {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        code: "run_agent_catalog_unavailable",
                        message: "agent catalog is unavailable".to_string(),
                    }
                }
            }),
    }
}

async fn stream_run(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
    Query(params): Query<StreamParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(error) = super::run_events::checked_public_run(&manager, &user, &run_id).await {
        return error.into_response();
    }
    // Subscribe before reading the ring. A missing producer may still have
    // committed archive rows; reconnect never starts or resumes execution.
    let rx = manager.subscribe(&run_id).await;
    let last_event_id = match headers.get("last-event-id") {
        None => params.last_event_id,
        Some(value) => match value.to_str().ok().and_then(|value| value.parse::<u64>().ok()) {
            Some(id) => Some(id),
            None => return RunApiError {
                status: StatusCode::BAD_REQUEST, code: "invalid_event_cursor",
                message: "Last-Event-ID must be a native event cursor".into(),
            }.into_response(),
        },
    };
    let (history, retention, available) = match super::run_events::observer_history(&manager, &user, &run_id).await {
        Ok(history) => history,
        Err(status) => return status.into_response(),
    };
    let archived = retention == "durable-archive";
    let agui_spec = params.stream_mode.as_deref() == Some("agui_spec");
    let last = history.last().map_or(0, |event| event.id);
    let terminal = history.iter().any(is_terminal_stream_event);
    let cursor = last_event_id.unwrap_or(if agui_spec && !archived && !terminal { last } else { 0 });
    let replay: Vec<_> = history.iter().filter(|event| event.id > cursor).cloned().collect();
    let mut previous = cursor;
    let gap = replay.iter().any(|event| {
        let expected = previous.checked_add(1);
        previous = event.id;
        expected != Some(event.id)
    });
    let prefix = &history[..history.partition_point(|event| event.id <= cursor)];
    let complete_prefix = u64::try_from(prefix.len()).ok() == Some(cursor)
        && prefix.iter().zip(1_u64..).all(|(event, expected)| event.id == expected);
    if !available || gap || cursor > last || (agui_spec && !complete_prefix) {
        return RunApiError {
            status: StatusCode::CONFLICT, code: "STREAM_GAP",
            message: "The requested native run history is incomplete".into(),
        }.into_response();
    }
    let replay_max_id = last;
    let replay_snapshot = agui_spec.then(|| build_agui_replay_snapshot(&run_id, &history, cursor));
    let projector = super::sse::AguiSpecProjector::from_prefix(if agui_spec { prefix } else { &[] });

    let live_manager = Arc::clone(&manager);
    let live_user = user.clone();
    let live_run_id = run_id.clone();
    let live_stream = async_stream::stream! {
        let Some(mut rx) = rx.filter(|_| !terminal) else { return; };
        let mut last_id = replay_max_id;
        loop {
            match rx.recv().await {
                Ok(event) if event.id <= last_id => {}
                Ok(event) if event.id == last_id.saturating_add(1) => {
                    last_id = event.id;
                    yield event;
                }
                Ok(_event) => {
                    yield unrecoverable_stream_gap(&live_run_id, last_id);
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let Some(recovered) = live_manager.history_since_for_context(&live_user, &live_run_id, Some(last_id)).await else {
                        yield unrecoverable_stream_gap(&live_run_id, last_id);
                        break;
                    };
                    let mut complete = true;
                    for event in recovered {
                        if event.id <= last_id {
                            continue;
                        }
                        if event.id != last_id.saturating_add(1) {
                            complete = false;
                            break;
                        }
                        last_id = event.id;
                        yield event;
                    }
                    if !complete {
                        yield unrecoverable_stream_gap(&live_run_id, last_id);
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    // GET /runs/{id}/stream is an observer of an admitted run. Dropping the
    // subscription never owns cancellation; use the explicit cancel endpoint.
    let stream = tokio_stream::iter(replay).chain(live_stream);
    let stream = async_stream::stream! {
        tokio::pin!(stream);
        while let Some(event) = stream.next().await {
            let terminal = matches!(
                &event.event,
                crate::uar::domain::events::NormalizedEvent::RunDone { .. }
                    | crate::uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }
                    | crate::uar::domain::events::NormalizedEvent::Cancelled { .. }
                    | crate::uar::domain::events::NormalizedEvent::Error { .. }
            );
            yield event;
            if terminal {
                break;
            }
        }
    };

    build_sse_response(stream, agui_spec, replay_snapshot, projector, manager, user, run_id).into_response()
}

pub(crate) fn unrecoverable_stream_gap(run_id: &str, last_id: u64) -> StreamEvent {
    StreamEvent {
        id: last_id.saturating_add(1),
        event: crate::uar::domain::events::NormalizedEvent::Error {
            run_id: run_id.to_owned(),
            code: "STREAM_GAP".to_owned(),
            message: "Run stream lost events that are no longer available for replay".to_owned(),
        },
    }
}

pub(crate) fn is_terminal_stream_event(event: &StreamEvent) -> bool {
    matches!(
        &event.event,
        crate::uar::domain::events::NormalizedEvent::RunDone { .. }
            | crate::uar::domain::events::NormalizedEvent::RunDoneWithUsage { .. }
            | crate::uar::domain::events::NormalizedEvent::Cancelled { .. }
            | crate::uar::domain::events::NormalizedEvent::Error { .. }
    )
}

#[derive(Deserialize)]
struct ToolApprovalRequest {
    approved: bool,
    #[serde(default)]
    approval_id: Option<String>,
    /// Resource renewal only; call bytes and history come from protected storage.
    #[serde(default)]
    resume: Option<ResumeRequest>,
}

/// POST /api/uar/runs/{run_id}/tool-approval
///
/// Submit an approval or rejection decision for a pending tool call.
/// Fresh recovery renews resources through current checkpoint admission. A
/// continuation admission response does not assert a committed tool effect.
async fn api_tool_approval(
    State(state): State<Arc<RunApiState>>,
    Extension(user): Extension<UserContext>,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Json(body): Json<ToolApprovalRequest>,
) -> axum::response::Response {
    let manager = &state.manager;
    if body.approved
        && manager
            .authorize_run_skill_roles(&user, &run_id)
            .await
            .is_err()
    {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"resolved":false,"code":"skill_forbidden"})),
        )
            .into_response();
    }
    let Some(approval_id) = body
        .approval_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({
            "resolved": false, "error": "approval_id_required",
            "message": "Submit the approval_id from the originating approval event or pending snapshot"
        }))).into_response();
    };
    if !manager.has_resident_run_for_context(&user, &run_id).await {
        let workspace = headers
            .get("x-uar-workspace-id")
            .and_then(|value| value.to_str().ok());
        if manager
            .approval_records_for_context(&user, &run_id, workspace)
            .await
            .is_err()
        {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"resolved":false,"code":"approval_history_unavailable"})),
            )
                .into_response();
        }
        let record = match manager
            .approval_recovery_record(&user, &run_id, approval_id, workspace)
            .await
        {
            Ok(Some(record)) => record,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"resolved":false})),
                )
                    .into_response();
            }
            Err(_) => return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(
                    serde_json::json!({"resolved":false,"code":"approval_persistence_unavailable"}),
                ),
            )
                .into_response(),
        };
        use crate::uar::persistence::approval_decisions::ApprovalState;
        if record.state != ApprovalState::Pending {
            return (StatusCode::CONFLICT, Json(serde_json::json!({"resolved":false,"code":"approval_not_pending","record":record}))).into_response();
        }
        if !body.approved {
            return match manager.deny_recovered_approval(&record).await {
                Ok(true) => (StatusCode::OK, Json(serde_json::json!({"resolved":true,"decision":"deny"}))).into_response(),
                Ok(false) => (StatusCode::CONFLICT, Json(serde_json::json!({"resolved":false,"code":"approval_decision_unavailable"}))).into_response(),
                Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"resolved":false,"code":"approval_persistence_unavailable"}))).into_response(),
            };
        }
        let Some(continuation) = &record.continuation else {
            if manager
                .finish_recovered_approval(&record, ApprovalState::Invalidated)
                .await
                .is_err()
            {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"resolved":false,"code":"approval_persistence_unavailable"}))).into_response();
            }
            return (StatusCode::CONFLICT, Json(serde_json::json!({"resolved":false,"code":"approval_continuation_unavailable"}))).into_response();
        };
        let checkpoint_id = continuation.checkpoint_id.clone();
        let req =
            match body.resume {
                Some(req) => req,
                None => match serde_json::from_value(serde_json::json!({})) {
                    Ok(req) => req,
                    Err(_) => return (
                        StatusCode::BAD_REQUEST,
                        Json(
                            serde_json::json!({"resolved":false,"code":"approval_resume_required"}),
                        ),
                    )
                        .into_response(),
                },
            };
        if req.input.is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"resolved":false,"code":"approval_resume_input_invalid"})),
            )
                .into_response();
        }
        return resume_checkpoint(
            state,
            user,
            credential_capture,
            run_id,
            checkpoint_id,
            req,
            Some(record),
        )
        .await;
    }
    match manager.resolve_approval_record(&run_id, Some(approval_id), body.approved).await {
        Ok(Some((record, delivered))) => (StatusCode::OK, Json(serde_json::json!({
            "resolved": delivered, "decision": if body.approved { "allow" } else { "deny" },
            "record": crate::uar::persistence::approval_decisions::ApprovalRecordView { record, resolvable: false, recovery_available: false },
        }))),
        Ok(None) => (StatusCode::NOT_FOUND, Json(serde_json::json!({ "resolved": false }))),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({
            "resolved": false, "code": "approval_persistence_unavailable",
        }))),
    }.into_response()
}

/// Owner-scoped history remains readable after the live run leaves memory.
async fn api_approval_records(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    let workspace = headers
        .get("x-uar-workspace-id")
        .and_then(|value| value.to_str().ok());
    match manager
        .approval_records_for_context(&user, &run_id, workspace)
        .await
    {
        Ok((durable, records)) => (
            StatusCode::OK,
            Json(
                serde_json::json!({ "version": 1, "runId": run_id, "durable": durable, "records": records }),
            ),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "code": "approval_history_unavailable" })),
        ),
    }
}

/// GET /api/uar/runs/{run_id}/tool-approval/pending
///
/// Replays the owner-scoped live waiter or reads its durable recovery record.
/// A read never creates a new waiter or execution authority.
async fn api_pending_tool_approval(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> axum::response::Response {
    if !manager.has_resident_run_for_context(&user, &run_id).await {
        let workspace = headers
            .get("x-uar-workspace-id")
            .and_then(|value| value.to_str().ok());
        return match manager
            .approval_records_for_context(&user, &run_id, workspace)
            .await
        {
            Ok((durable, records)) => {
                let pending = records.into_iter().find(|view| view.record.state == crate::uar::persistence::approval_decisions::ApprovalState::Pending)
                    .map(|view| serde_json::json!({"version":1,"approvalId":view.record.challenge_id,
                        "record":view.record,"resolvable":view.resolvable,"recoveryAvailable":view.recovery_available}));
                Json(serde_json::json!({"version":1,"runId":run_id,"durable":durable,"pending":pending})).into_response()
            }
            Err(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"code":"approval_history_unavailable"})),
            )
                .into_response(),
        };
    }
    let pending = manager
        .pending_approval_for_user(&user.user_id, &run_id)
        .await;
    let (sources, lease) = if pending.is_some() {
        match super::run_events::checked_public_run(&manager, &user, &run_id).await {
            Ok((run, lease)) => (vec![run], lease),
            Err(error) => return error.into_response(),
        }
    } else { (Vec::new(), None) };
    let response = Json(serde_json::json!({
        "version": 1,
        "runId": run_id,
        "pending": pending,
    })).into_response();
    super::run_events::guard_run_json(response, manager, user, sources, lease)
}

/// GET /api/uar/runs/{run_id}/tool-admission-evidence
///
/// Returns sanitized append-only lifecycle evidence. The owner filter is
/// applied in storage before the requested run tree is selected.
async fn api_tool_admission_evidence(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    if manager.get_run_for_context(&user, &run_id).await.is_none() {
        let Ok(owner) = user.session_owner_key() else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let Some(store) = &manager.persistence else {
            return StatusCode::NOT_FOUND.into_response();
        };
        match store.list_checkpoint_resumes(&owner, &run_id).await {
            Ok(records) if !records.is_empty() => {}
            Ok(_) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    match manager
        .tool_admission_evidence_for_user(&user.user_id, &run_id)
        .await
    {
        Ok(records) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "version": 1,
                "runId": run_id,
                "records": records,
            })),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "version": 1,
                "runId": run_id,
                "code": "tool_admission_evidence_unavailable",
                "error": "Tool admission evidence could not be read; check the configured persistence service",
            })),
        ),
    }.into_response()
}

/// POST /api/uar/runs/{run_id}/cancel
///
/// Request cancellation of an in-flight run. Idempotent: always responds 200
/// with `{ "cancelled": <bool> }` — `true` if a live run was found and
/// cancelled, `false` for an unknown or already-terminal run (no error, no
/// duplicate terminal event).
async fn api_cancel_run(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    if manager.get_run_for_context(&user, &run_id).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "cancelled": false })),
        )
            .into_response();
    }
    let cancelled = manager.cancel_run_for_context(&user, &run_id).await;
    Json(serde_json::json!({ "cancelled": cancelled })).into_response()
}

/// POST /api/uar/runs/{run_id}/mcp-grants/{server}/revoke
///
/// Revoke an admitted downstream credential and cancel its run. A replacement
/// is accepted only through the ordinary authenticated resume boundary.
async fn api_revoke_run_mcp_grant(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path((run_id, server)): Path<(String, String)>,
) -> impl IntoResponse {
    if manager.get_run_for_context(&user, &run_id).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "revoked": false })),
        )
            .into_response();
    }
    let revoked = manager
        .revoke_run_mcp_grant_for_context(&user, &run_id, &server)
        .await;
    Json(serde_json::json!({
        "run_id": run_id,
        "server": server,
        "revoked": revoked,
        "renewal": if revoked { "resume_required" } else { "not_applicable" },
    }))
    .into_response()
}

/// POST /api/uar/sessions/{session_id}/cancel
///
/// Cancel the active run projected through a stable conversation session id.
async fn api_cancel_session_run(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(session_id): Path<String>,
) -> impl IntoResponse {
    let cancelled = manager
        .cancel_session_run_for_context(&user, &session_id)
        .await;
    Json(serde_json::json!({ "cancelled": cancelled }))
}

// ── Checkpoint endpoints ──────────────────────────────────────────────────────

#[derive(Serialize)]
struct CheckpointListResponse {
    run_id: String,
    checkpoints: Vec<Checkpoint>,
    execution_restorable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_reason: Option<&'static str>,
}

/// GET /api/uar/runs/{run_id}/checkpoints
///
/// List all persisted checkpoints for a run, ordered by creation time.
/// Returns 503 if no persistence layer is configured.
fn checkpoint_resume_api_error(error: anyhow::Error) -> RunApiError {
    if error.downcast_ref::<KnowledgeBlocked>().is_some() {
        return knowledge_blocked();
    }
    if error
        .downcast_ref::<crate::uar::persistence::approval_decisions::ApprovalRecoveryError>()
        .is_some()
    {
        return RunApiError { status: StatusCode::SERVICE_UNAVAILABLE, code: "approval_persistence_unavailable",
            message: "Recovered approval state could not be durably confirmed; its continuation claim remains held".into() };
    }
    use crate::uar::persistence::checkpoint_resume::CheckpointResumeError;
    let (status, code, message) = match error.downcast_ref::<CheckpointResumeError>() {
        Some(CheckpointResumeError::Unsupported) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "checkpoint_resume_unsupported",
            "Durable checkpoint resume is unavailable",
        ),
        Some(CheckpointResumeError::PredecessorUncertain) => (
            StatusCode::CONFLICT,
            "checkpoint_predecessor_uncertain",
            "Predecessor execution and effects have not been safely excluded",
        ),
        Some(CheckpointResumeError::Conflict) => (
            StatusCode::CONFLICT,
            "checkpoint_resume_conflict",
            "This source run already has a continuation claim",
        ),
        Some(CheckpointResumeError::ExecutorClosed) => (
            StatusCode::CONFLICT,
            "checkpoint_executor_closed",
            "The executor is closed",
        ),
        Some(CheckpointResumeError::AdmissionDenied) => (
            StatusCode::CONFLICT,
            "checkpoint_admission_denied",
            "Current checkpoint authority did not admit execution",
        ),
        Some(CheckpointResumeError::ExecutionUnavailable) => (
            StatusCode::CONFLICT,
            "checkpoint_execution_unavailable",
            "The captured host execution definition cannot be reconstructed",
        ),
        Some(CheckpointResumeError::Invalid) => (
            StatusCode::CONFLICT,
            "checkpoint_resume_invalid",
            "Protected checkpoint metadata does not match the request",
        ),
        None => (
            StatusCode::CONFLICT,
            "checkpoint_resume_unavailable",
            "Checkpoint persistence or current admission could not be confirmed",
        ),
    };
    RunApiError {
        status,
        code,
        message: message.to_owned(),
    }
}

async fn list_checkpoints(
    State(RunManagerState(manager)): State<RunManagerState>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    let owner =
        match crate::uar::security::claims::CredentialPrincipal::from_verified_context(&user) {
            Ok(owner) => owner.storage_key(),
            Err(_) => return principal_invalid().into_response(),
        };
    let Some(db) = &manager.persistence else {
        return checkpoint_resume_api_error(
            crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported.into(),
        )
        .into_response();
    };
    let mut envelopes = match db.list_checkpoint_resumes(&owner, &run_id).await {
        Ok(envelopes) => envelopes,
        Err(error) => return checkpoint_resume_api_error(error).into_response(),
    };
    let mut delivery_attempts = std::collections::BTreeSet::new();
    for row in &envelopes {
        if row.owner_key != owner || row.source_run_id != run_id {
            return StatusCode::NOT_FOUND.into_response();
        }
        if let Err(error) = row.validate() {
            return checkpoint_resume_api_error(error).into_response();
        }
        match row.delivery_attempt() {
            Ok(Some(attempt)) => { delivery_attempts.insert(attempt); }
            Ok(None) => {}
            Err(error) => return checkpoint_resume_api_error(error).into_response(),
        }
    }
    envelopes.retain(|row| !row.delivery_attempt().is_ok_and(|attempt| attempt.is_some()));
    if envelopes.is_empty() && manager.get_run_for_context(&user, &run_id).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut lease = None;
    let mut sources = Vec::new();
    let mut checkpoints = Vec::with_capacity(envelopes.len());
    for envelope in &envelopes {
        let source = match envelope.source_run() {
            Ok(source) => source,
            Err(error) => return checkpoint_resume_api_error(error).into_response(),
        };
        if manager.authorize_knowledge_batch_item(&user, &source, true, &mut lease).await.is_err() {
            return super::run_events::PublicReadRefusal::for_run(&manager, &user, &source.run_id).await.into_response();
        }
        if RunManager::run_uses_knowledge(&source) { sources.push(source); }
        match envelope.checkpoint() {
            Ok(checkpoint) => checkpoints.push(checkpoint),
            Err(error) => return checkpoint_resume_api_error(error).into_response(),
        }
    }
    let execution_restorable = !envelopes.is_empty()
        && envelopes
            .iter()
            .all(|envelope| envelope.require_restorable_execution().is_ok()
                && manager.require_installed_checkpoint_execution(envelope).is_ok()
                && !delivery_attempts.contains(&(envelope.checkpoint_id.clone(), envelope.checkpoint_revision.clone())));
    let response = Json(CheckpointListResponse {
        run_id,
        checkpoints,
        execution_restorable,
        unavailable_reason: if envelopes.is_empty() {
            Some("checkpoint_resume_evidence_unavailable")
        } else if execution_restorable {
            None
        } else {
            Some("checkpoint_execution_unavailable")
        },
    })
    .into_response();
    super::run_events::guard_run_json(response, manager, user, sources, lease)
}

#[derive(Clone, Deserialize)]
pub(crate) struct ResumeRequest {
    #[serde(skip)]
    pub(crate) client_tools: Option<crate::uar::runtime::turn::client_tools::ClientToolInput>,
    #[serde(default)]
    artifact: Option<AgentArtifact>,
    /// Optional new input message; defaults to restoring the last checkpoint state.
    input: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    run_credentials: Option<Vec<crate::uar::runtime::turn::host::RunCredentialInput>>,
    #[serde(default)]
    mcp_servers: Option<Vec<crate::uar::runtime::turn::host::RunMcpServerInput>>,
    #[serde(default)]
    working_directory: Option<std::path::PathBuf>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    history: Option<crate::uar::runtime::turn::host::HostHistoryInput>,
    #[serde(default)]
    service_placement: Option<crate::uar::service_instance::ServicePlacementExpectation>,
    #[serde(flatten)]
    presentation_negotiation: crate::uar::a2ui::presentation_selection::PresentationNegotiation,
}

fn resume_artifact(
    source_run: &crate::uar::domain::runs::Run,
    supplied: Option<AgentArtifact>,
) -> Result<AgentArtifact, RunApiError> {
    let snapshot =
        crate::uar::domain::artifact::AgentArtifactSnapshot::from_run_context(&source_run.context)
            .map_err(|message| RunApiError {
                status: StatusCode::CONFLICT,
                code: "run_artifact_snapshot_unavailable",
                message: message.to_string(),
            })?;
    if supplied.is_some_and(|artifact| {
        artifact.definition_revision() != snapshot.artifact.definition_revision()
    }) {
        return Err(RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_artifact_mismatch",
            message: "resume artifact does not match the source run snapshot".to_string(),
        });
    }
    Ok(snapshot.artifact)
}

fn resume_service_binding(
    authority: &crate::uar::service_instance::ServiceInstanceAuthority,
    source_run: &crate::uar::domain::runs::Run,
    expectation: Option<&crate::uar::service_instance::ServicePlacementExpectation>,
) -> Result<Option<crate::uar::service_instance::EffectiveServiceBinding>, RunApiError> {
    let source = source_run
        .context
        .get("effective_service_binding")
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| RunApiError {
            status: StatusCode::CONFLICT,
            code: "service_binding_invalid",
            message: "source run service binding cannot be read".to_owned(),
        })?;
    let Some(mut source) = source else {
        if expectation.is_some() {
            return Err(RunApiError {
                status: StatusCode::CONFLICT,
                code: "service_binding_unavailable",
                message: "source run has no effective service binding to reattach".to_owned(),
            });
        }
        return Ok(None);
    };
    authority
        .revalidate(&source)
        .map_err(service_placement_error)?;
    if let Some(expectation) = expectation {
        let response = authority.evaluate(
            expectation,
            crate::uar::service_instance::PlacementIntent::Reattach,
        );
        if !response.compatible {
            return Err(service_placement_error(response));
        }
        let admitted = response.effective_binding.ok_or_else(|| RunApiError {
            status: StatusCode::CONFLICT,
            code: "service_instance_incompatible",
            message: "service placement produced no effective binding".to_owned(),
        })?;
        if admitted.instance_id != source.instance_id
            || admitted.profile != source.profile
            || admitted.endpoints != source.endpoints
            || (admitted.binding_id.is_some() && admitted.binding_id != source.binding_id)
            || (admitted.binding_revision.is_some()
                && admitted.binding_revision != source.binding_revision)
            || (admitted.credential_ref.is_some()
                && admitted.credential_ref != source.credential_ref)
        {
            return Err(RunApiError {
                status: StatusCode::CONFLICT,
                code: "service_reattachment_mismatch",
                message: "requested reattachment does not match the source run binding".to_owned(),
            });
        }
    }
    source.intent = crate::uar::service_instance::PlacementIntent::Reattach;
    Ok(Some(source))
}

fn renew_checkpoint_target(
    request: &mut crate::uar::runtime::turn::RunExecutionRequest,
    mut saved: super::targets::TargetReceipt,
    current: super::targets::TargetReceipt,
) -> Result<(), RunApiError> {
    // Verification is fresh; every definition, binding and configuration identity
    // must still match the protected source. The receipt is evidence, not a grant.
    saved.verified_at = current.verified_at;
    if saved != current {
        return Err(RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_target_changed",
            message: "the current verified target no longer matches the source run".to_owned(),
        });
    }
    request.host_policy_constraint = Some(crate::uar::domain::policy::RunPolicy {
        model: Some(crate::uar::domain::policy::ModelRoute {
            provider_id: current.provider_id.clone(),
            model_id: current.model_id.clone(),
        }),
        ..Default::default()
    });
    request.target_selection = Some(serde_json::json!(current));
    Ok(())
}

async fn resume_execution_request(
    state: &RunApiState,
    user: &UserContext,
    source_run: &crate::uar::domain::runs::Run,
    artifact: AgentArtifact,
    input: String,
) -> Result<(crate::uar::runtime::turn::RunExecutionRequest, bool), RunApiError> {
    let target: Option<super::targets::TargetReceipt> = source_run
        .context
        .get("effective_target")
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_target_changed",
            message: "the protected target receipt is invalid".to_owned(),
        })?;
    let Some(binding) = source_run
        .context
        .get("effective_collaboration_binding")
        .filter(|value| !value.is_null())
    else {
        let mut request = crate::uar::runtime::turn::RunExecutionRequest::new(artifact, input)
            .with_user_context(user)
            .map_err(|_| principal_invalid())?;
        if let Some(saved) = target {
            let selector = format!("{}/{}", saved.provider_id, saved.model_id);
            let (route, proof) = state
                .manager
                .target_sources()
                .verified_model(&selector)
                .await
                .map_err(|message| RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "target_model_unavailable",
                    message,
                })?;
            let current = super::targets::TargetReceipt {
                version: 1,
                id: selector,
                kind: "model".to_owned(),
                agent_id: request.artifact.id.clone(),
                provider_id: route.provider_id,
                model_id: route.model_id,
                verified_at: proof.verified_at,
                configuration_digest: proof.configuration_digest,
                definition: None,
                binding: None,
                workspace_id: saved.workspace_id.clone(),
                instance_id: Some(state.service_instance.descriptor().instance.id.clone()),
            };
            renew_checkpoint_target(&mut request, saved, current)?;
        }
        return Ok((request, false));
    };
    let owner_id = binding
        .get("ownerId")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_invalid",
            message: "source run collaboration owner is unavailable".to_owned(),
        })?;
    let workspace_id = binding
        .get("workspaceId")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_invalid",
            message: "source run collaboration workspace is unavailable".to_owned(),
        })?;
    let binding_id = binding
        .get("bindingId")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_invalid",
            message: "source run collaboration binding is unavailable".to_owned(),
        })?;
    let binding_revision = binding
        .get("bindingRevision")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_invalid",
            message: "source run collaboration binding revision is unavailable".to_owned(),
        })?;
    let current_owner =
        super::user_settings::principal_storage_key(user).ok_or_else(|| RunApiError {
            status: StatusCode::UNAUTHORIZED,
            code: "principal_invalid",
            message: "deployment binding requires a verified principal".to_owned(),
        })?;
    if current_owner != owner_id {
        return Err(RunApiError {
            status: StatusCode::FORBIDDEN,
            code: "run_binding_owner_mismatch",
            message: "source run deployment binding belongs to another principal".to_owned(),
        });
    }
    let bound = state
        .collaboration_catalog
        .resolve_bound_agent_run(owner_id, workspace_id, binding_id)
        .await
        .map_err(collaboration_run_error)?;
    if bound.binding.revision != binding_revision {
        return Err(RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_changed",
            message: "deployment binding no longer resolves the source run definition".to_owned(),
        });
    }
    let current_target = if let Some(saved) = target.as_ref() {
        Some(
            state
                .manager
                .target_sources()
                .admit_bound(
                    &bound,
                    Some(&format!("{}/{}", saved.provider_id, saved.model_id)),
                    workspace_id,
                )
                .await
                .map_err(|message| RunApiError {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    code: "target_model_unavailable",
                    message,
                })?,
        )
    } else {
        None
    };
    let mut request = crate::uar::runtime::turn::RunExecutionRequest::from_bound_agent(
        bound,
        input,
        owner_id.to_owned(),
        workspace_id.to_owned(),
        Arc::clone(&state.collaboration_catalog),
    )
    .with_user_context(user)
    .map_err(|_| principal_invalid())?;
    // Compare the current bound execution artifact after its existing model and
    // skill resolution, rather than the unbound package definition.
    if request.artifact.definition_revision() != artifact.definition_revision() {
        return Err(RunApiError {
            status: StatusCode::CONFLICT,
            code: "run_binding_changed",
            message: "deployment binding no longer resolves the source run definition".to_owned(),
        });
    }
    if let (Some(saved), Some(current)) = (target, current_target) {
        renew_checkpoint_target(&mut request, saved, current)?;
    }
    Ok((request, true))
}

/// POST /api/uar/runs/{run_id}/resume
///
/// Resume the latest protected checkpoint. Missing evidence never starts a fresh run.
async fn resume_run(
    State(state): State<Arc<RunApiState>>,
    Extension(user): Extension<UserContext>,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    Path(run_id): Path<String>,
    Json(req): Json<ResumeRequest>,
) -> impl IntoResponse {
    let owner =
        match crate::uar::security::claims::CredentialPrincipal::from_verified_context(&user) {
            Ok(owner) => owner.storage_key(),
            Err(_) => return principal_invalid().into_response(),
        };
    let Some(db) = &state.manager.persistence else {
        return checkpoint_resume_api_error(
            crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported.into(),
        )
        .into_response();
    };
    let mut envelopes = match db.list_checkpoint_resumes(&owner, &run_id).await {
        Ok(envelopes) => envelopes,
        Err(error) => return checkpoint_resume_api_error(error).into_response(),
    };
    envelopes.retain(|row| !row.delivery_attempt().is_ok_and(|attempt| attempt.is_some()));
    let Some(envelope) = envelopes.pop() else {
        return RunApiError {
            status: StatusCode::NOT_FOUND,
            code: "checkpoint_resume_evidence_unavailable",
            message: "No checkpoint with protected owner-bound resume metadata is available".into(),
        }
        .into_response();
    };
    resume_run_from_checkpoint(
        State(state),
        Extension(user),
        credential_capture,
        Path((run_id, envelope.checkpoint_id)),
        Json(req),
    )
    .await
    .into_response()
}

/// POST /api/uar/runs/{run_id}/resume/{checkpoint_id}
///
/// Resume a run from a specific named checkpoint.
/// The checkpoint's saved state is injected as context into the new run.
async fn resume_run_from_checkpoint(
    State(state): State<Arc<RunApiState>>,
    Extension(user): Extension<UserContext>,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    Path((run_id, checkpoint_id)): Path<(String, String)>,
    Json(req): Json<ResumeRequest>,
) -> impl IntoResponse {
    resume_checkpoint(
        state,
        user,
        credential_capture,
        run_id,
        checkpoint_id,
        req,
        None,
    )
    .await
}

async fn resume_checkpoint(
    state: Arc<RunApiState>,
    user: UserContext,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    run_id: String,
    checkpoint_id: String,
    req: ResumeRequest,
    approval: Option<crate::uar::persistence::approval_decisions::ApprovalRecord>,
) -> axum::response::Response {
    match resume_checkpoint_admitted(
        state,
        user,
        credential_capture,
        run_id,
        checkpoint_id,
        req,
        approval,
        None,
        None,
    )
    .await
    {
        Ok(receipt) => Json(receipt.response).into_response(),
        Err(response) => response,
    }
}

/// Exact host continuation result. Transport adapters never recreate admission.
pub(crate) struct CheckpointResumeReceipt {
    pub(crate) run_id: String,
    pub(crate) response: serde_json::Value,
}

impl ResumeRequest {
    pub(crate) fn for_approval() -> Self {
        let mut request = Self::for_input(String::new());
        request.input = None;
        request
    }
    pub(crate) fn for_input(input: String) -> Self {
        Self {
            client_tools: None,
            artifact: None,
            input: Some(input),
            session_id: None,
            run_credentials: None,
            mcp_servers: None,
            working_directory: None,
            reasoning_effort: None,
            history: None,
            service_placement: None,
            presentation_negotiation: Default::default(),
        }
    }
}

/// Transport projection of the existing broker decision, never a second ledger.
pub(crate) struct HostApprovalResolution {
    pub(crate) run_id: String,
}

/// Authenticate the exact committed challenge before deciding or reconstructing
/// its protected continuation. Callers reserve their transport correlation first.
pub(crate) async fn resolve_host_approval(
    state: Arc<RunApiState>,
    user: UserContext,
    credential_capture: Option<AuthenticatedCredentialCapture>,
    run_id: String,
    approval_id: String,
    approved: bool,
    workspace: Option<String>,
    resume: ResumeRequest,
    reserved_run_id: Option<String>,
    fresh_a2a_contract: Option<crate::uar::api::a2a::contract::UarDelegationContract>,
) -> Result<HostApprovalResolution, axum::response::Response> {
    use crate::uar::persistence::approval_decisions::ApprovalState;
    if approved {
        state
            .manager
            .authorize_run_skill_roles(&user, &run_id)
            .await
            .map_err(|_| {
                (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"code":"skill_forbidden"})),
                )
                    .into_response()
            })?;
    }
    let (_, records) = state
        .manager
        .approval_records_for_context(&user, &run_id, workspace.as_deref())
        .await
        .map_err(|error| checkpoint_resume_api_error(error).into_response())?;
    let view = records
        .into_iter()
        .find(|view| view.record.challenge_id == approval_id)
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let record = view.record;
    if record.state != ApprovalState::Pending {
        if record
            .decision
            .as_ref()
            .is_some_and(|decision| decision.approved == approved)
            && matches!(
                record.state,
                ApprovalState::Approved | ApprovalState::Denied
            )
        {
            return Ok(HostApprovalResolution { run_id });
        }
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"code":"approval_not_pending"})),
        )
            .into_response());
    }
    if view.resolvable {
        return match state
            .manager
            .resolve_approval_record(&run_id, Some(&approval_id), approved)
            .await
        {
            Ok(Some(_)) => Ok(HostApprovalResolution { run_id }),
            Ok(None) => Err(StatusCode::CONFLICT.into_response()),
            Err(error) => Err(checkpoint_resume_api_error(error).into_response()),
        };
    }
    if !approved {
        if !state
            .manager
            .deny_recovered_approval(&record)
            .await
            .map_err(|error| checkpoint_resume_api_error(error).into_response())?
        {
            return Err(StatusCode::CONFLICT.into_response());
        }
        let _record = state
            .manager
            .approval_recovery_record(&user, &run_id, &approval_id, workspace.as_deref())
            .await
            .map_err(|error| checkpoint_resume_api_error(error).into_response())?
            .ok_or_else(|| StatusCode::CONFLICT.into_response())?;
        return Ok(HostApprovalResolution { run_id });
    }
    if resume.input.is_some() || !view.recovery_available {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"code":"approval_continuation_unavailable"})),
        )
            .into_response());
    }
    let checkpoint_id = record
        .continuation
        .as_ref()
        .ok_or_else(|| StatusCode::CONFLICT.into_response())?
        .checkpoint_id
        .clone();
    let receipt = resume_checkpoint_admitted(
        Arc::clone(&state),
        user.clone(),
        credential_capture.map(Extension),
        run_id.clone(),
        checkpoint_id,
        resume,
        Some(record),
        reserved_run_id,
        fresh_a2a_contract,
    )
    .await?;
    let _record = state
        .manager
        .approval_recovery_record(&user, &run_id, &approval_id, workspace.as_deref())
        .await
        .map_err(|error| checkpoint_resume_api_error(error).into_response())?
        .ok_or_else(|| StatusCode::CONFLICT.into_response())?;
    Ok(HostApprovalResolution {
        run_id: receipt.run_id,
    })
}

/// Shared protected resume admission. A reserved ID comes only from a trusted
/// transport reservation, never a client-supplied run ID.
pub(crate) async fn resume_checkpoint_admitted(
    state: Arc<RunApiState>,
    user: UserContext,
    credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
    run_id: String,
    checkpoint_id: String,
    req: ResumeRequest,
    approval: Option<crate::uar::persistence::approval_decisions::ApprovalRecord>,
    reserved_run_id: Option<String>,
    fresh_a2a_contract: Option<crate::uar::api::a2a::contract::UarDelegationContract>,
) -> Result<CheckpointResumeReceipt, axum::response::Response> {
    let manager = Arc::clone(&state.manager);
    let owner =
        match crate::uar::security::claims::CredentialPrincipal::from_verified_context(&user) {
            Ok(owner) => owner.storage_key(),
            Err(_) => return Err(principal_invalid().into_response()),
        };
    let Some(db) = &manager.persistence else {
        return Err(checkpoint_resume_api_error(
            crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Unsupported.into(),
        )
        .into_response());
    };
    // Protected owner metadata comes first. No live manager or caller artifact
    // supplies the source authority after a process restart.
    let envelope = match db
        .load_checkpoint_resume(&owner, &run_id, &checkpoint_id)
        .await
    {
        Ok(Some(envelope)) => envelope,
        Ok(None) => {
            return Err(RunApiError {
                status: StatusCode::NOT_FOUND,
                code: "checkpoint_resume_evidence_unavailable",
                message: "No checkpoint with protected owner-bound resume metadata is available"
                    .into(),
            }
            .into_response());
        }
        Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
    };
    let source_run = match envelope.source_run() {
        Ok(source) => source,
        Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
    };
    let restorable = match &fresh_a2a_contract {
        Some(contract)
            if reserved_run_id.is_some()
                && contract.owner_id == user.user_id
                && user.claims.uar_instance_id.as_deref()
                    == Some(contract.source_instance_id.as_str())
                && contract.target_instance_id
                    == state.service_instance.descriptor().instance.id =>
        {
            envelope.require_restorable_a2a(contract)
        }
        Some(_) => {
            Err(crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid.into())
        }
        None => envelope.require_restorable_execution()
            .and_then(|()| manager.require_installed_checkpoint_execution(&envelope)),
    };
    if let Err(error) = restorable {
        return Err(checkpoint_resume_api_error(error).into_response());
    }
    if req
        .session_id
        .as_ref()
        .is_some_and(|id| Some(id) != source_run.conversation_id.as_ref())
    {
        return Err(checkpoint_resume_api_error(
            crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid.into(),
        )
        .into_response());
    }
    let service_binding = match resume_service_binding(
        &state.service_instance,
        &source_run,
        req.service_placement.as_ref(),
    ) {
        Ok(binding) => binding,
        Err(error) => {
            if req.service_placement.is_none()
                && let Some(record) = &approval
            {
                if manager
                    .finish_recovered_approval(
                        record,
                        crate::uar::persistence::approval_decisions::ApprovalState::Invalidated,
                    )
                    .await
                    .is_err()
                {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"code":"approval_persistence_unavailable"})),
                    )
                        .into_response());
                }
            }
            return Err(error.into_response());
        }
    };
    if req.history.is_some() {
        return Err(
            RunApiError::from(crate::uar::runtime::turn::host::HostInputError::new(
                "history_invalid",
                "checkpoint resume uses protected checkpoint history",
            ))
            .into_response(),
        );
    }
    let source_marker: crate::uar::runtime::turn::host::HostResourcesMarker = source_run
        .context
        .get("host_resources")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let artifact = match resume_artifact(&source_run, req.artifact) {
        Ok(artifact) => artifact,
        Err(error) => return Err(error.into_response()),
    };
    let checkpoint = match envelope.checkpoint() {
        Ok(checkpoint) => checkpoint,
        Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
    };

    // Seed the new run with what the checkpoint actually recorded. A resume
    // that starts from a prose sentence is not a resume: it discards the
    // conversation the checkpoint exists to preserve.
    let restored = match checkpoint.try_restore_state() {
        Ok(state) => state,
        Err(e) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response());
        }
    };
    let history = match crate::uar::runtime::checkpoint::history_from_checkpoint(&checkpoint) {
        Ok(messages) => messages,
        Err(e) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response());
        }
    };
    let restored_state_keys = restored.data.len();
    let restored_messages = history.len();
    let checkpoint_authorization_digest = checkpoint
        .protection
        .as_ref()
        .and_then(|protection| protection.authorization_sha256.clone());

    let (mut request, bound) = match resume_execution_request(
        &state,
        &user,
        &source_run,
        artifact,
        req.input.clone().unwrap_or_default(),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return Err(error.into_response()),
    };
    request = request.with_credential_capture(credential_capture.map(|Extension(capture)| capture));
    request.input = req.input;
    request.client_tools = req.client_tools;
    request.session_id = req
        .session_id
        .or_else(|| source_run.conversation_id.clone());
    request.host_resources_marker.artifact_inline = source_marker.artifact_inline;
    request.checkpoint_resume = Some(crate::uar::runtime::turn::CheckpointResume {
        state: restored,
        history,
        authorization_digest: checkpoint_authorization_digest
            .expect("validated current checkpoint has authorization binding"),
    });
    request.presentation_negotiation = req.presentation_negotiation;
    let response_service_binding = service_binding.clone();
    request.service_binding = service_binding;
    inherit_host_context(&source_run, &mut request);
    if let Err(error) = attach_host_resources(
        &manager,
        &user,
        &mut request,
        req.run_credentials,
        req.mcp_servers,
        req.working_directory,
        req.reasoning_effort,
        None,
    )
    .await
    {
        return Err(error.into_response());
    }
    if let Err(error) = require_matching_host_resources(&source_marker, &request) {
        return Err(error.into_response());
    }
    if let Some(contract) = fresh_a2a_contract {
        let Some(actor_owner) = request.verified_owner.as_ref() else {
            return Err(principal_invalid().into_response());
        };
        let Some(session_id) = request.session_id.as_deref() else {
            return Err(checkpoint_resume_api_error(
                crate::uar::persistence::checkpoint_resume::CheckpointResumeError::Invalid.into(),
            )
            .into_response());
        };
        request.resolved_policy = Some(
            match manager
                .resolve_remote_policy_constraint(
                    &request.artifact,
                    actor_owner,
                    session_id,
                    contract.execution_policy(),
                )
                .await
            {
                Ok(policy) => policy,
                Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
            },
        );
        let digest = match contract.digest() {
            Ok(digest) => digest,
            Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
        };
        request.host_budget_constraint = Some(contract.budgets.clone());
        request.host_policy_constraint = Some(contract.execution_policy());
        request.host_sandbox_constraint = Some(contract.sandbox.clone());
        request.host_usage_grant =
            Some(crate::uar::runtime::cost_budget::RemoteUsageGrantBinding {
                accounting_id: format!("a2a:{digest}"),
                grant: contract.usage_grant.clone(),
                started_at: std::time::Instant::now(),
            });
        request.presentation_negotiation = contract
            .presentation_negotiation
            .clone()
            .unwrap_or_default();
        request.a2a_delegation = Some(contract);
    }
    let recovering_approval = approval.clone();
    let execution = match reserved_run_id {
        Some(run_id) => {
            manager
                .execute_checkpoint_a2a_with_run_id(request, &envelope, bound, approval, run_id)
                .await
        }
        None => {
            manager
                .execute_checkpoint_approval(request, &envelope, bound, approval)
                .await
        }
    };
    let new_run_id = match execution {
        Ok(run_id) => run_id,
        Err(error) => return Err(checkpoint_resume_api_error(error).into_response()),
    };
    let decision_record = if let Some(record) = &recovering_approval {
        match manager.approval_recovery_record(&user, &run_id, &record.challenge_id,
            record.workspace_id.as_deref()).await {
            Ok(record) => record,
            Err(_) => return Err((StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({
                "code":"approval_decision_unconfirmed", "run_id":new_run_id, "continuation_admitted":true,
            }))).into_response()),
        }
    } else {
        None
    };

    let response = serde_json::json!({
        "resumed_from_run_id": run_id,
        "resolved": decision_record.as_ref().is_some_and(|record| record.state == crate::uar::persistence::approval_decisions::ApprovalState::Approved),
        "continuation_admitted": recovering_approval.is_some(),
        "approval_record": decision_record,
        "checkpoint_id": checkpoint_id,
        "checkpoint_node_id": checkpoint.node_id,
        "checkpoint_iteration": checkpoint.iteration,
        "restored_messages": restored_messages,
        "restored_state_keys": restored_state_keys,
        "run_id": new_run_id,
        "stream_url": format!("/api/uar/runs/{new_run_id}/stream"),
        "effective_service_binding": response_service_binding,
    });
    Ok(CheckpointResumeReceipt {
        run_id: new_run_id,
        response,
    })
}

/// GET /api/uar/resolve-model
///
/// Returns the resolved default model configuration (provider + model) or an error
/// if no model is available. Used by the frontend to guard chat before starting a run.
async fn resolve_model(
    State(RunManagerState(manager)): State<RunManagerState>,
) -> impl IntoResponse {
    let model = manager.resolve_default_model().await;
    match model {
        Some((provider_id, model_id)) => Json(serde_json::json!({
            "ok": true,
            "provider_id": provider_id,
            "model_id": model_id,
        }))
        .into_response(),
        None => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "ok": false,
                "error": "No model configured. Add a provider and set a default model in Settings → Providers.",
            })),
        )
            .into_response(),
    }
}
