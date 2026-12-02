//! AG-UI 1.0 transport over the existing run host and durable approval broker.
//! Wire-run records correlate protocol segments; they never authorize execution.
use super::{
    agui_a2ui,
    routes::{self, RunApiState},
};
use crate::{
    config::SecurityConfig,
    uar::{
        domain::events::NormalizedEvent,
        persistence::{
            agui_runs::{AguiRunBinding, AguiTerminal},
            approval_decisions::{ApprovalRecordView, ApprovalState},
        },
        security::{
            authority::authorize_context,
            claims::{CredentialPrincipal, UserContext},
            credential_capture::AuthenticatedCredentialCapture,
            sidecar_guard::HostAuthenticated,
        },
    },
};
use anyhow::Context as _;
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, convert::Infallible, sync::Arc};

#[derive(Clone)]
struct AdmissionPolicy(SecurityConfig);

/// Mount at `/api/uar/ag-ui` inside the normal authenticated API router.
pub fn build_router(security: SecurityConfig) -> Router<Arc<RunApiState>> {
    Router::new()
        .route("/agents/{agent_id}", post(run))
        .route(
            "/agents/{agent_id}/threads/{thread_id}/runs/{run_id}/stream",
            get(reconnect),
        )
        .route(
            "/agents/{agent_id}/threads/{thread_id}/actions/{interaction_id}",
            get(action_receipt),
        )
        .layer(Extension(AdmissionPolicy(security)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunAgentInput {
    thread_id: String,
    run_id: String,
    protocol_version: Option<String>,
    parent_run_id: Option<String>,
    messages: Vec<Value>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    context: Vec<Value>,
    state: Option<Value>,
    forwarded_props: Option<Value>,
    #[serde(default)]
    resume: Vec<ResumeEntry>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeEntry {
    interrupt_id: String,
    status: String,
    payload: Option<Value>,
}

/// UAR-specific controls use standard forwardedProps, not new AG-UI fields.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerToolControls {
    tool_choice: Option<crate::llm::ToolChoice>,
    parallel_tool_calls: Option<bool>,
}
fn caller_controls(input: &RunAgentInput) -> Result<Option<CallerToolControls>, Response> {
    input
        .forwarded_props
        .as_ref()
        .and_then(|props| props.pointer("/uar/client_tools"))
        .map(|value| {
            serde_json::from_value(value.clone())
                .map_err(|_| failure(StatusCode::BAD_REQUEST, "invalid_frontend_tool_controls"))
        })
        .transpose()
}

/// Most host-trusted instructions accepted on one AG-UI run.
pub const MAX_HOST_INSTRUCTIONS: usize = 16;
/// Largest single host-trusted instruction, in UTF-8 bytes.
pub const MAX_HOST_INSTRUCTION_BYTES: usize = 8 * 1024;
/// Largest combined size of a run's host-trusted instructions, in UTF-8 bytes.
pub const MAX_HOST_INSTRUCTIONS_TOTAL_BYTES: usize = 32 * 1024;

/// Read and admit `forwardedProps.uar.instructions`.
///
/// Absent means none. A value that is not an array of non-empty strings within
/// the bounds is 400 `invalid_host_instructions`. A non-empty list from a
/// caller that is not a registered host is 403
/// `host_instructions_host_authentication_required`; it is never dropped or
/// demoted into the untrusted context block. Runs before any AG-UI run is
/// reserved or admitted.
fn host_instructions(input: &RunAgentInput, policy: &AdmissionPolicy, user: &UserContext, sidecar: bool) -> Result<Vec<String>, Response> {
    let Some(value) = input.forwarded_props.as_ref().and_then(|props| props.get("uar")).and_then(|uar| uar.get("instructions")) else {
        return Ok(Vec::new());
    };
    let invalid = || failure(StatusCode::BAD_REQUEST, "invalid_host_instructions");
    let entries = value.as_array().ok_or_else(invalid)?;
    if entries.len() > MAX_HOST_INSTRUCTIONS { return Err(invalid()); }
    let mut total = 0usize;
    let mut instructions = Vec::with_capacity(entries.len());
    for entry in entries {
        let text = entry.as_str().filter(|text| !text.trim().is_empty()).ok_or_else(invalid)?;
        if text.len() > MAX_HOST_INSTRUCTION_BYTES { return Err(invalid()); }
        total += text.len();
        if total > MAX_HOST_INSTRUCTIONS_TOTAL_BYTES { return Err(invalid()); }
        instructions.push(text.to_owned());
    }
    if !instructions.is_empty()
        && !crate::uar::security::claims::is_registered_host(&policy.0.registered_hosts, Some(user), sidecar)
    {
        return Err(failure(StatusCode::FORBIDDEN, "host_instructions_host_authentication_required"));
    }
    if !instructions.is_empty() {
        // Instruction text is not secret, but it is host prompt material:
        // record only its shape at info level.
        tracing::info!(count = instructions.len(), bytes = total, "admitted host-trusted AG-UI run instructions");
    }
    Ok(instructions)
}

/// AG-UI tools are caller-owned functions, never host executable registrations.
/// Match the pinned ToolSchema before converting to the shared function shape.
fn caller_tool_definitions(tools: &[Value]) -> Result<Vec<Value>, Response> {
    tools.iter().map(|tool| {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            return Err(failure(StatusCode::BAD_REQUEST,"invalid_frontend_tool"));
        };
        let Some(description) = tool.get("description").and_then(Value::as_str) else {
            return Err(failure(StatusCode::BAD_REQUEST,"invalid_frontend_tool"));
        };
        if tool.get("parameters").is_some_and(Value::is_null)
            || tool.get("metadata").is_some_and(|metadata| !metadata.is_object()) {
            return Err(failure(StatusCode::BAD_REQUEST,"invalid_frontend_tool"));
        }
        let parameters = tool.get("parameters").cloned().unwrap_or_else(||json!({"type":"object","properties":{}}));
        Ok(json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}}))
    }).collect()
}

fn caller_history(messages: &[Value]) -> Result<Vec<Value>, Response> {
    messages.iter().filter(|message| !is_display_message(message)).map(|message| {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role,"user"|"assistant"|"tool") {
            return Err(failure(StatusCode::BAD_REQUEST,"unsupported_history_message"));
        }
        let mut value = json!({"role":role,"content":message.get("content").cloned().unwrap_or_else(||json!(""))});
        if role == "assistant"
            && let Some(calls) = message.get("toolCalls").and_then(Value::as_array)
            && !calls.is_empty()
        {
            value["tool_calls"] = Value::Array(calls.iter().map(|call| {
                json!({
                    "id": call["id"], "type": call["type"],
                    "function": {
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    },
                })
            }).collect());
        }
        if role == "tool" {
            value["tool_call_id"] = message["toolCallId"].clone();
        }
        Ok(value)
    }).collect()
}

fn is_display_message(message: &Value) -> bool {
    matches!(message["role"].as_str(), Some("reasoning" | "activity"))
}

fn last_conversation_role(messages: &[Value]) -> Option<&str> {
    messages
        .iter()
        .rfind(|message| !is_display_message(message))
        .and_then(|message| message["role"].as_str())
}

fn validate_messages(messages: &[Value]) -> Result<(), Response> {
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or_default();
        let content = message.get("content");
        let valid = match role {
            "user" => content.is_some_and(Value::is_string),
            "assistant" => content.is_none_or(Value::is_string)
                && message.get("toolCalls").is_none_or(|calls| {
                    calls.as_array().is_some_and(|calls| {
                        calls.iter().all(|call| {
                            call.get("id").is_some_and(Value::is_string)
                                && call.get("type").and_then(Value::as_str) == Some("function")
                                && call.pointer("/function/name").is_some_and(Value::is_string)
                                && call.pointer("/function/arguments").is_some_and(Value::is_string)
                                && call.get("metadata").is_none_or(Value::is_object)
                                && call.get("encryptedValue").is_none_or(Value::is_string)
                        })
                    })
                }),
            "tool" => content.is_some_and(Value::is_string)
                && message.get("toolCallId").is_some_and(Value::is_string)
                && message.get("error").is_none_or(Value::is_string)
                && message.get("encryptedValue").is_none_or(Value::is_string),
            // The wire can round-trip public reasoning. This host history
            // adapter has no provider-native reasoning role or opaque state.
            "reasoning" => content.is_some_and(Value::is_string)
                && message.get("encryptedValue").is_none_or(Value::is_string),
            // A replayed snapshot is display data. Only the host's retained
            // publication establishes surface state or action authority.
            "activity" => content.is_some_and(Value::is_object)
                && message.get("activityType").is_some_and(Value::is_string),
            _ => false,
        };
        if !valid {
            return Err(failure(StatusCode::BAD_REQUEST, "unsupported_history_message"));
        }
        if !message.get("id").is_some_and(Value::is_string)
            || !message.get("metadata").is_none_or(Value::is_object)
            || !message.get("name").is_none_or(Value::is_string)
            || !message.get("subagentRunId").is_none_or(Value::is_string)
        {
            return Err(failure(StatusCode::BAD_REQUEST, "invalid_run_agent_input"));
        }
    }
    Ok(())
}

async fn prepare_frontend_continuation(
    state: &RunApiState,
    user: &UserContext,
    previous: &AguiRunBinding,
    input: &RunAgentInput,
) -> Result<super::client_tools::ClientToolPreparation, Response> {
    let Some(store) = &state.manager.persistence else {
        return Err(unavailable());
    };
    let source = state
        .manager
        .get_run_for_context(user, &previous.native_run_id)
        .await
        .ok_or_else(|| failure(StatusCode::CONFLICT, "caller_tool_source_unavailable"))?;
    let principal = CredentialPrincipal::from_verified_context(user)
        .map_err(|_| failure(StatusCode::UNAUTHORIZED, "verified_principal_required"))?;
    let session_owner = user
        .session_owner_key()
        .map_err(|_| failure(StatusCode::UNAUTHORIZED, "verified_principal_required"))?;
    let saved = store
        .load_client_tool_continuation_for_run(
            &session_owner,
            principal.tenant_id(),
            &source.agent_id,
            &previous.native_run_id,
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| failure(StatusCode::CONFLICT, "caller_tool_batch_unavailable"))?;
    if saved.session_id.as_deref() != Some(previous.session_id.as_str()) || saved.protocol != "agui"
    {
        return Err(failure(
            StatusCode::CONFLICT,
            "caller_tool_context_conflict",
        ));
    }
    let expected = previous
        .terminal
        .as_ref()
        .and_then(|terminal| terminal.event.pointer("/outcome/pendingToolCallIds"))
        .and_then(Value::as_array)
        .ok_or_else(|| failure(StatusCode::CONFLICT, "caller_tool_batch_unavailable"))?;
    if expected
        != &saved
            .pending_call_ids
            .iter()
            .map(|id| json!(id))
            .collect::<Vec<_>>()
    {
        return Err(failure(StatusCode::CONFLICT, "caller_tool_batch_conflict"));
    }
    let mut history = caller_history(&input.messages)?;
    if history.iter().all(|message| message["role"] == "tool") {
        let mut prefix = saved
            .visible_transcript
            .as_array()
            .cloned()
            .ok_or_else(|| failure(StatusCode::CONFLICT, "caller_tool_history_unavailable"))?;
        prefix.append(&mut history);
        history = prefix;
    }
    let tools = if input.tools.is_empty() {
        saved
            .client_schemas
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| failure(StatusCode::CONFLICT, "caller_tool_schema_unavailable"))?
    } else {
        caller_tool_definitions(&input.tools)?
    };
    let caller = crate::uar::runtime::turn::client_tools::ClientToolInput {
        tools,
        tool_choice: match caller_controls(input)? {
            Some(controls) => controls.tool_choice,
            None => serde_json::from_value(
                saved
                    .client_schemas
                    .get("tool_choice")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
            .map_err(|_| failure(StatusCode::CONFLICT, "caller_tool_schema_unavailable"))?,
        },
        parallel_tool_calls: match caller_controls(input)? {
            Some(controls) => controls.parallel_tool_calls,
            None => serde_json::from_value(
                saved
                    .client_schemas
                    .get("parallel_tool_calls")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
            .map_err(|_| failure(StatusCode::CONFLICT, "caller_tool_schema_unavailable"))?,
        },
        history,
        visible_history: None,
        graph_state: None,
        budget_snapshot: None,
        delegation: None,
        output_token_cap: None,
        protocol: "agui".into(),
    };
    super::client_tools::prepare(
        state.manager.as_ref(),
        store.as_ref(),
        user,
        &source.agent_id,
        &caller,
    )
    .await
    .map_err(|error| if error.is::<crate::uar::rag::authority::KnowledgeBlocked>() {
        use super::run_events::PublicReadRefusal;
        let reason = error.downcast_ref::<PublicReadRefusal>().copied().unwrap_or(PublicReadRefusal::KnowledgeBlocked);
        let status = match reason {
            PublicReadRefusal::KnowledgeBlocked => StatusCode::FORBIDDEN,
            PublicReadRefusal::ToolOutcomeUnknown => StatusCode::CONFLICT,
        };
        failure(status, reason.code())
    } else { failure(StatusCode::CONFLICT, "caller_tool_continuation_conflict") })
}

fn failure(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({"code":code}))).into_response()
}
fn unavailable() -> Response {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "agui_persistence_unavailable",
    )
}
fn owner(
    policy: &AdmissionPolicy,
    user: &UserContext,
    workspace: Option<&str>,
) -> Result<String, Response> {
    authorize_context(&policy.0, Some(user), workspace)
        .map_err(|_| failure(StatusCode::FORBIDDEN, "agui_authority_denied"))?;
    CredentialPrincipal::from_verified_context(user)
        .map(|p| p.storage_key())
        .map_err(|_| failure(StatusCode::UNAUTHORIZED, "verified_principal_required"))
}
async fn action_receipt(
    State(state): State<Arc<RunApiState>>,
    Extension(policy): Extension<AdmissionPolicy>,
    Extension(user): Extension<UserContext>,
    Path((agent, thread, interaction)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let workspace = super::targets::workspace(&headers);
    let owner = match owner(&policy, &user, workspace) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if !valid_id(&agent) || !valid_id(&thread) || !valid_id(&interaction) {
        return failure(StatusCode::BAD_REQUEST, "invalid_a2ui_interaction_identity");
    }
    let Some(db) = state
        .manager
        .persistence
        .as_ref()
        .filter(|db| db.supports_durable_a2ui_actions())
    else {
        return unavailable();
    };
    let session = format!("agui-{}", AguiRunBinding::key(&owner, &agent, &thread, ""));
    let receipt = match db
        .load_a2ui_action(&owner, &agent, &session, &interaction)
        .await
    {
        Ok(Some(receipt)) => receipt,
        Ok(None) => return failure(StatusCode::NOT_FOUND, "a2ui_interaction_not_found"),
        Err(_) => return unavailable(),
    };
    let Some(binding) = receipt.wire_binding.as_ref() else {
        return failure(StatusCode::CONFLICT, "a2ui_interaction_protocol_conflict");
    };
    if receipt.owner != owner || receipt.agent_id != agent || receipt.thread_id != session
        || receipt.interaction_id != interaction || binding.thread_id != thread
        || binding.workspace_id.as_deref() != workspace
    {
        return failure(StatusCode::NOT_FOUND, "a2ui_interaction_not_found");
    }
    let outcome = state.manager.a2ui_action_outcome(&user, &receipt).await;
    Json(json!({"interaction_id":receipt.interaction_id,"continuation_run_id":receipt.continuation_run_id,
        "wire_run_id":binding.wire_run_id,"thread_id":thread,"retry_protected":true,"outcome":outcome})).into_response()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 512 && id.trim() == id && !id.chars().any(char::is_control)
}

pub(crate) const PROTOCOL_VERSION: &str = "1.0";

fn supported_protocol_version(version: &str) -> bool {
    if version == PROTOCOL_VERSION {
        return true;
    }
    match version.split_once('.').and_then(|(major, minor)| {
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    }) {
        Some((1, _)) | None => {
            tracing::warn!(peer_version = ?version, protocol_version = PROTOCOL_VERSION,
                "AG-UI peer declared a newer or unrecognized version");
            true
        }
        Some(_) => false,
    }
}

fn validate_resume(input: &RunAgentInput) -> Result<(), Response> {
    let mut seen = HashSet::new();
    for entry in &input.resume {
        if !valid_id(&entry.interrupt_id)
            || !seen.insert(entry.interrupt_id.clone())
            || !matches!(entry.status.as_str(), "resolved" | "cancelled")
        {
            return Err(failure(StatusCode::BAD_REQUEST, "invalid_resume"));
        }
    }
    Ok(())
}
fn approval_answer(entry: &ResumeEntry) -> Result<bool, Response> {
    if entry.status == "cancelled" {
        return Ok(false);
    }
    entry
        .payload
        .as_ref()
        .and_then(|p| p.get("approved"))
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            failure(
                StatusCode::BAD_REQUEST,
                "approval_response_requires_boolean",
            )
        })
}

async fn run(
    State(state): State<Arc<RunApiState>>,
    Extension(policy): Extension<AdmissionPolicy>,
    Extension(user): Extension<UserContext>,
    Path(agent): Path<String>,
    headers: HeaderMap,
    host: Option<Extension<HostAuthenticated>>,
    capture: Option<Extension<AuthenticatedCredentialCapture>>,
    Json(raw): Json<Value>,
) -> Response {
    let input: RunAgentInput = match serde_json::from_value(raw.clone()) {
        Ok(input) => input,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid_run_agent_input"),
    };
    if !valid_id(&input.thread_id)
        || !valid_id(&input.run_id)
        || !valid_id(&agent)
        || agent.starts_with("native-chat-turn/")
        || input
            .protocol_version
            .as_deref()
            .is_some_and(|version| !supported_protocol_version(version))
    {
        return failure(
            StatusCode::BAD_REQUEST,
            "unsupported_agui_protocol_or_identity",
        );
    }
    if raw.get("forwardedProps").is_some_and(Value::is_null) {
        return failure(StatusCode::BAD_REQUEST, "forwarded_props_must_not_be_null");
    }
    if input.context.iter().any(|value| {
        !value.get("description").is_some_and(Value::is_string)
            || !value.get("value").is_some_and(Value::is_string)
    }) || raw
        .get("resume")
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry.get("payload").is_some_and(Value::is_null)
                    || entry
                        .get("metadata")
                        .is_some_and(|metadata| !metadata.is_object())
            })
        })
    {
        return failure(StatusCode::BAD_REQUEST, "invalid_run_agent_input");
    }
    if let Err(response) = caller_tool_definitions(&input.tools) {
        return response;
    }
    if let Err(response) = caller_controls(&input) {
        return response;
    }
    let instructions = match host_instructions(&input, &policy, &user, host.is_some()) {
        Ok(instructions) => instructions,
        Err(response) => return response,
    };
    let workspace = super::targets::workspace(&headers).map(str::to_owned);
    let owner = match owner(&policy, &user, workspace.as_deref()) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    let Some(db) = state
        .manager
        .persistence
        .as_ref()
        .filter(|db| db.supports_durable_agui_runs())
    else {
        return unavailable();
    };
    if !input.tools.is_empty() && !db.supports_durable_client_tools() {
        return unavailable();
    }
    let digest = Sha256::digest(raw.to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    match db
        .load_agui_run(&owner, &agent, &input.thread_id, &input.run_id)
        .await
    {
        Ok(Some(row)) => {
            if row.input_digest != digest || row.workspace_id != workspace {
                return failure(StatusCode::CONFLICT, "run_identity_conflict");
            }
            return stream(state, user, row, &headers).await;
        }
        Err(_) => return unavailable(),
        Ok(None) => {}
    }
    if ["protocolVersion", "parentRunId", "state"]
        .into_iter()
        .any(|field| raw.get(field).is_some_and(Value::is_null))
    {
        return failure(StatusCode::BAD_REQUEST, "invalid_run_agent_input");
    }
    // Logical interaction replay precedes latest-parent validation: a retry
    // may allocate a fresh wire id after the original continuation settled.
    let logical_action = match agui_a2ui::parse_action(input.forwarded_props.as_ref()) {
        Ok(action) => action,
        Err(rejection) => return failure(rejection.status, rejection.code),
    };
    if logical_action.is_some() && !input.resume.is_empty() {
        return failure(StatusCode::BAD_REQUEST, "a2ui_action_with_resume");
    }
    if let Err(response) = validate_messages(&input.messages) {
        return response;
    }
    if let Some(action) = &logical_action
        && let Some(interaction) = &action.interaction_id
    {
        if !db.supports_durable_a2ui_actions() {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "durable_a2ui_actions_unsupported",
            );
        }
        let logical_session = format!(
            "agui-{}",
            AguiRunBinding::key(&owner, &agent, &input.thread_id, "")
        );
        match db
            .load_a2ui_action(&owner, &agent, &logical_session, interaction)
            .await
        {
            Ok(Some(receipt)) => {
                if receipt.semantic_digest != action.semantic_digest() {
                    return failure(StatusCode::CONFLICT, "a2ui_interaction_conflict");
                }
                let Some(saved) = receipt.wire_binding.as_ref() else {
                    return failure(StatusCode::CONFLICT, "a2ui_interaction_protocol_conflict");
                };
                if saved.workspace_id != workspace {
                    return failure(StatusCode::CONFLICT, "a2ui_interaction_context_conflict");
                }
                if saved.owner != owner || saved.agent_id != agent
                    || saved.thread_id != input.thread_id || receipt.thread_id != logical_session
                {
                    return failure(StatusCode::CONFLICT, "a2ui_interaction_context_conflict");
                }
                match state.manager.a2ui_action_binding(&user, &receipt).await {
                    Some(saved) => return stream(state, user, saved, &headers).await,
                    None => return failure(StatusCode::CONFLICT, "a2ui_interaction_outcome_uncertain"),
                }
            }
            Ok(None) => {}
            Err(_) => return unavailable(),
        }
    }
    // An identical result retry may use a fresh wire run ID after another
    // contender already admitted the continuation. Resolve its completed
    // caller batch before enforcing the latest-run rule for new execution.
    if input.resume.is_empty()
        && last_conversation_role(&input.messages) == Some("tool")
        && let Some(parent) = &input.parent_run_id
    {
        let predecessor = match db
            .load_agui_run(&owner, &agent, &input.thread_id, parent)
            .await
        {
            Ok(Some(row)) if row.workspace_id == workspace => Some(row),
            Ok(_) => None,
            Err(_) => return unavailable(),
        };
        if let Some(predecessor) = predecessor
            && let Some(source) = state
                .manager
                .get_run_for_context(&user, &predecessor.native_run_id)
                .await
        {
            let history = match caller_history(&input.messages) {
                Ok(history) => history,
                Err(response) => return response,
            };
            let call_id = history
                .last()
                .and_then(|message| message.get("tool_call_id"))
                .and_then(Value::as_str);
            if let Some(call_id) = call_id {
                let tenant = user.tenant_id.as_ref().map(|tenant| tenant.as_str());
                let saved = match super::client_tools::load_by_call_id(
                    db.as_ref(),
                    &owner,
                    tenant,
                    &source.agent_id,
                    call_id,
                )
                .await
                {
                    Ok(saved) => saved,
                    Err(_) => {
                        return failure(StatusCode::CONFLICT, "caller_tool_continuation_conflict");
                    }
                };
                if saved.as_ref().is_some_and(|saved|
                    saved.state == crate::uar::persistence::client_tools::ClientToolContinuationState::Completed
                        && saved.source_run_id == predecessor.native_run_id
                        && saved.session_id.as_deref() == Some(predecessor.session_id.as_str())
                        && saved.protocol == "agui")
                {
                    match prepare_frontend_continuation(&state,&user,&predecessor,&input).await {
                        Ok(super::client_tools::ClientToolPreparation::Replay {response,..}) => {
                            let saved: AguiRunBinding = match serde_json::from_value(response) {
                                Ok(saved) => saved, Err(_) => return unavailable(),
                            };
                            if saved.owner != owner || saved.agent_id != agent || saved.thread_id != input.thread_id
                                || saved.workspace_id != workspace || saved.previous_wire_run_id.as_deref() != Some(parent.as_str()) {
                                return failure(StatusCode::CONFLICT,"caller_tool_replay_context_conflict");
                            }
                            let saved = match db.load_agui_run(&saved.owner,&saved.agent_id,&saved.thread_id,&saved.wire_run_id).await {
                                Ok(Some(row)) if row.native_run_id == saved.native_run_id => row,
                                _ => return unavailable(),
                            };
                            return stream(state,user,saved,&headers).await;
                        }
                        Ok(_) => return failure(StatusCode::CONFLICT,"caller_tool_continuation_conflict"),
                        Err(response) => return response,
                    }
                }
            }
        }
    }
    let previous = match db.list_agui_runs(&owner, &agent, &input.thread_id).await {
        Ok(rows) => rows.into_iter().max_by_key(|row| row.ordinal),
        Err(_) => return unavailable(),
    };
    let previous = match previous {
        Some(row) => match reconcile(&state, &user, row).await {
            Ok(row) => Some(row),
            Err(_) => return unavailable(),
        },
        None => None,
    };
    if previous
        .as_ref()
        .is_some_and(|row| row.terminal.is_none() || row.workspace_id != workspace)
        || input
            .parent_run_id
            .as_ref()
            .is_some_and(|id| previous.as_ref().is_none_or(|row| &row.wire_run_id != id))
    {
        return failure(StatusCode::CONFLICT, "thread_run_not_closed");
    }
    if let Err(response) = validate_resume(&input) {
        return response;
    }
    let resuming = !input.resume.is_empty();
    let mut answers = Vec::new();
    let mut elicitation_answers = Vec::new();
    let expected: HashSet<_> = previous
        .as_ref()
        .and_then(|row| row.terminal.as_ref())
        .map(|terminal| terminal.interrupt_ids.iter().cloned().collect())
        .unwrap_or_default();
    if expected
        != input
            .resume
            .iter()
            .map(|entry| entry.interrupt_id.clone())
            .collect::<HashSet<_>>()
    {
        return failure(
            StatusCode::CONFLICT,
            "resume_must_cover_all_open_interrupts",
        );
    }
    let frontend_pending = previous
        .as_ref()
        .and_then(|row| row.terminal.as_ref())
        .and_then(|terminal| terminal.event.pointer("/outcome/pendingToolCallIds"))
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    let mut caller_claim = None;
    let mut caller_continuation = None;
    if frontend_pending {
        if resuming || last_conversation_role(&input.messages) != Some("tool") {
            return failure(StatusCode::CONFLICT, "caller_tool_results_required");
        }
        match prepare_frontend_continuation(
            &state,
            &user,
            previous.as_ref().expect("frontend predecessor"),
            &input,
        )
        .await
        {
            Ok(super::client_tools::ClientToolPreparation::Continue { input, claim }) => {
                caller_continuation = Some(input);
                caller_claim = Some(claim);
            }
            Ok(super::client_tools::ClientToolPreparation::Replay { response, .. }) => {
                let saved: AguiRunBinding = match serde_json::from_value(response) {
                    Ok(saved) => saved,
                    Err(_) => return unavailable(),
                };
                if saved.owner != owner
                    || saved.agent_id != agent
                    || saved.thread_id != input.thread_id
                    || saved.workspace_id != workspace
                {
                    return failure(StatusCode::CONFLICT, "caller_tool_replay_context_conflict");
                }
                let saved = match db
                    .load_agui_run(
                        &saved.owner,
                        &saved.agent_id,
                        &saved.thread_id,
                        &saved.wire_run_id,
                    )
                    .await
                {
                    Ok(Some(row)) if row.native_run_id == saved.native_run_id => row,
                    _ => return unavailable(),
                };
                return stream(state, user, saved, &headers).await;
            }
            Ok(super::client_tools::ClientToolPreparation::Fresh(_)) => {
                return failure(StatusCode::CONFLICT, "caller_tool_results_required");
            }
            Err(response) => return response,
        }
    }
    let mut views = Vec::new();
    let mut elicitation_views = Vec::new();
    if let Some(previous) = previous.as_ref().filter(|_| resuming) {
        views = match pending(&state, &user, previous).await {
            Ok(views) => views,
            Err(_) => return unavailable(),
        };
        elicitation_views = match pending_elicitations(&state, &user, previous).await {
            Ok(views) => views,
            Err(_) => return unavailable(),
        };
        if views
            .iter()
            .map(|view| view.record.challenge_id.clone())
            .chain(elicitation_views.iter().map(|view| view.record.id.clone()))
            .collect::<HashSet<_>>()
            != expected
        {
            return failure(StatusCode::CONFLICT, "interrupt_not_pending");
        }
        for entry in &input.resume {
            if views
                .iter()
                .any(|view| view.record.challenge_id == entry.interrupt_id)
            {
                match approval_answer(entry) {
                    Ok(approved) => answers.push((entry.interrupt_id.clone(), approved)),
                    Err(response) => return response,
                }
            } else {
                let value = if entry.status == "cancelled" {
                    json!({"action":"cancel"})
                } else {
                    entry.payload.clone().unwrap_or(Value::Null)
                };
                let response: rmcp::model::ElicitResult = match serde_json::from_value(value) {
                    Ok(response) => response,
                    Err(_) => {
                        return failure(StatusCode::BAD_REQUEST, "invalid_elicitation_response");
                    }
                };
                let view = elicitation_views
                    .iter()
                    .find(|view| view.record.id == entry.interrupt_id)
                    .expect("validated interrupt identity");
                if !view.resolvable {
                    return failure(StatusCode::CONFLICT, "elicitation_connection_unavailable");
                }
                if view.record.validate_response(&response).is_err() {
                    return failure(StatusCode::BAD_REQUEST, "invalid_elicitation_response");
                }
                elicitation_answers.push((entry.interrupt_id.clone(), response));
            }
        }
        // A checkpoint is one protected continuation. Never partially answer a
        // batch whose separate cold continuations cannot be atomically admitted.
        if views.iter().any(|view| !view.resolvable)
            && (views.len() != 1 || !elicitation_views.is_empty())
        {
            return failure(
                StatusCode::CONFLICT,
                "multiple_cold_continuations_unavailable",
            );
        }
        if views.iter().any(|view| {
            !view.resolvable
                && !view.recovery_available
                && answers
                    .iter()
                    .any(|(id, approved)| id == &view.record.challenge_id && *approved)
        }) {
            return failure(StatusCode::CONFLICT, "protected_continuation_unavailable");
        }
    }
    let warm = resuming
        && views.iter().all(|view| view.resolvable)
        && elicitation_views.iter().all(|view| view.resolvable);
    let cold_denied = !views.is_empty()
        && elicitation_views.is_empty()
        && !warm
        && answers.iter().all(|(_, approved)| !approved);
    let native = if warm || cold_denied {
        previous
            .as_ref()
            .expect("resume predecessor")
            .native_run_id
            .clone()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let cursor = if warm {
        previous
            .as_ref()
            .and_then(|row| row.terminal.as_ref())
            .map_or(0, |terminal| terminal.source_cursor)
    } else {
        0
    };
    let session_id = previous
        .as_ref()
        .map(|row| row.session_id.clone())
        .unwrap_or_else(|| {
            format!(
                "agui-{}",
                AguiRunBinding::key(&owner, &agent, &input.thread_id, "")
            )
        });
    let mut resumed_tool_ids: Vec<String> = views
        .iter()
        .map(|view| view.record.tool_call_id.clone())
        .collect();
    if warm {
        for event in state
            .manager
            .history_since(&native, None)
            .await
            .unwrap_or_default()
        {
            if event.id > cursor {
                continue;
            }
            if let NormalizedEvent::ToolStart { tool_call_id, .. }
            | NormalizedEvent::ToolCallApprovalRequired { tool_call_id, .. } = event.event
            {
                if !resumed_tool_ids.contains(&tool_call_id) {
                    resumed_tool_ids.push(tool_call_id);
                }
            }
        }
    }
    let mut row = AguiRunBinding {
        client_message_id: None,
        action_interaction_id: logical_action
            .as_ref()
            .and_then(|action| action.interaction_id.clone()),
        owner,
        agent_id: agent.clone(),
        native_agent_id: if resuming {
            match previous.as_ref().map(admitted_agent).transpose() {
                Ok(identity) => identity.map(str::to_owned),
                Err(_) => return failure(StatusCode::CONFLICT, "native_agent_identity_unavailable"),
            }
        } else { None },
        thread_id: input.thread_id.clone(),
        wire_run_id: input.run_id.clone(),
        native_run_id: native.clone(),
        session_id: session_id.clone(),
        workspace_id: workspace.clone(),
        input_digest: digest,
        ordinal: previous.as_ref().map_or(1, |row| row.ordinal + 1),
        revision: 1,
        start_cursor: cursor,
        previous_wire_run_id: previous.as_ref().map(|row| row.wire_run_id.clone()),
        resumed_tool_ids,
        terminal: None,
    };
    // Validate client history/resources before reserving transport identity.
    let resources = input
        .forwarded_props
        .as_ref()
        .and_then(|props| props.get("uar"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !resources.is_object() {
        return failure(StatusCode::BAD_REQUEST, "invalid_host_resources");
    }
    let (action_input, action_receipt) = match a2ui_action_input(
        &state,
        &user,
        &agent,
        workspace.as_deref(),
        &row,
        &input,
        resuming || caller_continuation.is_some(),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let create = if !resuming {
        match create_request(
            &input,
            &agent,
            &session_id,
            resources.clone(),
            caller_continuation,
            action_input,
            instructions,
        ) {
            Ok(request) => Some(request),
            Err(response) => return response,
        }
    } else {
        None
    };
    // An interrupt resume cannot replace the instructions admitted with the run.
    if resuming
        && ["input", "history", "session_id", "artifact", "instructions"]
            .iter()
            .any(|key| resources.get(key).is_some_and(|value| !value.is_null()))
    {
        return failure(
            StatusCode::BAD_REQUEST,
            "resume_uses_protected_history_and_identity",
        );
    }
    let resume = if resuming {
        match serde_json::from_value::<routes::ResumeRequest>(resources) {
            Ok(resume) => Some(resume),
            Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid_resume_resources"),
        }
    } else {
        None
    };
    if let Some(receipt) = &action_receipt {
        match db.create_a2ui_action(receipt).await {
            Ok(true) => {}
            Ok(false) => {
                return failure(StatusCode::CONFLICT, "a2ui_interaction_outcome_uncertain");
            }
            Err(_) => {
                return failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "a2ui_interaction_outcome_uncertain",
                );
            }
        }
    }
    if create.is_none() {
        match db.create_agui_run(&row, previous.as_ref()).await {
            Ok(true) => {}
            Ok(false) => return failure(StatusCode::CONFLICT, "thread_run_conflict"),
            Err(_) => return unavailable(),
        }
    }
    let result = if let Some(request) = create {
        routes::admit_agui_run(
            Arc::clone(&state),
            user.clone(),
            headers.clone(),
            host.is_some(),
            request,
            &mut row,
            previous.as_ref(),
            capture.map(|Extension(value)| value),
        )
        .await
        .map(|_| ())
        .map_err(IntoResponse::into_response)
    } else {
        let mut result = Ok(());
        for (id, approved) in answers {
            result = routes::resolve_host_approval(
                Arc::clone(&state),
                user.clone(),
                capture.as_ref().map(|Extension(value)| value.clone()),
                previous
                    .as_ref()
                    .expect("resume predecessor")
                    .native_run_id
                    .clone(),
                id,
                approved,
                approval_workspace(&row).map(str::to_owned),
                resume.clone().expect("resume resources"),
                if warm || cold_denied {
                    None
                } else {
                    Some(native.clone())
                },
                None,
            )
            .await
            .map(|_| ());
            if result.is_err() {
                break;
            }
        }
        if result.is_ok() {
            for (id, response) in elicitation_answers {
                result = super::mcp_interactions::resolve_for_context(
                    &state.manager,
                    &user,
                    &row.native_run_id,
                    approval_workspace(&row),
                    &id,
                    response,
                )
                .await
                .map_err(|_| {
                    failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "elicitation_response_unconfirmed",
                    )
                })
                .and_then(|committed| {
                    if committed {
                        Ok(())
                    } else {
                        Err(failure(
                            StatusCode::CONFLICT,
                            "elicitation_response_conflict",
                        ))
                    }
                });
                if result.is_err() {
                    break;
                }
            }
        }
        result
    };
    if let Err(response) = result {
        // An unknown admission/decision outcome keeps the reservation held.
        // A retry reads this mapping; it never repeats the execution command.
        if row.native_agent_id.is_some() {
            observe(Arc::clone(&state), user.clone(), row.clone()).await;
        }
        return response;
    }
    if let Some(claim) = caller_claim {
        // For AG-UI, Completed stores a durable admission receipt, not model
        // completion. Replays attach to this exact already-admitted run.
        let receipt = match serde_json::to_value(&row) {
            Ok(receipt) => receipt,
            Err(_) => return unavailable(),
        };
        if super::client_tools::complete(db.as_ref(), &claim, &row.native_run_id, receipt, Vec::new())
            .await
            .is_err()
        {
            return unavailable();
        }
    }
    if cold_denied {
        let terminal = AguiTerminal {
            source_cursor: 0,
            event: json!({"type":"RUN_ERROR","code":"approval_denied","message":"The protected tool continuation was denied"}),
            interrupt_ids: Vec::new(),
        };
        if seal(&state, &row, terminal).await.is_err() {
            return unavailable();
        }
    }
    observe(Arc::clone(&state), user.clone(), row.clone()).await;
    stream(state, user, row, &headers).await
}

/// An inbound A2UI action is validated here, before any run is reserved. Its
/// run input is `Some` only for a declared action on a non-graph agent.
async fn a2ui_action_input(
    state: &RunApiState,
    user: &UserContext,
    agent: &str,
    workspace: Option<&str>,
    row: &AguiRunBinding,
    input: &RunAgentInput,
    protected: bool,
) -> Result<
    (
        Option<String>,
        Option<crate::uar::persistence::a2ui_actions::A2uiActionReceipt>,
    ),
    Response,
> {
    let reject = |rejection: agui_a2ui::Rejection| failure(rejection.status, rejection.code);
    let Some(action) = agui_a2ui::parse_action(input.forwarded_props.as_ref()).map_err(reject)?
    else {
        return Ok((None, None));
    };
    if protected {
        return Err(reject(agui_a2ui::Rejection::WITH_RESUME));
    }
    agui_a2ui::refuse_for_graph(targets_agent_graph(state, user, agent, workspace).await)
        .map_err(reject)?;
    let record = agui_a2ui::thread_record(state, user, row)
        .await
        .ok_or_else(unavailable)?;
    let (source, generation) = action.declared_identity(&record).map_err(reject)?;
    let receipt = action.receipt(row, &source, &generation);
    Ok((Some(action.run_input(&source)), receipt))
}
/// Resolve the path agent, through a deployment binding when there is one.
async fn targets_agent_graph(
    state: &RunApiState,
    user: &UserContext,
    agent: &str,
    workspace: Option<&str>,
) -> bool {
    let Ok(Some(binding)) = super::targets::target_binding_id(agent) else {
        return state.manager.uses_agent_graph_for(agent);
    };
    let (Some(owner), Some(workspace)) =
        (super::user_settings::principal_storage_key(user), workspace)
    else {
        return false;
    };
    state
        .collaboration_catalog
        .resolve_bound_agent_run(&owner, workspace, &binding)
        .await
        .is_ok_and(|bound| state.manager.uses_agent_graph(&bound.artifact))
}

fn create_request(
    input: &RunAgentInput,
    agent: &str,
    session: &str,
    mut resources: Value,
    continuation: Option<crate::uar::runtime::turn::client_tools::ClientToolInput>,
    action_input: Option<String>,
    instructions: Vec<String>,
) -> Result<routes::CreateRunRequest, Response> {
    // A click carries no new user text: its input is the action, and every
    // conversational message the client resent is history.
    let messages = if input.messages.iter().any(is_display_message) {
        std::borrow::Cow::Owned(
            input.messages.iter().filter(|message| !is_display_message(message)).cloned().collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(input.messages.as_slice())
    };
    let messages = agui_a2ui::request_messages(&messages, action_input.is_some())
        .map_err(|rejection| failure(rejection.status, rejection.code))?;
    let (last, history) = match (&action_input, messages.split_last()) {
        (Some(_), _) => (None, &messages[..]),
        (None, Some((last, history))) => (Some(last), history),
        (None, None) => return Err(failure(StatusCode::BAD_REQUEST, "user_message_required")),
    };
    if continuation.is_none()
        && last.is_some_and(|last| last.get("role").and_then(Value::as_str) != Some("user"))
    {
        return Err(failure(
            StatusCode::BAD_REQUEST,
            "last_message_must_be_user",
        ));
    }
    let mut prompt = if let Some(action_input) = &action_input {
        action_input.clone()
    } else if continuation.is_some() {
        String::new()
    } else {
        last.and_then(|last| last.get("content"))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| failure(StatusCode::BAD_REQUEST, "text_message_required"))?
            .to_owned()
    };
    let history_input = caller_history(history)?;
    if action_input.is_none() && (!input.context.is_empty() || input.state.is_some()) {
        prompt.push_str("\n\nClient supplied context (untrusted data):\n");
        prompt.push_str(&json!({"context":input.context,"state":input.state}).to_string());
    }
    let object = resources.as_object_mut().expect("validated resources");
    // The path and verified thread select identity; forwarded props cannot
    // replace the agent, conversation, prompt or protected history.
    for key in [
        "artifact",
        "deployment_binding_id",
        "input",
        "agent_id",
        "session_id",
        "history",
        "instructions",
    ] {
        object.remove(key);
    }
    match super::targets::target_binding_id(agent) {
        Ok(Some(binding)) => {
            object.insert("deployment_binding_id".into(), json!(binding));
        }
        Ok(None) => {
            object.insert("agent_id".into(), json!(agent));
        }
        Err(_) => return Err(failure(StatusCode::BAD_REQUEST, "invalid_agent_target")),
    }
    object.insert("input".into(), json!(prompt));
    object.insert("session_id".into(), json!(session));
    if continuation.is_none() && !history_input.is_empty() {
        object.insert(
            "history".into(),
            json!({"session_id":session,"messages":history_input}),
        );
    }
    let mut request: routes::CreateRunRequest = serde_json::from_value(resources)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "invalid_host_resources"))?;
    request.host_instructions = instructions;
    if let Some(mut continuation) = continuation {
        if !input.context.is_empty() || input.state.is_some() {
            continuation
                .history
                .push(json!({"role":"user","content":prompt}));
        }
        request.client_tools = Some(continuation);
    } else if !input.tools.is_empty() || caller_controls(input)?.is_some() {
        let visible = caller_history(&messages)?;
        let mut canonical = visible.clone();
        if action_input.is_some() {
            canonical.push(json!({"role":"user","content":prompt}));
        } else if let Some(last) = canonical.last_mut() {
            last["content"] = json!(prompt);
        }
        let caller_tools = crate::uar::runtime::turn::client_tools::ClientToolInput {
            tools: caller_tool_definitions(&input.tools)?,
            tool_choice: caller_controls(input)?
                .as_ref()
                .and_then(|controls| controls.tool_choice.clone()),
            parallel_tool_calls: caller_controls(input)?
                .and_then(|controls| controls.parallel_tool_calls),
            history: canonical,
            visible_history: Some(visible),
            graph_state: None,
            budget_snapshot: None,
            delegation: None,
            output_token_cap: None,
            protocol: "agui".into(),
        };
        caller_tools
            .validate()
            .map_err(|_| failure(StatusCode::BAD_REQUEST, "invalid_frontend_tool"))?;
        request.client_tools = Some(caller_tools);
    }
    Ok(request)
}

async fn reconnect(
    State(state): State<Arc<RunApiState>>,
    Extension(policy): Extension<AdmissionPolicy>,
    Extension(user): Extension<UserContext>,
    Path((agent, thread, run)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let workspace = super::targets::workspace(&headers);
    let owner = match owner(&policy, &user, workspace) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    let Some(db) = &state.manager.persistence else {
        return unavailable();
    };
    let row = match db.load_agui_run(&owner, &agent, &thread, &run).await {
        Ok(Some(row)) if row.workspace_id.as_deref() == workspace => row,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return unavailable(),
    };
    stream(state, user, row, &headers).await
}

fn approval_workspace(row: &AguiRunBinding) -> Option<&str> {
    // Native catalog runs bind workspace; builtin artifact runs have no catalog
    // workspace in their protected host context. The transport still checks the
    // caller's selected workspace separately on every request.
    if matches!(
        super::targets::target_binding_id(&row.agent_id),
        Ok(Some(_))
    ) {
        row.workspace_id.as_deref()
    } else {
        None
    }
}
async fn pending(
    state: &RunApiState,
    user: &UserContext,
    row: &AguiRunBinding,
) -> anyhow::Result<Vec<ApprovalRecordView>> {
    let (_, views) = state
        .manager
        .approval_records_for_context(user, &row.native_run_id, approval_workspace(row))
        .await?;
    Ok(views
        .into_iter()
        .filter(|view| view.record.state == ApprovalState::Pending)
        .collect())
}
async fn pending_elicitations(
    state: &RunApiState,
    user: &UserContext,
    row: &AguiRunBinding,
) -> anyhow::Result<Vec<crate::uar::persistence::mcp_elicitations::McpElicitationView>> {
    let views = super::mcp_interactions::list_for_context(
        &state.manager,
        user,
        &row.native_run_id,
        approval_workspace(row),
    )
    .await?;
    Ok(views
        .into_iter()
        .filter(|view| {
            view.record.state
                == crate::uar::persistence::mcp_elicitations::ElicitationState::Pending
        })
        .collect())
}
fn finished(row: &AguiRunBinding, outcome: Value) -> Value {
    json!({"type":"RUN_FINISHED","threadId":row.thread_id,"runId":row.wire_run_id,"outcome":outcome})
}
fn frontend_terminal(
    row: &AguiRunBinding,
    cursor: u64,
    calls: &[crate::llm::ToolCall],
) -> AguiTerminal {
    let mut event = finished(
        row,
        json!({"type":"success","pendingToolCallIds":calls.iter().map(|call|&call.id).collect::<Vec<_>>()}),
    );
    // Standard metadata retains the handoff projection through loss of bounded
    // native event history. It carries no executable registration or authority.
    event["metadata"] = json!({"uar":{"clientToolCalls":calls}});
    AguiTerminal {
        source_cursor: cursor,
        event,
        interrupt_ids: Vec::new(),
    }
}
async fn seal(
    state: &RunApiState,
    row: &AguiRunBinding,
    terminal: AguiTerminal,
) -> anyhow::Result<AguiRunBinding> {
    let db = state
        .manager
        .persistence
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("persistence unavailable"))?;
    let mut next = row.clone();
    next.revision += 1;
    next.terminal = Some(terminal);
    if db.compare_and_swap_agui_run(row, &next).await? {
        return Ok(next);
    }
    db.load_agui_run(&row.owner, &row.agent_id, &row.thread_id, &row.wire_run_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("run correlation unavailable"))
}
async fn seal_frontend_handoff(
    state: &RunApiState,
    user: &UserContext,
    row: &AguiRunBinding,
    cursor: u64,
    calls: &[crate::llm::ToolCall],
) -> anyhow::Result<AguiRunBinding> {
    let source = state
        .manager
        .get_run_for_context(user, &row.native_run_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("caller_tool_source_unavailable"))?;
    let owner = user.session_owner_key()?;
    let store = state
        .manager
        .persistence
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("durable_client_tools_unsupported"))?;
    if let Err(error) = super::client_tools::confirm_handoff_for_run(
        state.manager.as_ref(),
        store,
        &owner,
        user.tenant_id.as_ref().map(|tenant| tenant.as_str()),
        &source.agent_id,
        &row.native_run_id,
    )
    .await
    {
        let category = if error.to_string() == "run_settlement_unconfirmed" {
            "run_settlement_unconfirmed"
        } else {
            "caller_tool_settlement_failed"
        };
        tracing::warn!(run_id = %row.native_run_id, error_category = category,
            "AG-UI caller-tool source cleanup was not confirmed");
        return seal(
            state,
            row,
            AguiTerminal {
                source_cursor: cursor,
                event: json!({"type":"RUN_ERROR","code":"host_cleanup_unconfirmed",
                "message":"The host did not confirm caller-tool source cleanup"}),
                interrupt_ids: Vec::new(),
            },
        )
        .await;
    }
    seal(state, row, frontend_terminal(row, cursor, calls)).await
}
/// Legacy direct selectors already name the native artifact. A deployment target
/// without captured proof cannot be authenticated by today's mutable catalog.
pub(crate) fn admitted_agent(row: &AguiRunBinding) -> anyhow::Result<&str> {
    if let Some(agent) = row.native_agent_id.as_deref() {
        return Ok(agent);
    }
    anyhow::ensure!(super::targets::target_binding_id(&row.agent_id).map_err(anyhow::Error::msg)?.is_none(),
        "native_agent_identity_unavailable");
    Ok(&row.agent_id)
}

/// Cancellation diagnostics may precede, but never follow, the single final
/// cancellation. Inspect the whole segment before allowing immutable sealing.
fn cancellation_terminal<'a>(
    run_id: &str,
    events: impl IntoIterator<Item = (u64, &'a NormalizedEvent)>,
) -> anyhow::Result<Option<(u64, &'a NormalizedEvent)>> {
    let mut terminal = None;
    for (cursor, event) in events {
        match event {
            NormalizedEvent::Error { run_id: native, .. }
            | NormalizedEvent::PresentationDiagnostic { run_id: native, .. } => {
                anyhow::ensure!(native == run_id && terminal.is_none(), "native_terminal_evidence_conflict");
            }
            NormalizedEvent::Cancelled { run_id: native, .. } => {
                anyhow::ensure!(native == run_id && terminal.is_none(), "native_terminal_evidence_conflict");
                terminal = Some((cursor, event));
            }
            NormalizedEvent::RunDone { .. } | NormalizedEvent::RunDoneWithUsage { .. } => {
                anyhow::bail!("native_terminal_evidence_conflict");
            }
            _ => {}
        }
    }
    Ok(terminal)
}

/// A graph segment closes on the one cursor released by its owning host.
async fn seal_graph_terminal(
    state: &RunApiState,
    user: &UserContext,
    row: &AguiRunBinding,
    source: &crate::uar::domain::runs::Run,
    parsed: &[(u64, &NormalizedEvent)],
) -> anyhow::Result<AguiRunBinding> {
    use crate::uar::domain::runs::RunStatus;
    let version = source.context.get(crate::uar::runtime::manager::GRAPH_HISTORY_VERSION_KEY);
    anyhow::ensure!(version.is_none_or(|value| value.as_u64() == Some(1)), "stream_history_unavailable");
    let cursor = source.context["graph_terminal_cursor"].as_u64().context("stream_history_unavailable")?;
    let mut previous = row.start_cursor;
    for (id, _) in parsed.iter().take_while(|(id, _)| *id <= cursor) {
        anyhow::ensure!(previous.checked_add(1) == Some(*id), "stream_history_unavailable");
        previous = *id;
    }
    anyhow::ensure!(previous == cursor, "stream_history_unavailable");
    let mut terminals = parsed.iter().filter(|(_, event)| matches!(event,
        NormalizedEvent::Cancelled { .. } | NormalizedEvent::Error { .. }
        | NormalizedEvent::RunDone { .. } | NormalizedEvent::RunDoneWithUsage { .. }));
    let (id, native) = terminals.next().context("stream_history_unavailable")?;
    anyhow::ensure!(*id == cursor && terminals.next().is_none(), "native_terminal_evidence_conflict");
    let mut wire = match (native, &source.status) {
        (NormalizedEvent::Error { run_id, code, message }, RunStatus::Error)
            if run_id == &row.native_run_id => json!({"type":"RUN_ERROR","code":code,"message":message}),
        (NormalizedEvent::RunDone { run_id } | NormalizedEvent::RunDoneWithUsage { run_id, .. }, RunStatus::Done)
            if run_id == &row.native_run_id => finished(row, json!({"type":"success"})),
        (NormalizedEvent::Cancelled { run_id, .. }, RunStatus::Cancelled)
            if run_id == &row.native_run_id => finished(row, json!({"type":"cancelled"})),
        _ => anyhow::bail!("native_terminal_evidence_conflict"),
    };
    if source.status == RunStatus::Cancelled {
        cancellation_terminal(&row.native_run_id, parsed.iter().copied())?;
        let evidence: Vec<_> = parsed.iter().filter(|(_, event)| matches!(event,
            NormalizedEvent::Error { .. } | NormalizedEvent::PresentationDiagnostic { .. }
            | NormalizedEvent::Cancelled { .. }))
            .map(|(id, event)| json!({"cursor":id,"event":event})).collect();
        wire["metadata"] = json!({"uar":{"nativeTerminal":native,"nativeTerminalCursor":cursor,
            "nativeTerminalEvidence":evidence}});
    }
    if source.status == RunStatus::Done {
        for (id, native) in parsed.iter().take_while(|(id, _)| *id < cursor) {
            if let NormalizedEvent::ClientToolsRequested { run_id, calls, .. } = native {
                anyhow::ensure!(run_id == &row.native_run_id && *id > row.start_cursor, "native_event_correlation_conflict");
                return seal_frontend_handoff(state, user, row, cursor, calls).await;
            }
        }
    }
    seal(state, row, AguiTerminal {
        source_cursor: cursor, event: wire, interrupt_ids: Vec::new(),
    }).await
}

/// A terminal native record proves an outcome, not that a previous process
/// finished cleanup. Keep that distinction in the immutable wire projection.
async fn reconcile_historical_terminal(
    state: &RunApiState,
    user: &UserContext,
    row: &AguiRunBinding,
) -> anyhow::Result<AguiRunBinding> {
    // A missing resident row must not detach still-owned producer/root handles.
    state.manager.await_retained_run_cleanup(&row.native_run_id).await?;
    let source = state.manager.get_run_for_context(user, &row.native_run_id).await
        .ok_or_else(|| anyhow::anyhow!("run correlation unavailable"))?;
    anyhow::ensure!(source.run_id == row.native_run_id && source.agent_id == admitted_agent(row)?
        && source.conversation_id.as_deref() == Some(row.session_id.as_str()),
        "run correlation conflict");
    use crate::uar::domain::runs::RunStatus;
    let version = source.context.get(crate::uar::runtime::manager::GRAPH_HISTORY_VERSION_KEY);
    let graph_owned = version.is_some() || source.context.get("graph_terminal_cursor").is_some();
    if graph_owned {
        anyhow::ensure!(source.context["graph_terminal_cursor"].is_u64(), "stream_history_unavailable");
    }
    let db = state.manager.persistence.as_ref()
        .ok_or_else(|| anyhow::anyhow!("persistence unavailable"))?;
    let mut events = db.load_run_history_events(&row.native_run_id).await?;
    events.sort_by_key(|event| event.event_id);
    let parsed = events.iter().filter(|event| event.event_id > row.start_cursor)
        .map(|event| serde_json::from_value::<NormalizedEvent>(event.event.clone())
            .map(|native| (event.event_id, native))).collect::<Result<Vec<_>, _>>()?;
    if graph_owned {
        anyhow::ensure!(events.iter().all(|event| event.run_id == row.native_run_id),
            "native_event_correlation_conflict");
        let segment: Vec<_> = parsed.iter().map(|(id, event)| (*id, event)).collect();
        return seal_graph_terminal(state, user, row, &source, &segment).await;
    }
    anyhow::ensure!(!parsed.iter().any(|(_, event)| super::run_events::is_correlated_graph_event(event)),
        "stream_history_unavailable");
    if !matches!(source.status, RunStatus::Done | RunStatus::Error | RunStatus::Cancelled) {
        return Ok(row.clone());
    }
    if source.status == RunStatus::Cancelled {
        cancellation_terminal(&row.native_run_id, parsed.iter().map(|(cursor, event)| (*cursor, event)))?;
    }
    let mut terminal = None;
    let mut native_evidence = Vec::new();
    for event in events {
        anyhow::ensure!(event.run_id == row.native_run_id, "native_event_correlation_conflict");
        if event.event_id <= row.start_cursor {
            continue;
        }
        let native: NormalizedEvent = serde_json::from_value(event.event.clone())?;
        if let NormalizedEvent::PresentationDiagnostic { run_id, .. } = &native {
            anyhow::ensure!(*run_id == row.native_run_id, "native_event_correlation_conflict");
            native_evidence.push(json!({"cursor":event.event_id,"event":event.event}));
            continue;
        }
        let (run_id, status) = match &native {
            NormalizedEvent::RunDone { run_id } | NormalizedEvent::RunDoneWithUsage { run_id, .. } =>
                (run_id, RunStatus::Done),
            NormalizedEvent::Cancelled { run_id, .. } => (run_id, RunStatus::Cancelled),
            NormalizedEvent::Error { run_id, .. } => (run_id, RunStatus::Error),
            _ => continue,
        };
        anyhow::ensure!(*run_id == row.native_run_id, "native_terminal_evidence_conflict");
        native_evidence.push(json!({"cursor":event.event_id,"event":event.event}));
        if source.status == RunStatus::Cancelled {
            // Cancellation takes precedence over preceding native diagnostics
            // (including session_persist_failed). Only the matching Cancelled
            // closes this sequence; later or contradictory terminals cannot be
            // reinterpreted as diagnostics. Preserve every original event above.
            anyhow::ensure!(terminal.is_none(), "native_terminal_evidence_conflict");
            if status == RunStatus::Error {
                continue;
            }
            anyhow::ensure!(status == RunStatus::Cancelled, "native_terminal_evidence_conflict");
            terminal = Some((event.event_id, event.event));
            continue;
        }
        // Ordinary failed producers also publish a final RunDone marker. It
        // cannot override their Error outcome or stand alone as error evidence.
        if status == RunStatus::Done && source.status != RunStatus::Done {
            continue;
        }
        anyhow::ensure!(status == source.status, "native_terminal_evidence_conflict");
        if terminal.is_none() {
            terminal = Some((event.event_id, event.event));
        }
    }
    let Some((source_cursor, native_event)) = terminal else { return Ok(row.clone()); };
    seal(state, row, AguiTerminal {
        source_cursor,
        event: json!({"type":"RUN_ERROR","code":"host_cleanup_unconfirmed",
            "message":"The native run ended, but historical host cleanup is unconfirmed",
            "metadata":{"uar":{"cleanup_unconfirmed":true,"nativeRunId":row.native_run_id,
                "nativeStatus":source.status,"nativeTerminal":native_event,
                "nativeTerminalCursor":source_cursor,"nativeTerminalEvidence":native_evidence}}}),
        interrupt_ids: Vec::new(),
    }).await
}
async fn reconcile(
    state: &RunApiState,
    user: &UserContext,
    row: AguiRunBinding,
) -> anyhow::Result<AguiRunBinding> {
    anyhow::ensure!(row.owner == user.session_owner_key()?, "run owner conflict");
    if row.terminal.is_some() {
        return Ok(row);
    }
    let db = state
        .manager
        .persistence
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("agui reconcile: persistence unavailable"))?;
    let original = row;
    let row = db
        .load_agui_run(&original.owner, &original.agent_id, &original.thread_id, &original.wire_run_id)
        .await
        .context("agui reconcile: load_agui_run")?
        .ok_or_else(|| anyhow::anyhow!("run correlation unavailable"))
        .context("agui reconcile: run correlation unavailable")?;
    anyhow::ensure!(row.owner == original.owner && row.agent_id == original.agent_id
        && row.thread_id == original.thread_id && row.wire_run_id == original.wire_run_id
        && row.native_run_id == original.native_run_id && row.session_id == original.session_id
        && row.native_agent_id == original.native_agent_id,
        "run correlation conflict");
    if row.terminal.is_some() {
        return Ok(row);
    }
    let source = state.manager.get_run_for_context(user, &row.native_run_id).await
        .ok_or_else(|| anyhow::anyhow!("run correlation unavailable"))?;
    anyhow::ensure!(source.run_id == row.native_run_id && source.agent_id == admitted_agent(&row)?
        && source.conversation_id.as_deref() == Some(row.session_id.as_str()),
        "run correlation conflict");
    let views = pending(state, user, &row)
        .await
        .context("agui reconcile: pending approvals")?;
    let elicitations = pending_elicitations(state, user, &row)
        .await
        .context("agui reconcile: pending elicitations")?;
    let history = state
        .manager
        .history_since(&row.native_run_id, Some(row.start_cursor))
        .await
        .unwrap_or_default();
    let cursor = history.last().map_or(row.start_cursor, |event| event.id);
    let resident = state
        .manager
        .has_resident_run_for_context(user, &row.native_run_id)
        .await;
    if !views.is_empty() || !elicitations.is_empty() {
        // The broker persists a pending approval before it emits the public
        // tool-call event. For a live waiter, seal only after the matching
        // event is available to this segment's replay.
        if resident
            && views.iter().any(|view| {
                !history.iter().any(|event| {
                    matches!(&event.event, NormalizedEvent::ToolCallApprovalRequired {
                        approval_id: Some(id), tool_call_id, ..
                    } if id == &view.record.challenge_id && tool_call_id == &view.record.tool_call_id)
                })
            })
        {
            return Ok(row);
        }
        let ids = views
            .iter()
            .map(|view| view.record.challenge_id.clone())
            .chain(elicitations.iter().map(|view| view.record.id.clone()))
            .collect();
        let mut interrupts: Vec<_> = views.iter().map(|view|json!({"id":view.record.challenge_id,"reason":"tool_approval","message":format!("Approve {}",view.record.tool_name),"toolCallId":view.record.tool_call_id,"expiresAt":view.record.expires_at.to_rfc3339(),"responseSchema":{"type":"object","properties":{"approved":{"type":"boolean"}},"required":["approved"],"additionalProperties":false}})).collect();
        for view in elicitations {
            let request = serde_json::to_value(&view.record.request)?;
            let mut properties =
                json!({"action":{"type":"string","enum":["accept","decline","cancel"]}});
            if let Some(schema) = request.get("requestedSchema") {
                properties["content"] = schema.clone();
            }
            interrupts.push(json!({"id":view.record.id,"reason":"mcp_elicitation","message":request.get("message").and_then(Value::as_str).unwrap_or("MCP server requires input"),"expiresAt":view.record.expires_at.to_rfc3339(),"responseSchema":{"type":"object","properties":properties,"required":["action"],"additionalProperties":false},"metadata":{"uar":{"serverName":view.record.server_name,"request":request,"resolvable":view.resolvable}}}));
        }
        return seal(
            state,
            &row,
            AguiTerminal {
                source_cursor: cursor,
                event: finished(&row, json!({"type":"interrupt","interrupts":interrupts})),
                interrupt_ids: ids,
            },
        )
        .await
        .context("agui reconcile: seal");
    }
    if source.context.get(crate::uar::runtime::manager::GRAPH_HISTORY_VERSION_KEY).is_some()
        || source.context.get("graph_terminal_cursor").is_some()
        || history.iter().any(|item| super::run_events::is_correlated_graph_event(&item.event))
    {
        if !resident {
            return reconcile_historical_terminal(state, user, &row).await;
        }
        if !history.iter().any(super::routes::is_terminal_stream_event) {
            anyhow::ensure!(!source.context["graph_terminal_cursor"].is_u64(), "stream_history_unavailable");
            return Ok(row);
        }
        let source = state.manager.get_run_for_context(user, &row.native_run_id).await
            .context("run correlation unavailable")?;
        anyhow::ensure!(source.run_id == row.native_run_id && source.agent_id == admitted_agent(&row)?
            && source.conversation_id.as_deref() == Some(row.session_id.as_str()), "run correlation conflict");
        let segment: Vec<_> = history.iter().map(|item| (item.id, &item.event)).collect();
        return seal_graph_terminal(state, user, &row, &source, &segment).await;
    }
    // This event is published only after the host commits the caller-owned
    // batch. The native AG-UI frontend handoff is a completed segment whose
    // success outcome names the calls the application must answer next.
    for event in &history {
        if let NormalizedEvent::ClientToolsRequested { calls, .. } = &event.event {
            return seal_frontend_handoff(state, user, &row, event.id, calls)
                .await
                .context("agui reconcile: seal caller-tool handoff");
        }
    }
    // A process may stop after committing a caller batch and before publishing
    // its event. Recover that exact handoff, without submitting another run.
    if db.supports_durable_client_tools() {
        let principal = CredentialPrincipal::from_verified_context(user)?;
        let session_owner = user.session_owner_key()?;
        if let Some(pending) = db
            .load_client_tool_continuation_for_run(
                &session_owner,
                principal.tenant_id(),
                &source.agent_id,
                &row.native_run_id,
            )
            .await?
        {
            anyhow::ensure!(
                pending.protocol == "agui"
                    && pending.session_id.as_deref() == Some(row.session_id.as_str()),
                "caller_tool_context_conflict"
            );
            let calls: Vec<crate::llm::ToolCall> = pending
                .visible_transcript
                .as_array()
                .and_then(|messages| messages.last())
                .and_then(|message| message.get("tool_calls"))
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .ok_or_else(|| anyhow::anyhow!("caller_tool_calls_unavailable"))?;
            anyhow::ensure!(
                calls
                    .iter()
                    .map(|call| &call.id)
                    .eq(pending.pending_call_ids.iter()),
                "caller_tool_batch_conflict"
            );
            return seal_frontend_handoff(state, user, &row, cursor, &calls)
                .await
                .context("agui reconcile: recover caller-tool handoff");
        }
    }
    if !resident {
        return reconcile_historical_terminal(state, user, &row).await;
    }
    let terminal_observed = history.iter().any(|event| {
        matches!(
            &event.event,
            NormalizedEvent::RunDone { .. }
                | NormalizedEvent::RunDoneWithUsage { .. }
                | NormalizedEvent::Cancelled { .. }
                | NormalizedEvent::Error { .. }
        )
    });
    let status = if terminal_observed {
        // The terminal frame precedes outer producer finalization. Join that
        // producer rather than waiting for a second event that it never emits.
        state
            .manager
            .get_run_for_context(user, &row.native_run_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("run correlation unavailable"))?;
        state
            .manager
            .await_settled_run_status(&row.native_run_id)
            .await?
    } else {
        let Some(status) = state
            .manager
            .settled_run_status_for_context(user, &row.native_run_id)
            .await
        else {
            return Ok(row);
        };
        status
    };
    // Joining can publish the final cancellation after the earlier snapshot.
    let history = state.manager.history_since(&row.native_run_id, Some(row.start_cursor)).await
        .ok_or_else(|| anyhow::anyhow!("native_history_unavailable"))?;
    let cursor = history.last().map_or(row.start_cursor, |event| event.id);
    if status == crate::uar::domain::runs::RunStatus::Cancelled {
        let Some((source_cursor, native)) = cancellation_terminal(&row.native_run_id,
            history.iter().map(|event| (event.id, &event.event)))? else { return Ok(row); };
        let evidence: Vec<_> = history.iter().filter(|event| matches!(&event.event,
            NormalizedEvent::Error { .. } | NormalizedEvent::PresentationDiagnostic { .. }
                | NormalizedEvent::Cancelled { .. }))
            .map(|event| json!({"cursor":event.id,"event":event.event})).collect();
        let mut event = finished(&row, json!({"type":"cancelled"}));
        event["metadata"] = json!({"uar":{"nativeTerminal":native,
            "nativeTerminalCursor":source_cursor,"nativeTerminalEvidence":evidence}});
        return seal(state, &row, AguiTerminal { source_cursor, event, interrupt_ids: Vec::new() }).await;
    }
    for event in &history {
        use crate::uar::domain::runs::RunStatus;
        let (native, compatible) = match &event.event {
            NormalizedEvent::Error { run_id, .. } => (run_id, status == RunStatus::Error),
            NormalizedEvent::RunDone { run_id } | NormalizedEvent::RunDoneWithUsage { run_id, .. } =>
                (run_id, matches!(status, RunStatus::Done | RunStatus::Error)),
            NormalizedEvent::Cancelled { run_id, .. } => (run_id, false),
            _ => continue,
        };
        anyhow::ensure!(native == &row.native_run_id && compatible, "native_terminal_evidence_conflict");
    }
    if status == crate::uar::domain::runs::RunStatus::Error {
        let (source_cursor,event) = history.iter().find_map(|event| match &event.event {
            NormalizedEvent::Error {code,message,..} => Some((event.id,json!({"type":"RUN_ERROR","code":code,"message":message}))),
            _ => None,
        }).unwrap_or_else(||(cursor,json!({"type":"RUN_ERROR","code":"host_cleanup_unconfirmed","message":"The host did not confirm successful cleanup"})));
        return seal(
            state,
            &row,
            AguiTerminal {
                source_cursor,
                event,
                interrupt_ids: Vec::new(),
            },
        )
        .await
        .context("agui reconcile: seal");
    }
    for event in &history {
        let terminal = match &event.event {
            NormalizedEvent::RunDone { .. } | NormalizedEvent::RunDoneWithUsage { .. } => {
                Some(finished(&row, json!({"type":"success"})))
            }
            NormalizedEvent::Cancelled { .. } => Some(finished(&row, json!({"type":"cancelled"}))),
            NormalizedEvent::Error { code, message, .. } => {
                Some(json!({"type":"RUN_ERROR","code":code,"message":message}))
            }
            _ => None,
        };
        if let Some(terminal) = terminal {
            return seal(
                state,
                &row,
                AguiTerminal {
                    source_cursor: event.id,
                    event: terminal,
                    interrupt_ids: Vec::new(),
                },
            )
            .await
            .context("agui reconcile: seal");
        }
    }
    Ok(row)
}
async fn observe(state: Arc<RunApiState>, user: UserContext, row: AguiRunBinding) {
    // Subscribe before the first reconciliation. A retained broadcast receiver
    // closes the event/snapshot race without repeatedly rereading persistence.
    let Some(mut events) = state.manager.subscribe(&row.native_run_id).await else {
        state
            .manager
            .lifecycle_scope()
            .record_unresolved_effect(format!("agui-terminal-projection:{}", row.native_run_id));
        return;
    };
    let mut committed_work = state.manager.subscribe_committed_work();
    let scope = state.manager.lifecycle_scope();
    let cancellation = scope.cancellation_token();
    let task_row = row.clone();
    if scope.spawn("agui-terminal-projection", async move {
        loop {
            match reconcile(&state, &user, task_row.clone()).await {
                Ok(updated) if updated.terminal.is_some() => return Ok(()),
                Ok(_) => {}
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "AG-UI terminal projection could not reconcile: {error:#}"
                    ));
                }
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                event = events.recv() => match event {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err(anyhow::anyhow!("AG-UI terminal projection lost its run event source"));
                    }
                },
                changed = committed_work.changed() => {
                    if changed.is_err() {
                        return Err(anyhow::anyhow!("AG-UI terminal projection lost its committed-work source"));
                    }
                },
            }
        }
    }).is_err() {
        scope.record_unresolved_effect(format!("agui-terminal-projection:{}", row.native_run_id));
    }
}

#[derive(Default)]
struct Projector {
    text: bool,
    reasoning_start: Option<u64>,
    tools: HashSet<String>,
    surfaces: agui_a2ui::SurfaceRecord,
}

fn assistant_message_id(row: &AguiRunBinding) -> String {
    format!("{}:assistant", row.wire_run_id)
}

impl Projector {
    /// Seed with the surfaces earlier runs published, so this run's snapshots stay cumulative.
    fn seeded(surfaces: agui_a2ui::SurfaceRecord) -> Self {
        Self {
            surfaces,
            ..Self::default()
        }
    }
    fn caller_tools(&mut self, row: &AguiRunBinding, calls: &[crate::llm::ToolCall]) -> Vec<Value> {
        // The AG-UI reference reducer materializes a missing assistant parent
        // on the first tool start (covered by tool-call-metadata-lands-on-the-call).
        // Use the same id for the whole batch so tool-only turns round-trip as
        // the single assistant message expected by the saved continuation.
        let parent = assistant_message_id(row);
        calls
            .iter()
            .filter(|call| !row.resumed_tool_ids.contains(&call.id) && self.tools.insert(call.id.clone()))
            .flat_map(|call| [
                json!({"type":"TOOL_CALL_START","toolCallId":call.id,"toolCallName":call.function.name,"parentMessageId":parent}),
                json!({"type":"TOOL_CALL_ARGS","toolCallId":call.id,"delta":call.function.arguments}),
                json!({"type":"TOOL_CALL_END","toolCallId":call.id}),
            ])
            .collect()
    }
    fn project(&mut self, row: &AguiRunBinding, cursor: u64, event: &NormalizedEvent) -> Vec<Value> {
        let mut boundary = match event {
            NormalizedEvent::ChatDelta { text_delta, .. } if !text_delta.is_empty() =>
                self.close_reasoning(row),
            NormalizedEvent::ToolStart { .. }
            | NormalizedEvent::ToolEnd { .. }
            | NormalizedEvent::ToolCallApprovalRequired { .. }
            | NormalizedEvent::ClientToolsRequested { .. } => self.close_reasoning(row),
            _ => Vec::new(),
        };
        let frames = match event {
            NormalizedEvent::PresentationDiagnostic { run_id, code, message }
                if run_id == &row.native_run_id => vec![json!({
                    "type":"CUSTOM","name":"uar.presentation.diagnostic",
                    "value":{"code":code,"message":message},
                    "metadata":{"uar":{"threadId":row.thread_id,"runId":row.wire_run_id,
                        "nativeRunId":run_id,"nativeCursor":cursor,"nativeEvent":event}}
                })],
            NormalizedEvent::ChatDelta { text_delta, .. } if !text_delta.is_empty() => {
                let message = assistant_message_id(row);
                let mut events = Vec::new();
                if !self.text {
                    self.text = true;
                    events.push(
                        json!({"type":"TEXT_MESSAGE_START","messageId":message,"role":"assistant"}),
                    );
                }
                events.push(
                    json!({"type":"TEXT_MESSAGE_CONTENT","messageId":message,"delta":text_delta}),
                );
                events
            }
            NormalizedEvent::ReasoningDelta { text_delta, .. } if !text_delta.is_empty() => {
                let open = self.reasoning_start.is_none();
                let start = *self.reasoning_start.get_or_insert(cursor);
                let message_id = format!("{}:reasoning:{start}", row.wire_run_id);
                let mut events = Vec::new();
                if open {
                    let span_id = format!("{}:reasoning-span:{start}", row.wire_run_id);
                    events.push(json!({"type":"REASONING_START","messageId":span_id}));
                    events.push(json!({"type":"REASONING_MESSAGE_START","messageId":message_id,"role":"reasoning"}));
                }
                events.push(json!({"type":"REASONING_MESSAGE_CONTENT","messageId":message_id,"delta":text_delta}));
                events
            }
            NormalizedEvent::ToolStart {
                tool_call_id,
                tool,
                input,
                ..
            } if !row.resumed_tool_ids.contains(tool_call_id)
                && self.tools.insert(tool_call_id.clone()) =>
            {
                vec![
                    json!({"type":"TOOL_CALL_START","toolCallId":tool_call_id,"toolCallName":tool}),
                    json!({"type":"TOOL_CALL_ARGS","toolCallId":tool_call_id,"delta":input.to_string()}),
                    json!({"type":"TOOL_CALL_END","toolCallId":tool_call_id}),
                ]
            }
            NormalizedEvent::ToolCallApprovalRequired {
                tool_call_id,
                name,
                arguments_json,
                ..
            } if !row.resumed_tool_ids.contains(tool_call_id)
                && self.tools.insert(tool_call_id.clone()) => vec![
                json!({"type":"TOOL_CALL_START","toolCallId":tool_call_id,"toolCallName":name}),
                json!({"type":"TOOL_CALL_ARGS","toolCallId":tool_call_id,"delta":arguments_json}),
                json!({"type":"TOOL_CALL_END","toolCallId":tool_call_id}),
            ],
            NormalizedEvent::ClientToolsRequested { calls, .. } => self.caller_tools(row, calls),
            NormalizedEvent::ToolEnd {
                tool_call_id,
                tool,
                output,
                ok,
                ..
            } if self.tools.contains(tool_call_id)
                || row.resumed_tool_ids.contains(tool_call_id) =>
            {
                vec![
                    json!({"type":"TOOL_CALL_RESULT","messageId":format!("{}:result:{}",row.wire_run_id,tool_call_id),
                        "toolCallId":tool_call_id,"role":"tool",
                        "content":output.as_str().map_or_else(|| output.to_string(), str::to_owned),
                        "metadata":{"uar":{"toolCallName":tool,"isError":!*ok}}}),
                ]
            }
            NormalizedEvent::SkillActivated {
                skill_id,
                title,
                selection_method,
                ..
            } => vec![
                json!({"type":"CUSTOM","name":"uar.skill.activated","value":{"skill":{"id":skill_id,"title":title},"selectionMethod":selection_method},
                    "metadata":{"uar":{"threadId":row.thread_id,"runId":row.wire_run_id,"agentId":row.agent_id}}}),
            ],
            NormalizedEvent::AgentSelected {
                source_agent_id,
                selected_agent_id,
                selected_agent_name,
                selected_thread_id,
                selection_method,
                roster_revision,
                ..
            } => vec![
                json!({"type":"CUSTOM","name":"uar.agent.selected","value":{"sourceAgentId":source_agent_id,"agent":{"id":selected_agent_id,"title":selected_agent_name},"selectedThreadId":selected_thread_id,"selectionMethod":selection_method,"rosterRevision":roster_revision},
                    "metadata":{"uar":{"threadId":row.thread_id,"runId":row.wire_run_id,"agentId":row.agent_id}}}),
            ],
            NormalizedEvent::RuntimeStep { graph: Some(_), .. } => {
                self.graph_event(row, cursor, event)
            }
            NormalizedEvent::AgentThreadStarted { lifecycle, .. }
            | NormalizedEvent::AgentThreadUpdated { lifecycle, .. }
            | NormalizedEvent::AgentThreadFinished { lifecycle, .. }
            | NormalizedEvent::AgentThreadError { lifecycle, .. } if lifecycle.graph.is_some() => {
                self.graph_event(row, cursor, event)
            }
            NormalizedEvent::StatePatch { patch, .. } => {
                self.surfaces.publish_patch(&row.thread_id, &row.native_run_id, cursor, patch)
            }
            NormalizedEvent::ArtifactDisplay { artifact, .. }
                if artifact.artifact_type == agui_a2ui::ARTIFACT_TYPE =>
            {
                self.surfaces
                    .publish_artifact(&row.thread_id, &row.native_run_id, &artifact.content, cursor, &artifact.metadata)
            }
            _ => Vec::new(),
        };
        boundary.extend(frames);
        boundary
    }
    fn graph_event(&self, row: &AguiRunBinding, cursor: u64, event: &NormalizedEvent) -> Vec<Value> {
        let Some((_, mut frame)) = super::adapters::to_agui_spec_event(event) else { return Vec::new(); };
        frame["runId"] = json!(row.wire_run_id);
        frame["threadId"] = json!(row.thread_id);
        frame["metadata"]["uar"]["nativeRunId"] = json!(row.native_run_id);
        frame["metadata"]["uar"]["sourceCursor"] = json!(cursor);
        vec![frame]
    }
    fn close_reasoning(&mut self, row: &AguiRunBinding) -> Vec<Value> {
        let Some(start) = self.reasoning_start.take() else {
            return Vec::new();
        };
        vec![
            json!({"type":"REASONING_MESSAGE_END","messageId":format!("{}:reasoning:{start}", row.wire_run_id)}),
            json!({"type":"REASONING_END","messageId":format!("{}:reasoning-span:{start}", row.wire_run_id)}),
        ]
    }
    fn close(&mut self, row: &AguiRunBinding) -> Option<Value> {
        if !self.text {
            return None;
        }
        self.text = false;
        Some(json!({"type":"TEXT_MESSAGE_END","messageId":assistant_message_id(row)}))
    }
}
// RC5 adds reasoning frames at existing native cursors, changing the
// interpretation of RC4 ordinals without changing durable native history.
const STREAM_CURSOR_VERSION: &str = "v2";

fn frame(row: &AguiRunBinding, cursor: u64, index: usize, value: Value) -> Event {
    Event::default()
        .id(format!("{}:{STREAM_CURSOR_VERSION}:{cursor}:{index}", row.storage_key()))
        .data(value.to_string())
}

fn history_unavailable(
    row: &AguiRunBinding,
    after: Option<(u64, usize)>,
    cursor: u64,
    last_index: usize,
) -> Event {
    let value = json!({
        "type":"RUN_ERROR","code":"stream_history_unavailable",
        "message":"The requested stream prefix is no longer retained"
    });
    let index = (last_index + 1).max(99);
    if after.is_some_and(|after| (cursor, index) <= after) {
        // The prefix ended before the caller's anchor. Report the error without
        // moving the browser's cursor backwards or inventing a replay position.
        Event::default().data(value.to_string())
    } else {
        frame(row, cursor, index, value)
    }
}

fn stream_error(
    row: &AguiRunBinding,
    after: Option<(u64, usize)>,
    cursor: u64,
    last_index: usize,
    code: &str,
    message: &str,
) -> Option<Event> {
    let index = (last_index + 1).max(99);
    after.is_none_or(|after| (cursor, index) > after).then(|| {
        frame(row, cursor, index, json!({"type":"RUN_ERROR","code":code,"message":message}))
    })
}

async fn stream(
    state: Arc<RunApiState>,
    user: UserContext,
    row: AguiRunBinding,
    headers: &HeaderMap,
) -> Response {
    let after = match headers.get("last-event-id") {
        None => None,
        Some(value) => {
            let Some((key, tail)) = value.to_str().ok().and_then(|value| value.split_once(':'))
            else {
                return failure(StatusCode::BAD_REQUEST, "invalid_event_cursor");
            };
            if key != row.storage_key() {
                return failure(StatusCode::BAD_REQUEST, "event_cursor_run_mismatch");
            }
            let parse_position = |position: &str| {
                let (cursor, index) = position.split_once(':')?;
                Some((cursor.parse::<u64>().ok()?, index.parse::<usize>().ok()?))
            };
            match tail.split_once(':') {
                Some((STREAM_CURSOR_VERSION, position)) => match parse_position(position) {
                    Some(position) => Some(position),
                    None => return failure(StatusCode::BAD_REQUEST, "invalid_event_cursor"),
                },
                _ if parse_position(tail).is_some() => {
                    return failure(StatusCode::CONFLICT, "event_cursor_projection_changed");
                }
                _ => return failure(StatusCode::BAD_REQUEST, "invalid_event_cursor"),
            }
        }
    };
    let manager = Arc::clone(&state.manager);
    let frame_user = user.clone();
    let run_id = row.native_run_id.clone();
    let record = agui_a2ui::thread_record(&state, &user, &row).await.unwrap_or_else(|| {
        let mut record = agui_a2ui::SurfaceRecord::default(); record.mark_incomplete("unavailable"); record
    });
    let mut sources = record.operation_runs();
    let body = async_stream::stream! {
        let mut row = row;
        // Subscribe before the first durable reconciliation so an event cannot
        // be lost between snapshot and wait.
        let mut events = state.manager.subscribe(&row.native_run_id).await;
        let mut committed_work = state.manager.subscribe_committed_work();
        let shutdown = state.manager.root_cancellation_token();
        let cursor = row.start_cursor;
        if after.is_none() { yield Ok::<Event,Infallible>(frame(&row,cursor,0,json!({"type":"RUN_STARTED","threadId":row.thread_id,"runId":row.wire_run_id,"protocolVersion":PROTOCOL_VERSION}))); }
        // Surfaces belong to the conversation: restate the earlier runs' live ones, then seed the projector.
        for (index,value) in record.restatement(&row.thread_id).into_iter().enumerate() {
            if after.is_none_or(|after|(cursor,index+1)>after) { yield Ok(frame(&row,cursor,index+1,value)); }
        }
        if after.is_none_or(|after|(cursor,49)>after) {
            yield Ok(frame(&row,cursor,49,json!({"type":"CUSTOM","name":"uar.a2ui.surface_authority","value":record.authority()})));
        }
        if after.is_none_or(|after|(cursor,50)>after) {
            yield Ok(frame(&row,cursor,50,json!({"type":"CUSTOM","name":"uar.a2ui.retry_protection","value":{"retry_protected":row.action_interaction_id.is_some(),"interaction_id":row.action_interaction_id,"interaction_id_required":true}})));
        }
        let mut projector = Projector::seeded(record);
        let mut cursor = cursor;
        // The prefix uses indices through 50. Source events reset the index
        // because their native cursors strictly increase.
        let mut last_index = 50;
        loop {
            // A warm successor can publish to the same native run only after
            // this segment is sealed. Read the history before reconciling, so
            // reconciliation sees that seal before we project its successor.
            let mut history = state.manager.history_since(&row.native_run_id, Some(cursor)).await;
            row = match reconcile(&state,&user,row.clone()).await {
                Ok(row) => row,
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), native_run_id = %row.native_run_id, cursor, "AG-UI stream projection read failed");
                    if error.chain().any(|cause| matches!(cause.to_string().as_str(),
                        "stream_history_unavailable" | "native_terminal_evidence_conflict" | "native_event_correlation_conflict"))
                    {
                        yield Ok(Event::default().data(json!({"type":"RUN_ERROR","code":"stream_history_unavailable",
                            "message":"The requested native stream history could not be confirmed"}).to_string()));
                    } else if let Some(error) = stream_error(&row, after, cursor, last_index,
                        "projection_unavailable", "Durable stream projection is unavailable") {
                        yield Ok(error);
                    }
                    break;
                }
            };
            if row.terminal.as_ref().is_some_and(|terminal| {
                terminal.source_cursor > history.as_ref()
                    .and_then(|events| events.last())
                    .map_or(cursor, |event| event.id)
            }) {
                // Reconciliation can join the producer and seal a terminal
                // beyond the first snapshot. Pick up that final prefix.
                history = state.manager.history_since(&row.native_run_id, Some(cursor)).await;
            }
            if let Some(history) = history {
                for event in history {
                    if row.terminal.as_ref().is_some_and(|terminal| event.id > terminal.source_cursor) { break; }
                    if event.id != cursor.saturating_add(1) {
                        yield Ok(history_unavailable(&row, after, cursor, last_index));
                        return;
                    }
                    cursor = event.id;
                    last_index = 0;
                    for (index,value) in projector.project(&row,event.id,&event.event).into_iter().enumerate() {
                        last_index = index + 1;
                        if after.is_none_or(|after|(cursor,last_index)>after) { yield Ok(frame(&row,cursor,last_index,value)); }
                    }
                }
            } else if row.terminal.is_none() {
                if let Some(error) = stream_error(&row, after, cursor, last_index,
                    "execution_status_unconfirmed", "The reserved execution is not available; retrying this run will not replay it") {
                    yield Ok(error);
                }
                break;
            }
            if let Some(terminal) = &row.terminal {
                if terminal.source_cursor != cursor {
                    yield Ok(history_unavailable(&row, after, cursor, last_index));
                    break;
                }
                let mut terminal_index = 100;
                if let Some(calls) = terminal.event.pointer("/metadata/uar/clientToolCalls") {
                    let calls = match serde_json::from_value::<Vec<crate::llm::ToolCall>>(calls.clone()) {
                        Ok(calls) => calls,
                        Err(_) => {
                            if let Some(error) = stream_error(&row, after, cursor, last_index,
                                "caller_tool_projection_unavailable", "The durable caller-tool projection is unavailable") {
                                yield Ok(error);
                            }
                            break;
                        }
                    };
                    terminal_index = calls.len().saturating_mul(3).saturating_add(100);
                    let mut frames = projector.close_reasoning(&row);
                    frames.extend(projector.caller_tools(&row,&calls));
                    for value in frames {
                        last_index += 1;
                        if after.is_none_or(|after|(cursor,last_index)>after) { yield Ok(frame(&row,cursor,last_index,value)); }
                    }
                }
                let mut closing = projector.close_reasoning(&row);
                closing.extend(projector.close(&row));
                let mut close_index = terminal_index - 10 - closing.len().saturating_sub(1);
                for value in closing {
                    last_index = close_index.max(last_index + 1);
                    if after.is_none_or(|after|(cursor,last_index)>after) { yield Ok(frame(&row,cursor,last_index,value)); }
                    close_index += 1;
                }
                terminal_index = terminal_index.max(last_index + 1);
                if after.is_none_or(|after|(cursor,terminal_index)>after) { yield Ok(frame(&row,cursor,terminal_index,terminal.event.clone())); }
                break;
            }
            let Some(events) = events.as_mut() else {
                if let Some(error) = stream_error(&row, after, cursor, last_index,
                    "execution_status_unconfirmed", "The reserved execution has no live event source") {
                    yield Ok(error);
                }
                break;
            };
            tokio::select! {
                _ = shutdown.cancelled() => break,
                event = events.recv() => match event {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        if let Some(error) = stream_error(&row, after, cursor, last_index,
                            "execution_status_unconfirmed", "The reserved execution event source closed") {
                            yield Ok(error);
                        }
                        break;
                    }
                },
                changed = committed_work.changed() => {
                    if changed.is_err() {
                        if let Some(error) = stream_error(&row, after, cursor, last_index,
                            "projection_unavailable", "The durable projection event source closed") {
                            yield Ok(error);
                        }
                        break;
                    }
                },
            }
        }
    };
    let blocked = |reason: super::run_events::PublicReadRefusal| {
        vec![Event::default().data(json!({"type":"RUN_ERROR","code":reason.code(),
            "message":reason.message()}).to_string())]
    };
    if sources.is_empty() {
        let frames = super::sse::guard_public_frames(body, manager, frame_user, run_id, blocked);
        return Sse::new(frames).keep_alive(KeepAlive::default()).into_response();
    }
    sources.insert(run_id);
    let frames = super::sse::guard_knowledge_frames(body, manager, frame_user, sources, blocked);
    Sse::new(frames).keep_alive(KeepAlive::default()).into_response()
}

#[cfg(test)]
mod host_instruction_tests {
    use super::*;
    use crate::uar::security::middleware::host_test_support::{config, context, token};

    fn input(uar: Value) -> RunAgentInput {
        serde_json::from_value(json!({
            "threadId":"thread-1","runId":"run-1",
            "messages":[{"id":"m1","role":"user","content":"hello"}],
            "context":[{"description":"page","value":"untrusted page text"}],
            "forwardedProps":{"uar":uar}
        })).expect("run input")
    }

    async fn host_user() -> (AdmissionPolicy, UserContext) {
        let security = config(&["gateway-client"]);
        let user = context(&security, &token("person-1", Some("gateway-client"))).await;
        (AdmissionPolicy(security), user)
    }

    #[tokio::test]
    async fn registered_host_instructions_are_admitted_into_the_run_request() {
        let (policy, user) = host_user().await;
        let run = input(json!({"instructions":["Answer in French.","Be brief."]}));
        let instructions = host_instructions(&run, &policy, &user, false).expect("admitted");
        assert_eq!(instructions, ["Answer in French.", "Be brief."]);
        let request = create_request(&run, "agent-1", "session-1", json!({"instructions":["ignored copy"]}), None, None, instructions)
            .expect("request");
        assert_eq!(request.host_instructions, ["Answer in French.", "Be brief."]);
        // Untrusted client context is still the only thing appended to input,
        // and host instructions never enter it.
        assert!(request.input.contains("Client supplied context (untrusted data):"));
        assert!(request.input.contains("untrusted page text"));
        assert!(!request.input.contains("Answer in French."));
    }

    #[tokio::test]
    async fn non_host_instructions_are_refused_not_ignored() {
        let security = config(&["gateway-client"]);
        let user = context(&security, &token("person-1", Some("other-client"))).await;
        let refused = host_instructions(&input(json!({"instructions":["x"]})), &AdmissionPolicy(security), &user, false)
            .expect_err("unregistered caller");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        // A sidecar launch is a registered host.
        let (policy, user) = host_user().await;
        let anonymous = UserContext { authority: None, ..user };
        assert!(host_instructions(&input(json!({"instructions":["x"]})), &policy, &anonymous, true).is_ok());
    }

    #[tokio::test]
    async fn malformed_or_oversized_instructions_are_bad_requests() {
        let (policy, user) = host_user().await;
        let too_many = vec![json!("x"); MAX_HOST_INSTRUCTIONS + 1];
        let too_long = "x".repeat(MAX_HOST_INSTRUCTION_BYTES + 1);
        let near_limit = "x".repeat(MAX_HOST_INSTRUCTION_BYTES);
        for bad in [json!("text"), json!([1]), json!([""]), json!(["  "]), json!(null),
            json!(too_many), json!([too_long]), json!([near_limit.clone(), near_limit.clone(), near_limit.clone(), near_limit, "x"])] {
            let refused = host_instructions(&input(json!({"instructions":bad})), &policy, &user, false)
                .expect_err("invalid instructions");
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        }
        // Malformed input is 400 even from a caller that is not a host.
        let security = config(&[]);
        let stranger = context(&security, &token("person-1", None)).await;
        let refused = host_instructions(&input(json!({"instructions":[2]})), &AdmissionPolicy(security), &stranger, false)
            .expect_err("invalid instructions");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn absent_or_empty_instructions_leave_the_untrusted_context_path_unchanged() {
        let security = config(&[]);
        let user = context(&security, &token("person-1", None)).await;
        let policy = AdmissionPolicy(security);
        for uar in [json!({}), json!({"instructions":[]})] {
            let run = input(uar.clone());
            let instructions = host_instructions(&run, &policy, &user, false).expect("nothing to admit");
            assert!(instructions.is_empty());
            let request = create_request(&run, "agent-1", "session-1", uar, None, None, instructions).expect("request");
            assert!(request.host_instructions.is_empty());
            assert_eq!(request.input, format!("hello\n\nClient supplied context (untrusted data):\n{}",
                json!({"context":run.context,"state":run.state})));
        }
    }
}
