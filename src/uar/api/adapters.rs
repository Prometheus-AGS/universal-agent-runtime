//! Transport-free `NormalizedEvent` → wire-event adapters.
//!
//! This module is intentionally **ungated** (no `#[cfg(feature = "server")]`)
//! and imports nothing from a transport layer (no axum, no SSE). Every AG-UI /
//! A2UI encoder that turns a runtime event into a wire payload lives here, so it
//! is reachable by BOTH the HTTP/SSE server path AND the embedded, in-process
//! runtime (mobile/desktop hosts that never enable the `server` feature).
//!
//! Matches the AG-UI protocol's own architecture: its reference SDKs ship a
//! standalone `EventEncoder` (`@ag-ui/encoder`, `ag-ui-protocol`) that is
//! separate from the HTTP handler. `api/sse.rs` re-exports these functions and
//! only adds the Axum SSE framing on top. See `docs/adr/0012`.

use crate::uar::domain::events::NormalizedEvent;
use serde_json::{Value, json};

/// Content-free projection of host memory provenance. Invalid host JSON cannot
/// manufacture a submitted claim or carry arbitrary memory facts onto the wire.
pub(crate) fn memory_context_value(value: Option<&Value>) -> Value {
    fn label(value: Option<&Value>) -> Option<&str> {
        value.and_then(Value::as_str).filter(|text| {
            !text.is_empty()
                && text.len() <= 96
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
    }
    let invalid = || {
        json!({"status":"unavailable", "reason_code":"invalid_memory_context_provenance",
        "retrieval_method":"unavailable", "memory_ids":[]})
    };
    let Some(value) = value.and_then(Value::as_object) else {
        return invalid();
    };
    let Some(status) = label(value.get("status")) else {
        return invalid();
    };
    if !matches!(
        status,
        "disabled"
            | "opt_out"
            | "no_match"
            | "bounded_out"
            | "unavailable"
            | "refused"
            | "selected_prepared"
            | "submitted"
    ) {
        return invalid();
    }
    let (Some(reason), Some(method), Some(ids)) = (
        label(value.get("reason_code")),
        label(value.get("retrieval_method")),
        value.get("memory_ids").and_then(Value::as_array),
    ) else {
        return invalid();
    };
    if ids.len() > 20
        || ids.iter().any(|id| {
            !id.as_str().is_some_and(|id| {
                !id.is_empty()
                    && id.len() <= 256
                    && id.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':')
                    })
            })
        })
    {
        return invalid();
    }
    let mut projected =
        json!({"status":status, "reason_code":reason, "retrieval_method":method, "memory_ids":ids});
    if status == "submitted" {
        let basis = value.get("evidence_basis").and_then(Value::as_str);
        let hash = value.get("request_content_sha256").and_then(Value::as_str);
        let model = value.get("model").and_then(Value::as_str);
        if basis != Some("final_driver_request_and_provider_response")
            || !hash.is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            || !model.is_some_and(|model| {
                !model.is_empty()
                    && model.len() <= 256
                    && model.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric()
                            || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':')
                    })
            })
            || ids.is_empty()
        {
            return invalid();
        }
        projected["evidence_basis"] = json!(basis);
        projected["request_content_sha256"] = json!(hash);
        projected["model"] = json!(model);
    }
    projected
}

pub(crate) fn sanitize_memory_context_patch(
    patch: &[crate::uar::domain::events::StatePatchOp],
) -> Vec<crate::uar::domain::events::StatePatchOp> {
    patch
        .iter()
        .map(|operation| {
            if operation.path == "/memory_context" || operation.path.starts_with("/memory_context/")
            {
                crate::uar::domain::events::StatePatchOp {
                    op: "add".into(),
                    path: "/memory_context".into(),
                    value: Some(memory_context_value(
                        (operation.path == "/memory_context"
                            && matches!(operation.op.as_str(), "add" | "replace"))
                        .then_some(operation.value.as_ref())
                        .flatten(),
                    )),
                }
            } else {
                operation.clone()
            }
        })
        .collect()
}

pub fn to_ag_ui(event: &NormalizedEvent) -> Value {
    match event {
        NormalizedEvent::ChatDelta { run_id, text_delta } => json!({
            "type": "token.delta",
            "id": run_id,
            "payload": { "delta": text_delta }
        }),
        NormalizedEvent::ToolStart {
            run_id,
            tool_call_id,
            tool,
            input,
            call_index,
        } => json!({
            "type": "tool.call",
            "id": run_id,
            "payload": {
                "call_id": tool_call_id,
                "tool": tool,
                "args": input,
                "call_index": call_index
            }
        }),
        NormalizedEvent::Artifact { run_id, artifact } => json!({
            "type": "ui.render",
            "id": run_id,
            "payload": {
                "schema": "a2ui.v1",
                "component": "artifact",
                "props": artifact
            }
        }),
        NormalizedEvent::StatePatch { run_id, patch } => json!({
            "type":"StatePatch", "data":{"run_id":run_id,"patch":sanitize_memory_context_patch(patch)}
        }),
        // Default fallthrough to raw event
        other => serde_json::to_value(other).unwrap_or(json!({"error": "serialization_failed"})),
    }
}

/// Map a `NormalizedEvent` to an **official AG-UI protocol** event
/// (`RUN_STARTED`, `TEXT_MESSAGE_CONTENT`, `TOOL_CALL_*`, `STATE_DELTA`, …)
/// instead of UAR's invented `agui.*` names (CH-21, fable §7 R6). This is what
/// CopilotKit / Microsoft Agent Framework / Oracle A2UI clients expect on the
/// wire. Payloads use official field names; UAR-only signals are named
/// `CUSTOM` extensions. This is intentionally separate from the deprecated
/// legacy `agui.*` mapping (`to_agui_event`).
///
/// Transport-free: this returns `(event_name, json)` and knows nothing about
/// SSE/WebSocket. `api/sse.rs::build_sse_response` frames the result for HTTP;
/// the embedded runtime encodes it directly. Returns `None` for events that
/// don't produce a wire frame.
#[must_use]
pub fn to_agui_spec_event(event: &NormalizedEvent) -> Option<(&'static str, serde_json::Value)> {
    const PROFILE: &str = "uar.agui/1";
    let custom = |name: &'static str, run_id: Option<&str>, value: serde_json::Value| {
        (
            "CUSTOM",
            serde_json::json!({
                "type": "CUSTOM",
                "profile": PROFILE,
                "name": name,
                "value": value,
                "runId": run_id,
                "threadId": run_id,
            }),
        )
    };

    let mapped = match event {
        NormalizedEvent::ClientToolsRequested {
            run_id,
            batch_id,
            calls,
        } => custom(
            "uar.client_tools.requested",
            Some(run_id),
            serde_json::json!({"batchId":batch_id,"calls":calls}),
        ),
        NormalizedEvent::RunStart { run_id, agent_id } => (
            "RUN_STARTED",
            serde_json::json!({
                "type": "RUN_STARTED", "profile": PROFILE,
                "threadId": run_id, "runId": run_id,
                "input": { "agentId": agent_id }
            }),
        ),
        NormalizedEvent::ChatDelta { run_id, text_delta } => (
            "TEXT_MESSAGE_CONTENT",
            serde_json::json!({
                "type": "TEXT_MESSAGE_CONTENT", "profile": PROFILE,
                "messageId": format!("{run_id}:assistant"), "delta": text_delta,
                "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::ThinkingDelta { .. } => return None,
        NormalizedEvent::ReasoningDelta { run_id, text_delta } => (
            "REASONING_MESSAGE_CONTENT",
            serde_json::json!({
                "type": "REASONING_MESSAGE_CONTENT", "profile": PROFILE,
                "messageId": format!("{run_id}:reasoning"), "delta": text_delta,
                "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::Citation { run_id, sources } => custom(
            "uar.citation.added",
            Some(run_id),
            serde_json::json!({ "citation": sources }),
        ),
        NormalizedEvent::RagCitations { run_id, citations } => custom(
            "uar.rag_citations",
            Some(run_id),
            serde_json::json!({ "citations": citations }),
        ),
        NormalizedEvent::RagDiagnostic {
            run_id,
            code,
            message,
        } => custom(
            "uar.rag.diagnostic",
            Some(run_id),
            serde_json::json!({ "code": code, "message": message }),
        ),
        NormalizedEvent::MemoryRecall { run_id, items } => custom(
            "uar.memory.recall",
            Some(run_id),
            serde_json::json!({ "items": items, "count": items.len() }),
        ),
        NormalizedEvent::AgentSelected {
            run_id,
            source_agent_id,
            selected_agent_id,
            selected_agent_name,
            selected_thread_id,
            selection_method,
            roster_revision,
        } => custom(
            "uar.agent.selected",
            Some(run_id),
            serde_json::json!({
                "sourceAgentId": source_agent_id,
                "agent": { "id": selected_agent_id, "title": selected_agent_name },
                "selectedThreadId": selected_thread_id,
                "selectionMethod": selection_method,
                "rosterRevision": roster_revision,
            }),
        ),
        NormalizedEvent::SkillActivated {
            run_id,
            skill_id,
            title,
            selection_method,
        } => custom(
            "uar.skill.activated",
            Some(run_id),
            serde_json::json!({
                "skill": { "id": skill_id, "title": title },
                "selectionMethod": selection_method
            }),
        ),
        NormalizedEvent::ToolDelta {
            run_id,
            tool_call_id,
            delta,
            ..
        } => (
            "TOOL_CALL_ARGS",
            serde_json::json!({
                "type": "TOOL_CALL_ARGS", "profile": PROFILE,
                "toolCallId": tool_call_id, "delta": delta.to_string(),
                "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::ToolStart {
            run_id,
            tool_call_id,
            tool,
            input,
            ..
        } => (
            "TOOL_CALL_END",
            serde_json::json!({
                "type": "TOOL_CALL_END", "profile": PROFILE,
                "toolCallId": tool_call_id, "toolCallName": tool,
                "arguments": input, "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::ToolEnd {
            run_id,
            tool_call_id,
            tool,
            output,
            ok,
            ..
        } => (
            "TOOL_CALL_RESULT",
            serde_json::json!({
                "type": "TOOL_CALL_RESULT", "profile": PROFILE,
                "messageId": format!("{run_id}:tool:{tool_call_id}"),
                "toolCallId": tool_call_id, "toolCallName": tool,
                "content": output.to_string(),
                "isError": !ok,
                "role": "tool", "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::Artifact { run_id, artifact }
        | NormalizedEvent::ArtifactDisplay { run_id, artifact } => custom(
            "uar.artifact.available",
            Some(run_id),
            serde_json::json!({
                "artifactId": artifact.artifact_id,
                "artifactType": artifact.artifact_type,
                "title": artifact.title, "content": artifact.content,
                "language": artifact.language, "metadata": artifact.metadata,
                "sourceRunId": run_id
            }),
        ),
        NormalizedEvent::ArtifactInputRequest { run_id, artifact } => custom(
            "uar.artifact.input_required",
            Some(run_id),
            serde_json::json!({
                "artifactId": artifact.artifact_id,
                "artifactType": artifact.artifact_type,
                "title": artifact.title, "content": artifact.content,
                "metadata": artifact.metadata,
                "sourceRunId": run_id
            }),
        ),
        NormalizedEvent::PresentationDiagnostic {
            run_id,
            code,
            message,
        } => custom(
            "uar.presentation.diagnostic",
            Some(run_id),
            serde_json::json!({ "code": code, "message": message }),
        ),
        NormalizedEvent::Error {
            run_id,
            code,
            message,
        } => (
            "RUN_ERROR",
            serde_json::json!({
                "type": "RUN_ERROR", "profile": PROFILE,
                "threadId": run_id, "runId": run_id,
                "code": code, "message": message
            }),
        ),
        NormalizedEvent::RunDone { run_id } => (
            "RUN_FINISHED",
            serde_json::json!({
                "type": "RUN_FINISHED", "profile": PROFILE,
                "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::Cancelled { run_id, usage } => {
            let mut payload = json!({
                "type": "RUN_ERROR", "profile": PROFILE,
                "threadId": run_id, "runId": run_id,
                "code": "CANCELLED", "message": "Run cancelled"
            });
            if let Some(usage) = usage {
                let mut reported = json!({
                    "inputTokens": usage.input_tokens, "outputTokens": usage.output_tokens,
                    "totalTokens": usage.total_tokens, "costUsdEstimate": usage.cost_usd_estimate,
                    "model": usage.model
                });
                if let Some(count) = usage.uncached_input_tokens {
                    reported["uncachedInputTokens"] = count.into();
                }
                if let Some(count) = usage.cache_read_input_tokens {
                    reported["cacheReadInputTokens"] = count.into();
                }
                if let Some(count) = usage.cache_creation_input_tokens {
                    reported["cacheCreationInputTokens"] = count.into();
                }
                payload["result"] = json!({"usage": reported});
            }
            ("RUN_ERROR", payload)
        }
        NormalizedEvent::SycophancyFlagged {
            run_id,
            sycophancy_score,
            has_critical,
            correction_mandatory,
            classifications,
        } => custom(
            "uar.quality.sycophancy_flagged",
            Some(run_id),
            serde_json::json!({
                "score": sycophancy_score, "hasCritical": has_critical,
                "correctionMandatory": correction_mandatory,
                "classifications": classifications
            }),
        ),
        NormalizedEvent::SycophancyCorrected {
            run_id,
            corrected_text,
        } => custom(
            "uar.quality.sycophancy_corrected",
            Some(run_id),
            serde_json::json!({ "correctedText": corrected_text }),
        ),
        NormalizedEvent::GuardrailFlagged {
            run_id,
            category,
            reason,
        } => custom(
            "uar.guardrail.flagged",
            run_id.as_deref(),
            serde_json::json!({ "category": category, "reason": reason }),
        ),
        NormalizedEvent::RuntimeStep { run_id, step, kind, graph, tool, observed_at } => {
            let step_name = graph.as_ref().map_or_else(|| format!("step-{step}"), |graph| graph.node_id.clone());
            let event_type = match kind.as_str() {
                "started" => "STEP_STARTED",
                "finished" => "STEP_FINISHED",
                _ => return Some(custom("uar.runtime.step", Some(run_id), json!({
                    "step": step, "status": kind, "graph": graph, "tool": tool, "observedAt": observed_at,
                }))),
            };
            let mut payload = json!({
                "type": event_type, "profile": PROFILE,
                "stepId": format!("step-{step}"), "stepName": step_name,
                "threadId": run_id, "runId": run_id
            });
            if let Some(at) = observed_at {
                payload["timestamp"] = json!(at.timestamp_millis());
            }
            if let Some(graph) = graph {
                payload["metadata"] = json!({"uar":{"graph":graph,"status":kind}});
            }
            (event_type, payload)
        }
        NormalizedEvent::McpServerStateChanged { run_id, lifecycle } => custom(
            "uar.mcp.server_state",
            run_id.as_deref(),
            serde_json::json!(lifecycle),
        ),
        NormalizedEvent::AgentThreadStarted { run_id, lifecycle } => {
            subagent_spec_event("SUBAGENT_STARTED", run_id, lifecycle)
        }
        NormalizedEvent::AgentThreadFinished { run_id, lifecycle } => {
            subagent_spec_event("SUBAGENT_FINISHED", run_id, lifecycle)
        }
        NormalizedEvent::AgentThreadError { run_id, lifecycle } => {
            subagent_spec_event("SUBAGENT_ERROR", run_id, lifecycle)
        }
        NormalizedEvent::AgentThreadUpdated { run_id, lifecycle } => {
            subagent_spec_event("CUSTOM", run_id, lifecycle)
        }
        NormalizedEvent::StatePatch { run_id, patch } => (
            "STATE_DELTA",
            serde_json::json!({
                "type": "STATE_DELTA", "profile": PROFILE,
                "delta": sanitize_memory_context_patch(patch), "threadId": run_id, "runId": run_id
            }),
        ),
        NormalizedEvent::ContextAction(action) => custom(
            "uar.context.updated",
            None,
            serde_json::json!({
                "strategy": action.strategy,
                "messagesRemoved": action.messages_removed,
                "tokensSaved": action.tokens_saved,
                "wasApplied": action.was_applied,
                "summaryGenerated": action.summary_generated
            }),
        ),
        NormalizedEvent::BudgetAlert {
            run_id,
            scope,
            scope_id,
            spent_usd,
            limit_usd,
            exceeded,
        } => custom(
            "uar.budget.alert",
            Some(run_id),
            serde_json::json!({
                "scope": scope, "scopeId": scope_id, "spentUsd": spent_usd,
                "limitUsd": limit_usd, "exceeded": exceeded
            }),
        ),
        NormalizedEvent::MemoryMutation {
            run_id,
            operation,
            memory_id,
            content,
            scope,
            memory_type,
        } => custom(
            "uar.memory.mutation",
            Some(run_id),
            serde_json::json!({
                "operation": operation, "memoryId": memory_id, "content": content,
                "scope": scope, "memoryType": memory_type
            }),
        ),
        NormalizedEvent::ToolCallApprovalRequired {
            run_id,
            approval_id,
            admission_id,
            tool_call_id,
            name,
            arguments_json,
            risk_reason,
            ..
        } => custom(
            "uar.tool.approval_required",
            Some(run_id),
            serde_json::json!({
                "approvalId": approval_id,
                "admissionId": admission_id,
                "toolCallId": tool_call_id, "name": name,
                "arguments": arguments_json, "riskReason": risk_reason
            }),
        ),
        NormalizedEvent::ToolCallDenied {
            run_id,
            tool_call_id,
            name,
            reason,
            ..
        } => custom(
            "uar.tool.denied",
            Some(run_id),
            serde_json::json!({
                "toolCallId": tool_call_id, "name": name, "reason": reason
            }),
        ),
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
        } => {
            let mut usage = serde_json::json!({
                "inputTokens": input_tokens, "outputTokens": output_tokens,
                "totalTokens": total_tokens, "costUsdEstimate": cost_usd_estimate, "model": model
            });
            if let Some(count) = uncached_input_tokens {
                usage["uncachedInputTokens"] = (*count).into();
            }
            if let Some(count) = cache_read_input_tokens {
                usage["cacheReadInputTokens"] = (*count).into();
            }
            if let Some(count) = cache_creation_input_tokens {
                usage["cacheCreationInputTokens"] = (*count).into();
            }
            (
                "RUN_FINISHED",
                serde_json::json!({
                    "type": "RUN_FINISHED", "profile": PROFILE,
                    "threadId": run_id, "runId": run_id,
                    "result": { "usage": usage }
                }),
            )
        }
    };
    Some(mapped)
}

/// Preserve the root stream's run identity while correlating the actual child
/// turn. Pre-start transitions have no child run ID and use a named extension,
/// never a fabricated SUBAGENT_STARTED/FINISHED/ERROR run identifier.
fn subagent_spec_event(
    requested_type: &'static str,
    run_id: &str,
    lifecycle: &crate::uar::domain::events::AgentLifecycle,
) -> (&'static str, Value) {
    let Some(child_run_id) = lifecycle
        .child_run_id
        .as_deref()
        .filter(|_| requested_type != "CUSTOM")
    else {
        let name = if requested_type == "SUBAGENT_ERROR" {
            "uar.agent_thread.error"
        } else {
            "uar.agent_thread.updated"
        };
        return (
            "CUSTOM",
            json!({
                "type": "CUSTOM", "profile": "uar.agui/1", "name": name,
                "runId": run_id, "threadId": lifecycle.root_thread_id,
                "timestamp": lifecycle.timestamp.timestamp_millis(), "value": lifecycle,
            }),
        );
    };
    let mut payload = json!({
        "type": requested_type, "profile": "uar.agui/1",
        "runId": run_id, "threadId": lifecycle.root_thread_id,
        "subagentRunId": child_run_id,
        "timestamp": lifecycle.timestamp.timestamp_millis(), "lifecycle": lifecycle,
    });
    if requested_type == "SUBAGENT_STARTED" {
        payload["name"] = json!(lifecycle.canonical_path);
        if lifecycle.parent_thread_id != lifecycle.root_thread_id
            && let Some(parent_run_id) = &lifecycle.parent_run_id
        {
            payload["parentSubagentRunId"] = json!(parent_run_id);
        }
    } else if requested_type == "SUBAGENT_ERROR" {
        // Stored backend messages may contain prompts or secrets. Only a
        // host-defined category crosses the lifecycle transport boundary.
        let cancelled = lifecycle.terminal_outcome
            == Some(crate::uar::domain::events::AgentLifecycleOutcome::Cancelled);
        payload["code"] = json!(if cancelled {
            "CANCELLED"
        } else {
            "AGENT_FAILED"
        });
        payload["message"] = json!(if cancelled {
            "Child agent cancelled"
        } else {
            "Child agent failed"
        });
    }
    (requested_type, payload)
}

/// Add the stable UAR profile metadata shared by live and replayed AG-UI frames.
#[must_use]
pub fn enrich_agui_spec_payload(
    event_type: &str,
    mut payload: serde_json::Value,
    source_id: &str,
    ordinal: u64,
) -> serde_json::Value {
    // Frames synthesized from one retained runtime event share its ordering
    // sequence. Their stable event ids carry the per-frame ordinal, so an
    // arbitrarily long tool-argument stream cannot overlap the next event's
    // sequence range.
    let sequence = source_id.parse::<u64>().unwrap_or(0).saturating_mul(16);
    if let Some(object) = payload.as_object_mut() {
        object.insert("type".to_string(), serde_json::json!(event_type));
        object.insert("profile".to_string(), serde_json::json!("uar.agui/1"));
        object.insert(
            "eventId".to_string(),
            serde_json::json!(format!("{source_id}:{ordinal}")),
        );
        object.insert("sequence".to_string(), serde_json::json!(sequence));
    }
    payload
}
