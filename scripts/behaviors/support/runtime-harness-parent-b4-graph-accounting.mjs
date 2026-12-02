import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { readAmbiguousGraphAccounting } from './runtime-harness-parent-b4-graph-cancel.mjs';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const counters = ['provider_openings_or_peer_requests', 'admitted_tool_attempts', 'total_tokens', 'usage_reports', 'completed_usage_reports'];
const isCount = value => Number.isSafeInteger(value) && value >= 0;
const identifiers = rows => rows.map(row => row.id);
const hash = value => createHash('sha256').update(value).digest('hex');
export const undispatchedTokenCeiling = 256;

function expect(condition, code) {
  if (!condition) throw Object.assign(new Error(`GRAPH-04 ${code}`), { code });
}

function ownerEvents(snapshot, runId) {
  expect(snapshot?.version === 1 && snapshot.runId === runId && snapshot.after === 0
    && ['process-local-bounded', 'durable-archive'].includes(snapshot.retention)
    && snapshot.gapReason === null && snapshot.firstAvailableEventId === 1
    && isCount(snapshot.cursor) && Array.isArray(snapshot.events) && snapshot.events.length > 0,
  'graph_accounting_owner_events_unavailable');
  const { events } = snapshot;
  expect(events.every((event, index) => isCount(event.eventId) && event.eventId <= snapshot.cursor
    && event.eventId > (events[index - 1]?.eventId ?? 0)),
    'graph_accounting_events_unordered');
  return events;
}

function graphUsage(snapshot, runId) {
  const events = ownerEvents(snapshot, runId);
  const terminals = events.filter(event => ['agui.error', 'agui.cancelled', 'agui.done'].includes(event.eventName));
  const [terminal] = terminals;
  expect(terminals.length === 1 && terminal.eventId === snapshot.cursor && terminal.data?.request_id === runId,
    'graph_accounting_owner_terminal_missing');
  const graph = events.flatMap(event => event.eventId < terminal.eventId && event.eventName === 'agui.state.patch'
    && event.data?.request_id === runId && Array.isArray(event.data?.patch)
    ? event.data.patch.filter(patch => patch.op === 'add' && patch.path === '/graph_usage').map(patch => patch.value)
    : []);
  const usage = graph.at(-1);
  expect(usage?.run_id === runId && Array.isArray(usage.included_children)
    && usage.cancellation_cleanup_pending !== true
    && usage.held_remote_reservations && usage.released_remote_reservations, 'graph_accounting_usage_missing');
  return { usage, terminal, events };
}

function equalUsage(actual, expected) {
  return Boolean(actual && expected && counters.every(key => isCount(actual[key]) && actual[key] === expected[key])
    && Number.isFinite(actual.cost_usd) && actual.cost_usd >= 0
    && Number.isFinite(expected.cost_usd) && expected.cost_usd >= 0
    && Math.abs(actual.cost_usd - expected.cost_usd) <= 8 * Number.EPSILON * Math.max(1, actual.cost_usd, expected.cost_usd)
    && typeof actual.unpriced_usage === 'boolean' && actual.unpriced_usage === expected.unpriced_usage);
}

function recipientEvidence(arm) {
  const { journal, runId } = arm;
  expect(journal?.runId === runId && journal.sealed === true && Array.isArray(journal.children)
    && Array.isArray(journal.dispatches) && Array.isArray(journal.usageDeltas) && Array.isArray(journal.remoteUsage),
  'graph_accounting_independent_journal_missing');
  const recipients = identifiers(journal.children);
  expect(new Set(recipients).size === recipients.length && recipients.every(id => typeof id === 'string' && id.length > 0 && id !== runId)
    && journal.children.every(child => ['local_run', 'remote_thread'].includes(child.scope)),
    'graph_accounting_duplicate_scope');
  expect(journal.dispatches.every((entry, index) => ['provider_open', 'tool_call', 'peer_send'].includes(entry.kind)
    && isCount(entry.order) && entry.order > (journal.dispatches[index - 1]?.order ?? 0)
    && (entry.scopeId === runId || recipients.includes(entry.scopeId)) && typeof entry.id === 'string' && entry.id.length > 0)
    && new Set(identifiers(journal.dispatches)).size === journal.dispatches.length, 'graph_accounting_dispatch_journal_invalid');
  return journal;
}

function usageByScope(journal) {
  const empty = () => ({ ...Object.fromEntries(counters.map(key => [key, 0])), cost_usd: 0, unpriced_usage: false });
  const scopes = new Map([journal.runId, ...identifiers(journal.children)].map(id => [id, empty()]));
  const remoteScopes = new Set(journal.children.filter(child => child.scope === 'remote_thread').map(child => child.id));
  const openings = new Map();
  const peerSends = new Set();
  for (const entry of journal.dispatches) {
    const observed = scopes.get(entry.scopeId);
    if (entry.kind === 'peer_send') {
      expect(remoteScopes.has(entry.scopeId), 'graph_accounting_peer_scope_invalid');
      peerSends.add(entry.scopeId);
      continue;
    }
    expect(!remoteScopes.has(entry.scopeId), 'graph_accounting_remote_receipt_double_count');
    if (entry.kind === 'provider_open') {
      observed.provider_openings_or_peer_requests++;
      openings.set(entry.id, entry.scopeId);
    } else {
      observed.admitted_tool_attempts++;
    }
  }
  const reportIds = new Set();
  const reportedOpenings = new Set();
  const completedOpenings = new Set();
  for (const row of journal.usageDeltas) {
    expect(typeof row.id === 'string' && row.id.length > 0 && !reportIds.has(row.id)
      && openings.has(row.openingId) && openings.get(row.openingId) === row.scopeId && !completedOpenings.has(row.openingId)
      && ['usage', 'completed'].includes(row.kind) && typeof row.priced === 'boolean'
      && isCount(row.tokens) && Number.isFinite(row.costUsd), 'graph_accounting_usage_delta_invalid');
    reportIds.add(row.id);
    const observed = scopes.get(row.scopeId);
    if (row.kind === 'completed') {
      expect(reportedOpenings.has(row.openingId) && row.priced && row.settled === true
        && row.tokens === 0 && row.costUsd === 0, 'graph_accounting_terminal_settlement_missing');
      completedOpenings.add(row.openingId);
      observed.completed_usage_reports++;
      continue;
    }
    if (!reportedOpenings.has(row.openingId)) {
      reportedOpenings.add(row.openingId);
      observed.usage_reports++;
      observed.unpriced_usage ||= !row.priced;
    }
    observed.total_tokens += row.tokens;
    observed.cost_usd += row.costUsd;
  }
  const remoteReadbacks = new Map();
  for (const { childThreadId, receipt } of journal.remoteUsage) {
    expect(peerSends.has(childThreadId) && !remoteReadbacks.has(childThreadId) && receipt
      && [receipt.model_requests, receipt.tool_calls, receipt.total_tokens].every(isCount)
      && Number.isFinite(receipt.cost_usd) && receipt.cost_usd >= 0, 'graph_accounting_peer_usage_invalid');
    remoteReadbacks.set(childThreadId, receipt);
    Object.assign(scopes.get(childThreadId), { provider_openings_or_peer_requests: receipt.model_requests,
      admitted_tool_attempts: receipt.tool_calls, total_tokens: receipt.total_tokens, cost_usd: receipt.cost_usd });
  }
  const inclusive = empty();
  for (const observed of scopes.values()) {
    for (const key of [...counters, 'cost_usd']) inclusive[key] += observed[key];
    inclusive.unpriced_usage ||= observed.unpriced_usage;
  }
  return { scopes, inclusive, remoteReadbacks };
}

function checkScopes(usage, journal) {
  const { scopes, inclusive, remoteReadbacks } = usageByScope(journal);
  const children = usage.included_children;
  expect(new Set(identifiers(children)).size === children.length && children.length === journal.children.length
    && children.every(actual => journal.children.some(expected => actual.id === expected.id
      && actual.scope === expected.scope && equalUsage(actual.observed, scopes.get(expected.id))))
    && equalUsage(usage.inclusive, inclusive), 'graph_accounting_wrong_scope_or_usage');
  return { scopes, inclusive, remoteReadbacks };
}

function checkRefusal(arm, expected) {
  const { terminal, usage, events } = graphUsage(arm.snapshot, arm.runId);
  const journal = recipientEvidence(arm);
  const observed = checkScopes(usage, journal);
  expect(typeof expected?.code === 'string' && expected.code.length > 0 && isCount(expected.limit) && expected.limit > 0
    && ['provider_open', 'tool_call'].includes(expected.kind), 'graph_accounting_refusal_not_bound');
  const child = journal.childTerminal;
  const refusals = ownerEvents(arm.childSnapshot, child?.scopeId).filter(row => row.eventName === 'agui.error'
    && row.data?.request_id === child.scopeId && row.data.code === expected.code);
  expect(rejectedLocalGraph(terminal, events, arm.runId, child?.scopeId) && child?.code === expected.code && refusals.length === 1
    && refusals[0].eventId === arm.childSnapshot.cursor
    && isCount(journal.refusalOrder) && journal.refusalOrder > 0, 'graph_accounting_actual_refusal_missing');
  const counter = expected.kind === 'provider_open' ? 'provider_openings_or_peer_requests' : 'admitted_tool_attempts';
  expect(journal.dispatches.every(entry => entry.order < journal.refusalOrder)
    && observed.scopes.get(arm.runId)[counter] > 0
    && journal.children.some(child => observed.scopes.get(child.id)[counter] > 0)
    && observed.inclusive[counter] === expected.limit,
    'graph_accounting_dispatch_after_cut_or_wrong_limit');
  return { runId: arm.runId, refusal: expected.code, measuredDispatches: journal.dispatches.length };
}

function rejectedLocalGraph(terminal, events, runId, childRunId) {
  const child = events.filter(row => row.eventName === 'agui.subagent.error' && row.data?.lifecycle?.child_run_id === childRunId
    && row.data.lifecycle.parent_run_id === runId && row.data.lifecycle.terminal_outcome === 'failed');
  const stopped = events.filter(row => row.eventName === 'agui.runtime.step' && row.data?.status === 'failed'
    && row.data.graph?.run_id === runId && row.data.graph.node_id === 'selected-agent' && row.data.graph.iteration === 2);
  return terminal.eventName === 'agui.error' && terminal.data.code === 'graph_node_failed' && child.length === 1
    && stopped.length === 1 && child[0].eventId < stopped[0].eventId && stopped[0].eventId < terminal.eventId;
}

// Convert independently observed collaborator traffic and native receipts to the
// scoped accounting witness. No totals are copied from the root usage projection.
export function bindLocalGraphAccounting(capture) {
  const { runId, childRunId, arm, caps, raw, snapshot, childSnapshot, admissions, providerOpenings, sentUsage, effects, terminalOrder } = capture;
  const shared = arm === 'shared';
  const count = shared ? 1 : 10;
  expect(isDeepStrictEqual(caps, { providerOpenings: shared ? 2 : null, toolIterations: shared ? null : 10 })
    && (shared || arm === 'iteration') && runId !== childRunId, 'graph_accounting_local_grant_changed');
  expect(isDeepStrictEqual(JSON.parse(raw.owner), snapshot) && isDeepStrictEqual(JSON.parse(raw.child), childSnapshot)
    && isDeepStrictEqual(JSON.parse(raw.admissions), admissions), 'graph_accounting_raw_source_changed');
  const rootEvents = ownerEvents(snapshot, runId);
  const childEvents = ownerEvents(childSnapshot, childRunId);
  const childStarted = rootEvents.filter(row => row.eventName === 'agui.subagent.started'
    && row.data?.lifecycle?.child_run_id === childRunId && row.data.lifecycle.parent_run_id === runId);
  const childFailed = rootEvents.filter(row => row.eventName === 'agui.subagent.error'
    && row.data?.lifecycle?.child_run_id === childRunId && row.data.lifecycle.parent_run_id === runId);
  const childError = childEvents.at(-1);
  const expectedCode = shared ? 'budget_admission_failed' : 'MAX_ITERATIONS';
  expect(childStarted.length === 1 && childFailed.length === 1 && childStarted[0].eventId < childFailed[0].eventId
    && childError?.eventName === 'agui.error' && childError.data?.request_id === childRunId
    && childError.data.code === expectedCode && childError.eventId === childSnapshot.cursor, 'graph_accounting_local_failure_changed');

  expect(admissions?.version === 1 && admissions.runId === runId && Array.isArray(admissions.records), 'graph_accounting_admission_missing');
  const dispatched = admissions.records.filter(row => row.state === 'succeeded');
  const spawn = dispatched.filter(row => row.root_run_id === runId && row.run_id === runId && row.tool_name === 'spawn_agent');
  const childTools = dispatched.filter(row => row.root_run_id === runId && row.run_id === childRunId && row.tool_name === 'b4replay__replay_lookup');
  expect(spawn.length === 1 && childTools.length === count && dispatched.length === 1 + count
    && new Set(dispatched.map(row => row.invocation_id)).size === dispatched.length,
  'graph_accounting_dispatch_receipt_changed');
  expect(providerOpenings.length === count + 1 && providerOpenings[0].scope === 'root'
    && providerOpenings.slice(1).every(row => row.scope === 'child') && effects.length === count
    && sentUsage.length === providerOpenings.length, 'graph_accounting_collaborator_count_changed');

  const dispatches = providerOpenings.map((opening, index) => ({ id: sentUsage[index].requestId,
    scopeId: opening.scope === 'root' ? runId : childRunId, kind: 'provider_open', order: opening.order * 2 }));
  const usageDeltas = sentUsage.map(({ requestId, receiptId, usage }, index) => {
    expect(receiptId === providerOpenings[index].id && typeof requestId === 'string'
      && isCount(usage?.prompt_tokens) && isCount(usage.completion_tokens)
      && usage.total_tokens === usage.prompt_tokens + usage.completion_tokens, 'graph_accounting_provider_receipt_changed');
    // The invocation-owned provider/model is absent from the price catalog.
    return { id: `${requestId}:usage`, openingId: requestId, scopeId: dispatches[index].scopeId, kind: 'usage',
      priced: false, tokens: usage.total_tokens, costUsd: 0 };
  });
  dispatches.push({ id: spawn[0].invocation_id, scopeId: runId, kind: 'tool_call', order: providerOpenings[0].order * 2 + 1 });
  for (const [index, effect] of effects.entries()) {
    expect(effect.issuingRunId === childRunId && effect.nodeId === 'selected-agent'
      && effect.iteration === 2 && effect.nativeCallId === hash(`${childRunId}\0${effect.callId}`)
      && effect.request?.method === 'tools/call' && effect.response?.result?.isError === false
      && effect.order > providerOpenings[index + 1].order, 'graph_accounting_tool_effect_changed');
    dispatches.push({ id: effect.nativeCallId, scopeId: childRunId, kind: 'tool_call', order: effect.order * 2 });
  }
  dispatches.sort((left, right) => left.order - right.order);
  return { ...capture, journal: { runId, sealed: true, children: [{ id: childRunId, scope: 'local_run' }],
    dispatches, usageDeltas, remoteUsage: [], refusalOrder: terminalOrder * 2,
    childTerminal: { code: expectedCode, scopeId: childRunId, order: terminalOrder * 2, iteration: count } } };
}

export function bindUndispatchedGraphAccounting(capture) {
  const { runId, childThreadId, before, snapshot, admissions, raw, transport, heldDelegation } = capture;
  expect(isDeepStrictEqual(JSON.parse(raw.before), before) && isDeepStrictEqual(JSON.parse(raw.owner), snapshot)
    && isDeepStrictEqual(JSON.parse(raw.admissions), admissions), 'graph_accounting_raw_source_changed');
  const starting = ownerEvents(before, runId);
  expect(!starting.some(row => ['agui.done', 'agui.error', 'agui.cancelled'].includes(row.eventName))
    && starting.some(row => row.eventName.startsWith('agui.subagent.') && row.data?.lifecycle?.parent_run_id === runId
      && row.data.lifecycle.child_thread_id === childThreadId && row.data.lifecycle.terminal_outcome === null),
  'graph_accounting_no_owned_child_before_cut');
  expect(isDeepStrictEqual(transport.map(row => row.kind), ['discovery_served', 'discovery_held', 'owner_cancel', 'discovery_closed'])
    && transport[2].runId === runId && transport[2].childThreadId === childThreadId && transport[3].responseWritten === false,
  'graph_accounting_undispatched_transport_unconfirmed');
  const { usage, terminal, events } = graphUsage(snapshot, runId);
  expect(terminal.eventName === 'agui.cancelled' && isDeepStrictEqual(events.slice(0, starting.length), starting),
    'graph_accounting_undispatched_terminal_changed');
  const reservations = Object.entries(usage.released_remote_reservations).filter(([, row]) => row.child_thread_id === childThreadId);
  const reservationId = heldDelegation?.source?.call_id;
  const grant = { max_total_tokens: undispatchedTokenCeiling, max_total_cost_usd: null,
    max_total_model_requests: null, max_total_tool_calls: null, expires_after_seconds: null };
  expect(heldDelegation?.source?.run_id === runId && heldDelegation.source.attempt === 1
    && typeof reservationId === 'string' && /^[a-f0-9-]{36}$/.test(reservationId)
    && /^[a-f0-9]{64}$/.test(heldDelegation.contract_digest ?? '') && reservations.length === 1
    && reservations[0][0] === reservationId && isDeepStrictEqual(reservations[0][1].grant, grant),
  'graph_accounting_undispatched_reservation_missing');
  const claims = admissions.records?.filter(row => row.state === 'claim_intent');
  expect(admissions.version === 1 && admissions.runId === runId && claims?.length === 1 && claims[0].root_run_id === runId
    && claims[0].run_id === runId && claims[0].tool_name === 'spawn_agent', 'graph_accounting_undispatched_spawn_missing');
  return { ...capture, reservationId, grant, journal: { runId, sealed: true,
    children: [{ id: childThreadId, scope: 'remote_thread' }], dispatches: [{ id: claims[0].invocation_id, kind: 'tool_call', scopeId: runId, order: 1 }],
    usageDeltas: [], remoteUsage: [], nonDispatch: { childThreadId, reservationId, stage: 'before_request_body_handoff' } } };
}

function bindAmbiguousGraphAccounting(capture) {
  const { childThreadId, peerRequestId, reservationId, runId, admissions, peerUnavailableRequestIds, remoteUsage } = capture;
  const claims = admissions.records?.filter(row => row.state === 'claim_intent');
  expect(admissions.version === 1 && admissions.runId === runId && claims?.length === 1 && claims[0].root_run_id === runId
    && claims[0].run_id === runId && claims[0].tool_name === 'spawn_agent', 'graph_accounting_ambiguous_spawn_missing');
  expect(typeof peerRequestId === 'string' && new Set(peerUnavailableRequestIds).size === peerUnavailableRequestIds.length
    && peerUnavailableRequestIds.length > 0 && !peerUnavailableRequestIds.includes(peerRequestId),
  'graph_accounting_ambiguous_peer_source_changed');
  return { ...capture, journal: { runId, sealed: true, children: [{ id: childThreadId, scope: 'remote_thread' }],
    dispatches: [{ id: claims[0].invocation_id, kind: 'tool_call', scopeId: runId, order: 1 },
      { id: peerRequestId, kind: 'peer_send', scopeId: childThreadId, order: 2 }],
    usageDeltas: [], remoteUsage: remoteUsage ? [{ childThreadId, receipt: remoteUsage }] : [],
    terminalUnavailable: { childThreadId, reservationId } } };
}

// The admitted standalone graph is acyclic. The independently exhaustible
// production arm is its delegated local ToolLoop, which allows ten steps.
function checkIteration(arm) {
  const { terminal, usage, events } = graphUsage(arm.snapshot, arm.runId);
  const journal = recipientEvidence(arm);
  checkScopes(usage, journal);
  const observed = journal.childTerminal;
  expect(rejectedLocalGraph(terminal, events, arm.runId, observed?.scopeId) && observed?.code === 'MAX_ITERATIONS' && observed.iteration === 10
    && isCount(observed.order) && journal.children.some(child => child.scope === 'local_run' && child.id === observed.scopeId),
  'graph_accounting_child_iteration_not_exercised');
  const childErrors = ownerEvents(arm.childSnapshot, observed.scopeId).filter(event => event.eventName === 'agui.error'
    && event.data?.request_id === observed.scopeId && event.data?.code === observed.code);
  const rootChildErrors = events.filter(event => event.eventId < terminal.eventId && event.eventName === 'agui.subagent.error'
    && event.data?.lifecycle?.parent_run_id === arm.runId && event.data.lifecycle.child_run_id === observed.scopeId
    && event.data.lifecycle.terminal_outcome === 'failed');
  expect(childErrors.length === 1 && rootChildErrors.length === 1, 'graph_accounting_child_iteration_scope_mismatch');
  const openings = journal.dispatches.filter(entry => entry.kind === 'provider_open' && entry.scopeId === observed.scopeId);
  expect(openings.length === 10 && journal.dispatches.every(entry => entry.order < observed.order),
    'graph_accounting_dispatch_after_iteration_cut');
  return { runId: arm.runId, childRunId: observed.scopeId, refusal: observed.code, childOpenings: openings.length };
}

function checkReservation(arm, disposition) {
  const { usage, terminal } = graphUsage(arm.snapshot, arm.runId);
  const journal = recipientEvidence(arm);
  const { remoteReadbacks } = checkScopes(usage, journal);
  expect(typeof arm.reservationId === 'string' && arm.reservationId.length > 0
    && typeof arm.childThreadId === 'string' && arm.childThreadId.length > 0
    && arm.grant && typeof arm.grant === 'object' && !Array.isArray(arm.grant) && Object.keys(arm.grant).length > 0
    && journal.children.some(child => child.id === arm.childThreadId && child.scope === 'remote_thread'),
    'graph_accounting_reservation_scope_missing');
  const id = arm.reservationId;
  const sends = journal.dispatches.filter(entry => entry.kind === 'peer_send' && entry.scopeId === arm.childThreadId);
  const held = Object.hasOwn(usage.held_remote_reservations, id) ? usage.held_remote_reservations[id] : null;
  const released = Object.hasOwn(usage.released_remote_reservations, id) ? usage.released_remote_reservations[id] : null;
  expect([...Object.values(usage.held_remote_reservations), ...Object.values(usage.released_remote_reservations)]
    .filter(row => row?.child_thread_id === arm.childThreadId).length === 1, 'graph_accounting_reservation_duplicate_or_missing');
  if (disposition === 'undispatched') {
    expect(terminal.eventName !== 'agui.done' && journal.nonDispatch?.reservationId === id && journal.nonDispatch.childThreadId === arm.childThreadId
      && journal.nonDispatch.stage === 'before_request_body_handoff' && sends.length === 0
      && held === null && released?.disposition === 'undispatched' && released.child_thread_id === arm.childThreadId
      && released.submitted_messages === 0 && isDeepStrictEqual(released.grant, arm.grant)
      && isDeepStrictEqual(released.observed, { total_tokens: 0, cost_usd: 0, model_requests: 0, tool_calls: 0 }),
    'graph_accounting_non_dispatch_unproven');
  } else {
    expect(terminal.eventName === 'agui.error' && sends.length > 0 && journal.terminalUnavailable?.childThreadId === arm.childThreadId
      && journal.terminalUnavailable.reservationId === id && released === null && held?.disposition === 'unresolved'
      && held.child_thread_id === arm.childThreadId && held.submitted_messages === sends.length
      && isDeepStrictEqual(held.observed, remoteReadbacks.get(arm.childThreadId) ?? null)
      && isDeepStrictEqual(held.grant, arm.grant), 'graph_accounting_unresolved_liability_released');
  }
  return { runId: arm.runId, childThreadId: arm.childThreadId, disposition, peerSends: sends.length };
}

export function verifyGraph04Evidence({ arms, limits, mode }) {
  const { shared, iteration, undispatched, ambiguous } = arms;
  const identities = [shared, iteration, undispatched, ambiguous].map(row => row?.runId);
  expect(identities.every(id => typeof id === 'string' && id.length > 0) && new Set(identities).size === 4,
    'graph_accounting_requires_distinct_runs');
  const observations = [checkRefusal(shared, limits.shared), checkIteration(iteration),
    checkReservation(undispatched, 'undispatched'), checkReservation(ambiguous, 'unresolved')];
  if (mode === 'case') return { observations };
  expect(mode === 'control', 'graph_accounting_invalid_mode');
  const wrongScope = structuredClone(shared);
  const wrongUsage = graphUsage(wrongScope.snapshot, wrongScope.runId).usage;
  expect(wrongUsage.included_children.length > 0, 'graph_accounting_child_scope_control_unavailable');
  wrongUsage.included_children[0].observed.total_tokens -= 1;
  const prematureRelease = structuredClone(ambiguous);
  const releaseUsage = graphUsage(prematureRelease.snapshot, prematureRelease.runId).usage;
  const id = prematureRelease.reservationId;
  releaseUsage.released_remote_reservations = {
    ...releaseUsage.released_remote_reservations,
    [id]: { ...releaseUsage.held_remote_reservations[id], disposition: 'undispatched' },
  };
  delete releaseUsage.held_remote_reservations[id];
  const rejections = [
    ['graph_accounting_wrong_scope_or_usage', () => checkRefusal(wrongScope, limits.shared)],
    ['graph_accounting_unresolved_liability_released', () => checkReservation(prematureRelease, 'unresolved')],
  ].map(([expected, verify]) => {
    try { verify(); } catch (error) {
      expect(error?.code === expected, 'graph_accounting_wrong_control_rejection');
      return expected;
    }
    throw new Error(`GRAPH-04 control accepted ${expected}`);
  });
  return { observations, rejections };
}

async function checkAccountingVenues(venues, fixture, mode) {
  expect(isDeepStrictEqual(venues.map(row => row.venue), ['macos', 'linux']), 'graph_accounting_venue_scope_changed');
  const seen = new Set();
  const summaries = [];
  for (const venue of venues) {
    const { attemptId, candidateSourceSha256 } = fixture;
    const signal = AbortSignal.timeout(20_000);
    const directory = graphObserverScope({ venue: venue.venue, attemptId, runId: venue.runId });
    const bytes = await readGraphRecord(join(directory, 'graph-accounting.json'), signal);
    expect(bytes && hash(bytes) === venue.accountingSha256, 'graph_accounting_witness_changed');
    const witness = JSON.parse(bytes.toString('utf8'));
    expect(witness.schema === 'uar.b4.graph-accounting/v1' && witness.venue === venue.venue && witness.attemptId === attemptId
      && witness.candidateSourceSha256 === candidateSourceSha256 && witness.capture.shared?.runId === venue.runId,
    'graph_accounting_witness_scope_changed');
    const { shared, iteration, undispatched } = witness.capture;
    const ambiguous = await readAmbiguousGraphAccounting({ venue: venue.venue, attemptId, evidence: venue.ambiguous, signal });
    const arms = { shared: bindLocalGraphAccounting(shared), iteration: bindLocalGraphAccounting(iteration),
      undispatched: bindUndispatchedGraphAccounting(undispatched), ambiguous: bindAmbiguousGraphAccounting(ambiguous) };
    for (const { runId } of Object.values(arms)) {
      expect(!seen.has(runId), 'graph_accounting_cross_venue_run_reuse');
      seen.add(runId);
    }
    const limits = { shared: { code: 'budget_admission_failed', limit: 2, kind: 'provider_open' } };
    const { observations, rejections } = verifyGraph04Evidence({ arms, limits, mode });
    summaries.push({ ...venue, observations, settlementSha256: ambiguous.settlementSha256, ...(rejections && { rejections }) });
  }
  return summaries;
}

export async function collectGraphAccountingCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId: 'GRAPH-04' });
  return { venues: await checkAccountingVenues(venues, fixture, 'case') };
}

export async function challengeGraphAccountingPredecessor({ inputs, fixture }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId: 'GRAPH-04' });
  return { caseAttemptId: record.cucumberAttemptId, venues: await checkAccountingVenues(record.evidence.venues, fixture, 'control') };
}
