//! ACP HTTP route definitions.
//!
//! Mounts the ACP JSON-RPC endpoint at the path configured via `acp.path`
//! (default: `/acp`). All requests are POST to the root path; SSE streaming
//! is available at `<path>/stream` for clients that support it.

use crate::uar::security::credential_capture::AuthenticatedCredentialCapture;
use super::handler::{AcpSessionStore, dispatch_with_capture};
use super::types::{JsonRpcRequest, JsonRpcResponse, RPC_PARSE_ERROR};
use crate::AppState;
use crate::uar::api::run_events::{PublicReadRefusal, checked_retained_knowledge, guard_finite_json};
use crate::uar::security::claims::UserContext;
use axum::{
    Extension, Json, Router,
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::post,
};
use futures::stream;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;

// =============================================================================
// Router builder
// =============================================================================

#[derive(Debug)]
pub struct AcpRouter {
    pub sessions: Arc<AcpSessionStore>,
    auth_required: bool,
}

impl AcpRouter {
    pub fn new(auth_required: bool) -> Self {
        Self {
            sessions: Arc::new(AcpSessionStore::new()),
            auth_required,
        }
    }

    /// Build Axum router. Call `.nest()` on the parent router with the configured path.
    pub fn into_router(self, app_state: Arc<AppState>) -> Router {
        let sessions = self.sessions;
        let auth_required = self.auth_required;
        Router::new()
            .route(
                "/",
                post({
                    let sess = Arc::clone(&sessions);
                    let state = Arc::clone(&app_state);
                    move |Extension(user): Extension<UserContext>,
                          credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
                          headers: HeaderMap,
                          Json(req): Json<serde_json::Value>| {
                        let sess = Arc::clone(&sess);
                        let state = Arc::clone(&state);
                        async move {
                            handle_rpc(req, state, sess, user, auth_required, headers, credential_capture.map(|Extension(capture)| capture)).await
                        }
                    }
                }),
            )
            .route(
                "/stream",
                post({
                    let sess = Arc::clone(&sessions);
                    let state = Arc::clone(&app_state);
                    move |Extension(user): Extension<UserContext>,
                          credential_capture: Option<Extension<AuthenticatedCredentialCapture>>,
                          headers: HeaderMap,
                          Json(req): Json<serde_json::Value>| {
                        let sess = Arc::clone(&sess);
                        let state = Arc::clone(&state);
                        async move {
                            handle_rpc_stream(req, state, sess, user, auth_required, headers, credential_capture.map(|Extension(capture)| capture)).await
                        }
                    }
                }),
            )
    }
}

// =============================================================================
// Handlers
// =============================================================================

async fn handle_rpc(
    req_val: Value,
    state: Arc<AppState>,
    sessions: Arc<AcpSessionStore>,
    user: UserContext,
    auth_required: bool,
    _headers: HeaderMap,
    credential_capture: Option<AuthenticatedCredentialCapture>,
) -> Response {
    if auth_required && user.user_id == crate::session::ANONYMOUS_SESSION_OWNER {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let req: JsonRpcRequest = match serde_json::from_value(req_val) {
        Ok(r) => r,
        Err(e) => {
            let resp = JsonRpcResponse::err(None, RPC_PARSE_ERROR, format!("Parse error: {}", e));
            return (StatusCode::OK, Json(resp)).into_response();
        }
    };
    let resp = dispatch_with_capture(req, Arc::clone(&state), sessions, &user, credential_capture).await;
    checked_json(resp, state, user).await
}

/// SSE streaming endpoint — sends ACP run events as Server-Sent Events.
async fn handle_rpc_stream(
    req_val: Value,
    state: Arc<AppState>,
    sessions: Arc<AcpSessionStore>,
    user: UserContext,
    auth_required: bool,
    headers: HeaderMap,
    credential_capture: Option<AuthenticatedCredentialCapture>,
) -> Response {
    // For non-runs/create methods, fall back to regular JSON response.
    let method = req_val.get("method").and_then(Value::as_str).unwrap_or("");
    if method != "runs/create" && method != "runs/submit_tool_results" {
        return handle_rpc(req_val, state, sessions, user, auth_required, headers, credential_capture).await;
    }

    if auth_required && user.user_id == crate::session::ANONYMOUS_SESSION_OWNER {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let req: JsonRpcRequest = match serde_json::from_value(req_val) {
        Ok(r) => r,
        Err(e) => {
            let resp = JsonRpcResponse::err(None, RPC_PARSE_ERROR, format!("Parse error: {}", e));
            return (StatusCode::OK, Json(resp)).into_response();
        }
    };

    // Start the run and subscribe to its event stream.
    let resp = dispatch_with_capture(req, Arc::clone(&state), Arc::clone(&sessions), &user, credential_capture).await;
    if resp.error.is_some() {
        return checked_json(resp, state, user).await;
    }

    // Caller-tool continuations are persisted and completed before public replay.
    if let Some(events) = resp.result.as_ref().and_then(|result| result.get("events")).and_then(Value::as_array) {
        let mut serialized = events.iter().map(|event| Event::default().data(event.to_string())).collect::<Vec<_>>();
        if let Some(result) = &resp.result {
            serialized.push(Event::default().event("acp_result").data(result.to_string()));
        }
        let replay = stream::iter(serialized.into_iter().map(Ok::<Event, Infallible>));
        let denial_id = resp.id;
        let replay = crate::uar::api::sse::guard_knowledge_frames(replay, Arc::clone(&state.run_manager),
            user, resp.knowledge_runs, move |reason| blocked_frames(denial_id, reason));
        return Sse::new(replay).into_response();
    }

    let run_id = resp
        .result
        .as_ref()
        .and_then(|r| r.get("run_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();

    let receiver = state.run_manager.subscribe(&run_id).await;
    let sse_stream = match receiver {
        Some(rx) => {
            let stream = stream::unfold(rx, |mut rx| async move {
                match rx.recv().await {
                    Ok(evt) => {
                        let data = serde_json::to_string(&evt.event).unwrap_or_default();
                        let sse = Event::default().data(data);
                        Some((Ok::<Event, Infallible>(sse), rx))
                    }
                    Err(_) => None, // Channel closed — run is done
                }
            });
            let denial_id = resp.id;
            let stream = crate::uar::api::sse::guard_public_frames(stream, Arc::clone(&state.run_manager),
                user, run_id, move |reason| blocked_frames(denial_id, reason));
            Sse::new(stream).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Run not found"})),
        )
            .into_response(),
    };
    sse_stream
}

async fn checked_json(mut packet: JsonRpcResponse, state: Arc<AppState>, user: UserContext) -> Response {
    let runs = std::mem::take(&mut packet.knowledge_runs);
    let lease = match checked_retained_knowledge(&state.run_manager, &user, &runs).await {
        Ok(lease) => lease,
        Err(reason) => return Json(super::handler::read_refusal(packet.id, reason)).into_response(),
    };
    let id = packet.id.clone();
    guard_finite_json(Json(packet).into_response(), lease, async move {
        checked_retained_knowledge(&state.run_manager, &user, &runs).await
    }, move |reason| json!(super::handler::read_refusal(id, reason)))
}

fn blocked_frames(id: Option<Value>, reason: PublicReadRefusal) -> Vec<Event> {
    vec![Event::default().event("acp_result")
        .data(json!(super::handler::read_refusal(id, reason)).to_string())]
}
