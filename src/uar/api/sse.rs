use crate::uar::domain::events::NormalizedEvent;
use crate::uar::runtime::manager::{RunManager, StreamEvent};
use super::run_events::PublicReadRefusal;
use crate::uar::security::claims::UserContext;
use std::sync::Arc;
use axum::response::sse::{Event, Sse};
use futures::{Stream, StreamExt};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::time::Duration;

#[derive(Clone, Debug)]
pub(crate) struct AguiReplaySnapshot {
    cursor: u64,
    run_id: String,
    state: Option<serde_json::Value>,
    presentation: Option<serde_json::Value>,
    messages: Vec<serde_json::Value>,
}

fn pointer_segments(path: &str) -> Option<Vec<String>> {
    if path.is_empty() {
        return Some(Vec::new());
    }
    path.strip_prefix('/').map(|pointer| {
        pointer
            .split('/')
            .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
            .collect()
    })
}

fn value_at_mut<'a>(
    mut value: &'a mut serde_json::Value,
    segments: &[String],
) -> Option<&'a mut serde_json::Value> {
    for segment in segments {
        value = match value {
            serde_json::Value::Object(object) => object.get_mut(segment)?,
            serde_json::Value::Array(array) => array.get_mut(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(value)
}

fn apply_state_patch(
    state: &mut serde_json::Value,
    patch: &[crate::uar::domain::events::StatePatchOp],
) -> bool {
    for operation in patch {
        let Some(segments) = pointer_segments(&operation.path) else {
            return false;
        };
        if segments.is_empty() {
            match operation.op.as_str() {
                "add" | "replace" => {
                    let Some(value) = operation.value.clone() else {
                        return false;
                    };
                    *state = value;
                }
                _ => return false,
            }
            continue;
        }

        let Some(key) = segments.last().cloned() else {
            return false;
        };
        let Some(parent) = value_at_mut(state, &segments[..segments.len() - 1]) else {
            return false;
        };
        match parent {
            serde_json::Value::Object(object) => match operation.op.as_str() {
                "add" => {
                    let Some(value) = operation.value.clone() else {
                        return false;
                    };
                    object.insert(key, value);
                }
                "replace" if object.contains_key(&key) => {
                    let Some(value) = operation.value.clone() else {
                        return false;
                    };
                    object.insert(key, value);
                }
                "remove" if object.remove(&key).is_some() => {}
                _ => return false,
            },
            serde_json::Value::Array(array) => {
                let index = if key == "-" {
                    array.len()
                } else if let Ok(index) = key.parse::<usize>() {
                    index
                } else {
                    return false;
                };
                match operation.op.as_str() {
                    "add" if index <= array.len() => {
                        let Some(value) = operation.value.clone() else {
                            return false;
                        };
                        array.insert(index, value);
                    }
                    "replace" if index < array.len() => {
                        let Some(value) = operation.value.clone() else {
                            return false;
                        };
                        array[index] = value;
                    }
                    "remove" if index < array.len() => {
                        array.remove(index);
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

#[must_use]
pub(crate) fn build_agui_replay_snapshot(
    run_id: &str,
    history: &[StreamEvent],
    cursor: u64,
) -> AguiReplaySnapshot {
    let mut state = serde_json::json!({
        "run": null,
        "a2ui": { "surfaces": {} }
    });
    let mut state_synchronized = true;
    let mut assistant_text = String::new();
    let mut presentation = None;

    for event in history.iter().filter(|event| event.id <= cursor) {
        if let NormalizedEvent::StatePatch { patch, .. } = &event.event {
            for op in patch {
                if op.path == "/presentation" && op.op == "add" {
                    presentation = op.value.clone();
                }
            }
        }
        match &event.event {
            NormalizedEvent::StatePatch { patch, .. } if state_synchronized => {
                state_synchronized = apply_state_patch(
                    &mut state,
                    &super::adapters::sanitize_memory_context_patch(patch),
                );
            }
            NormalizedEvent::ChatDelta { text_delta, .. } => assistant_text.push_str(text_delta),
            _ => {}
        }
    }

    let messages = if assistant_text.is_empty() {
        Vec::new()
    } else {
        vec![serde_json::json!({
            "id": format!("{run_id}:assistant"),
            "role": "assistant",
            "content": assistant_text,
        })]
    };
    AguiReplaySnapshot {
        cursor,
        run_id: run_id.to_string(),
        state: state_synchronized.then_some(state),
        presentation,
        messages,
    }
}

struct AguiSpecFrame {
    event_name: &'static str,
    payload: serde_json::Value,
    ordinal: u64,
}

#[derive(Default)]
pub(crate) struct AguiSpecProjector {
    seen_tool_calls: HashSet<String>,
    pending_tool_args: HashMap<String, Vec<AguiSpecFrame>>,
}

impl AguiSpecProjector {
    pub(crate) fn from_prefix(prefix: &[StreamEvent]) -> Self {
        let mut projector = Self::default();
        for item in prefix {
            // Earlier buffered arguments and seen tool calls determine exactly
            // which frames (and ordinals) the next native event projects.
            drop(projector.project(&item.event));
        }
        projector
    }

    fn project(&mut self, event: &NormalizedEvent) -> Vec<AguiSpecFrame> {
        if let NormalizedEvent::ToolDelta { tool_call_id, .. } = event
            && !self.seen_tool_calls.contains(tool_call_id)
        {
            if let Some((event_name, payload)) = to_agui_spec_event(event) {
                let pending = self
                    .pending_tool_args
                    .entry(tool_call_id.clone())
                    .or_default();
                pending.push(AguiSpecFrame {
                    event_name,
                    payload,
                    ordinal: 0,
                });
            }
            return Vec::new();
        }

        let tool_start = match event {
            NormalizedEvent::ToolStart {
                run_id,
                tool_call_id,
                tool,
                ..
            }
            | NormalizedEvent::ToolEnd {
                run_id,
                tool_call_id,
                tool,
                ..
            } => Some((run_id, tool_call_id, tool.as_str())),
            _ => None,
        };

        let mut frames = Vec::new();
        if let Some((run_id, tool_call_id, tool_name)) = tool_start
            && self.seen_tool_calls.insert(tool_call_id.clone())
        {
            frames.push(AguiSpecFrame {
                event_name: "TOOL_CALL_START",
                payload: serde_json::json!({
                    "type": "TOOL_CALL_START",
                    "profile": "uar.agui/1",
                    "toolCallId": tool_call_id,
                    "toolCallName": tool_name,
                    "threadId": run_id,
                    "runId": run_id,
                }),
                ordinal: 0,
            });
            frames.extend(
                self.pending_tool_args
                    .remove(tool_call_id)
                    .unwrap_or_default(),
            );
            if matches!(event, NormalizedEvent::ToolEnd { .. }) {
                frames.push(AguiSpecFrame {
                    event_name: "TOOL_CALL_END",
                    payload: serde_json::json!({
                        "type": "TOOL_CALL_END",
                        "profile": "uar.agui/1",
                        "toolCallId": tool_call_id,
                        "toolCallName": tool_name,
                        "threadId": run_id,
                        "runId": run_id,
                    }),
                    ordinal: 0,
                });
            }
        }
        if let Some((event_name, payload)) = to_agui_spec_event(event) {
            frames.push(AguiSpecFrame {
                event_name,
                payload,
                ordinal: 0,
            });
        }
        for (ordinal, frame) in frames.iter_mut().enumerate() {
            frame.ordinal = ordinal as u64;
        }
        frames
    }
}

fn replay_snapshot_events(snapshot: AguiReplaySnapshot) -> Vec<Result<Event, Infallible>> {
    let source_id = snapshot.cursor.to_string();
    let mut frames = Vec::new();
    if let Some(state) = snapshot.state {
        let mut payload = enrich_agui_spec_payload(
            "STATE_SNAPSHOT",
            serde_json::json!({
                "type": "STATE_SNAPSHOT", "profile": "uar.agui/1",
                "threadId": snapshot.run_id, "runId": snapshot.run_id,
                "snapshot": state,
            }),
            &source_id,
            1,
        );
        payload["eventId"] = serde_json::json!(format!("{source_id}:state-snapshot"));
        frames.push(Ok(Event::default()
            .event("STATE_SNAPSHOT")
            .data(payload.to_string())));
    } else if let Some(presentation) = snapshot.presentation {
        // An unrelated incomplete state patch must not fabricate a synchronized
        // global baseline or hide this independently retained full host record.
        let mut payload = enrich_agui_spec_payload(
            "CUSTOM",
            serde_json::json!({
                "type": "CUSTOM", "profile": "uar.agui/1",
                "threadId": snapshot.run_id, "runId": snapshot.run_id,
                "name": "uar.presentation.snapshot", "value": presentation,
            }),
            &source_id,
            3,
        );
        payload["eventId"] = serde_json::json!(format!("{source_id}:presentation-snapshot"));
        frames.push(Ok(Event::default()
            .event("CUSTOM")
            .data(payload.to_string())));
    }
    let mut payload = enrich_agui_spec_payload(
        "MESSAGES_SNAPSHOT",
        serde_json::json!({
            "type": "MESSAGES_SNAPSHOT", "profile": "uar.agui/1",
            "threadId": snapshot.run_id, "runId": snapshot.run_id,
            "messages": snapshot.messages,
        }),
        &source_id,
        2,
    );
    payload["eventId"] = serde_json::json!(format!("{source_id}:messages-snapshot"));
    frames.push(Ok(Event::default()
        .event("MESSAGES_SNAPSHOT")
        .data(payload.to_string())));
    frames
}

pub(crate) fn build_sse_response<S>(
    stream: S,
    agui_spec: bool,
    replay_snapshot: Option<AguiReplaySnapshot>,
    mut agui_spec_projector: AguiSpecProjector,
    manager: Arc<RunManager>,
    user: UserContext,
    run_id: String,
) -> Sse<impl Stream<Item = Result<Event, Infallible>> + Send>
where
    S: Stream<Item = StreamEvent> + Send + 'static,
{
    let snapshot_stream = futures::stream::iter(
        replay_snapshot
            .filter(|_| agui_spec)
            .map(replay_snapshot_events)
            .unwrap_or_default(),
    );
    let event_stream = stream.flat_map(move |event| {
        // A gap is a transport observation without a native event. Browsers
        // must retain the preceding Last-Event-ID for the next reconnect.
        if let NormalizedEvent::Error { run_id, code, message } = &event.event
            && code == "STREAM_GAP"
        {
            let (name, data) = if agui_spec {
                ("CUSTOM", serde_json::json!({"type":"CUSTOM","name":"uar.stream.gap",
                    "runId":run_id,"value":{"code":code,"message":message}}))
            } else {
                ("agui.error", serde_json::json!({"request_id":run_id,"code":code,"message":message}))
            };
            return futures::stream::iter(vec![Ok(Event::default().event(name).data(data.to_string()))]);
        }
        let source_id = event.id.to_string();
        let frames = if agui_spec {
            let projected = agui_spec_projector.project(&event.event);
            let count = projected.len();
            projected.into_iter().enumerate()
                .map(|(index, frame)| {
                    let payload = enrich_agui_spec_payload(
                        frame.event_name,
                        frame.payload,
                        &source_id,
                        frame.ordinal,
                    );
                    let event = Event::default().event(frame.event_name).data(payload.to_string());
                    // The browser acknowledges the native cursor only after
                    // every sibling frame has been delivered.
                    Ok(if index + 1 == count { event.id(source_id.clone()) } else { event })
                })
                .collect()
        } else {
            to_agui_event(&event.event)
                .map(|(event_name, payload)| {
                    let json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
                    vec![Ok(Event::default()
                        .event(event_name)
                        .id(source_id)
                        .data(json))]
                })
                .unwrap_or_default()
        };
        futures::stream::iter(frames)
    });

    let frames = snapshot_stream.chain(event_stream);
    let body = guard_public_frames(frames, manager, user, run_id, move |reason| vec![refusal_frame(agui_spec, reason)]);
    Sse::new(body)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
}

pub(crate) fn refusal_frame(agui_spec: bool, reason: PublicReadRefusal) -> Event {
    let (name, payload) = if agui_spec {
        ("RUN_ERROR", serde_json::json!({"type":"RUN_ERROR", "code":reason.code(), "message":reason.message()}))
    } else {
        ("agui.error", serde_json::json!({"code":reason.code(), "message":reason.message()}))
    };
    Event::default().event(name).data(payload.to_string())
}

pub(crate) fn guard_public_frames<S>(
    frames: S, manager: Arc<RunManager>, user: UserContext, run_id: String,
    blocked_frames: impl FnOnce(PublicReadRefusal) -> Vec<Event> + Send,
) -> impl Stream<Item = Result<Event, Infallible>> + Send
where
    S: Stream<Item = Result<Event, Infallible>> + Send,
{
    guard_frames(frames, manager, user, FrameSources::Native(run_id), blocked_frames)
}

pub(crate) fn guard_knowledge_frames<S>(
    frames: S, manager: Arc<RunManager>, user: UserContext, run_ids: BTreeSet<String>,
    blocked_frames: impl FnOnce(PublicReadRefusal) -> Vec<Event> + Send,
) -> impl Stream<Item = Result<Event, Infallible>> + Send
where
    S: Stream<Item = Result<Event, Infallible>> + Send,
{
    guard_frames(frames, manager, user, FrameSources::Retained(run_ids), blocked_frames)
}

enum FrameSources {
    Native(String),
    Retained(BTreeSet<String>),
}

/// Authorize the actual transport frame, including projected siblings, frozen
/// snapshots and lag recovery. A refusal never acknowledges a native cursor.
fn guard_frames<S>(
    frames: S, manager: Arc<RunManager>, user: UserContext, sources: FrameSources,
    blocked_frames: impl FnOnce(PublicReadRefusal) -> Vec<Event> + Send,
) -> impl Stream<Item = Result<Event, Infallible>> + Send
where
    S: Stream<Item = Result<Event, Infallible>> + Send,
{
    let guarded = async_stream::stream! {
        futures::pin_mut!(frames);
        while let Some(frame) = frames.next().await {
            let authorization = match &sources {
                FrameSources::Native(run_id) => super::run_events::checked_public_run(&manager, &user, run_id)
                    .await.map(|(_, lease)| lease).map_err(|error| error.refusal().unwrap_or(PublicReadRefusal::KnowledgeBlocked)),
                FrameSources::Retained(ids) => match manager.lease_client_knowledge_runs(&user, ids).await {
                    Ok(lease) => Ok(lease),
                    Err(_) => Err(PublicReadRefusal::for_runs(&manager, &user, ids).await),
                },
            };
            match authorization {
                Ok(lease) => yield (frame, lease),
                Err(reason) => {
                    for event in blocked_frames(reason) {
                        yield (Ok(event), None);
                    }
                    break;
                }
            }
        }
    };
    // Release at the transport handoff, without retaining a lease while the client is idle.
    guarded.map(|(frame, _lease)| frame)
}

pub fn to_agui_event(event: &NormalizedEvent) -> Option<(&'static str, serde_json::Value)> {
    match event {
        NormalizedEvent::ClientToolsRequested {
            run_id,
            batch_id,
            calls,
        } => Some((
            "agui.client_tools.requested",
            serde_json::json!({
                "kind": "client_tools",
                "request_id": run_id,
                "batch_id": batch_id,
                "calls": calls
            }),
        )),
        NormalizedEvent::RunStart { run_id, agent_id } => Some((
            "agui.stream.start",
            serde_json::json!({
                "kind": "stream",
                "phase": "start",
                "request_id": run_id,
                "agent_id": agent_id
            }),
        )),
        NormalizedEvent::ChatDelta { run_id, text_delta } => Some((
            "agui.message.delta",
            serde_json::json!({
                "kind": "message",
                "phase": "delta",
                "request_id": run_id,
                "delta": { "text": text_delta }
            }),
        )),
        NormalizedEvent::ThinkingDelta { run_id, text_delta } => Some((
            "agui.thinking.delta",
            serde_json::json!({
                "kind": "thinking",
                "phase": "delta",
                "request_id": run_id,
                "delta": { "text": text_delta }
            }),
        )),
        NormalizedEvent::ReasoningDelta { run_id, text_delta } => Some((
            "agui.reasoning.delta",
            serde_json::json!({
                "kind": "reasoning",
                "phase": "delta",
                "request_id": run_id,
                "delta": { "text": text_delta }
            }),
        )),
        NormalizedEvent::Citation { run_id, sources } => {
            if sources.is_empty() {
                return None;
            }
            let citations: Vec<serde_json::Value> = sources
                .iter()
                .enumerate()
                .map(|(index, source)| {
                    serde_json::json!({
                        "index": index,
                        "url": source.url,
                        "title": source.title,
                        "snippet": source.snippet
                    })
                })
                .collect();

            Some((
                "agui.citation.added",
                serde_json::json!({
                    "kind": "citation",
                    "phase": "added",
                    "request_id": run_id,
                    "citation": citations.first(),
                    "citations": citations
                }),
            ))
        }
        NormalizedEvent::RagCitations { run_id, citations } => {
            if citations.is_empty() {
                return None;
            }
            Some((
                "agui.rag_citations",
                serde_json::json!({
                    "kind": "rag_citations",
                    "phase": "added",
                    "request_id": run_id,
                    "citations": citations
                }),
            ))
        }
        NormalizedEvent::RagDiagnostic {
            run_id,
            code,
            message,
        } => Some((
            "agui.custom",
            serde_json::json!({
                "kind": "custom", "request_id": run_id,
                "name": "uar.rag.diagnostic",
                "value": { "code": code, "message": message }
            }),
        )),
        NormalizedEvent::MemoryRecall { run_id, items } => {
            // Distinguish pre-call context hits (source == "memory_context") from
            // model-provided memory updates so clients can render them differently.
            let is_context_injection = items.first().is_some_and(|i| i.source == "memory_context");
            if is_context_injection {
                Some((
                    "agui.memory.recall",
                    serde_json::json!({
                        "kind": "memory",
                        "phase": "recall",
                        "request_id": run_id,
                        "items": items,
                        "count": items.len()
                    }),
                ))
            } else {
                // Backward-compatible path: model-provided memory updates.
                let value = serde_json::to_string(items).unwrap_or_default();
                Some((
                    "agui.memory.update",
                    serde_json::json!({
                        "kind": "memory",
                        "phase": "update",
                        "request_id": run_id,
                        "key": "recall",
                        "value": value,
                        "operation": "set"
                    }),
                ))
            }
        }
        NormalizedEvent::AgentSelected {
            run_id,
            source_agent_id,
            selected_agent_id,
            selected_agent_name,
            selected_thread_id,
            selection_method,
            roster_revision,
        } => Some((
            "agui.agent.selected",
            serde_json::json!({
                "kind": "custom", "request_id": run_id,
                "name": "uar.agent.selected",
                "value": {
                    "sourceAgentId": source_agent_id,
                    "agent": { "id": selected_agent_id, "title": selected_agent_name },
                    "selectedThreadId": selected_thread_id,
                    "selectionMethod": selection_method,
                    "rosterRevision": roster_revision,
                }
            }),
        )),
        NormalizedEvent::SkillActivated {
            run_id,
            skill_id,
            title,
            selection_method,
        } => Some((
            "agui.skill.activated",
            serde_json::json!({
                "kind": "skill",
                "phase": "activated",
                "request_id": run_id,
                "skill": {
                    "id": skill_id,
                    "title": title
                },
                "selection_method": selection_method
            }),
        )),
        NormalizedEvent::ToolDelta {
            run_id,
            call_index,
            tool_call_id,
            delta,
        } => Some((
            "agui.tool_call.delta",
            serde_json::json!({
                "kind": "tool_call",
                "phase": "delta",
                "request_id": run_id,
                "call_index": call_index,
                "id": tool_call_id,
                "delta": { "arguments": delta.to_string() }
            }),
        )),
        NormalizedEvent::ToolStart {
            run_id,
            call_index,
            tool_call_id,
            tool,
            input,
        } => Some((
            "agui.tool_call.complete",
            serde_json::json!({
                "kind": "tool_call",
                "phase": "complete",
                "request_id": run_id,
                "call_index": call_index,
                "id": tool_call_id,
                "name": tool,
                "arguments_json": input.to_string()
            }),
        )),
        NormalizedEvent::ToolEnd {
            run_id,
            call_index,
            tool_call_id,
            tool,
            output,
            ok,
        } => Some((
            "agui.tool_result",
            serde_json::json!({
                "kind": "tool_result",
                "request_id": run_id,
                "call_index": call_index,
                "id": tool_call_id,
                "name": tool,
                "content": output.to_string(),
                "success": ok
            }),
        )),
        NormalizedEvent::Artifact { run_id, artifact } => Some((
            "agui.artifact",
            serde_json::json!({
                "kind": "artifact",
                "phase": "complete",
                "request_id": run_id,
                "artifact_id": artifact.artifact_id,
                "artifact_type": artifact.artifact_type,
                "title": artifact.title,
                "content": artifact.content,
                "language": artifact.language,
                "metadata": artifact.metadata
            }),
        )),
        NormalizedEvent::ArtifactDisplay { run_id, artifact } => Some((
            "agui.artifact",
            serde_json::json!({
                "kind": "artifact",
                "phase": "complete",
                "request_id": run_id,
                "artifact_id": artifact.artifact_id,
                "artifact_type": artifact.artifact_type,
                "title": artifact.title,
                "content": artifact.content,
                "language": artifact.language,
                "metadata": artifact.metadata
            }),
        )),
        NormalizedEvent::ArtifactInputRequest { run_id, artifact } => Some((
            "agui.artifact_input_request",
            serde_json::json!({
                "kind": "artifact_input_request",
                "request_id": run_id,
                "artifact_id": artifact.artifact_id,
                "artifact_type": artifact.artifact_type,
                "title": artifact.title,
                "content": artifact.content,
                "metadata": artifact.metadata
            }),
        )),
        NormalizedEvent::PresentationDiagnostic {
            run_id,
            code,
            message,
        } => Some((
            "agui.custom",
            serde_json::json!({
                "kind": "custom", "request_id": run_id,
                "name": "uar.presentation.diagnostic",
                "value": { "code": code, "message": message }
            }),
        )),
        NormalizedEvent::Error {
            run_id,
            code,
            message,
        } => Some((
            "agui.error",
            serde_json::json!({
                "kind": "error",
                "request_id": run_id,
                "message": message,
                "code": code
            }),
        )),
        NormalizedEvent::RunDone { run_id } => Some((
            "agui.done",
            serde_json::json!({
                "kind": "done",
                "request_id": run_id
            }),
        )),
        NormalizedEvent::Cancelled { run_id, usage } => {
            let mut payload = serde_json::json!({
                "kind": "cancelled",
                "request_id": run_id
            });
            // Same shape as `agui.done`, present only when the provider
            // reported usage before the cancel.
            if let Some(usage) = usage {
                payload["usage"] = serde_json::json!({
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "total_tokens": usage.total_tokens,
                    "cost_usd_estimate": usage.cost_usd_estimate,
                    "model": usage.model
                });
            }
            Some(("agui.cancelled", payload))
        }
        NormalizedEvent::SycophancyFlagged {
            run_id,
            sycophancy_score,
            has_critical,
            correction_mandatory,
            classifications,
        } => Some((
            "agui.quality.sycophancy",
            serde_json::json!({
                "kind": "quality",
                "phase": "sycophancy",
                "request_id": run_id,
                "score": sycophancy_score,
                "has_critical": has_critical,
                "correction_mandatory": correction_mandatory,
                "classifications": classifications,
            }),
        )),
        NormalizedEvent::SycophancyCorrected {
            run_id,
            corrected_text,
        } => Some((
            "agui.quality.sycophancy_corrected",
            serde_json::json!({
                "kind": "quality",
                "phase": "sycophancy_corrected",
                "request_id": run_id,
                "corrected_text": corrected_text,
            }),
        )),
        NormalizedEvent::GuardrailFlagged {
            run_id,
            category,
            reason,
        } => Some((
            "agui.guardrail",
            serde_json::json!({
                "kind": "guardrail",
                "phase": "flagged",
                "request_id": run_id,
                "category": category,
                "reason": reason,
            }),
        )),
        NormalizedEvent::RunDoneWithUsage {
            run_id,
            input_tokens,
            output_tokens,
            total_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            uncached_input_tokens,
            cost_usd_estimate,
            model,
        } => Some((
            "agui.done",
            serde_json::json!({
                "kind": "done",
                "request_id": run_id,
                "usage": crate::uar::domain::events::RunUsage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    total_tokens: *total_tokens,
                    cache_read_input_tokens: *cache_read_input_tokens,
                    cache_creation_input_tokens: *cache_creation_input_tokens,
                    uncached_input_tokens: *uncached_input_tokens,
                    cost_usd_estimate: *cost_usd_estimate,
                    model: model.clone(),
                }
            }),
        )),
        NormalizedEvent::StatePatch { run_id, patch }
            if patch.iter().any(|operation| {
                operation.path == "/memory_context"
                    || operation.path.starts_with("/memory_context/")
            }) =>
        {
            let sanitized = super::adapters::sanitize_memory_context_patch(patch);
            let value = super::adapters::memory_context_value(
                sanitized
                    .iter()
                    .rev()
                    .find(|operation| operation.path == "/memory_context")
                    .and_then(|operation| operation.value.as_ref()),
            );
            let mut provenance = serde_json::json!({"retrieval_method":value["retrieval_method"], "memory_ids":value["memory_ids"]});
            for key in ["evidence_basis", "request_content_sha256", "model"] {
                if let Some(field) = value.get(key) {
                    provenance[key] = field.clone();
                }
            }
            Some((
                "agui.memory.context",
                serde_json::json!({
                    "kind":"memory", "phase":"context", "request_id":run_id,
                    "status":value["status"], "reason_code":value["reason_code"],
                    "count":value["memory_ids"].as_array().map_or(0, Vec::len), "provenance":provenance
                }),
            ))
        }
        NormalizedEvent::StatePatch { run_id, patch } => Some((
            "agui.state.patch",
            serde_json::json!({
                "kind": "state",
                "phase": "patch",
                "request_id": run_id,
                "patch": patch
            }),
        )),
        NormalizedEvent::ContextAction(action) => Some((
            "agui.context.update",
            serde_json::json!({
                "kind": "context",
                "phase": "update",
                "strategy": action.strategy,
                "messages_removed": action.messages_removed,
                "tokens_saved": action.tokens_saved,
                "was_applied": action.was_applied,
                "summary_generated": action.summary_generated
            }),
        )),
        NormalizedEvent::ToolCallApprovalRequired {
            run_id,
            approval_id,
            admission_id,
            call_index,
            tool_call_id,
            name,
            arguments_json,
            risk_reason,
        } => Some((
            "agui.tool_call.approval_required",
            serde_json::json!({
                "kind": "tool_call",
                "phase": "approval_required",
                "request_id": run_id,
                "approval_id": approval_id,
                "admission_id": admission_id,
                "call_index": call_index,
                "id": tool_call_id,
                "name": name,
                "arguments_json": arguments_json,
                "risk_reason": risk_reason
            }),
        )),
        NormalizedEvent::ToolCallDenied {
            run_id,
            call_index,
            tool_call_id,
            name,
            reason,
        } => Some((
            "agui.tool_call.denied",
            serde_json::json!({
                "kind": "tool_call", "phase": "denied", "request_id": run_id,
                "call_index": call_index, "id": tool_call_id, "name": name,
                "reason": reason
            }),
        )),
        NormalizedEvent::MemoryMutation {
            run_id,
            operation,
            memory_id,
            content,
            scope,
            memory_type,
        } => Some((
            "agui.memory.mutation",
            serde_json::json!({
                "kind": "memory",
                "phase": "mutation",
                "request_id": run_id,
                "operation": operation,
                "memory_id": memory_id,
                "content": content,
                "scope": scope,
                "memory_type": memory_type
            }),
        )),
        NormalizedEvent::RuntimeStep { run_id, step, kind, graph: Some(graph), tool, observed_at } => Some((
            "agui.runtime.step",
            serde_json::json!({
                "request_id": run_id, "step": step, "status": kind, "graph": graph, "tool": tool, "observed_at": observed_at,
            }),
        )),
        // Legacy linear progress retains its runtime entity bus projection.
        NormalizedEvent::RuntimeStep { .. } => None,
        NormalizedEvent::McpServerStateChanged { run_id, lifecycle } => Some((
            "agui.mcp.state",
            serde_json::json!({ "kind": "mcp", "request_id": run_id, "lifecycle": lifecycle }),
        )),
        NormalizedEvent::AgentThreadStarted { run_id, lifecycle }
        | NormalizedEvent::AgentThreadUpdated { run_id, lifecycle }
        | NormalizedEvent::AgentThreadFinished { run_id, lifecycle }
        | NormalizedEvent::AgentThreadError { run_id, lifecycle } => {
            let (name, phase) = match event {
                NormalizedEvent::AgentThreadStarted { .. } => ("agui.subagent.started", "started"),
                NormalizedEvent::AgentThreadFinished { .. } => {
                    ("agui.subagent.finished", "finished")
                }
                NormalizedEvent::AgentThreadError { .. } => ("agui.subagent.error", "error"),
                _ => ("agui.subagent.updated", "updated"),
            };
            Some((
                name,
                serde_json::json!({
                    "kind": "subagent", "phase": phase, "request_id": run_id,
                    "lifecycle": lifecycle,
                }),
            ))
        }
        NormalizedEvent::BudgetAlert {
            run_id,
            scope,
            scope_id,
            spent_usd,
            limit_usd,
            exceeded,
        } => Some((
            "agui.budget.alert",
            serde_json::json!({
                "kind": "budget",
                "phase": if *exceeded { "exceeded" } else { "warning" },
                "request_id": run_id,
                "scope": scope,
                "scope_id": scope_id,
                "spent_usd": spent_usd,
                "limit_usd": limit_usd
            }),
        )),
    }
}

/// Convert a [`NormalizedEvent`] into a `runtime.*` entity-bus event.
///
/// The returned event name + JSON payload are in the shape consumed by
/// `frontend/src/entities/runtime-ingest.ts` (`ingestRuntimeEvent`).
/// These are emitted alongside `agui.*` events in the SSE stream when
/// `stream_mode` is `dual` or when a `runtime` consumer is connected.
///
// The canonical transport-free AG-UI encoder + profile enricher now live in
// `super::adapters` so the embedded (non-`server`) runtime can reach them.
// Re-exported here for the SSE path and existing callers/tests.
pub use super::adapters::{enrich_agui_spec_payload, to_agui_spec_event};

pub fn to_runtime_entity_event(
    event: &NormalizedEvent,
) -> Option<(&'static str, serde_json::Value)> {
    match event {
        NormalizedEvent::RunStart { run_id, agent_id } => Some((
            "runtime.run",
            serde_json::json!({
                "type": "run_started",
                "id": run_id,
                "run_id": run_id,
                "agent_id": agent_id,
                "status": "running",
                "started_at": chrono::Utc::now().to_rfc3339(),
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::RunDone { run_id } | NormalizedEvent::RunDoneWithUsage { run_id, .. } => {
            let (input_tokens, output_tokens, total_tokens, cost_usd_estimate) = match event {
                NormalizedEvent::RunDoneWithUsage {
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    cost_usd_estimate,
                    ..
                } => (
                    *input_tokens,
                    *output_tokens,
                    *total_tokens,
                    *cost_usd_estimate,
                ),
                _ => (None, None, None, None),
            };
            let mut payload = serde_json::json!({
                "type": "run_finished", "id": run_id, "run_id": run_id,
                "status": "completed", "input_tokens": input_tokens,
                "output_tokens": output_tokens, "total_tokens": total_tokens,
                "cost_usd_estimate": cost_usd_estimate,
                "updated_at": chrono::Utc::now().to_rfc3339()
            });
            if let NormalizedEvent::RunDoneWithUsage {
                cache_read_input_tokens,
                cache_creation_input_tokens,
                uncached_input_tokens,
                ..
            } = event
            {
                if let Some(count) = uncached_input_tokens {
                    payload["uncached_input_tokens"] = (*count).into();
                }
                if let Some(count) = cache_read_input_tokens {
                    payload["cache_read_input_tokens"] = (*count).into();
                }
                if let Some(count) = cache_creation_input_tokens {
                    payload["cache_creation_input_tokens"] = (*count).into();
                }
            }
            Some(("runtime.run", payload))
        }
        NormalizedEvent::Error {
            run_id,
            code,
            message,
        } => Some((
            "runtime.run",
            serde_json::json!({
                "type": "run_failed",
                "id": run_id,
                "run_id": run_id,
                "status": "failed",
                "error_code": code,
                "error_message": message,
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::ToolStart {
            run_id,
            call_index,
            tool_call_id,
            tool,
            input,
        } => Some((
            "runtime.tool_call",
            serde_json::json!({
                "type": "tool_call_started",
                "id": tool_call_id,
                "run_id": run_id,
                "call_index": call_index,
                "tool_call_id": tool_call_id,
                "name": tool,
                "arguments_json": input.to_string(),
                "status": "running",
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::ToolEnd {
            run_id,
            call_index,
            tool_call_id,
            tool,
            output,
            ok,
        } => Some((
            "runtime.tool_call",
            serde_json::json!({
                "type": if *ok { "tool_call_finished" } else { "tool_call_failed" },
                "id": tool_call_id,
                "run_id": run_id,
                "call_index": call_index,
                "tool_call_id": tool_call_id,
                "name": tool,
                "result": output.to_string(),
                "status": if *ok { "completed" } else { "failed" },
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::ToolCallApprovalRequired {
            run_id,
            approval_id,
            admission_id,
            call_index,
            tool_call_id,
            name,
            arguments_json,
            risk_reason,
        } => Some((
            "runtime.approval",
            serde_json::json!({
                "type": "approval_requested",
                "id": approval_id.as_ref().map(|id| format!("approval:{id}"))
                    .unwrap_or_else(|| format!("approval:{tool_call_id}")),
                "approval_id": approval_id,
                "admission_id": admission_id,
                "run_id": run_id,
                "call_index": call_index,
                "tool_call_id": tool_call_id,
                "tool_name": name,
                "arguments_json": arguments_json,
                "risk_reason": risk_reason,
                "status": "pending",
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::ToolCallDenied {
            run_id,
            call_index,
            tool_call_id,
            name,
            reason,
        } => Some((
            "runtime.approval",
            serde_json::json!({
                "type": "approval_denied",
                "id": format!("approval:{tool_call_id}"),
                "run_id": run_id,
                "call_index": call_index,
                "tool_call_id": tool_call_id,
                "tool_name": name,
                "reason": reason,
                "status": "denied",
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        NormalizedEvent::RuntimeStep { run_id, step, kind, graph, tool, observed_at } => Some((
            "runtime.step",
            serde_json::json!({
                "type": format!("step_{kind}"),
                "id": format!("{run_id}-{step}"),
                "run_id": run_id,
                "step": step,
                "status": kind,
                "graph": graph,
                "tool": tool,
                "updated_at": observed_at.as_ref().map(chrono::DateTime::to_rfc3339)
            }),
        )),
        NormalizedEvent::BudgetAlert {
            run_id,
            scope,
            scope_id,
            spent_usd,
            limit_usd,
            exceeded,
        } => Some((
            "runtime.budget_alert",
            serde_json::json!({
                "type": "budget_alert",
                "id": format!("budget:{scope}:{scope_id}:{run_id}"),
                "run_id": run_id,
                "scope": scope,
                "scope_id": scope_id,
                "spent_usd": spent_usd,
                "limit_usd": limit_usd,
                "exceeded": exceeded,
                "updated_at": chrono::Utc::now().to_rfc3339()
            }),
        )),
        // All other events don't produce a Runtime entity.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{
        AguiSpecProjector, build_agui_replay_snapshot, enrich_agui_spec_payload, to_agui_event,
        to_agui_spec_event, to_runtime_entity_event,
    };
    use crate::uar::domain::{
        context::{ContextAction, ContextStrategy},
        events::{NormalizedEvent, RagCitation, StatePatchOp},
    };
    use crate::uar::runtime::manager::StreamEvent;

    #[test]
    fn maps_skill_activation_event_with_selection_method() {
        let event = NormalizedEvent::SkillActivated {
            run_id: "run-1".to_string(),
            skill_id: "skills.weather".to_string(),
            title: "Weather Skill".to_string(),
            selection_method: "skill_service.keyword".to_string(),
        };

        let (name, payload) = to_agui_event(&event).expect("skill activation should map");
        assert_eq!(name, "agui.skill.activated");
        assert_eq!(payload["kind"], "skill");
        assert_eq!(payload["phase"], "activated");
        assert_eq!(payload["request_id"], "run-1");
        assert_eq!(payload["skill"]["id"], "skills.weather");
        assert_eq!(payload["skill"]["title"], "Weather Skill");
        assert_eq!(payload["selection_method"], "skill_service.keyword");
    }

    #[test]
    fn maps_rag_citation_with_knowledge_base_and_document_provenance() {
        let event = NormalizedEvent::RagCitations {
            run_id: "run-rag".to_string(),
            citations: vec![RagCitation {
                marker: 1,
                chunk_id: "chunk-1".to_string(),
                document_id: Some("doc-1".to_string()),
                knowledge_base_id: Some("kb-1".to_string()),
                document_name: "handbook.txt".to_string(),
                relevance_score: Some(0.91),
                snippet: "grounded content".to_string(),
            }],
        };

        let (name, payload) = to_agui_event(&event).expect("RAG citation should map");
        assert_eq!(name, "agui.rag_citations");
        assert_eq!(payload["request_id"], "run-rag");
        assert_eq!(payload["citations"][0]["knowledge_base_id"], "kb-1");
        assert_eq!(payload["citations"][0]["document_id"], "doc-1");
        assert_eq!(payload["citations"][0]["document_name"], "handbook.txt");
    }

    #[test]
    fn maps_runtime_step_started_to_runtime_entity() {
        let event = NormalizedEvent::RuntimeStep {
            run_id: "run-1".to_string(),
            step: 2,
            kind: "started".to_string(),
            graph: None,
            tool: None,
            observed_at: None,
        };
        let (name, payload) = to_runtime_entity_event(&event).expect("step should map");
        assert_eq!(name, "runtime.step");
        assert_eq!(payload["type"], "step_started");
        assert_eq!(payload["id"], "run-1-2");
        assert_eq!(payload["run_id"], "run-1");
        assert_eq!(payload["step"], 2);
        // Step progress is not mirrored to the agui surface.
        assert!(to_agui_event(&event).is_none());
    }

    #[test]
    fn maps_runtime_step_finished_to_runtime_entity() {
        let event = NormalizedEvent::RuntimeStep {
            run_id: "run-9".to_string(),
            step: 5,
            kind: "finished".to_string(),
            graph: None,
            tool: None,
            observed_at: None,
        };
        let (name, payload) = to_runtime_entity_event(&event).expect("step should map");
        assert_eq!(name, "runtime.step");
        assert_eq!(payload["type"], "step_finished");
        assert_eq!(payload["id"], "run-9-5");
    }

    #[test]
    fn maps_run_start_event_with_agent_id() {
        let event = NormalizedEvent::RunStart {
            run_id: "run-1".to_string(),
            agent_id: "orchestrator-agent".to_string(),
        };

        let (name, payload) = to_agui_event(&event).expect("run start should map");
        assert_eq!(name, "agui.stream.start");
        assert_eq!(payload["request_id"], "run-1");
        assert_eq!(payload["agent_id"], "orchestrator-agent");
    }

    #[test]
    fn maps_run_done_with_usage_includes_model() {
        let event = NormalizedEvent::RunDoneWithUsage {
            run_id: "run-1".to_string(),
            input_tokens: Some(120),
            output_tokens: Some(45),
            total_tokens: Some(165),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            uncached_input_tokens: None,
            cost_usd_estimate: None,
            model: Some("qwen3.7-max".to_string()),
        };

        let (name, payload) = to_agui_event(&event).expect("run done should map");
        assert_eq!(name, "agui.done");
        assert_eq!(payload["usage"]["input_tokens"], 120);
        assert_eq!(payload["usage"]["output_tokens"], 45);
        assert_eq!(payload["usage"]["total_tokens"], 165);
        assert_eq!(payload["usage"]["model"], "qwen3.7-max");
    }

    #[test]
    fn terminal_projections_preserve_independently_proven_uncached_input() {
        let event = NormalizedEvent::RunDoneWithUsage {
            run_id: "owned-mixed-cache".into(),
            input_tokens: Some(56),
            output_tokens: Some(18),
            total_tokens: Some(74),
            uncached_input_tokens: Some(18),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: Some(21),
            cost_usd_estimate: None,
            model: None,
        };
        let (_, agui) = to_agui_event(&event).expect("terminal event");
        assert_eq!(agui["usage"]["input_tokens"], 56);
        assert_eq!(agui["usage"]["uncached_input_tokens"], 18);
        assert!(agui["usage"].get("cache_read_input_tokens").is_none());
        assert_eq!(agui["usage"]["cache_creation_input_tokens"], 21);
        let (_, runtime) = to_runtime_entity_event(&event).expect("runtime terminal event");
        assert_eq!(runtime["input_tokens"], 56);
        assert_eq!(runtime["uncached_input_tokens"], 18);
        assert!(runtime.get("cache_read_input_tokens").is_none());
    }

    #[test]
    fn memory_context_status_is_explicit_content_free_and_never_inferred_from_hits() {
        let event = NormalizedEvent::StatePatch {
            run_id: "owned-run".into(),
            patch: vec![StatePatchOp {
                op: "add".into(),
                path: "/memory_context".into(),
                value: Some(serde_json::json!({
                    "status":"selected_prepared", "reason_code":"memory_context_prepared",
                    "retrieval_method":"owner_scoped_hybrid_cosine_eligible", "memory_ids":["owned-memory"],
                    "query":"private-query-sentinel", "facts":"private-fact-sentinel"
                })),
            }],
        };
        let (name, payload) = to_agui_event(&event).expect("memory context projection");
        assert_eq!(name, "agui.memory.context");
        assert_eq!(payload["status"], "selected_prepared");
        assert_eq!(payload["count"], 1);
        assert!(payload.get("injected").is_none());
        assert!(!payload.to_string().contains("private-"));
        let (_, spec) = to_agui_spec_event(&event).expect("state delta");
        assert_eq!(spec["delta"][0]["value"]["status"], "selected_prepared");
        assert!(!spec.to_string().contains("private-"));
    }

    #[test]
    fn memory_submitted_requires_typed_final_request_proof() {
        let patch = |value| NormalizedEvent::StatePatch {
            run_id: "owned-run".into(),
            patch: vec![StatePatchOp {
                op: "add".into(),
                path: "/memory_context".into(),
                value: Some(value),
            }],
        };
        let mut value = serde_json::json!({"status":"submitted", "reason_code":"memory_context_submitted",
            "retrieval_method":"owner_scoped_hybrid_cosine_eligible", "memory_ids":["owned-memory"]});
        let (_, missing) = to_agui_event(&patch(value.clone())).expect("invalid proof projection");
        assert_eq!(missing["status"], "unavailable");
        value["evidence_basis"] = "final_driver_request_and_provider_response".into();
        value["request_content_sha256"] = "a".repeat(64).into();
        value["model"] = "owned/model".into();
        let (_, proven) = to_agui_event(&patch(value)).expect("typed proof projection");
        assert_eq!(proven["status"], "submitted");
        assert_eq!(proven["provenance"]["model"], "owned/model");
    }

    #[test]
    fn maps_context_action_event_with_strategy() {
        let event = NormalizedEvent::ContextAction(ContextAction {
            strategy: ContextStrategy::SlidingWindow,
            messages_removed: 5,
            tokens_saved: 2000,
            was_applied: true,
            summary_generated: false,
        });

        let (name, payload) = to_agui_event(&event).expect("context action should map");
        assert_eq!(name, "agui.context.update");
        assert_eq!(payload["kind"], "context");
        assert_eq!(payload["phase"], "update");
        assert_eq!(payload["strategy"], "sliding_window");
        assert_eq!(payload["messages_removed"], 5);
        assert_eq!(payload["tokens_saved"], 2000);
        assert_eq!(payload["was_applied"], true);
        assert_eq!(payload["summary_generated"], false);
    }

    #[test]
    fn maps_core_lifecycle_text_tool_state_and_error_to_agui_profile() {
        assert!(
            to_agui_spec_event(&NormalizedEvent::ThinkingDelta {
                run_id: "run-1".into(),
                text_delta: "private thinking".into(),
            })
            .is_none()
        );
        let cases = [
            (
                NormalizedEvent::RunStart {
                    run_id: "run-1".into(),
                    agent_id: "agent-1".into(),
                },
                "RUN_STARTED",
            ),
            (
                NormalizedEvent::ChatDelta {
                    run_id: "run-1".into(),
                    text_delta: "hello".into(),
                },
                "TEXT_MESSAGE_CONTENT",
            ),
            (
                NormalizedEvent::ReasoningDelta {
                    run_id: "run-1".into(),
                    text_delta: "reason".into(),
                },
                "REASONING_MESSAGE_CONTENT",
            ),
            (
                NormalizedEvent::ToolDelta {
                    run_id: "run-1".into(),
                    call_index: 0,
                    tool_call_id: "call-1".into(),
                    delta: serde_json::json!({"city": "Chi"}),
                },
                "TOOL_CALL_ARGS",
            ),
            (
                NormalizedEvent::ToolStart {
                    run_id: "run-1".into(),
                    call_index: 0,
                    tool_call_id: "call-1".into(),
                    tool: "weather".into(),
                    input: serde_json::json!({"city": "Chicago"}),
                },
                "TOOL_CALL_END",
            ),
            (
                NormalizedEvent::ToolEnd {
                    run_id: "run-1".into(),
                    call_index: 0,
                    tool_call_id: "call-1".into(),
                    tool: "weather".into(),
                    output: serde_json::json!({"temperature": 72}),
                    ok: true,
                },
                "TOOL_CALL_RESULT",
            ),
            (
                NormalizedEvent::StatePatch {
                    run_id: "run-1".into(),
                    patch: vec![StatePatchOp {
                        op: "replace".into(),
                        path: "/status".into(),
                        value: Some(serde_json::json!("ready")),
                    }],
                },
                "STATE_DELTA",
            ),
            (
                NormalizedEvent::Error {
                    run_id: "run-1".into(),
                    code: "PROVIDER_ERROR".into(),
                    message: "provider failed".into(),
                },
                "RUN_ERROR",
            ),
            (
                NormalizedEvent::RunDone {
                    run_id: "run-1".into(),
                },
                "RUN_FINISHED",
            ),
        ];

        for (index, (event, expected_type)) in cases.into_iter().enumerate() {
            let (event_type, payload) = to_agui_spec_event(&event).expect("event maps");
            assert_eq!(event_type, expected_type);
            assert_eq!(payload["type"], expected_type);
            assert_eq!(payload["profile"], "uar.agui/1");
            let enriched = enrich_agui_spec_payload(event_type, payload, "7", index as u64);
            assert_eq!(enriched["eventId"], format!("7:{index}"));
            assert!(enriched["sequence"].as_u64().is_some());
        }
    }

    #[test]
    fn native_agui_cancellation_retains_available_usage_without_success_or_fabricated_counts() {
        use crate::uar::domain::events::RunUsage;

        for usage in [
            None,
            Some(RunUsage {
                input_tokens: None,
                output_tokens: Some(3),
                total_tokens: None,
                cost_usd_estimate: Some(0.02),
                cache_read_input_tokens: Some(2),
                ..RunUsage::default()
            }),
            Some(RunUsage {
                input_tokens: Some(0),
                output_tokens: Some(3),
                total_tokens: Some(3),
                cost_usd_estimate: Some(0.02),
                ..RunUsage::default()
            }),
        ] {
            let events = [
                (8, NormalizedEvent::PresentationDiagnostic {
                    run_id: "run-1".into(), code: "session_persist_failed".into(),
                    message: "Conversation terminal could not be saved".into(),
                }),
                (9, NormalizedEvent::Cancelled { run_id: "run-1".into(), usage: usage.clone() }),
            ];
            let mut projector = AguiSpecProjector::default();
            let mut frames = Vec::new();
            for (cursor, event) in events {
                for frame in projector.project(&event) {
                    frames.push((frame.event_name, enrich_agui_spec_payload(
                        frame.event_name, frame.payload, &cursor.to_string(), frame.ordinal,
                    )));
                }
            }
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].0, "CUSTOM");
            assert_eq!(frames[0].1["name"], "uar.presentation.diagnostic");
            assert_eq!(frames[0].1["runId"], "run-1");
            assert_eq!(frames[0].1["value"], serde_json::json!({
                "code": "session_persist_failed", "message": "Conversation terminal could not be saved",
            }));
            assert_eq!(frames[0].1["eventId"], "8:0");
            assert_eq!(frames[0].1["sequence"], 128);
            assert_eq!(frames.iter().filter(|(name, _)| *name == "RUN_ERROR").count(), 1);
            assert!(frames.iter().all(|(name, _)| *name != "RUN_FINISHED"));
            assert_eq!(frames[1].0, "RUN_ERROR");
            let payload = &frames[1].1;
            assert_eq!(payload["eventId"], "9:0");
            assert_eq!(payload["sequence"], 144);
            assert_eq!(payload["profile"], "uar.agui/1");
            assert_eq!(payload["runId"], "run-1");
            assert_eq!(payload["code"], "CANCELLED");
            assert!(payload["eventId"].as_str().is_some());
            assert!(payload["sequence"].as_u64().is_some());
            match usage {
                Some(usage) => {
                    assert_eq!(payload["result"]["usage"]["inputTokens"], serde_json::json!(usage.input_tokens));
                    assert_eq!(payload["result"]["usage"]["outputTokens"], serde_json::json!(usage.output_tokens));
                    assert_eq!(payload["result"]["usage"]["totalTokens"], serde_json::json!(usage.total_tokens));
                    assert_eq!(payload["result"]["usage"]["costUsdEstimate"], serde_json::json!(usage.cost_usd_estimate));
                    if let Some(count) = usage.cache_read_input_tokens {
                        assert_eq!(payload["result"]["usage"]["cacheReadInputTokens"], count);
                    } else {
                        assert!(payload["result"]["usage"].get("cacheReadInputTokens").is_none());
                    }
                }
                None => assert!(payload.get("result").is_none()),
            }
        }
        let success = AguiSpecProjector::default().project(&NormalizedEvent::RunDone { run_id: "run-1".into() });
        assert_eq!(success.last().expect("success terminal").event_name, "RUN_FINISHED");
        let failure = AguiSpecProjector::default().project(&NormalizedEvent::Error {
            run_id: "run-1".into(), code: "PROVIDER_ERROR".into(), message: "failed".into(),
        });
        assert_eq!(failure.last().expect("error terminal").payload["code"], "PROVIDER_ERROR");
    }

    #[test]
    fn replay_snapshot_matches_the_selected_cursor() {
        let history = vec![
            StreamEvent {
                id: 1,
                event: NormalizedEvent::StatePatch {
                    run_id: "run-1".into(),
                    patch: vec![StatePatchOp {
                        op: "replace".into(),
                        path: "/run".into(),
                        value: Some(serde_json::json!({ "status": "running" })),
                    }],
                },
            },
            StreamEvent {
                id: 2,
                event: NormalizedEvent::ChatDelta {
                    run_id: "run-1".into(),
                    text_delta: "hello".into(),
                },
            },
            StreamEvent {
                id: 3,
                event: NormalizedEvent::ChatDelta {
                    run_id: "run-1".into(),
                    text_delta: " world".into(),
                },
            },
        ];

        let snapshot = build_agui_replay_snapshot("run-1", &history, 2);

        assert_eq!(snapshot.cursor, 2);
        assert_eq!(
            snapshot.state.expect("state remains synchronized")["run"]["status"],
            "running"
        );
        assert_eq!(snapshot.messages.len(), 1);
        assert_eq!(snapshot.messages[0]["content"], "hello");
    }

    #[test]
    fn replay_snapshot_does_not_claim_state_after_an_invalid_patch() {
        let history = vec![StreamEvent {
            id: 1,
            event: NormalizedEvent::StatePatch {
                run_id: "run-1".into(),
                patch: vec![StatePatchOp {
                    op: "replace".into(),
                    path: "/missing".into(),
                    value: Some(serde_json::json!(true)),
                }],
            },
        }];

        assert!(
            build_agui_replay_snapshot("run-1", &history, 1)
                .state
                .is_none()
        );
    }

    #[test]
    fn presentation_replay_is_independent_of_broken_state_and_never_backfills_future_receipts() {
        let receipt = serde_json::json!({"version": 1, "client_display": "unconfirmed"});
        let history = vec![
            StreamEvent {
                id: 7,
                event: NormalizedEvent::StatePatch {
                    run_id: "run".into(),
                    patch: vec![StatePatchOp {
                        op: "replace".into(),
                        path: "/missing".into(),
                        value: Some(serde_json::json!(true)),
                    }],
                },
            },
            StreamEvent {
                id: 9,
                event: NormalizedEvent::StatePatch {
                    run_id: "run".into(),
                    patch: vec![StatePatchOp {
                        op: "add".into(),
                        path: "/presentation".into(),
                        value: Some(receipt.clone()),
                    }],
                },
            },
        ];
        let earlier = build_agui_replay_snapshot("run", &history, 8);
        assert!(earlier.state.is_none());
        assert!(earlier.presentation.is_none());
        let current = build_agui_replay_snapshot("run", &history, 9);
        assert!(current.state.is_none());
        assert_eq!(current.presentation, Some(receipt));
    }

    #[tokio::test]
    async fn independent_presentation_replay_emits_custom_receipt_not_global_snapshot() {
        use axum::response::IntoResponse;
        let snapshot = super::AguiReplaySnapshot {
            cursor: 9,
            run_id: "run".into(),
            state: None,
            messages: vec![],
            presentation: Some(serde_json::json!({"version": 1, "client_display": "unconfirmed"})),
        };
        let response = axum::response::Sse::new(futures::stream::iter(
            super::replay_snapshot_events(snapshot),
        ))
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let wire = std::str::from_utf8(&body).unwrap();
        assert!(!wire.contains("STATE_SNAPSHOT"));
        let payloads: Vec<serde_json::Value> = wire
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["type"], "CUSTOM");
        assert_eq!(payloads[0]["name"], "uar.presentation.snapshot");
        assert_eq!(payloads[0]["eventId"], "9:presentation-snapshot");
        assert_eq!(payloads[0]["value"]["client_display"], "unconfirmed");
        assert_eq!(payloads[1]["type"], "MESSAGES_SNAPSHOT");
    }

    #[test]
    fn replay_tool_projection_synthesizes_start_exactly_once() {
        let mut projector = AguiSpecProjector::default();
        for index in 0..8 {
            let delta = NormalizedEvent::ToolDelta {
                run_id: "run-1".into(),
                call_index: 0,
                tool_call_id: "call-1".into(),
                delta: serde_json::json!({ "chunk": index }),
            };
            assert!(projector.project(&delta).is_empty());
        }
        let end = NormalizedEvent::ToolStart {
            run_id: "run-1".into(),
            call_index: 0,
            tool_call_id: "call-1".into(),
            tool: "weather".into(),
            input: serde_json::json!({ "city": "Chicago" }),
        };

        let end_frames = projector.project(&end);

        assert_eq!(
            end_frames
                .iter()
                .map(|frame| frame.event_name)
                .collect::<Vec<_>>(),
            vec![
                "TOOL_CALL_START",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_ARGS",
                "TOOL_CALL_END",
            ]
        );
        assert_eq!(
            end_frames
                .iter()
                .map(|frame| frame.ordinal)
                .collect::<Vec<_>>(),
            (0..10).collect::<Vec<_>>()
        );
        assert_eq!(end_frames[0].payload["toolCallName"], "weather");
        let enriched = end_frames
            .into_iter()
            .map(|frame| {
                enrich_agui_spec_payload(frame.event_name, frame.payload, "7", frame.ordinal)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            enriched
                .iter()
                .map(|payload| payload["eventId"].as_str().expect("event id"))
                .collect::<std::collections::HashSet<_>>()
                .len(),
            10
        );
        assert!(enriched.iter().all(|payload| payload["sequence"] == 112));
        let next = enrich_agui_spec_payload("TOOL_CALL_RESULT", serde_json::json!({}), "8", 0);
        assert_eq!(next["sequence"], 128);
    }
}
