import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const scenarioId = 'GRAPH-01';
const graphNodes = ['router', 'selected-agent', 'deliver-answer'];
const retainedChildNames = {
  'agui.subagent.started': 'SUBAGENT_STARTED', 'agui.subagent.finished': 'SUBAGENT_FINISHED',
  'agui.subagent.updated': 'CUSTOM', 'agui.subagent.error': 'SUBAGENT_ERROR',
};
const digest = /^[a-f0-9]{64}$/;
const identifier = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const graphFields = ['run_id', 'node_id', 'iteration'];
const toolFields = ['run_id', 'call_id', 'name', 'child_thread_id'];
const lifecycleFields = ['graph', 'root_thread_id', 'parent_thread_id', 'child_thread_id', 'parent_run_id', 'child_run_id',
  'canonical_path', 'artifact_id', 'status', 'terminal_outcome', 'revision', 'lifecycle_id', 'timestamp'];
const publicEnvelope = ['type', 'profile', 'runId', 'threadId', 'timestamp', 'eventId', 'sequence'];

function fact(condition, code) {
  if (!condition) throw Object.assign(new Error(`${scenarioId} ${code}`), { code });
}

function graphRows(events) {
  return events.filter(row => row.eventName === 'agui.runtime.step' || Object.hasOwn(retainedChildNames, row.eventName));
}

function hasOnly(value, fields) {
  return value != null && typeof value === 'object' && !Array.isArray(value)
    && Object.keys(value).every(field => fields.includes(field));
}

function publicGraphShape({ name, data }) {
  if (name === 'STEP_STARTED' || name === 'STEP_FINISHED') {
    return hasOnly(data, [...publicEnvelope, 'stepId', 'stepName', 'metadata']) && hasOnly(data.metadata, ['uar'])
      && hasOnly(data.metadata.uar, ['graph', 'status']) && hasOnly(data.metadata.uar.graph, graphFields);
  }
  if (name === 'CUSTOM' && data.name === 'uar.runtime.step') {
    return hasOnly(data, [...publicEnvelope, 'name', 'value'])
      && hasOnly(data.value, ['step', 'status', 'graph', 'tool', 'observedAt']) && hasOnly(data.value.graph, graphFields)
      && (data.value.tool == null || hasOnly(data.value.tool, toolFields));
  }
  const lifecycle = name === 'CUSTOM' ? data.value : data.lifecycle;
  const fields = name === 'CUSTOM' ? ['name', 'value'] : ['lifecycle', 'subagentRunId'];
  if (name === 'SUBAGENT_STARTED') fields.push('name');
  return hasOnly(data, [...publicEnvelope, ...fields])
    && hasOnly(lifecycle, lifecycleFields) && hasOnly(lifecycle.graph, graphFields);
}

export function checkOwnedGraphTrace(capture) {
  const { runId, retained, publicTrace, publicTerminal, peerEffect, markers, callId, toolName } = capture;
  fact(identifier.test(runId ?? '') && digest.test(capture.admissionSha256 ?? '') && digest.test(capture.retainedSha256 ?? '')
    && retained?.runId === runId && retained.after === 0 && retained.gapReason === null && retained.firstAvailableEventId === 1
    && Array.isArray(retained.events) && Array.isArray(publicTrace), 'trace_owner_scope');
  const trace = graphRows(retained.events);
  const graphWire = JSON.stringify([trace, publicTrace]);
  const probes = [markers?.arguments, markers?.result, markers?.reasoning];
  fact(probes.every(probe => typeof probe === 'string' && identifier.test(probe)) && new Set(probes).size === probes.length
    && typeof markers?.prompt === 'string' && /^B4 observe the completed child tool trace [a-f0-9-]{36}$/.test(markers.prompt),
  'trace_privacy_markers_unbound');
  probes.push(markers.prompt);
  fact(probes.every(probe => !graphWire.includes(probe)), 'trace_private_content_exposed');
  fact(trace.every((row, index) => Number.isSafeInteger(row.eventId) && row.eventId > (trace[index - 1]?.eventId ?? 0)
    && row.eventId < retained.cursor && row.data?.request_id === runId && traceGraph(row)?.run_id === runId), 'trace_owner_order');

  const nodeSteps = trace.filter(row => row.eventName === 'agui.runtime.step' && row.data.tool == null);
  const expected = graphNodes.flatMap((node, index) => ['started', 'finished'].map(status => [node, index + 1, status]));
  fact(isDeepStrictEqual(nodeSteps.map(({ data }) => [data.graph.node_id, data.graph.iteration, data.status]), expected),
    'trace_graph_iteration_changed');
  const [, , activeNode, finishedNode] = nodeSteps;
  const children = trace.filter(row => Object.hasOwn(retainedChildNames, row.eventName));
  const started = children.filter(row => row.eventName === 'agui.subagent.started');
  const finished = children.filter(row => row.eventName === 'agui.subagent.finished');
  fact(started.length === 1 && finished.length === 1 && children.at(-1) === finished[0]
    && !children.some(row => row.eventName === 'agui.subagent.error'), 'trace_child_lifecycle_missing');
  const child = started[0].data.lifecycle;
  fact(child.status === 'running' && child.terminal_outcome === null && identifier.test(child.child_thread_id ?? '')
    && identifier.test(child.child_run_id ?? '') && identifier.test(child.root_thread_id ?? '')
    && child.child_run_id !== runId && child.child_thread_id !== child.parent_thread_id
    && child.canonical_path === `/root/${child.child_thread_id}`,
  'trace_child_identity_missing');
  fact(children.every(({ data: { lifecycle }, eventId, eventName }, index) => lifecycle.parent_run_id === runId
    && lifecycle.root_thread_id === child.root_thread_id && lifecycle.parent_thread_id === child.root_thread_id
    && lifecycle.child_thread_id === child.child_thread_id && lifecycle.artifact_id === 'general-purpose'
    && lifecycle.canonical_path === child.canonical_path
    && (lifecycle.child_run_id === child.child_run_id || (eventName === 'agui.subagent.updated'
      && lifecycle.child_run_id === null && lifecycle.status === 'pending' && eventId < started[0].eventId))
    && lifecycle.graph.node_id === 'selected-agent' && lifecycle.graph.iteration === 2
    && lifecycle.revision > (children[index - 1]?.data.lifecycle.revision ?? -1)
    && lifecycle.lifecycle_id === `agent-thread:${lifecycle.child_thread_id}:${lifecycle.revision}`
    && eventId > activeNode.eventId && eventId < finishedNode.eventId), 'trace_child_parent_or_node_changed');
  fact(finished[0].data.lifecycle.status === 'completed' && finished[0].data.lifecycle.terminal_outcome === 'completed',
    'trace_child_outcome_changed');

  const tools = trace.filter(row => row.eventName === 'agui.runtime.step' && row.data.tool != null);
  fact(tools.length === 2 && tools[0].data.status === 'tool_requested' && tools[1].data.status === 'tool_succeeded'
    && started[0].eventId < tools[0].eventId && tools[1].eventId < finished[0].eventId, 'trace_tool_order_changed');
  fact(identifier.test(callId ?? '') && typeof toolName === 'string'
    && peerEffect?.runId === runId && peerEffect.issuingRunId === child.child_run_id && peerEffect.nodeId === 'selected-agent'
    && peerEffect.iteration === 2 && peerEffect.nativeCallId === hash(`${child.child_run_id}\0${callId}`)
    && tools.every(({ data }) => isDeepStrictEqual(data.graph, child.graph) && data.tool.name === toolName
      && data.tool.run_id === child.child_run_id && data.tool.child_thread_id === child.child_thread_id
      && data.tool.call_id === peerEffect.nativeCallId), 'trace_tool_peer_correlation_changed');
  const { request, response } = peerEffect;
  fact(request?.method === 'tools/call' && request.jsonrpc === '2.0' && toolName.endsWith(`__${request.params?.name}`)
    && request.params?.arguments?.marker === markers.arguments && response?.jsonrpc === '2.0' && response.id === request.id
    && response.result?.isError === false && response.result?.content?.[0]?.text === `Observed ${markers.result}`,
  'trace_tool_effect_unobserved');

  fact(trace.every(row => row.eventName === 'agui.runtime.step'
    ? hasOnly(row.data, ['request_id', 'step', 'status', 'graph', 'tool', 'observed_at']) && hasOnly(row.data.graph, graphFields)
      && (row.data.tool == null || hasOnly(row.data.tool, toolFields))
    : hasOnly(row.data, ['kind', 'phase', 'request_id', 'lifecycle']) && hasOnly(row.data.lifecycle, lifecycleFields)
      && hasOnly(row.data.lifecycle.graph, graphFields)) && publicTrace.every(publicGraphShape), 'trace_fields_changed');
  fact(digest.test(capture.approvals?.spawn ?? '') && (capture.approvals.tool === null || digest.test(capture.approvals.tool)),
    'trace_approval_receipt_missing');

  const expectedWire = trace.map(row => retainedProjection(row));
  fact(isDeepStrictEqual(publicTrace.map(publicProjection), expectedWire), 'trace_public_retained_join_changed');
  const terminal = retained.events.filter(row => ['agui.done', 'agui.cancelled', 'agui.error'].includes(row.eventName));
  fact(terminal.length === 1 && terminal[0].eventName === 'agui.done' && terminal[0].eventId === retained.cursor
    && terminal[0].data?.request_id === runId && publicTerminal?.name === 'RUN_FINISHED'
    && publicTerminal.native === retained.cursor && publicTerminal.acknowledged,
  'trace_terminal_changed');
  return { runId, childRunId: child.child_run_id, childThreadId: child.child_thread_id, toolCallSha256: peerEffect.nativeCallId };
}

function traceGraph(row) {
  return row.eventName === 'agui.runtime.step' ? row.data?.graph : row.data?.lifecycle?.graph;
}

function retainedProjection(row) {
  if (row.eventName === 'agui.runtime.step') {
    const { graph, status, tool } = row.data;
    return { eventId: row.eventId, graph, status, tool: tool ?? null };
  }
  const { lifecycle } = row.data;
  const name = lifecycle.child_run_id != null ? retainedChildNames[row.eventName] : 'CUSTOM';
  return { eventId: row.eventId, name, lifecycle, ...(name === 'CUSTOM' && {
    customName: row.eventName === 'agui.subagent.error' ? 'uar.agent_thread.error' : 'uar.agent_thread.updated',
  }) };
}

function publicProjection({ native, name, data }) {
  if (name === 'STEP_STARTED' || name === 'STEP_FINISHED') {
    return { eventId: native, graph: data.metadata.uar.graph, status: data.metadata.uar.status, tool: null };
  }
  if (name === 'CUSTOM' && data.name === 'uar.runtime.step') {
    return { eventId: native, graph: data.value.graph, status: data.value.status, tool: data.value.tool ?? null };
  }
  return { eventId: native, name, lifecycle: name === 'CUSTOM' ? data.value : data.lifecycle,
    ...(name === 'CUSTOM' && { customName: data.name }) };
}

function challenge(capture) {
  const wrongParent = structuredClone(capture);
  wrongParent.retained.events.find(row => row.eventName === 'agui.subagent.finished').data.lifecycle.parent_run_id = 'different-parent';
  const reordered = structuredClone(capture);
  const first = reordered.retained.events.find(row => row.eventName === 'agui.runtime.step' && row.data.status === 'started');
  first.data.graph.iteration = 2;
  const disclosed = structuredClone(capture);
  disclosed.publicTrace[0].data.privateResult = capture.markers.result;
  const credential = structuredClone(capture);
  credential.publicTrace[0].data.credential = 'synthetic-credential-canary';
  const wrongChild = structuredClone(capture);
  wrongChild.retained.events.find(row => row.eventName === 'agui.subagent.finished').data.lifecycle.child_run_id = null;
  return [[wrongParent, 'trace_child_parent_or_node_changed'], [reordered, 'trace_graph_iteration_changed'],
    [disclosed, 'trace_private_content_exposed'], [credential, 'trace_fields_changed'],
    [wrongChild, 'trace_child_parent_or_node_changed']].map(([variant, expected]) => {
    try { checkOwnedGraphTrace(variant); } catch (error) {
      fact(error.code === expected, 'trace_control_rejected_for_wrong_reason');
      return expected;
    }
    fact(false, 'trace_control_was_accepted');
  });
}

async function checkVenues(venues, fixture, control) {
  fact(isDeepStrictEqual(venues.map(row => row.venue), ['macos', 'linux']) && new Set(venues.map(row => row.runId)).size === 2,
    'trace_venue_scope_changed');
  const checked = [];
  for (const venue of venues) {
    const { attemptId, candidateSourceSha256 } = fixture;
    const directory = graphObserverScope({ venue: venue.venue, attemptId, runId: venue.runId });
    const bytes = await readGraphRecord(join(directory, 'graph-trace.json'), AbortSignal.timeout(3_000));
    fact(bytes && hash(bytes) === venue.traceSha256, 'trace_witness_bytes_changed');
    const evidence = JSON.parse(bytes.toString('utf8'));
    fact(evidence.schema === 'uar.b4.graph-trace/v1' && evidence.venue === venue.venue && evidence.attemptId === attemptId
      && evidence.candidateSourceSha256 === candidateSourceSha256 && evidence.capture?.runId === venue.runId, 'trace_witness_scope_changed');
    const { retainedBytes, retainedSha256, retained } = evidence.capture;
    fact(typeof retainedBytes === 'string' && hash(retainedBytes) === retainedSha256
      && isDeepStrictEqual(JSON.parse(retainedBytes), retained), 'trace_retained_bytes_changed');
    const summary = checkOwnedGraphTrace(evidence.capture);
    checked.push({ ...venue, ...summary, ...(control && { rejections: challenge(evidence.capture) }) });
  }
  return checked;
}

export async function collectGraphTraceCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId });
  return { venues: await checkVenues(venues, fixture, false) };
}

export async function challengeGraphTracePredecessor({ fixture, inputs }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId });
  return { caseAttemptId: record.cucumberAttemptId, venues: await checkVenues(record.evidence.venues, fixture, true) };
}
