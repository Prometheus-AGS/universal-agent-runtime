//! Owner-scoped, inert snapshots of the existing bounded public run history.

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{routes::RunApiState, sse::to_agui_event};
use crate::uar::{
    domain::{events::NormalizedEvent, runs::{Run, RunStatus}},
    rag::authority::{KnowledgeBlocked, KnowledgeLease},
    runtime::manager::{GRAPH_HISTORY_VERSION_KEY, RunManager, StreamEvent},
    security::claims::UserContext,
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunEventQuery {
    #[serde(default)]
    after: u64,
}

/// The payload is the existing public SSE projection, not internal authority.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PublicRunEvent {
    event_id: u64,
    event_name: &'static str,
    data: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RunEventGap {
    RetentionGap,
    CursorAhead,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunEventSnapshot {
    version: u32,
    run_id: String,
    after: u64,
    cursor: u64,
    retention: &'static str,
    first_available_event_id: Option<u64>,
    gap_reason: Option<RunEventGap>,
    events: Vec<PublicRunEvent>,
}

pub(super) fn is_correlated_graph_event(event: &NormalizedEvent) -> bool {
    match event {
        NormalizedEvent::RuntimeStep { graph, .. } => graph.is_some(),
        NormalizedEvent::AgentThreadStarted { lifecycle, .. }
        | NormalizedEvent::AgentThreadUpdated { lifecycle, .. }
        | NormalizedEvent::AgentThreadFinished { lifecycle, .. }
        | NormalizedEvent::AgentThreadError { lifecycle, .. } => lifecycle.graph.is_some(),
        _ => false,
    }
}

/// Only host-attested terminal facts may survive source revocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublicReadRefusal {
    KnowledgeBlocked,
    ToolOutcomeUnknown,
}

impl PublicReadRefusal {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::KnowledgeBlocked => KnowledgeBlocked::CODE,
            Self::ToolOutcomeUnknown => "TOOL_OUTCOME_UNKNOWN",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::KnowledgeBlocked => "Required knowledge evidence is unavailable",
            Self::ToolOutcomeUnknown => RunManager::UNKNOWN_TOOL_MESSAGE,
        }
    }

    pub(crate) fn body(self) -> Value {
        json!({"code":self.code(), "error":self.message()})
    }

    pub(crate) async fn for_run(manager: &RunManager, user: &UserContext, id: &str) -> Self {
        if manager.run_has_unknown_tool_outcome(user, id).await {
            Self::ToolOutcomeUnknown
        } else {
            Self::KnowledgeBlocked
        }
    }

    pub(crate) async fn for_runs(manager: &RunManager, user: &UserContext, ids: &BTreeSet<String>) -> Self {
        for id in ids {
            if manager.run_has_unknown_tool_outcome(user, id).await {
                return Self::ToolOutcomeUnknown;
            }
        }
        Self::KnowledgeBlocked
    }
}

impl IntoResponse for PublicReadRefusal {
    fn into_response(self) -> Response {
        let status = match self {
            Self::KnowledgeBlocked => StatusCode::FORBIDDEN,
            Self::ToolOutcomeUnknown => StatusCode::CONFLICT,
        };
        (status, Json(self.body())).into_response()
    }
}

impl std::fmt::Display for PublicReadRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

pub(crate) async fn checked_retained_knowledge(
    manager: &RunManager,
    user: &UserContext,
    sources: &BTreeSet<String>,
) -> Result<Option<KnowledgeLease>, PublicReadRefusal> {
    match manager.lease_client_knowledge_runs(user, sources).await {
        Ok(lease) => Ok(lease),
        Err(_) => Err(PublicReadRefusal::for_runs(manager, user, sources).await),
    }
}

/// Owner mismatches remain indistinguishable from an absent run.
pub(crate) enum PublicRunReadError {
    Missing,
    HistoryUnavailable,
    KnowledgeBlocked,
    ToolOutcomeUnknown,
}

impl PublicRunReadError {
    pub(crate) fn refusal(&self) -> Option<PublicReadRefusal> {
        match self {
            Self::KnowledgeBlocked => Some(PublicReadRefusal::KnowledgeBlocked),
            Self::ToolOutcomeUnknown => Some(PublicReadRefusal::ToolOutcomeUnknown),
            _ => None,
        }
    }
}

impl IntoResponse for PublicRunReadError {
    fn into_response(self) -> Response {
        match self {
            Self::Missing => StatusCode::NOT_FOUND.into_response(),
            Self::HistoryUnavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            Self::KnowledgeBlocked => PublicReadRefusal::KnowledgeBlocked.into_response(),
            Self::ToolOutcomeUnknown => PublicReadRefusal::ToolOutcomeUnknown.into_response(),
        }
    }
}

/// Bind the current middleware identity and source permissions at the public handoff.
pub(crate) async fn checked_public_run(
    manager: &RunManager,
    user: &UserContext,
    run_id: &str,
) -> Result<(Run, Option<KnowledgeLease>), PublicRunReadError> {
    let run = manager.get_run_for_context(user, run_id).await.ok_or(PublicRunReadError::Missing)?;
    let lease = match manager.authorize_run_knowledge(user, &run).await {
        Ok(lease) => lease,
        Err(_) if manager.run_has_unknown_tool_outcome(user, run_id).await => return Err(PublicRunReadError::ToolOutcomeUnknown),
        Err(_) => return Err(PublicRunReadError::KnowledgeBlocked),
    };
    Ok((run, lease))
}

/// Guard a previously authorized, finite JSON response at the HTTP body's first poll.
pub(crate) fn guard_finite_json(
    response: Response,
    initial_lease: Option<KnowledgeLease>,
    renew: impl std::future::Future<Output = Result<Option<KnowledgeLease>, PublicReadRefusal>> + Send + 'static,
    denied_body: impl FnOnce(PublicReadRefusal) -> Value + Send + 'static,
) -> Response {
    use axum::body::{Body, Bytes};
    use futures::TryStreamExt;

    if initial_lease.is_none() {
        return response;
    }
    let (mut parts, original) = response.into_parts();
    // The refusal body can have a different size after the headers have been committed.
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let body = futures::stream::once(async move {
        let bytes = axum::body::to_bytes(original, usize::MAX).await?;
        let authorization = renew.await.and_then(|lease| lease.ok_or(PublicReadRefusal::KnowledgeBlocked));
        let publication = match authorization {
            Ok(lease) => (bytes, Some(lease)),
            Err(reason) => (Bytes::from(denied_body(reason).to_string()), None),
        };
        Ok::<_, axum::Error>(publication)
    }).map_ok(|(bytes, _lease)| bytes);
    drop(initial_lease);
    Response::from_parts(parts, Body::from_stream(body))
}

pub(crate) fn guard_run_json(
    response: Response, manager: Arc<RunManager>, user: UserContext,
    sources: Vec<Run>, lease: Option<KnowledgeLease>,
) -> Response {
    guard_finite_json(response, lease, async move {
        let mut fresh = None;
        for source in sources {
            if manager.authorize_knowledge_batch_item(&user, &source, false, &mut fresh).await.is_err() {
                return Err(PublicReadRefusal::for_run(&manager, &user, &source.run_id).await);
            }
        }
        Ok(fresh)
    }, PublicReadRefusal::body)
}

/// Performs owner admission before reading a stream. Archive reads recheck
/// the exact persisted run so a previously resident snapshot cannot certify
/// the terminal cursor. An incomplete archive never supplies replay frames.
pub(crate) async fn observer_history(
    manager: &RunManager,
    user: &UserContext,
    run_id: &str,
) -> Result<(Vec<StreamEvent>, &'static str, bool), PublicRunReadError> {
    let (_source, _lease) = checked_public_run(manager, user, run_id).await?;
    let (events, retention, available) = manager.retained_history_under_lease(run_id, None).await
        .ok_or(PublicRunReadError::HistoryUnavailable)?;
    if retention != "durable-archive" {
        return Ok((events, retention, available));
    }
    let Some(source) = manager.get_run_for_context(user, run_id).await else {
        return Ok((Vec::new(), retention, false));
    };
    let mut terminals = events.iter().filter(|item| super::routes::is_terminal_stream_event(item));
    let Some(terminal) = terminals.next() else { return Ok((Vec::new(), retention, false)); };
    if source.context.get(GRAPH_HISTORY_VERSION_KEY).is_some()
        || source.context.get("graph_terminal_cursor").is_some()
    {
        let stamp = source.context["graph_terminal_cursor"].as_u64();
        if source.context.get(GRAPH_HISTORY_VERSION_KEY).is_some_and(|v| v.as_u64() != Some(1)) {
            return Ok((Vec::new(), retention, false));
        }
        let matches_outcome = match &terminal.event {
            NormalizedEvent::RunDone { run_id: native } | NormalizedEvent::RunDoneWithUsage { run_id: native, .. } =>
                native == run_id && source.status == RunStatus::Done,
            NormalizedEvent::Error { run_id: native, .. } => native == run_id && source.status == RunStatus::Error,
            NormalizedEvent::Cancelled { run_id: native, .. } => native == run_id && source.status == RunStatus::Cancelled,
            _ => false,
        };
        let prefix_len = events.partition_point(|event| event.id <= terminal.id);
        let complete = u64::try_from(prefix_len).ok() == Some(terminal.id)
            && events[..prefix_len].iter().zip(1_u64..).all(|(event, id)| event.id == id);
        if !complete || stamp != Some(terminal.id) || !matches_outcome || terminals.next().is_some() {
            return Ok((Vec::new(), retention, false));
        }
        return Ok((events.into_iter().take(prefix_len).collect(), retention, true));
    }
    // A graph receipt written before the corresponding run record is not a
    // legacy execution. Wait for both halves of the archive acknowledgement.
    if events.iter().any(|item| is_correlated_graph_event(&item.event)) {
        return Ok((Vec::new(), retention, false));
    }
    Ok((events, retention, true))
}

pub(crate) async fn snapshot(
    State(state): State<Arc<RunApiState>>,
    Extension(user): Extension<UserContext>,
    Path(run_id): Path<String>,
    Query(query): Query<RunEventQuery>,
) -> Result<Response, PublicRunReadError> {
    let (history, retention, available) = observer_history(&state.manager, &user, &run_id).await?;
    let first_available_event_id = history.first().map(|event| event.id);
    let cursor = history.last().map_or(0, |event| event.id);
    let mut gap_reason = (query.after > cursor).then_some(RunEventGap::CursorAhead);
    if !available {
        gap_reason = Some(RunEventGap::RetentionGap);
    }
    let mut previous = query.after;
    let mut events = Vec::new();
    for event in history.iter().filter(|event| event.id > query.after) {
        if event.id != previous.saturating_add(1) {
            gap_reason = Some(RunEventGap::RetentionGap);
        }
        previous = event.id;
        if let Some((event_name, data)) = to_agui_event(&event.event) {
            events.push(PublicRunEvent {
                event_id: event.id,
                event_name,
                data,
            });
        }
    }
    let (source, lease) = checked_public_run(&state.manager, &user, &run_id).await?;
    let response = Json(RunEventSnapshot {
        version: 1,
        run_id,
        after: query.after,
        cursor,
        retention,
        first_available_event_id,
        gap_reason,
        events,
    }).into_response();
    Ok(guard_run_json(response, Arc::clone(&state.manager), user, vec![source], lease))
}

pub(crate) fn snapshot_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["version", "runId", "after", "cursor", "retention", "firstAvailableEventId", "gapReason", "events"],
        "properties": {
            "version": {"type": "integer", "enum": [1]},
            "runId": {"type": "string"},
            "after": {"type": "integer", "minimum": 0},
            "cursor": {"type": "integer", "minimum": 0},
            "retention": {"type": "string", "enum": ["process-local-bounded", "durable-archive"]},
            "firstAvailableEventId": {"type": ["integer", "null"], "minimum": 1},
            "gapReason": {"type": ["string", "null"], "enum": ["retention-gap", "cursor-ahead", null]},
            "events": {
                "type": "array", "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["eventId", "eventName", "data"],
                    "properties": {
                        "eventId": {"type": "integer", "minimum": 1},
                        "eventName": {"type": "string", "description": "Existing public AG-UI SSE event name"},
                        "data": {"type": null, "description": "Existing public payload for eventName; no internal admission or credential objects"}
                    }
                }
            }
        }
    })
}
