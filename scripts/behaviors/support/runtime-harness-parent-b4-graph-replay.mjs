import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';
import { evidenceMediaType } from './runtime-harness-parent-b4-bindings.mjs';
import { readGraphVenueBuilds } from './runtime-harness-parent-b4-graph-builds.mjs';
import { reconcileReports } from './runtime-harness-parent-b4-reports.mjs';
import { createGraphReplaySupervisor, graphEngineLogTarget, requestGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const MAX_BYTES = 1024 * 1024;
const MAX_EVENTS = 512;
const TERMINALS = new Set(['agui.error', 'agui.cancelled', 'agui.done']);
const SPEC_TERMINALS = new Set(['RUN_ERROR', 'RUN_FINISHED']);
const SUBAGENT_EVENTS = new Map([
  ['agui.subagent.started', 'SUBAGENT_STARTED'], ['agui.subagent.finished', 'SUBAGENT_FINISHED'],
  ['agui.subagent.error', 'SUBAGENT_ERROR'], ['agui.subagent.updated', 'CUSTOM'],
]);
const SNAPSHOT_FRAMES = new Map([
  ['STATE_SNAPSHOT', 'state-snapshot'],
  ['MESSAGES_SNAPSHOT', 'messages-snapshot'],
  ['CUSTOM', 'presentation-snapshot'],
]);
const ID = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const SHA256 = /^[a-f0-9]{64}$/;
const RETENTION = new Set(['process-local-bounded', 'durable-archive']);
const isId = value => typeof value === 'string' && ID.test(value);
const isDigest = value => typeof value === 'string' && SHA256.test(value);
const isCursor = value => Number.isSafeInteger(value) && value >= 0;
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const verifiedCaptures = new WeakMap();

function requireReplay(condition, code) {
  if (!condition) throw Object.assign(new Error(`GRAPH-02 ${code}`), { code });
}

export function matchesApprovalDisplay(pending, expectedArguments) {
  const display = JSON.parse(pending.argumentsJson);
  const operation = pending.name;
  if (isDeepStrictEqual(display, { operation, detailsAvailable: false })) return true;
  return display?.operation === operation && Object.keys(display).length === 2 && expectedArguments(display.arguments);
}

function ownerReads({ baseUrl, workspaceId, observationTimeoutMs, signal: venueSignal }) {
  const base = new URL(baseUrl);
  requireReplay(['http:', 'https:'].includes(base.protocol) && ['127.0.0.1', '[::1]'].includes(base.hostname)
    && base.pathname === '/' && !base.username && !base.password && !base.search && !base.hash
    && isId(workspaceId) && Number.isSafeInteger(observationTimeoutMs)
    && observationTimeoutMs > 0 && observationTimeoutMs <= 300_000, 'owner_scope_invalid');
  const deadline = AbortSignal.timeout(observationTimeoutMs);
  const signal = venueSignal ? AbortSignal.any([deadline, venueSignal]) : deadline;
  const read = (path, accept, cursor) => fetch(new URL(path, base), {
    signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: accept, 'x-uar-workspace-id': workspaceId,
      ...(cursor === undefined ? {} : { 'Last-Event-ID': String(cursor) }) },
  });
  const admit = (sessionId, input, agentId = 'orchestrator-agent') => fetch(new URL('/api/uar/runs', base), {
    method: 'POST', signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
    body: JSON.stringify({ agent_id: agentId, session_id: sessionId, input }),
  });
  const post = (path, payload) => fetch(new URL(path, base), {
    method: 'POST', signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
    body: JSON.stringify(payload),
  });
  const decide = (path, approvalId, approved = true) => post(path, { approval_id: approvalId, approved });
  return { read, admit, decide, post, signal };
}

async function* body(response) {
  requireReplay(response.body, 'owner_body_missing');
  let size = 0;
  for await (const chunk of response.body) {
    size += chunk.length;
    requireReplay(size <= MAX_BYTES, 'owner_body_too_large');
    yield Buffer.from(chunk);
  }
}

const graph06ResponseCodes = new Set([
  'approval_persistence_unavailable', 'checkpoint_admission_denied', 'checkpoint_execution_unavailable',
  'checkpoint_executor_closed', 'checkpoint_predecessor_uncertain', 'checkpoint_resume_conflict',
  'checkpoint_resume_evidence_unavailable', 'checkpoint_resume_invalid', 'checkpoint_resume_unavailable',
  'checkpoint_resume_unsupported', 'durable_tool_outcomes_unsupported', 'history_invalid',
  'knowledge_evidence_blocked', 'principal_invalid', 'run_artifact_mismatch', 'run_artifact_snapshot_unavailable',
  'run_binding_changed', 'run_binding_invalid', 'run_binding_owner_mismatch', 'run_mcp_grant_authentication_required',
  'run_target_changed', 'service_binding_invalid', 'service_binding_unavailable', 'service_instance_incompatible',
  'service_reattachment_mismatch', 'target_model_unavailable', 'tool_outcomes_storage_unavailable', 'TOOL_OUTCOME_UNKNOWN',
]);

export async function requireGraph06Response(response, expectedStatus, operation) {
  if (response.status === expectedStatus) return;
  const details = { operation, status: response.status, expectedStatus, responseCode: null, responseSha256: null };
  try {
    const chunks = [];
    if (response.body) for await (const chunk of body(response)) chunks.push(chunk);
    const bytes = Buffer.concat(chunks);
    details.responseSha256 = hash(bytes);
    details.responseBody = bytes.length ? 'other' : 'empty';
    if (bytes.length && /^application\/(?:[a-z0-9.+-]+\+)?json\b/i.test(response.headers.get('content-type') ?? '')) {
      try {
        const payload = JSON.parse(bytes.toString('utf8'));
        details.responseBody = 'json';
        if (graph06ResponseCodes.has(payload?.code)) details.responseCode = payload.code;
        if (operation === 'resume-checkpoint' && response.status === 422 && typeof payload?.error === 'string') {
          // Protected state errors can contain checkpoint IDs and parser text.
          if (/^checkpoint \S+ has an unreadable state bag:/.test(payload.error)) details.reason = 'invalid_checkpoint_state';
          else if (/^checkpoint \S+ message \d+ is not a valid conversation message:/.test(payload.error)) {
            details.reason = 'invalid_checkpoint_message';
          }
        }
      } catch {
        details.responseBody = 'invalid_json';
      }
    }
  } catch (error) {
    details.responseBody = error?.code === 'owner_body_too_large' ? 'too_large' : 'unreadable';
  }
  throw Object.assign(new Error(`GRAPH-06 owner response ${JSON.stringify(details)}`), {
    graph06OwnerResponse: true, graph06OwnerResponseDetails: details,
  });
}

async function readJson(response, expectedStatus, graph06Operation) {
  if (graph06Operation !== undefined) await requireGraph06Response(response, expectedStatus, graph06Operation);
  if (response.status !== expectedStatus) {
    await response.body?.cancel();
    throw Object.assign(new Error('GRAPH-02 unexpected owner response status'), {
      code: 'owner_response_status',
      status: response.status,
    });
  }
  const chunks = [];
  for await (const chunk of body(response)) chunks.push(chunk);
  const bytes = Buffer.concat(chunks);
  return { value: JSON.parse(bytes.toString('utf8')), sha256: hash(bytes), bytes };
}

function parseFrame(block) {
  const fields = new Map();
  for (const line of block.split(/\r?\n/)) {
    const match = /^(id|event|data): ?(.*)$/.exec(line);
    if (!match) continue;
    const [, field, value] = match;
    const previous = fields.get(field);
    requireReplay(previous === undefined || field === 'data', 'sse_fields_ambiguous');
    fields.set(field, previous === undefined ? value : `${previous}\n${value}`);
  }
  if (!fields.has('data')) return null;
  const name = fields.get('event');
  const id = fields.get('id');
  const data = JSON.parse(fields.get('data'));
  requireReplay(typeof name === 'string' && name === data?.type, 'sse_event_type_mismatch');
  return { name, id, data };
}

async function* frames(response) {
  if (response.status === 409) {
    const rejection = await readJson(response, 409);
    requireReplay(rejection.value.code !== 'STREAM_GAP', 'replay_stream_gap');
    throw Object.assign(new Error('GRAPH-02 owner stream was refused'), { code: 'owner_stream_refused' });
  }
  if (response.status !== 200 || !/^text\/event-stream\b/i.test(response.headers.get('content-type') ?? '')) {
    await response.body?.cancel();
    requireReplay(false, 'owner_stream_unavailable');
  }
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let pending = '';
  for await (const chunk of body(response)) {
    pending += decoder.decode(chunk, { stream: true });
    let boundary;
    while ((boundary = /\r?\n\r?\n/.exec(pending))) {
      const record = parseFrame(pending.slice(0, boundary.index));
      pending = pending.slice(boundary.index + boundary[0].length);
      if (record) yield record;
    }
  }
  pending += decoder.decode();
  requireReplay(!pending.trim(), 'sse_partial_frame');
}

async function* orderedFrames(response, { runId, start, onGraphFrame, onInitialSnapshot, onFrame }) {
  const snapshots = new Set();
  let previous;
  let total = 0;
  for await (const { name, id, data } of frames(response)) {
    requireReplay(++total <= MAX_EVENTS, 'sse_event_limit');
    requireReplay(!(name === 'CUSTOM' && data.name === 'uar.stream.gap'), 'replay_stream_gap');
    const snapshotKind = SNAPSHOT_FRAMES.get(name);
    if (snapshotKind && data.eventId === `${start}:${snapshotKind}`) {
      requireReplay(!previous && id === undefined && data.runId === runId && data.profile === 'uar.agui/1'
        && !snapshots.has(snapshotKind) && (name !== 'CUSTOM' || data.name === 'uar.presentation.snapshot'),
      'sse_snapshot_identity');
      snapshots.add(snapshotKind);
      if (snapshotKind === 'messages-snapshot') onInitialSnapshot?.();
      continue;
    }
    const match = /^([1-9]\d*):(0|[1-9]\d*)$/.exec(data.eventId ?? '');
    const native = Number(match?.[1]);
    const ordinal = Number(match?.[2]);
    requireReplay(snapshots.has('messages-snapshot') && isCursor(native) && native > start
      && isCursor(ordinal) && data.sequence === native * 16 && data.profile === 'uar.agui/1'
      && (id === undefined || id === String(native)), 'sse_native_identity');
    requireReplay(previous?.native === native
      ? !previous.acknowledged && ordinal === previous.ordinal + 1
      : (!previous || (previous.acknowledged && native > previous.native)) && ordinal === 0,
    'sse_native_order');
    const row = { native, ordinal, name, acknowledged: id !== undefined };
    if (name === 'STATE_DELTA' && Array.isArray(data.delta)) {
      const usage = data.delta.filter(patch => patch.path === '/graph_usage');
      if (usage.length) {
        requireReplay(data.runId === runId && row.acknowledged, 'sse_graph_usage_scope');
        row.graphUsageSha256 = hash(JSON.stringify(usage));
      }
    }
    if (name === 'CUSTOM' && data.name === 'uar.runtime.step' && data.value?.graph) {
      const graph = data.value.graph;
      requireReplay(data.runId === runId && graph.run_id === runId
        && isId(graph.node_id) && isCursor(graph.iteration), 'sse_graph_step_identity');
      row.step = { nodeId: graph.node_id, iteration: graph.iteration, status: data.value.status, tool: data.value.tool ?? null };
    }
    if (['STEP_STARTED', 'STEP_FINISHED'].includes(name) && data.metadata?.uar?.graph) {
      const { graph, status } = data.metadata.uar;
      requireReplay(data.runId === runId && graph.run_id === runId && data.stepName === graph.node_id
        && isId(graph.node_id) && isCursor(graph.iteration)
        && status === (name === 'STEP_STARTED' ? 'started' : 'finished'), 'sse_graph_step_identity');
      row.step = { nodeId: graph.node_id, iteration: graph.iteration, status, tool: null };
    }
    if (name.startsWith('SUBAGENT_') || (name === 'CUSTOM' && /^uar\.agent_thread\.(updated|error)$/.test(data.name))) {
      const lifecycle = name === 'CUSTOM' ? data.value : data.lifecycle;
      requireReplay(data.runId === runId && typeof lifecycle?.lifecycle_id === 'string'
        && isCursor(lifecycle.revision) && data.threadId === lifecycle.root_thread_id
        && data.timestamp === Date.parse(lifecycle.timestamp)
        && (name === 'CUSTOM' || data.subagentRunId === lifecycle.child_run_id), 'sse_child_lifecycle_identity');
      if (name === 'SUBAGENT_STARTED') {
        const parent = lifecycle.parent_thread_id !== lifecycle.root_thread_id && lifecycle.parent_run_id != null
          ? lifecycle.parent_run_id : undefined;
        requireReplay(data.name === lifecycle.canonical_path && data.parentSubagentRunId === parent,
          'sse_child_parent_identity');
      }
      if (name === 'SUBAGENT_ERROR') {
        requireReplay(data.code === (lifecycle.terminal_outcome === 'cancelled' ? 'CANCELLED' : 'AGENT_FAILED'),
          'sse_child_terminal_code');
      }
      row.child = { lifecycle, ...(name === 'CUSTOM' && { customName: data.name }) };
    }
    if (SPEC_TERMINALS.has(name)) {
      requireReplay(data.runId === runId && data.threadId === runId && row.acknowledged,
        'sse_terminal_identity');
      row.code = data.code ?? null;
    }
    if (row.step || row.child) onGraphFrame?.({ native, ordinal, name, data });
    onFrame?.({ native, name, data });
    previous = row;
    yield row;
  }
  requireReplay(!previous || previous.acknowledged, 'sse_native_group_incomplete');
}

export async function readOwnedToolLoopProjection(request, runId) {
  requireReplay(isId(runId), 'tool_loop_owner_run');
  const evidence = { steps: [], toolEvents: [], terminals: [] };
  const response = await request(`/api/uar/runs/${runId}/stream?stream_mode=agui_spec&last_event_id=0`, 'text/event-stream');
  for await (const frame of orderedFrames(response, { runId, start: 0, onFrame({ native, name, data }) {
    if (name === 'STEP_STARTED' || name === 'STEP_FINISHED') {
      requireReplay(data.runId === runId && data.threadId === runId && data.stepId === data.stepName
        && /^step-[1-9]\d*$/.test(data.stepId) && !data.metadata?.uar?.graph, 'tool_loop_step_identity');
      evidence.steps.push({ eventId: native, runId, step: Number(data.stepId.slice(5)), kind: name });
    } else if (name.startsWith('TOOL_CALL_')) {
      requireReplay((data.runId ?? data.threadId) === runId && typeof data.toolCallId === 'string', 'tool_loop_tool_identity');
      evidence.toolEvents.push({ eventId: native, runId, name, toolCallId: data.toolCallId });
    }
  } })) {
    if (SPEC_TERMINALS.has(frame.name)) evidence.terminals.push({ eventId: frame.native, runId, name: frame.name, code: frame.code });
  }
  requireReplay(evidence.terminals.length === 1, 'tool_loop_owner_terminal');
  return evidence;
}

// Observe the owner-scoped graph success and resolve only the exact local
// child dispatch and, if required, its invocation-owned read-only tool.
export async function observeOwnedGraphSuccess(scope) {
  const observer = new AbortController();
  const { read, admit, decide, signal } = ownerReads({ ...scope,
    signal: scope.signal ? AbortSignal.any([scope.signal, observer.signal]) : observer.signal });
  const { sessionId, input, callId, toolName } = scope;
  requireReplay(isId(sessionId) && isId(callId) && isId(toolName) && typeof input === 'string' && input.length <= 4096,
    'graph01_scope_invalid');
  const admitted = await readJson(await admit(sessionId, input), 200);
  const runId = admitted.value.run_id;
  requireReplay(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'graph01_admission_changed');
  const path = `/api/uar/runs/${runId}`;
  const publicTrace = [];
  const projected = [];
  const live = (async () => {
    const output = await read(`${path}/stream?stream_mode=agui_spec`, 'text/event-stream', 0);
    for await (const frame of orderedFrames(output, { runId, start: 0, onGraphFrame: row => publicTrace.push(row),
      onInitialSnapshot: scope.onStreamReady })) projected.push(frame);
    return {};
  })().catch(error => ({ error }));
  try {
    return await observeGraphSuccess({ path, runId, admitted, live, publicTrace, projected, read, decide, signal,
      input, callId, toolName, argumentMarker: scope.argumentMarker });
  } finally {
    observer.abort();
    await live;
  }
}

async function observeGraphSuccess({ path, runId, admitted, live, publicTrace, projected, read, decide, signal,
  input, callId, toolName, argumentMarker }) {
  const approvals = new Map();
  let history;
  for (;;) {
    history = await readJson(await read(`${path}/events?after=0`, 'application/json'), 200);
    const events = snapshotEvents(history.value, runId, 0);
    requireReplay(history.value.gapReason === null && history.value.firstAvailableEventId === 1,
      'graph01_retained_history_incomplete');
    const terminal = events.find(event => TERMINALS.has(event.eventName));
    if (terminal) {
      requireReplay(terminal.eventName === 'agui.done' && terminal.eventId === history.value.cursor,
        'graph01_root_did_not_complete');
      break;
    }
    const { value } = await readJson(await read(`${path}/tool-approval/pending`, 'application/json'), 200);
    requireReplay(value.runId === runId, 'graph01_approval_run_changed');
    if (value.pending) {
      const pending = value.pending;
      const spawn = pending.name === 'spawn_agent';
      const displayMatches = matchesApprovalDisplay(pending, args => spawn
        ? args?.artifact_id === 'general-purpose' && args.delegated_prompt === input
        : isDeepStrictEqual(args, { marker: argumentMarker }));
      requireReplay(pending.version === 1 && pending.rootRunId === runId && isId(pending.issuerId)
        && isId(pending.approvalId) && pending.challengeId === pending.approvalId && isId(pending.admissionId) && displayMatches
        && (spawn ? isId(pending.toolCallId) : approvals.has('spawn_agent') && pending.name === toolName && pending.toolCallId === callId),
      'graph01_approval_scope_changed');
      const previous = approvals.get(pending.name);
      if (!previous) {
        const resolved = await readJson(await decide(`${path}/tool-approval`, pending.approvalId), 200);
        requireReplay(resolved.value.resolved === true, 'graph01_approval_not_resolved');
        approvals.set(pending.name, { id: pending.approvalId, sha256: resolved.sha256 });
      } else {
        requireReplay(previous.id === pending.approvalId, 'graph01_extra_approval');
      }
    }
    await delay(50, undefined, { signal });
  }
  requireReplay(approvals.has('spawn_agent'), 'graph01_spawn_approval_unobserved');
  const streamed = await live;
  if (streamed.error) throw streamed.error;
  const terminal = projected.filter(row => SPEC_TERMINALS.has(row.name));
  requireReplay(terminal.length === 1 && terminal[0].name === 'RUN_FINISHED' && terminal[0].native === history.value.cursor
    && terminal[0] === projected.at(-1), 'graph01_public_terminal_changed');
  return { runId, admissionSha256: admitted.sha256, retainedSha256: history.sha256, retained: history.value,
    retainedBytes: history.bytes.toString('utf8'), publicTrace, publicTerminal: terminal[0],
    approvals: { spawn: approvals.get('spawn_agent').sha256, tool: approvals.get(toolName)?.sha256 ?? null } };
}

function snapshotEvents(value, runId, after) {
  requireReplay(value?.version === 1 && value.runId === runId && value.after === after
    && isCursor(value.cursor) && RETENTION.has(value.retention) && Array.isArray(value.events)
    && value.events.length <= MAX_EVENTS, 'owner_snapshot_scope');
  requireReplay(value.events.every((event, index) =>
    isCursor(event.eventId) && event.eventId > (value.events[index - 1]?.eventId ?? after)
    && event.eventId <= value.cursor && typeof event.eventName === 'string'), 'owner_snapshot_order');
  return value.events;
}

// Capture owner decisions and host evidence from a single GRAPH-03 run.
// The separate provider and MCP collaborators supply proposal and effect counts.
export async function observeOwnedGraphDenial(scope) {
  const { read, admit, decide, post, signal } = ownerReads(scope);
  const { sessionId, input, arm, firstCallId, toolName, marker } = scope;
  const isGraph = arm !== 'linear-owner';
  const isOperator = arm !== 'graph-policy';
  const admitted = await readJson(await admit(sessionId, input, isGraph ? 'orchestrator-agent' : 'general-purpose'), 200);
  const runId = admitted.value.run_id;
  requireReplay(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'graph03_admission_changed');
  const path = `/api/uar/runs/${runId}`;
  const decisions = new Map();
  let history;
  for (;;) {
    history = await readJson(await read(`${path}/events?after=0`, 'application/json'), 200);
    const events = snapshotEvents(history.value, runId, 0);
    requireReplay(history.value.gapReason === null && history.value.firstAvailableEventId === 1,
      'graph03_retained_history_incomplete');
    if (events.some(event => TERMINALS.has(event.eventName))) break;
    const { value, sha256: pendingSha256 } = await readJson(await read(`${path}/tool-approval/pending`, 'application/json'), 200);
    requireReplay(value.version === 1 && value.runId === runId, 'graph03_pending_scope_changed');
    if (value.pending) {
      const pending = value.pending;
      const spawn = pending.name === 'spawn_agent';
      const displayMatches = matchesApprovalDisplay(pending, args => spawn
        ? args?.artifact_id === 'general-purpose' && args.delegated_prompt === input
        : isDeepStrictEqual(args, { marker }));
      requireReplay(pending.rootRunId === runId && isId(pending.approvalId) && pending.challengeId === pending.approvalId
        && isId(pending.admissionId) && isId(pending.toolCallId) && displayMatches
        && (spawn ? isGraph : isOperator && pending.name === toolName && pending.toolCallId === firstCallId),
      'graph03_unexpected_approval');
      const previous = decisions.get(pending.name);
      if (!previous) {
        const { value: response, sha256: decisionSha256 } = await readJson(await decide(`${path}/tool-approval`, pending.approvalId, spawn), 200);
        requireReplay(response.resolved === true && response.decision === (spawn ? 'allow' : 'deny'),
          'graph03_decision_not_recorded');
        decisions.set(pending.name, { rootRunId: runId, toolCallId: pending.toolCallId, name: pending.name,
          approvalId: pending.approvalId, admissionId: pending.admissionId, pendingSha256, decisionSha256, approved: spawn });
      } else {
        requireReplay(previous.approvalId === pending.approvalId, 'graph03_excess_approval');
      }
    }
    await delay(50, undefined, { signal });
  }
  const approvals = await readJson(await read(`${path}/tool-approval`, 'application/json'), 200);
  const admissions = await readJson(await read(`${path}/tool-admission-evidence`, 'application/json'), 200);
  let resume = null;
  if (!isGraph) {
    const denied = approvals.value.records?.find(record => record.challengeId === decisions.get(toolName)?.approvalId);
    const checkpointId = denied?.continuation?.checkpointId;
    requireReplay(denied?.state === 'denied' && isId(checkpointId), 'graph03_denied_checkpoint_unbound');
    const checkpoints = await readJson(await read(`${path}/checkpoints`, 'application/json'), 200);
    const checkpoint = checkpoints.value.checkpoints?.find(row => row.id === checkpointId);
    requireReplay(checkpoint?.run_id === runId && checkpoint.node_id === 'pending_tool_approval'
      && checkpoint.state?._pending_approval?.challenge_id === denied.challengeId
      && checkpoint.state._pending_approval.call?.id === firstCallId, 'graph03_checkpoint_mismatch');
    const rejected = await readJson(await post(`${path}/resume/${checkpointId}`, {}), 409);
    requireReplay(rejected.value.code === 'checkpoint_resume_invalid', 'graph03_resume_reason_changed');
    const afterApprovals = await readJson(await read(`${path}/tool-approval`, 'application/json'), 200);
    const afterAdmissions = await readJson(await read(`${path}/tool-admission-evidence`, 'application/json'), 200);
    const afterHistory = await readJson(await read(`${path}/events?after=0`, 'application/json'), 200);
    resume = { checkpointId, checkpoints: checkpoints.bytes.toString('utf8'), rejection: rejected.bytes.toString('utf8'),
      status: 409, afterApprovals: afterApprovals.bytes.toString('utf8'), afterAdmissions: afterAdmissions.bytes.toString('utf8'),
      afterHistory: afterHistory.bytes.toString('utf8') };
  }
  return { runId, admissionSha256: admitted.sha256, decisions: [...decisions.values()], observations: {
    history: history.bytes.toString('utf8'), approvals: approvals.bytes.toString('utf8'), admissions: admissions.bytes.toString('utf8'), resume,
  } };
}

export async function observeOwnedGraphAccounting(scope) {
  const { read, admit, decide, signal } = ownerReads(scope);
  const { sessionId, input, expectedCalls, toolName, observeTerminal } = scope;
  const admitted = await readJson(await admit(sessionId, input), 200);
  const runId = admitted.value.run_id;
  requireReplay(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'graph04_admission_changed');
  const path = `/api/uar/runs/${runId}`;
  const expected = new Map(expectedCalls.map(({ callId, marker }) => [callId, marker]));
  const decisions = new Map();
  let history;
  for (;;) {
    history = await readJson(await read(`${path}/events?after=0`, 'application/json'), 200);
    const events = snapshotEvents(history.value, runId, 0);
    requireReplay(history.value.gapReason === null && history.value.firstAvailableEventId === 1,
      'graph04_retained_history_incomplete');
    if (events.some(event => TERMINALS.has(event.eventName))) break;
    const { value } = await readJson(await read(`${path}/tool-approval/pending`, 'application/json'), 200);
    requireReplay(value.version === 1 && value.runId === runId, 'graph04_pending_scope_changed');
    if (value.pending) {
      const pending = value.pending;
      const spawn = pending.name === 'spawn_agent';
      const displayMatches = matchesApprovalDisplay(pending, args => spawn
        ? args?.artifact_id === 'general-purpose' && args.delegated_prompt === input
        : isDeepStrictEqual(args, { marker: expected.get(pending.toolCallId) }));
      requireReplay(pending.rootRunId === runId && isId(pending.approvalId) && pending.challengeId === pending.approvalId
        && isId(pending.admissionId) && isId(pending.toolCallId) && displayMatches
        && (spawn || (pending.name === toolName && expected.has(pending.toolCallId))), 'graph04_unexpected_approval');
      const key = spawn ? 'spawn_agent' : pending.toolCallId;
      const previous = decisions.get(key);
      if (!previous) {
        const resolved = await readJson(await decide(`${path}/tool-approval`, pending.approvalId), 200);
        requireReplay(resolved.value.resolved === true, 'graph04_decision_not_recorded');
        decisions.set(key, pending.approvalId);
      } else {
        requireReplay(previous === pending.approvalId, 'graph04_excess_approval');
      }
    }
    await delay(50, undefined, { signal });
  }
  requireReplay(decisions.has('spawn_agent'), 'graph04_spawn_decision_missing');
  const terminalOrder = observeTerminal();
  const children = history.value.events.filter(row => row.eventName === 'agui.subagent.started');
  const childRunId = children[0]?.data?.lifecycle?.child_run_id;
  requireReplay(children.length === 1 && isId(childRunId), 'graph04_child_unobserved');
  const child = await readJson(await read(`/api/uar/runs/${childRunId}/events?after=0`, 'application/json'), 200);
  snapshotEvents(child.value, childRunId, 0);
  const admissions = await readJson(await read(`${path}/tool-admission-evidence`, 'application/json'), 200);
  return { runId, childRunId, terminalOrder, admissionSha256: admitted.sha256,
    snapshot: history.value, childSnapshot: child.value, admissions: admissions.value,
    raw: { owner: history.bytes.toString('utf8'), child: child.bytes.toString('utf8'), admissions: admissions.bytes.toString('utf8') } };
}

export async function readOwnedGraphCheckpoint(scope, stage) {
  const { read } = ownerReads(scope);
  const { runId, childRunId } = scope;
  requireReplay(isId(runId) && isId(childRunId) && runId !== childRunId, 'graph06_origin_scope_changed');
  const checkpoints = await readJson(await read(`/api/uar/runs/${runId}/checkpoints`, 'application/json'), 200, `${stage}:source-checkpoints`);
  const outcomes = await readJson(await read(`/api/uar/runs/${childRunId}/tool-outcomes`, 'application/json'), 200, `${stage}:original-child-tool-outcomes`);
  return { checkpoints: checkpoints.bytes.toString('utf8'), outcomes: outcomes.bytes.toString('utf8') };
}

export async function readOwnedGraphRunRules(scope, runId, stage, onActivatedSkillCount) {
  const { read } = ownerReads(scope);
  requireReplay(isId(runId), 'graph06_inspection_scope_invalid');
  const { value } = await readJson(await read(`/api/uar/runs/${runId}`, 'application/json'), 200, `${stage}:run-rules`);
  onActivatedSkillCount?.(Array.isArray(value.activated_skills) ? value.activated_skills.length : null);
  return {
    runId: value.run_id,
    agentId: value.agent_id,
    revision: value.agent_revision,
    contextStrategy: value.effective_run_policy?.context_strategy,
  };
}

export async function readOwnedGraphResumeSourceHistory(scope) {
  const { read } = ownerReads(scope);
  const { runId } = scope;
  requireReplay(isId(runId), 'graph06_source_history_scope_invalid');
  const { bytes } = await readJson(await read(`/api/uar/runs/${runId}/events?after=0`, 'application/json'), 200, 'source-history-after-resume');
  return bytes.toString('utf8');
}

const graph06ContinuationErrorCodes = new Set([
  'actor_root_mismatch', 'approval_channel_unavailable', 'approval_persistence_unavailable', 'budget_admission_failed',
  'budget_root_deadline_exceeded', 'canonical_history_invalid', 'checkpoint_admission_required',
  'checkpoint_authorization_revoked', 'child_bindings_unavailable', 'delegated_result_claim_mismatch',
  'durable_client_tools_unavailable', 'embedding_space_mismatch', 'graph_admission_unconfirmed',
  'graph_checkpoint_admission_denied', 'graph_checkpoint_definition_mismatch', 'graph_checkpoint_invalid',
  'graph_finalization_unconfirmed', 'graph_node_failed', 'graph_root_failed', 'graph_terminal_unconfirmed',
  'kernel_completion_closed', 'kernel_panicked',
  'invalid_response_format', 'knowledge_evidence_blocked', 'knowledge_regeneration_incomplete',
  'mcp_capture_mismatch', 'mcp_catalog_unavailable', 'mcp_interaction_admission_failed', 'mcp_preflight_failed',
  'mcp_server_not_run_scoped', 'model_binding_unavailable', 'orchestrator_start_failed', 'output_budget_unavailable',
  'protected_history_unavailable', 'provider_model_unavailable', 'remote_budget_invalid', 'remote_sandbox_incompatible',
  'remote_sandbox_unavailable', 'representation_admission_denied', 'run_owner_mismatch', 'sandbox_binding_unavailable',
  'session_owner_invalid', 'session_persist_failed', 'session_restore_failed', 'skill_activation_invalidated',
  'skill_matching_unavailable', 'skill_selection_unavailable', 'structured_graph_unsupported', 'summary_binding_unavailable',
  'thread_attachment_failed', 'thread_cleanup_unconfirmed', 'tool_admission_context_failed', 'turn_assembly_rejected',
  'world_state_assembly_failed', 'world_state_budget_exceeded', 'world_state_load_failed',
  'EXECUTABLE_ARTIFACT_UNAVAILABLE', 'SECRET_IN_EXECUTABLE_ARTIFACT', 'TOOL_OUTCOME_UNKNOWN',
]);
const graph06MessageRoles = new Set(['system', 'user', 'assistant', 'tool']);
const graph06RunStatuses = new Set(['pending', 'running', 'paused', 'done', 'error', 'cancelled']);
const graph06GapReasons = new Set(['retention-gap', 'cursor-ahead']);
const graph06EventNames = new Set([
  ...TERMINALS, 'agui.agent.selected', 'agui.artifact', 'agui.budget.alert', 'agui.client_tools.requested',
  'agui.context.update', 'agui.custom', 'agui.guardrail', 'agui.mcp.state', 'agui.message.delta',
  'agui.runtime.step', 'agui.skill.activated', 'agui.state.patch', 'agui.stream.start', 'agui.subagent.error',
  'agui.subagent.finished', 'agui.subagent.started', 'agui.subagent.updated', 'agui.tool_call.approval_required',
  'agui.tool_call.complete', 'agui.tool_call.denied', 'agui.tool_result',
]);
const graph06Nodes = new Set(['router', 'selected-agent', 'deliver-answer']);
const graph06StepStatuses = new Set(['started', 'finished', 'failed', 'tool_succeeded', 'tool_unsuccessful']);
const graph06AdmissionStates = new Set([
  'awaiting_approval', 'claim_intent', 'succeeded', 'failed', 'application_failed',
  'transport_failed', 'denied', 'cancelled', 'invalidated', 'interrupted', 'outcome_unknown',
]);
const graph06AuthorizationFields = [
  'version', 'chat_mode', 'agent_id', 'model', 'skills', 'tools', 'mcp_servers', 'knowledge_bases',
  'presentations', 'memory_enabled', 'prompt_caching_enabled', 'context_strategy', 'tool_approval', 'provenance', 'warnings',
];

async function graph06DenialJson(response) {
  if (response.status === 200) return (await readJson(response, 200)).value;
  await response.body?.cancel();
  return null;
}

function projectGraph06History(snapshot, runId) {
  const rows = Array.isArray(snapshot?.events) ? snapshot.events : [];
  const events = rows.slice(-24).map(row => {
    const name = graph06EventNames.has(row?.eventName) ? row.eventName : 'other';
    const data = row?.data;
    const event = { id: isCursor(row?.eventId) ? row.eventId : null, name, ownerMatches: data?.request_id === runId };
    if (graph06ContinuationErrorCodes.has(data?.code)) event.code = data.code;
    if (name === 'agui.runtime.step') {
      event.node = graph06Nodes.has(data?.graph?.node_id) ? data.graph.node_id : null;
      event.iteration = isCursor(data?.graph?.iteration) ? data.graph.iteration : null;
      event.status = graph06StepStatuses.has(data?.status) ? data.status : null;
    }
    return event;
  });
  return {
    ownerMatches: snapshot?.runId === runId,
    after: isCursor(snapshot?.after) ? snapshot.after : null,
    cursor: isCursor(snapshot?.cursor) ? snapshot.cursor : null,
    firstAvailableEventId: isCursor(snapshot?.firstAvailableEventId) ? snapshot.firstAvailableEventId : null,
    retention: RETENTION.has(snapshot?.retention) ? snapshot.retention : null,
    gap: snapshot?.gapReason === null ? null : graph06GapReasons.has(snapshot?.gapReason) ? snapshot.gapReason : 'unknown',
    eventCount: Array.isArray(snapshot?.events) ? rows.length : null,
    terminalCount: rows.filter(row => TERMINALS.has(row?.eventName)).length,
    events,
  };
}

function projectGraph06SourceAdmissions(source, runId, childRunId) {
  if (source?.version !== 1 || source.runId !== runId || !Array.isArray(source.records)) return null;
  const counts = { root: {}, child: {}, unrelated: 0, unknownState: 0 };
  for (const row of source.records) {
    if (row?.root_run_id !== runId || (row.run_id !== runId && row.run_id !== childRunId)) {
      counts.unrelated++;
      continue;
    }
    if (!graph06AdmissionStates.has(row.state)) {
      counts.unknownState++;
      continue;
    }
    const scoped = row.run_id === runId ? counts.root : counts.child;
    scoped[row.state] = (scoped[row.state] ?? 0) + 1;
  }
  return counts;
}

async function observeGraph06ResumeDenial(scope, signal) {
  const { sessionId, runId, childRunId, checkpointId, reopenedCheckpoints, sourceAdmissionEvidence, sourceActivatedSkillCount } = scope;
  const evidence = {
    terminalObservation: 'unavailable', sessionComparison: 'unavailable',
    sourceActivatedSkillCount: Number.isSafeInteger(sourceActivatedSkillCount) ? sourceActivatedSkillCount : null,
  };
  if (!isId(sessionId) || !isId(childRunId) || childRunId === runId) return evidence;
  evidence.sourceAdmissionStatesBeforeRestart = projectGraph06SourceAdmissions(sourceAdmissionEvidence, runId, childRunId);
  const { read, signal: readSignal } = ownerReads({ ...scope, signal: AbortSignal.any([signal, AbortSignal.timeout(4000)]) });
  const observeSession = async () => {
    const response = await read(`/api/uar/sessions/${sessionId}`, 'application/json');
    evidence.sessionStatus = response.status;
    const session = await graph06DenialJson(response);
    const checkpoint = JSON.parse(reopenedCheckpoints).checkpoints?.find(row => row.id === checkpointId);
    if (session?.id !== sessionId || checkpoint?.run_id !== runId || checkpoint.thread_id !== sessionId
      || !Array.isArray(session.messages) || !Array.isArray(checkpoint.messages)) return;
    const actual = session.messages;
    const expected = checkpoint.messages;
    evidence.protectedHistoryPresent = session.protected_history != null;
    evidence.sessionMessageMetadataCount = session.message_metadata && typeof session.message_metadata === 'object'
      ? Object.keys(session.message_metadata).length : null;
    if (isDeepStrictEqual(actual, expected)) {
      evidence.sessionComparison = 'matches';
      return;
    }
    evidence.sessionComparison = 'differs';
    evidence.messageCounts = { session: actual.length, checkpoint: expected.length };
    const differingIndex = actual.findIndex((message, index) => !isDeepStrictEqual(message, expected[index]));
    const index = differingIndex < 0 ? Math.min(actual.length, expected.length) : differingIndex;
    const publicRole = message => graph06MessageRoles.has(message?.role) ? message.role : null;
    evidence.firstDifference = { index, sessionRole: publicRole(actual[index]), checkpointRole: publicRole(expected[index]) };
  };
  const observeRun = async () => {
    const list = await read('/api/uar/runs', 'application/json');
    evidence.runsStatus = list.status;
    const runs = await graph06DenialJson(list);
    if (!Array.isArray(runs)) return;
    const continuations = runs.filter(row => row?.conversation_id === sessionId && row.agent_id === 'orchestrator-agent'
      && isId(row.run_id) && row.run_id !== runId && row.run_id !== childRunId);
    evidence.continuationCount = continuations.length;
    if (continuations.length !== 1) {
      evidence.terminalObservation = continuations.length === 0 ? 'no_visible_continuation' : 'ambiguous_continuation';
      return;
    }
    const continuation = continuations[0];
    const continuationId = continuation.run_id;
    const publicStatus = value => graph06RunStatuses.has(value) ? value : null;
    evidence.continuationStatusAtList = publicStatus(continuation.status);
    evidence.continuationArtifactRevisionAvailable = isDigest(continuation.agent_revision?.replace(/^sha256:/, ''));
    evidence.historyPolls = 0;
    for (let poll = 0; poll < 20 && !readSignal.aborted; poll++) {
      try {
        const history = await read(`/api/uar/runs/${continuationId}/events?after=0`, 'application/json');
        evidence.historyStatus = history.status;
        evidence.historyPolls++;
        const snapshot = await graph06DenialJson(history);
        if (!snapshot) break;
        const projected = projectGraph06History(snapshot, continuationId);
        evidence.firstHistory ??= projected;
        evidence.latestHistory = projected;
        if (snapshot.runId !== continuationId) break;
        const terminals = snapshotEvents(snapshot, continuationId, 0).filter(row => TERMINALS.has(row.eventName));
        if (terminals.length === 1 && terminals[0].data?.request_id === continuationId) {
          const { eventName, data, eventId } = terminals[0];
          evidence.terminalObservation = snapshot.gapReason === null && snapshot.firstAvailableEventId === 1
            && eventId === snapshot.cursor ? 'correlated' : 'correlated_with_history_limit';
          evidence.terminal = eventName;
          evidence.terminalCode = graph06ContinuationErrorCodes.has(data.code) ? data.code : null;
          break;
        }
        if (poll < 19) await delay(140, undefined, { signal: readSignal });
      } catch {
        break;
      }
    }
    if (isDeepStrictEqual(evidence.firstHistory, evidence.latestHistory)) delete evidence.firstHistory;
    if (!readSignal.aborted) {
      const response = await read(`/api/uar/runs/${continuationId}`, 'application/json');
      evidence.continuationStatusRead = response.status;
      const current = await graph06DenialJson(response);
      if (current?.run_id === continuationId && current.conversation_id === sessionId && current.agent_id === 'orchestrator-agent') {
        evidence.continuationStatusAfterHistory = publicStatus(current.status);
      }
    }
    evidence.policyComparison = 'unavailable';
    const currentPolicy = continuation.effective_run_policy;
    if (!currentPolicy || typeof currentPolicy !== 'object' || Array.isArray(currentPolicy)) return;
    const response = await read(`/api/uar/runs/${runId}`, 'application/json');
    const source = await graph06DenialJson(response);
    const originalPolicy = source?.effective_run_policy;
    if (source?.run_id !== runId || source.conversation_id !== sessionId || source.agent_id !== 'orchestrator-agent'
      || !originalPolicy || typeof originalPolicy !== 'object' || Array.isArray(originalPolicy)) return;
    evidence.policyComparison = 'compared';
    evidence.changedPolicyFields = graph06AuthorizationFields
      .filter(field => !isDeepStrictEqual(originalPolicy[field], currentPolicy[field]));
  };
  await Promise.allSettled([observeSession(), observeRun()]);
  return evidence;
}

export async function resumeOwnedGraphCheckpoint(scope) {
  const { read, post, signal } = ownerReads(scope);
  const { runId: sourceRunId, checkpointId } = scope;
  requireReplay(isId(sourceRunId) && isId(checkpointId), 'graph06_resume_scope_changed');
  let admitted;
  try {
    admitted = await readJson(await post(`/api/uar/runs/${sourceRunId}/resume/${checkpointId}`, {}), 200, 'resume-checkpoint');
  } catch (error) {
    const details = error?.graph06OwnerResponseDetails;
    if (details?.operation === 'resume-checkpoint' && details.status === 409 && details.responseCode === 'checkpoint_admission_denied') {
      const evidence = await observeGraph06ResumeDenial(scope, signal);
      console.error(`GRAPH-06 resume denial readback ${JSON.stringify(evidence)}`);
    }
    throw error;
  }
  const runId = admitted.value.run_id;
  requireReplay(isId(runId) && runId !== sourceRunId && admitted.value.checkpoint_id === checkpointId
    && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'graph06_resume_admission_changed');
  let history;
  for (;;) {
    history = await readJson(await read(`/api/uar/runs/${runId}/events?after=0`, 'application/json'), 200, 'continuation-history');
    const events = snapshotEvents(history.value, runId, 0);
    requireReplay(history.value.gapReason === null && history.value.firstAvailableEventId === 1, 'graph06_history_incomplete');
    if (events.some(row => TERMINALS.has(row.eventName))) break;
    await delay(50, undefined, { signal });
  }
  const outcomes = await readJson(await read(`/api/uar/runs/${runId}/tool-outcomes`, 'application/json'), 200, 'continuation-tool-outcomes');
  return { runId, admission: admitted.bytes.toString('utf8'), history: history.bytes.toString('utf8'),
    outcomes: outcomes.bytes.toString('utf8') };
}

function readTerminal(events, runId, code) {
  const terminals = events.filter(event => TERMINALS.has(event.eventName));
  if (!terminals.length) return null;
  const terminal = terminals[0];
  requireReplay(terminals.length === 1 && terminal.eventName === 'agui.error'
    && terminal.data?.request_id === runId && terminal.data.code === code
    && events.at(-1) === terminal, 'owner_terminal_or_failure_changed');
  return { native: terminal.eventId, code: terminal.data.code };
}

async function waitForOriginal(read, path, scope, signal) {
  for (;;) {
    const result = await readJson(await read(`${path}/events?after=0`, 'application/json'), 200);
    const all = snapshotEvents(result.value, scope.runId, 0);
    requireReplay(result.value.gapReason === null && result.value.firstAvailableEventId === 1,
      'original_retained_history_gap');
    const terminal = readTerminal(all, scope.runId, scope.failureCode);
    if (terminal) {
      requireReplay(terminal.native === result.value.cursor, 'original_terminal_cursor_mismatch');
      return { ...result, terminal };
    }
    await delay(50, undefined, { signal });
  }
}

async function readInTime(read, signal) {
  signal.throwIfAborted();
  let abort;
  const interrupted = new Promise((_, reject) => {
    abort = () => reject(signal.reason);
    signal.addEventListener('abort', abort, { once: true });
  });
  try {
    const bytes = await Promise.race([Promise.resolve().then(read), interrupted]);
    signal.throwIfAborted();
    return bytes;
  } finally {
    signal.removeEventListener('abort', abort);
  }
}

function verifyWitness(bytes, row, journal) {
  requireReplay(bytes instanceof Uint8Array && bytes.length > 0 && bytes.length <= MAX_BYTES
    && hash(bytes) === row.witnessSha256, 'independent_replay_witness_bytes');
  const witness = JSON.parse(Buffer.from(bytes).toString('utf8'));
  requireReplay(witness?.schema === 'uar.b4.graph-replay-witness/v1' && witness.captureId === journal.captureId
    && witness.attemptId === journal.attemptId && witness.rootRunId === journal.runId
    && witness.runId === row.runId && witness.nodeId === row.nodeId && witness.iteration === row.iteration
    && witness.id === row.id && witness.sequence === row.sequence, 'independent_replay_witness_scope');
  if (row.kind === 'node_invocation') {
    const { event, dispatch } = witness.observation ?? {};
    requireReplay(witness.source === 'node-observer' && event?.eventName === 'agui.runtime.step'
      && event.data?.status === 'started' && event.data.graph?.run_id === row.runId
      && event.data.graph.node_id === row.nodeId && event.data.graph.iteration === row.iteration
      && dispatch?.target === graphEngineLogTarget && dispatch.fields?.message === 'Executing graph node'
      && dispatch.fields.run_id === row.runId && dispatch.fields.node_id === row.nodeId
      && dispatch.fields.iteration === row.iteration,
    'independent_replay_node_claim');
  } else {
    const { request, response, effectId } = witness.observation ?? {};
    requireReplay(witness.source === 'tool-peer' && request?.jsonrpc === '2.0' && request.method === 'tools/call'
      && typeof request.params?.name === 'string' && request.id !== undefined && response?.jsonrpc === '2.0'
      && response.id === request.id && response.result !== undefined && effectId === row.id,
    'independent_replay_tool_effect_claim');
  }
}

/** The trusted adapter must retain the complete invocation and effect journal. */
async function independentJournal(readers, scope, stage, terminal, signal, capture) {
  const input = { runId: scope.runId, attemptId: scope.attemptId, stage, nativeTerminal: terminal, signal };
  await readInTime(() => capture(input), signal);
  const bytes = await readInTime(() => readers.readIndependent(input), signal);
  requireReplay(bytes instanceof Uint8Array && bytes.length > 0 && bytes.length <= MAX_BYTES,
    'independent_journal_bytes');
  const journal = JSON.parse(Buffer.from(bytes).toString('utf8'));
  requireReplay(journal?.runId === scope.runId && journal.attemptId === scope.attemptId
    && journal.candidateSourceSha256 === scope.candidateSourceSha256 && isId(journal.captureId)
    && journal.stage === stage && journal.nativeTerminal === terminal && Array.isArray(journal.entries)
    && journal.entries.length <= MAX_EVENTS, 'independent_journal_scope');
  const entries = journal.entries.map((row, index) => {
    requireReplay(row.sequence === index + 1 && isId(row.id)
      && ['node_invocation', 'tool_effect'].includes(row.kind)
      && isId(row.runId) && isId(row.nodeId) && isCursor(row.iteration) && isDigest(row.witnessSha256),
    'independent_journal_invalid');
    return { sequence: row.sequence, id: row.id, kind: row.kind, runId: row.runId, nodeId: row.nodeId,
      iteration: row.iteration, witnessSha256: row.witnessSha256 };
  });
  requireReplay(new Set(entries.map(row => row.id)).size === entries.length, 'independent_effect_duplicate');
  for (const row of entries) {
    const witness = await readInTime(() => readers.readWitness({ runId: scope.runId, attemptId: scope.attemptId,
      witnessSha256: row.witnessSha256, signal }), signal);
    verifyWitness(witness, row, journal);
  }
  return { captureId: journal.captureId, entries, sha256: hash(bytes) };
}

function compareReplay(evidence) {
  const { runId, before, after, cursor, original, replay, suffix, expectedGraphUsage, expectedLifecycle } = evidence;
  requireReplay(before.captureId === after.captureId && isDeepStrictEqual(before.entries, after.entries),
    'reconnect_added_invocation_or_effect');
  requireReplay(before.entries.some(row => row.kind === 'node_invocation' && row.runId === runId
    && row.nodeId === cursor.step.nodeId && row.iteration === cursor.step.iteration), 'original_node_dispatch_unproven');
  const terminals = replay.filter(row => SPEC_TERMINALS.has(row.name));
  requireReplay(terminals.length === 1 && terminals[0].name === 'RUN_ERROR' && terminals[0] === replay.at(-1)
    && terminals[0].native === original.native && terminals[0].code === original.code
    && terminals[0].acknowledged === true && cursor.acknowledged === true && cursor.step.status === 'failed'
    && original.native > cursor.native && suffix.native === original.native && suffix.code === original.code,
  'reconnect_terminal_identity_changed');
  requireReplay(replay.every((row, index) => {
    const prior = replay[index - 1];
    return isCursor(row.native) && row.native > cursor.native && isCursor(row.ordinal)
      && (prior?.native === row.native
        ? !prior.acknowledged && row.ordinal === prior.ordinal + 1
        : row.ordinal === 0 && (!prior || (prior.acknowledged && row.native > prior.native)));
  }), 'reconnect_native_order_changed');
  const graphUsage = replay.filter(row => row.graphUsageSha256).map(row => ({ native: row.native, sha256: row.graphUsageSha256 }));
  requireReplay(expectedGraphUsage.length > 0 && isDeepStrictEqual(graphUsage, expectedGraphUsage), 'reconnect_graph_usage_suffix_changed');
  const lifecycle = replay.filter(row => row.step || row.child).map(({ native, name, step, child }) => ({
    native, name, ...(step ? { step } : { child }),
  }));
  requireReplay(isDeepStrictEqual(lifecycle, expectedLifecycle), 'reconnect_lifecycle_suffix_changed');
}

export function compareGraph02Evidence(evidence, mode) {
  const capture = verifiedCaptures.get(evidence);
  requireReplay(capture, 'replay_capture_not_verified');
  compareReplay(capture);
  if (mode === 'case') return structuredClone(capture);
  requireReplay(mode === 'control', 'mode_invalid');
  return challengeReplay(capture);
}

function challengeReplay(capture) {
  compareReplay(capture);
  const extraTerminal = structuredClone(capture);
  const last = extraTerminal.replay.at(-1);
  extraTerminal.replay.push({ ...last, native: last.native + 1 });
  const extraEffect = structuredClone(capture);
  const originalDispatch = extraEffect.after.entries.find(row => row.kind === 'node_invocation');
  extraEffect.after.entries.push({ ...originalDispatch, sequence: extraEffect.after.entries.length + 1 });
  const rejections = [
    [extraTerminal, 'reconnect_terminal_identity_changed'],
    [extraEffect, 'reconnect_added_invocation_or_effect'],
  ].map(([challenge, code]) => {
    try {
      compareReplay(challenge);
    } catch (error) {
      requireReplay(error?.code === code, 'control_rejected_for_wrong_reason');
      return code;
    }
    requireReplay(false, 'control_accepted');
  });
  return { ...structuredClone(capture), rejections };
}

function verifyReplayScope({ attemptId, candidateSourceSha256, nodeId, iteration, failureCode }, readers, capture) {
  requireReplay([attemptId, nodeId, failureCode].every(isId) && isDigest(candidateSourceSha256)
    && failureCode !== 'STREAM_GAP' && failureCode !== 'CANCELLED'
    && isCursor(iteration) && iteration > 0 && typeof readers?.readIndependent === 'function'
    && typeof readers.readWitness === 'function' && typeof capture === 'function', 'fixture_scope_invalid');
}

async function observeReplay(scope, readers, { read, signal }, admissionSha256, capture) {
  const { runId, attemptId, candidateSourceSha256, nodeId, iteration, failureCode } = scope;
  requireReplay(isId(runId), 'fixture_run_identity_invalid');
  const path = `/api/uar/runs/${encodeURIComponent(runId)}`;
  const stream = `${path}/stream?stream_mode=agui_spec`;
  let cursor;
  for await (const frame of orderedFrames(await read(stream, 'text/event-stream', 0), { runId, start: 0 })) {
    requireReplay(!SPEC_TERMINALS.has(frame.name), 'initial_stream_terminal_before_cut');
    if (frame.step?.status === 'failed' && frame.step.nodeId === nodeId && frame.step.iteration === iteration) {
      requireReplay(frame.acknowledged, 'failure_step_did_not_acknowledge_cursor');
      cursor = frame;
      break;
    }
  }
  requireReplay(cursor, 'initial_stream_failed_node_missing');
  const original = await waitForOriginal(read, path, scope, signal);
  const cutRows = original.value.events.filter(event => event.eventId === cursor.native);
  const [cut] = cutRows;
  requireReplay(cutRows.length === 1 && cut.eventName === 'agui.runtime.step' && cut.data?.request_id === runId
    && cut.data.status === 'failed' && cut.data.graph?.run_id === runId
    && cut.data.graph.node_id === nodeId && cut.data.graph.iteration === iteration, 'retained_failed_node_identity');
  const before = await independentJournal(readers, scope, 'before_reconnect', original.terminal.native, signal, capture);
  const replay = [];
  for await (const frame of orderedFrames(await read(stream, 'text/event-stream', cursor.native), { runId, start: cursor.native })) {
    requireReplay(frame.native <= original.terminal.native, 'reconnect_projected_new_native_event');
    replay.push(frame);
  }
  const suffixResult = await readJson(await read(`${path}/events?after=${cursor.native}`, 'application/json'), 200);
  const suffixEvents = snapshotEvents(suffixResult.value, runId, cursor.native);
  requireReplay(suffixResult.value.gapReason === null && suffixResult.value.cursor === original.terminal.native
    && isDeepStrictEqual(suffixEvents, original.value.events.filter(event => event.eventId > cursor.native)),
  'snapshot_suffix_changed');
  const suffix = readTerminal(suffixEvents, runId, failureCode);
  requireReplay(suffix, 'snapshot_suffix_terminal_missing');
  const expectedGraphUsage = suffixEvents.flatMap(event => {
    if (event.eventName !== 'agui.state.patch' || !Array.isArray(event.data?.patch)) return [];
    const usage = event.data.patch.filter(patch => patch.path === '/graph_usage');
    return usage.length ? [{ native: event.eventId, sha256: hash(JSON.stringify(usage)) }] : [];
  });
  const expectedLifecycle = suffixEvents.flatMap(({ eventId: native, eventName, data }) => {
    if (eventName === 'agui.runtime.step' && data.graph) {
      const { graph, status } = data;
      const name = status === 'started' ? 'STEP_STARTED' : status === 'finished' ? 'STEP_FINISHED' : 'CUSTOM';
      const tool = name === 'CUSTOM' ? data.tool ?? null : null;
      return [{ native, name, step: { nodeId: graph.node_id, iteration: graph.iteration, status, tool } }];
    }
    if (SUBAGENT_EVENTS.has(eventName)) {
      const lifecycle = data.lifecycle;
      const name = lifecycle.child_run_id ? SUBAGENT_EVENTS.get(eventName) : 'CUSTOM';
      const customName = eventName === 'agui.subagent.error' ? 'uar.agent_thread.error' : 'uar.agent_thread.updated';
      return [{ native, name, child: { lifecycle, ...(name === 'CUSTOM' && { customName }) } }];
    }
    return [];
  });
  const after = await independentJournal(readers, scope, 'after_reconnect', original.terminal.native, signal, capture);
  const evidence = { runId, attemptId, candidateSourceSha256, cursor, replay, before, after,
    expectedGraphUsage, expectedLifecycle, ...(admissionSha256 && { admissionSha256 }),
    original: { ...original.terminal, sha256: original.sha256 }, suffix: { ...suffix, sha256: suffixResult.sha256 } };
  compareReplay(evidence);
  verifiedCaptures.set(evidence, structuredClone(evidence));
  return evidence;
}

/** Use a run already admitted by the owned fixture. The subscriptions only observe it. */
export async function observeGraphReplay(scope, { readers, capture }) {
  verifyReplayScope(scope, readers, capture);
  return observeReplay(scope, readers, ownerReads(scope), undefined, capture);
}

/** Start the frozen synthetic failure through ordinary registered-agent admission. */
export async function observeAdmittedGraphReplay(scope, { readers, capture }) {
  verifyReplayScope(scope, readers, capture);
  requireReplay(scope.runId === undefined && isId(scope.sessionId) && typeof scope.input === 'string'
    && scope.input.trim().length > 0 && Buffer.byteLength(scope.input) <= 4096, 'failure_input_scope_invalid');
  const owner = ownerReads(scope);
  const admitted = await readJson(await owner.admit(scope.sessionId, scope.input), 200);
  const runId = admitted.value?.run_id;
  requireReplay(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'admitted_run_identity_invalid');
  return observeReplay({ ...scope, runId }, readers, owner, admitted.sha256, capture);
}

/** Record a real retention gap separately from a successful reconnection. */
export async function observeGraphReplayRetentionGap(scope, expiredCursor) {
  requireReplay(isId(scope.runId) && isCursor(expiredCursor), 'gap_scope_invalid');
  const { read } = ownerReads(scope);
  const path = `/api/uar/runs/${encodeURIComponent(scope.runId)}`;
  const snapshot = await readJson(await read(`${path}/events?after=${expiredCursor}`, 'application/json'), 200);
  snapshotEvents(snapshot.value, scope.runId, expiredCursor);
  requireReplay(snapshot.value.gapReason === 'retention-gap', 'retention_gap_not_observed');
  const rejected = await readJson(await read(`${path}/stream?stream_mode=agui_spec`, 'text/event-stream', expiredCursor), 409);
  requireReplay(rejected.value.code === 'STREAM_GAP', 'retention_gap_hidden_in_stream');
  return { runId: scope.runId, cursor: expiredCursor, gapReason: snapshot.value.gapReason,
    snapshotSha256: snapshot.sha256, streamRefusalSha256: rejected.sha256 };
}

/** A separate direct-agent run fills its native history through real provider
 * deltas. Wait for the owner endpoint to report eviction before claiming a gap.
 */
export async function admitGraphReplayGapRun(scope) {
  requireReplay(isId(scope.sessionId) && typeof scope.input === 'string' && scope.input.length <= 4096,
    'gap_run_fixture_scope_invalid');
  const { read, admit, signal } = ownerReads(scope);
  const admitted = await readJson(await admit(scope.sessionId, scope.input, 'default-agent'), 200);
  const runId = admitted.value?.run_id;
  requireReplay(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'gap_run_admission_invalid');
  const path = `/api/uar/runs/${encodeURIComponent(runId)}/events?after=0`;
  for (;;) {
    const snapshot = await readJson(await read(path, 'application/json'), 200);
    const { version, runId: actual, after, cursor, gapReason, firstAvailableEventId, events } = snapshot.value;
    requireReplay(version === 1 && actual === runId && after === 0 && isCursor(cursor) && Array.isArray(events),
      'gap_run_owner_history_invalid');
    requireReplay(!events.some(event => event.eventName === 'agui.error' || event.eventName === 'agui.cancelled'),
      'gap_run_failed_before_retention_observed');
    if (events.some(event => event.eventName === 'agui.done')) {
      requireReplay(cursor > 512 && firstAvailableEventId > 1 && gapReason === 'retention-gap', 'gap_run_did_not_evict_old_cursor');
      return { ...scope, runId, expiredCursor: 0 };
    }
    await delay(50, undefined, { signal });
  }
}

// Shared native host entry for one GRAPH-02 arm. The venue supplies its exact
// dedicated candidate log, live peer reader, and an independently retained gap.
export async function runNativeGraphReplayCase({ replay, retentionGap, readPeerEffects }) {
  requireReplay(retentionGap && replay.venue === retentionGap.venue
    && replay.attemptId === retentionGap.attemptId && replay.candidateSourceSha256 === retentionGap.candidateSourceSha256
    && replay.workspaceId === retentionGap.workspaceId && replay.baseUrl === retentionGap.baseUrl,
  'gap_fixture_changed_venue');
  const supervisor = createGraphReplaySupervisor(replay, readPeerEffects);
  const evidence = compareGraph02Evidence(await observeAdmittedGraphReplay(replay, supervisor), 'case');
  const gapRun = retentionGap.runId ? retentionGap : await admitGraphReplayGapRun(retentionGap);
  requireReplay(evidence.runId !== gapRun.runId, 'gap_fixture_reused_replay_run');
  const gap = await observeGraphReplayRetentionGap(gapRun, gapRun.expiredCursor);
  return { venue: replay.venue, replay: evidence, retentionGap: gap };
}

function checkedVenueEvidence(records, fixture) {
  requireReplay(isDeepStrictEqual(records.map(row => row.venue), ['macos', 'linux'])
    && new Set(records.flatMap(row => [row.replay?.runId, row.retentionGap?.runId])).size === 4,
  'case_predecessor_venue_missing');
  for (const { replay, retentionGap, candidateArtifactSha256, identityArtifactSha256 } of records) {
    requireReplay(replay?.attemptId === fixture.attemptId && replay.candidateSourceSha256 === fixture.candidateSourceSha256
      && isDigest(candidateArtifactSha256) && isDigest(identityArtifactSha256) && isDigest(replay.admissionSha256)
      && isId(replay.runId) && isId(retentionGap?.runId) && isCursor(retentionGap.cursor)
      && retentionGap.gapReason === 'retention-gap' && isDigest(retentionGap.snapshotSha256)
      && isDigest(retentionGap.streamRefusalSha256), 'case_predecessor_graph02_scope_changed');
    compareReplay(replay);
  }
  return records;
}

export async function collectNativeGraphVenues({ inputs, fixture, commands, scenarioId }) {
  const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
  const builds = readGraphVenueBuilds({ inputs, fixture, commands, read(path, digest) {
    const bytes = readFileSync(path);
    requireReplay(hash(bytes) === digest, 'graph_case_build_receipt_changed');
    return bytes;
  } });
  const venues = [];
  for (const { venue, candidateArtifact, identityArtifact } of builds) {
    const evidence = await requestGraphReplayVenue({ venue, attemptId, contractDigest, candidateSourceSha256, scenarioId,
      candidateArtifactSha256: candidateArtifact.sha256, identityArtifactSha256: identityArtifact.sha256,
    }, AbortSignal.timeout(1_350_000));
    requireReplay(evidence.venue === venue, 'case_replay_venue_swapped');
    venues.push(evidence);
  }
  return venues;
}

export async function collectGraphReplayVenues({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId: 'GRAPH-02' });
  return { venues: checkedVenueEvidence(venues, fixture) };
}

// The control root may use only the earlier reconciled case and challenges
// copies of its observations. This path never admits another candidate run.
export function readGraphCasePredecessor({ fixture, inputs, scenarioId, commandId = 'b4-case-graph', includeResolvedInputs = false }) {
  const root = `target/runtime-harness-gap-closure/b4-build/receipts/${commandId}`;
  function read(name, path, expectedDigest) {
    const input = inputs[name];
    requireReplay(input?.path === path && isDigest(input?.sha256)
      && (expectedDigest === undefined || input.sha256 === expectedDigest), 'case_report_input_changed');
    const bytes = readFileSync(path);
    requireReplay(hash(bytes) === input.sha256, 'case_report_bytes_changed');
    return bytes;
  }
  const { attempt, contractDigest, candidateSourceSha256 } = fixture;
  const expected = { commandId, attempt, contractDigest, candidateSourceSha256 };
  const guard = JSON.parse(read('caseGuard', `${root}.guard.json`));
  requireReplay(guard.kind === 'uar.b4-guarded-command/v1' && guard.physicalStart === `macos/controller/${commandId}`
    && guard.disposition === 'RECONCILED_CHILD' && guard.cucumberStarts === 1 && guard.child?.childSettled === true
    && guard.child.exitCode === 0 && guard.child.stopped === null && guard.child.signal === null
    && Object.entries(expected).every(([key, value]) => guard[key] === value), 'case_predecessor_not_reconciled');
  const planned = fixture.commands[commandId]?.variants;
  requireReplay(Array.isArray(planned) && guard.resolvedVariantInputs?.length === planned.length,
    'case_predecessor_selection_missing');
  const variants = planned.map((variant, index) => {
    const actual = guard.resolvedVariantInputs[index];
    requireReplay(actual && Object.keys(actual).length === Object.keys(variant.inputs).length
      && Object.entries(variant.inputs).every(([name, input]) => actual[name]?.path === input.path
        && isDigest(actual[name].sha256) && (input.sha256 === actual[name].sha256 ||
          (input.sha256 === undefined && typeof input.predecessor === 'string'))), 'case_predecessor_input_changed');
    return { ...variant, inputs: actual };
  });
  const legacy = JSON.parse(read('caseJson', `${root}.json`, guard.reports.json.sha256));
  const messages = read('caseMessages', `${root}.ndjson`, guard.reports.messages.sha256)
    .toString('utf8').trimEnd().split('\n').map(line => JSON.parse(line));
  const results = reconcileReports(legacy, messages, variants, expected, evidenceMediaType, { includeEvidence: true });
  requireReplay(isDeepStrictEqual(guard.observations, results.map(({ binding, cucumberAttemptId }) => ({
    binding, cucumberAttemptId,
  }))), 'case_predecessor_attachment_changed');
  const records = results.filter(row => row.binding.startsWith(`${scenarioId}/case/`));
  requireReplay(records.length === 1 && Array.isArray(records[0].evidence.venues), 'case_predecessor_graph_observation_missing');
  if (scenarioId === 'GRAPH-05') {
    const linux = records[0].evidence.venues.find(row => row.venue === 'linux');
    requireReplay(isDigest(linux?.databaseArtifactSha256) && linux.databaseArtifactSha256 === guard.graphLinuxSurreal?.sha256,
      'case_predecessor_graph05_database_changed');
  }
  const [record] = records;
  return includeResolvedInputs
    ? { ...record, guard, resolvedInputs: variants[results.indexOf(record)].inputs }
    : record;
}

export function challengeGraphReplayPredecessor({ fixture, inputs }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId: 'GRAPH-02' });
  const venues = checkedVenueEvidence(record.evidence.venues, fixture);
  return { caseAttemptId: record.cucumberAttemptId, venues: venues.map(({ venue, replay, retentionGap }) => ({
    venue, runId: replay.runId, gapRunId: retentionGap.runId, rejections: challengeReplay(replay).rejections,
  })) };
}
