import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { graphJournalReaders, graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { startGraphCancellationPeer } from './runtime-harness-parent-b4-graph-cancel-peer.mjs';
import { matchesApprovalDisplay } from './runtime-harness-parent-b4-graph-replay.mjs';

const AGENT = 'orchestrator-agent';
const DELEGATION_VERSION = 2;
const MAX_BYTES = 1024 * 1024;
const MAX_EVENTS = 512;
const MAX_JOURNAL_ROWS = 64;
const TERMINAL = new Map([['agui.cancelled', 'cancelled'], ['agui.error', 'error'], ['agui.done', 'done']]);
const JOURNAL_KINDS = new Set(['child_send', 'child_active', 'cancel_request', 'peer_cancel', 'cleanup_pending',
  'peer_cancelled', 'peer_drained', 'peer_terminal_unavailable']);
const isId = value => typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(value);
const isDigest = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
const isCursor = value => Number.isSafeInteger(value) && value >= 0;
const isCost = value => Number.isFinite(value) && value >= 0;
const sha256 = value => createHash('sha256').update(value).digest('hex');
const verifiedCaptures = new WeakMap();

class ObservationError extends Error {
  constructor(code) {
    super(`parent B4 GRAPH-05: ${code}`);
    this.code = code;
  }
}

function requireEvidence(condition, code) {
  if (!condition) throw new ObservationError(code);
}

function grantProjection(grant) {
  const counts = ['max_total_tokens', 'max_total_model_requests', 'max_total_tool_calls', 'expires_after_seconds'];
  requireEvidence(grant && counts.every(key => grant[key] === null || isCursor(grant[key]))
    && (grant.expires_after_seconds === null || grant.expires_after_seconds > 0)
    && (grant.max_total_cost_usd === null || isCost(grant.max_total_cost_usd)), 'reservation_grant_invalid');
  return Object.fromEntries([...counts, 'max_total_cost_usd'].map(key => [key, grant[key]]));
}

function usageProjection(usage) {
  if (usage === null) return null;
  requireEvidence(usage && [usage.total_tokens, usage.model_requests, usage.tool_calls].every(isCursor)
    && isCost(usage.cost_usd), 'reservation_usage_invalid');
  return { total_tokens: usage.total_tokens, model_requests: usage.model_requests,
    tool_calls: usage.tool_calls, cost_usd: usage.cost_usd };
}

function cumulativeUsagePreserved(before, after) {
  return before === null || (after !== null && Object.entries(before).every(([counter, value]) => after[counter] >= value));
}

function eventProof(events) {
  return events.map(event => ({ eventId: event.eventId, sha256: sha256(JSON.stringify(event)) }));
}

function isRpc(request, method) {
  return request?.jsonrpc === '2.0' && isId(request.id) && request.method === method;
}

function peerTask(request, response, httpStatus, childThreadId, expectedTask, targetInstanceId, contractDigest) {
  requireEvidence(Number.isInteger(httpStatus) && httpStatus >= 200 && httpStatus < 300
    && response?.jsonrpc === '2.0' && response.id === request?.id && response.error === undefined,
    'peer_response_identity');
  let task = response.result;
  if (request.method === 'SendMessage') task = response.result?.task;
  if (request.method === 'SubscribeToTask') {
    const update = response.result?.statusUpdate;
    requireEvidence(!update || !response.result.task, 'peer_stream_payload_ambiguous');
    task = update ? { id: update.taskId, contextId: update.contextId, status: update.status, metadata: update.metadata }
      : response.result?.task;
  }
  const ack = task?.metadata?.['uar.delegation_ack'];
  requireEvidence(task?.id === expectedTask && isId(task.contextId) && ack?.child_thread_id === childThreadId
    && ack.version === DELEGATION_VERSION && ack.target_instance_id === targetInstanceId
    && ack.contract_digest === contractDigest,
  'peer_task_identity');
  return task;
}

function witnessedRecord(bytes, { attemptId, runId }) {
  const record = JSON.parse(Buffer.from(bytes).toString('utf8'));
  requireEvidence(record?.schema === 'uar.b4.graph-cancel-witness/v1' && record.attemptId === attemptId
    && record.runId === runId && record.capture && typeof record.capture === 'object', 'independent_witness_scope');
  return record;
}

function checkWitnessClaims(journal, witnesses, target) {
  const get = digest => {
    const record = witnesses.get(digest);
    requireEvidence(record, 'independent_witness_not_read');
    return record;
  };
  const grantRecord = get(journal.reservation.grantWitnessSha256);
  const sent = grantRecord.capture.request;
  const contract = sent?.params?.metadata?.['uar.delegation_contract'];
  requireEvidence(grantRecord.source === 'peer-ingress' && isRpc(sent, 'SendMessage')
    && contract?.version === DELEGATION_VERSION && contract.root_run_id === journal.runId
    && contract.child_thread_id === journal.childThreadId
    && contract.target_agent_id === target.agentId && contract.target_instance_id === target.targetInstanceId
    && isDeepStrictEqual(grantProjection(contract.usage_grant), journal.reservation.grant), 'independent_grant_claim');
  // The host persists its Rust-computed contract digest against this exact
  // source reservation before sending. JSON-RPC carries a JSON Value, so
  // hashing a JavaScript reserialization would use different typed bytes.
  const accountingRecord = get(journal.reservation.accountingWitnessSha256);
  const link = accountingRecord.capture.delegation;
  requireEvidence(accountingRecord.source === 'source-accounting-store' && accountingRecord.childThreadId === journal.childThreadId
    && link?.source?.run_id === journal.runId && link.source.call_id === journal.reservation.id
    && link.source.attempt === 1 && isDigest(link.contract_digest), 'independent_accounting_delegation_claim');

  let cancelledRequest;
  let acceptedTask;
  let activeResources;
  let pendingOwnerCursor = null;
  let pendingOwnerHistorySha256 = null;
  let observedUsage = null;
  const unavailableRequests = new Set();
  for (const row of journal.entries) {
    const record = get(row.witnessSha256);
    const { source, capture } = record;
    requireEvidence(record.sequence === row.sequence && record.childThreadId === row.childThreadId,
      'independent_witness_row_identity');
    const { request, response } = capture;
    switch (row.kind) {
      case 'child_send':
        requireEvidence(row.witnessSha256 === journal.reservation.grantWitnessSha256 && source === 'peer-ingress',
          'independent_send_claim');
        break;
      case 'child_active': {
        const direct = isRpc(request, 'SendMessage') && request.id === sent.id;
        const lookup = isRpc(request, 'GetTask') && request.params?.id === row.remoteTaskId;
        const stream = isRpc(request, 'SubscribeToTask') && request.params?.id === row.remoteTaskId;
        requireEvidence((source === 'peer-exchange' && (direct || lookup)) || (source === 'peer-stream' && stream),
          'independent_active_exchange');
        const accepted = peerTask(sent, direct ? response : capture.sendResponse, direct ? capture.httpStatus : capture.sendHttpStatus,
          row.childThreadId, row.remoteTaskId,
          target.targetInstanceId, link.contract_digest);
        if (stream && response?.result?.statusUpdate) {
          const initial = peerTask(request, capture.initialResponse, capture.httpStatus,
            row.childThreadId, row.remoteTaskId, target.targetInstanceId, link.contract_digest);
          requireEvidence(capture.initialResponse.result?.task && initial.contextId === accepted.contextId,
            'independent_peer_initial_stream_receipt');
        }
        const task = peerTask(request, response, capture.httpStatus, row.childThreadId, row.remoteTaskId,
          target.targetInstanceId, link.contract_digest);
        requireEvidence(task.status?.state === 'TASK_STATE_WORKING' && task.contextId === accepted.contextId, 'independent_peer_not_working');
        const held = capture.activeResourceIds;
        requireEvidence(Array.isArray(held) && held.length > 0 && new Set(held).size === held.length
          && held.every(isId), 'independent_peer_active_resources');
        activeResources = [...held].sort();
        acceptedTask = task.contextId;
        observedUsage = usageProjection(task.metadata['uar.usage'] ?? null);
        break;
      }
      case 'cancel_request':
        requireEvidence(source === 'owner-ingress' && request?.method === 'POST'
          && request.path === `/api/uar/runs/${encodeURIComponent(journal.runId)}/cancel`, 'independent_owner_cancel_claim');
        break;
      case 'peer_cancel':
        requireEvidence(source === 'peer-ingress' && isRpc(request, 'CancelTask') && request.params?.id === row.remoteTaskId,
          'independent_peer_cancel_claim');
        cancelledRequest = request.id;
        break;
      case 'cleanup_pending': {
        const snapshot = capture.ownerSnapshot;
        requireEvidence(source === 'resource-supervisor' && capture.taskId === row.remoteTaskId && activeResources
          && Array.isArray(capture.activeResourceIds) && isDeepStrictEqual([...capture.activeResourceIds].sort(), activeResources)
          && snapshot?.version === 1 && snapshot.runId === journal.runId && snapshot.after === 0
          && snapshot.gapReason === null && snapshot.firstAvailableEventId === 1 && isCursor(snapshot.cursor)
          && Array.isArray(snapshot.events) && snapshot.events.length <= MAX_EVENTS
          && snapshot.events.every((event, index) => isCursor(event?.eventId) && event.eventId <= snapshot.cursor
            && event.eventId > (snapshot.events[index - 1]?.eventId ?? 0))
          && !snapshot.events.some(event => TERMINAL.has(event.eventName)), 'independent_pending_terminal_claim');
        const pending = snapshot.events.flatMap(event => event.eventName === 'agui.state.patch'
          && event.data?.request_id === journal.runId ? event.data.patch ?? [] : []).find(patch => patch.path === '/graph_usage'
          && patch.value?.cancellation_cleanup_pending === true);
        requireEvidence(pending?.value.run_id === journal.runId
          && pending.value.held_remote_reservations?.[journal.reservation.id]?.child_thread_id === journal.childThreadId,
        'independent_pending_liability_claim');
        pendingOwnerCursor = snapshot.cursor;
        pendingOwnerHistorySha256 = sha256(JSON.stringify(eventProof(snapshot.events)));
        break;
      }
      case 'peer_cancelled': {
        requireEvidence(source === 'peer-exchange' && request?.params?.id === row.remoteTaskId
          && ((isRpc(request, 'CancelTask') && request.id === cancelledRequest) || isRpc(request, 'GetTask')),
        'independent_terminal_exchange');
        const task = peerTask(request, response, capture.httpStatus, row.childThreadId, row.remoteTaskId,
          target.targetInstanceId, link.contract_digest);
        requireEvidence(task.status?.state === 'TASK_STATE_CANCELED' && task.metadata['uar.cleanup_closed'] === true
          && (task.metadata.cleanup_unconfirmed === undefined || task.metadata.cleanup_unconfirmed === false)
          && task.contextId === acceptedTask,
          'independent_peer_cleanup_not_confirmed');
        observedUsage = usageProjection(task.metadata['uar.usage']);
        break;
      }
      case 'peer_drained': {
        const { taskId, activeResourceIds, settledResources } = capture;
        requireEvidence(source === 'resource-supervisor' && taskId === row.remoteTaskId && activeResources
          && Array.isArray(activeResourceIds) && isDeepStrictEqual([...activeResourceIds].sort(), activeResources)
          && Array.isArray(settledResources)
          && settledResources.length === activeResourceIds.length
          && activeResourceIds.every(id => settledResources.some(resource => resource.id === id && resource.state === 'closed')),
        'independent_peer_drain_claim');
        break;
      }
      case 'peer_terminal_unavailable':
        requireEvidence(source === 'peer-exchange' && request?.params?.id === row.remoteTaskId
          && isRpc(request, 'GetTask') && cancelledRequest && capture.failedCancellation?.requestId === cancelledRequest
          && capture.failedCancellation.response === null && capture.failedCancellation.transport === 'closed-without-receipt'
          && response === null && capture.transport === 'closed-without-receipt' && !unavailableRequests.has(request.id),
        'independent_missing_terminal_claim');
        unavailableRequests.add(request.id);
        break;
    }
  }
  requireEvidence(isDeepStrictEqual(observedUsage, journal.reservation.observed), 'independent_usage_claim');
  return { pendingOwnerCursor, pendingOwnerHistorySha256 };
}

function ownerClient(baseUrl, workspaceId, signal) {
  const origin = new URL(baseUrl);
  requireEvidence(['http:', 'https:'].includes(origin.protocol)
    && ['127.0.0.1', '[::1]'].includes(origin.hostname) && origin.pathname === '/'
    && !origin.username && !origin.password && !origin.search && !origin.hash, 'loopback_owner_origin_required');
  return async (method, path, body) => {
    const response = await fetch(new URL(path, origin), {
      method, body, signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
      headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId,
        ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
    });
    if (response.status !== 200) {
      await response.body?.cancel();
      throw new ObservationError(`owner_http_${response.status}`);
    }
    requireEvidence(response.body, 'owner_body_missing');
    const chunks = [];
    let size = 0;
    for await (const chunk of response.body) {
      size += chunk.length;
      requireEvidence(size <= MAX_BYTES, 'owner_body_limit');
      chunks.push(chunk);
    }
    const raw = Buffer.concat(chunks);
    return { value: JSON.parse(raw.toString('utf8')), sha256: sha256(raw), bytes: raw };
  };
}

async function resolveOwnedSpawnApproval(request, path, runId, validateArgs) {
  const { value } = await request('GET', `${path}/tool-approval/pending`);
  requireEvidence(value.version === 1 && value.runId === runId, 'cancel_approval_run_mismatch');
  const pending = value.pending;
  if (!pending) return null;
  requireEvidence(pending.rootRunId === runId && pending.name === 'spawn_agent' && isId(pending.admissionId)
    && isId(pending.toolCallId) && isId(pending.approvalId) && pending.challengeId === pending.approvalId
    && matchesApprovalDisplay(pending, validateArgs), 'cancel_spawn_outside_owned_fixture');
  const decision = await request('POST', `${path}/tool-approval`, JSON.stringify({ approval_id: pending.approvalId, approved: true }));
  requireEvidence(decision.value.resolved === true && decision.value.decision === 'allow', 'cancel_spawn_decision_not_recorded');
  return decision.sha256;
}

export async function observeOwnedUndispatchedRemote({ baseUrl, workspaceId, sessionId, input, target, peer, readDelegation, signal }) {
  const request = ownerClient(baseUrl, workspaceId, signal);
  const admitted = await request('POST', '/api/uar/runs', JSON.stringify({ agent_id: AGENT, session_id: sessionId, input }));
  const runId = admitted.value.run_id;
  requireEvidence(isId(runId) && admitted.value.stream_url === `/api/uar/runs/${runId}/stream`, 'undispatched_admission_changed');
  const path = `/api/uar/runs/${runId}`;
  let before;
  let childThreadId;
  let spawnDecisionSha256;
  for (;;) {
    before = await request('GET', `${path}/events?after=0`);
    const graph = graphSnapshot(before, runId, target.agentId);
    requireEvidence(graph.terminal.length === 0, 'undispatched_terminated_before_cut');
    if (!spawnDecisionSha256) spawnDecisionSha256 = await resolveOwnedSpawnApproval(request, path, runId,
      args => args?.endpoint === peer.endpoint && args.delegatedPrompt === input);
    const child = graph.child.at(-1);
    if (child && child.outcome === null && peer.active()) {
      childThreadId = child.childThreadId;
      break;
    }
    await delay(50, undefined, { signal });
  }
  requireEvidence(isDigest(spawnDecisionSha256), 'undispatched_spawn_decision_missing');
  const heldDelegation = await readDelegation({ runId, childThreadId, signal });
  requireEvidence(heldDelegation?.source?.run_id === runId && isId(heldDelegation.source.call_id) && peer.active(),
    'undispatched_reservation_not_observed_during_discovery');
  peer.markCancellation({ runId, childThreadId });
  const cancelled = await request('POST', `${path}/cancel`);
  requireEvidence(cancelled.value.cancelled === true, 'undispatched_cancel_not_acknowledged');
  let done;
  for (;;) {
    done = await request('GET', `${path}/events?after=0`);
    const graph = graphSnapshot(done, runId, target.agentId);
    if (graph.terminal.length) break;
    await delay(50, undefined, { signal });
  }
  const transport = await peer.seal();
  const admissions = await request('GET', `${path}/tool-admission-evidence`);
  return { runId, childThreadId, admissionSha256: admitted.sha256, spawnDecisionSha256,
    cancelSha256: cancelled.sha256, transport, heldDelegation, before: before.value, snapshot: done.value, admissions: admissions.value,
    raw: { before: before.bytes.toString('utf8'), owner: done.bytes.toString('utf8'), admissions: admissions.bytes.toString('utf8') } };
}

function graphSnapshot(read, runId, graphNodeId) {
  const snapshot = read.value;
  requireEvidence(snapshot.version === 1 && snapshot.runId === runId && snapshot.after === 0
    && snapshot.gapReason === null && isCursor(snapshot.cursor) && Array.isArray(snapshot.events)
    && snapshot.events.length <= MAX_EVENTS, 'owner_event_snapshot_scope');
  let previousId = 0;
  const child = [];
  const terminal = [];
  let graphUsage;
  for (const { eventId, eventName, data } of snapshot.events) {
    requireEvidence(isCursor(eventId) && eventId > previousId && eventId <= snapshot.cursor, 'owner_event_order');
    previousId = eventId;
    if (eventName.startsWith('agui.subagent.') && data?.lifecycle?.graph) {
      const row = data.lifecycle;
      requireEvidence(data.request_id === runId && row.parent_run_id === runId && row.graph.run_id === runId
        && row.graph.node_id === graphNodeId && isCursor(row.graph.iteration) && isId(row.child_thread_id)
        && typeof row.lifecycle_id === 'string' && isCursor(row.revision), 'owner_graph_child_scope');
      child.push({ eventId, eventName, childThreadId: row.child_thread_id, iteration: row.graph.iteration,
        status: row.status, outcome: row.terminal_outcome, lifecycleId: row.lifecycle_id, revision: row.revision });
    }
    if (TERMINAL.has(eventName)) {
      requireEvidence(data?.request_id === runId, 'owner_terminal_scope');
      terminal.push({ eventId, status: TERMINAL.get(eventName), code: data.code });
    }
    if (eventName === 'agui.state.patch') {
      const usage = data?.patch?.find(item => item.path === '/graph_usage')?.value;
      if (usage) {
        requireEvidence(data.request_id === runId && usage.run_id === runId, 'owner_graph_usage_scope');
        const reservations = (records, ledger) => Object.entries(records).map(([id, row]) => ({
          id, ledger, childThreadId: row.child_thread_id, disposition: row.disposition,
          submittedMessages: row.submitted_messages, grant: grantProjection(row.grant), observed: usageProjection(row.observed),
        }));
        graphUsage = { eventId, cleanupPending: usage.cancellation_cleanup_pending === true, reservations: [
          ...reservations(usage.held_remote_reservations, 'held'),
          ...reservations(usage.released_remote_reservations, 'released'),
        ] };
      }
    }
  }
  return { cursor: snapshot.cursor, sha256: read.sha256, history: eventProof(snapshot.events), child, terminal, graphUsage };
}

// The invocation-owned adapter reads a cumulative journal from real host and
// peer observations. Each row links to retained raw evidence by witnessSha256.
// The observer records the owner cancellation request before the host can
// acknowledge it. The closed journal rejects sends throughout that interval
// and afterward, so it needs no inferred timestamp for the internal cut.
// sealedThroughCursor is the owner terminal cursor through which capture was
// kept open. Sealing capture says nothing about the remote work's disposition.
function journalProjection(journal, { attemptId, runId }) {
  requireEvidence(journal?.attemptId === attemptId && journal.runId === runId && isId(journal.childThreadId)
    && Array.isArray(journal.entries) && journal.entries.length <= MAX_JOURNAL_ROWS
    && (journal.sealedThroughCursor === null || isCursor(journal.sealedThroughCursor)), 'independent_journal_scope');
  const entries = journal.entries.map((row, index) => {
    requireEvidence(row.sequence === index + 1 && JOURNAL_KINDS.has(row.kind) && isDigest(row.witnessSha256)
      && isId(row.childThreadId) && (row.kind === 'child_send' || row.childThreadId === journal.childThreadId),
    'independent_journal_order_or_identity');
    const taskScoped = row.kind !== 'child_send' && row.kind !== 'cancel_request';
    requireEvidence(taskScoped ? isId(row.remoteTaskId) : row.remoteTaskId == null, 'independent_task_identity');
    return { sequence: row.sequence, kind: row.kind, childThreadId: row.childThreadId,
      remoteTaskId: row.remoteTaskId ?? null, witnessSha256: row.witnessSha256 };
  });
  const reservation = journal.reservation;
  requireEvidence(isId(reservation?.id) && reservation.childThreadId === journal.childThreadId
    && isDigest(reservation.grantWitnessSha256) && isDigest(reservation.accountingWitnessSha256), 'independent_reservation_missing');
  return { attemptId, runId, childThreadId: journal.childThreadId, sealedThroughCursor: journal.sealedThroughCursor, entries,
    pendingOwnerCursor: journal.pendingOwnerCursor ?? null,
    pendingOwnerHistorySha256: journal.pendingOwnerHistorySha256 ?? null,
    reservation: { id: reservation.id, childThreadId: reservation.childThreadId, grantWitnessSha256: reservation.grantWitnessSha256,
      accountingWitnessSha256: reservation.accountingWitnessSha256,
      grant: grantProjection(reservation.grant), observed: usageProjection(reservation.observed) } };
}

function activeChild(snapshot, journal) {
  if (snapshot.terminal.length || journal.sealedThroughCursor !== null
    || journal.entries.some(row => !['child_send', 'child_active'].includes(row.kind))) {
    throw new ObservationError('child_not_held_at_cancel');
  }
  const sends = journal.entries.filter(row => row.kind === 'child_send');
  const active = journal.entries.filter(row => row.kind === 'child_active');
  const latest = snapshot.child.at(-1);
  if (!latest || !active.length) return undefined;
  requireEvidence(sends.length === 1 && active.length === 1 && sends[0].sequence < active[0].sequence
    && sends[0].childThreadId === journal.childThreadId && latest.childThreadId === journal.childThreadId
    && latest.status === 'running' && latest.outcome === null
    && snapshot.child.every(row => row.childThreadId === latest.childThreadId && row.iteration === latest.iteration),
  'active_child_identity');
  return active[0];
}

/** Compare captured evidence. The B4 control may challenge copies of these observations. */
function assertGraphCancellationEvidence(evidence, expectedDisposition) {
  requireEvidence(['confirmed', 'unresolved'].includes(expectedDisposition), 'expected_disposition');
  const { attemptId, runId, agentRevision, activeRun, before, after, run, cancellation,
    independentBefore, independentAfter } = evidence;
  const scope = { attemptId, runId };
  const first = journalProjection(independentBefore, scope);
  const last = journalProjection(independentAfter, scope);
  const active = activeChild(before, first);
  requireEvidence(activeRun?.status === 'running' && activeRun.agentRevision === agentRevision
    && run.agentRevision === agentRevision, 'owner_root_revision');
  requireEvidence(active && first.childThreadId === last.childThreadId && after.cursor > before.cursor
    && last.sealedThroughCursor === after.cursor
    && first.reservation.id === last.reservation.id && first.reservation.grantWitnessSha256 === last.reservation.grantWitnessSha256
    && first.reservation.accountingWitnessSha256 === last.reservation.accountingWitnessSha256
    && isDeepStrictEqual(first.reservation.grant, last.reservation.grant)
    && cumulativeUsagePreserved(first.reservation.observed, last.reservation.observed)
    && isDeepStrictEqual(last.entries.slice(0, first.entries.length), first.entries), 'independent_journal_join');
  requireEvidence(cancellation?.cancelled === true, 'owner_cancel_unacknowledged');

  const one = kind => {
    const matches = last.entries.filter(row => row.kind === kind);
    requireEvidence(matches.length <= 1, 'duplicate_independent_transition');
    return matches[0];
  };
  const cut = one('cancel_request');
  requireEvidence(cut && cut.sequence > active.sequence, 'independent_cancel_cut_missing');
  requireEvidence(!last.entries.some(row => row.kind === 'child_send' && row.sequence > cut.sequence), 'child_send_after_cancel');
  requireEvidence(last.entries.filter(row => row.kind === 'child_send').length === 1, 'unexpected_child_send');
  const peerCancel = one('peer_cancel');
  const pending = one('cleanup_pending');
  const peerTerminal = one('peer_cancelled');
  const peerDrain = one('peer_drained');
  const unavailable = last.entries.filter(row => row.kind === 'peer_terminal_unavailable');
  requireEvidence(unavailable.length <= 4 && [peerCancel, pending, peerTerminal, peerDrain, ...unavailable].filter(Boolean).every(row =>
    row.sequence > cut.sequence && row.remoteTaskId === active.remoteTaskId), 'independent_cancel_task_join');

  const [terminal] = after.terminal;
  const children = after.child.filter(row => row.outcome !== null);
  const [terminalChild] = children;
  const [reservation] = after.graphUsage?.reservations ?? [];
  requireEvidence(after.terminal.length === 1 && terminal.eventId === after.cursor && terminal.status === run.status
    && children.length === 1 && terminalChild.eventName === 'agui.subagent.error'
    && terminalChild.eventId > before.cursor && terminalChild.eventId < after.graphUsage?.eventId
    && after.graphUsage.eventId < terminal.eventId && !after.graphUsage.cleanupPending && after.graphUsage.reservations.length === 1
    && reservation?.submittedMessages === 1 && reservation.childThreadId === first.childThreadId
    && reservation.id === last.reservation.id && isDeepStrictEqual(reservation.grant, last.reservation.grant)
    && isDeepStrictEqual(reservation.observed, last.reservation.observed)
    && after.child.every(row => row.childThreadId === first.childThreadId && row.iteration === before.child.at(-1).iteration)
    && isDeepStrictEqual(after.child.filter(row => row.eventId <= before.cursor), before.child), 'owner_settlement_join');
  if (expectedDisposition === 'confirmed') {
    requireEvidence(peerCancel && pending && peerTerminal && peerDrain && unavailable.length === 0
      && peerCancel.sequence < pending.sequence && pending.sequence < peerDrain.sequence && peerDrain.sequence < peerTerminal.sequence
      && isCursor(last.pendingOwnerCursor) && last.pendingOwnerCursor > before.cursor && last.pendingOwnerCursor < terminal.eventId
      && last.pendingOwnerHistorySha256 === sha256(JSON.stringify(after.history.filter(event => event.eventId <= last.pendingOwnerCursor)))
      && terminal.status === 'cancelled' && terminalChild.status === 'cancelled' && terminalChild.outcome === 'cancelled'
      && reservation.ledger === 'released' && reservation.disposition === 'confirmed_terminal'
      && reservation.observed !== null, 'confirmed_cleanup_missing');
  } else {
    requireEvidence(unavailable.length > 0 && !peerTerminal && !peerDrain && peerCancel
      && unavailable.every(row => peerCancel.sequence < row.sequence)
      && terminal.status === 'error' && terminal.code === 'thread_cleanup_unconfirmed'
      && terminalChild.status === 'failed' && terminalChild.outcome === 'failed'
      && reservation.ledger === 'held' && reservation.disposition === 'unresolved', 'unresolved_cleanup_not_retained');
  }
}

export function compareRemoteGraph05({ confirmed, unresolved, mode }) {
  const confirmedCapture = verifiedCaptures.get(confirmed);
  const unresolvedCapture = verifiedCaptures.get(unresolved);
  requireEvidence(confirmedCapture && unresolvedCapture, 'remote_graph_capture_not_verified');
  return compareObservedRemoteGraph05(confirmedCapture, unresolvedCapture, mode);
}

function compareObservedRemoteGraph05(confirmedCapture, unresolvedCapture, mode) {
  requireEvidence(confirmedCapture.runId !== unresolvedCapture.runId, 'remote_graph_cancellation_runs_must_be_distinct');
  assertGraphCancellationEvidence(confirmedCapture, 'confirmed');
  assertGraphCancellationEvidence(unresolvedCapture, 'unresolved');
  const cases = { confirmed: confirmedCapture.runId, unresolved: unresolvedCapture.runId };
  if (mode === 'case') return { cases };
  requireEvidence(mode === 'control', 'remote_graph_cancellation_mode');
  const lateSend = structuredClone(confirmedCapture);
  const firstSend = lateSend.independentAfter.entries.find(row => row.kind === 'child_send');
  lateSend.independentAfter.entries.push({ ...firstSend, sequence: lateSend.independentAfter.entries.length + 1 });
  const relabelled = structuredClone(unresolvedCapture);
  Object.assign(relabelled.after.graphUsage.reservations[0], { ledger: 'released', disposition: 'confirmed_terminal' });
  const challenged = [[lateSend, 'confirmed', 'child_send_after_cancel'], [relabelled, 'unresolved', 'unresolved_cleanup_not_retained']];
  const rejections = challenged.map(([evidence, disposition, expected]) => {
    try {
      assertGraphCancellationEvidence(evidence, disposition);
    } catch (error) {
      requireEvidence(error?.code === expected, 'remote_graph_control_wrong_rejection');
      return expected;
    }
    throw new ObservationError('remote_graph_control_was_accepted');
  });
  return { cases, rejections };
}

async function reconcileRemoteJournal({ venue, attemptId, evidence, signal }) {
  const { runId, independentAfter } = evidence;
  const directory = graphObserverScope({ venue, attemptId, runId });
  const raw = await readGraphRecord(join(directory, 'cancellation.json'), signal);
  const ownerTerminal = await readGraphRecord(join(directory, 'owner-cancellation-terminal.json'), signal);
  requireEvidence(raw, 'graph05_sealed_case_journal_missing');
  requireEvidence(ownerTerminal && sha256(ownerTerminal) === evidence.after.sha256
    && isDeepStrictEqual(graphSnapshot({ value: JSON.parse(ownerTerminal.toString('utf8')), sha256: sha256(ownerTerminal) },
      runId, evidence.graphNodeId), evidence.after), 'graph05_sealed_owner_history_changed');
  const journal = journalProjection(JSON.parse(raw.toString('utf8')), { attemptId, runId });
  const expected = journalProjection(independentAfter, { attemptId, runId });
  const readers = graphJournalReaders({ venue, attemptId });
  const scoped = { attemptId, runId, signal };
  const digests = [journal.reservation.accountingWitnessSha256, journal.reservation.grantWitnessSha256,
    ...journal.entries.map(row => row.witnessSha256)];
  const witnesses = new Map();
  for (const digest of new Set(digests)) {
    const bytes = await readers.readWitness({ ...scoped, witnessSha256: digest });
    requireEvidence(sha256(bytes) === digest, 'graph05_sealed_case_witness_changed');
    witnesses.set(digest, witnessedRecord(bytes, scoped));
  }
  const sent = witnesses.get(journal.reservation.grantWitnessSha256);
  const contract = sent.capture.request.params.metadata['uar.delegation_contract'];
  const target = { agentId: 'fixture-cancel-child', targetInstanceId: contract.target_instance_id };
  const claims = checkWitnessClaims(journal, witnesses, target);
  requireEvidence(isDeepStrictEqual({ ...journal, ...claims }, expected), 'graph05_sealed_case_journal_changed');
  return { sha256: sha256(raw), journal, witnesses, ownerSnapshot: JSON.parse(ownerTerminal.toString('utf8')) };
}

async function checkSettlement({ venue, attemptId, unresolved, captured, signal }) {
  const { runId, after, independentAfter, fixtureSettlement } = unresolved;
  requireEvidence(fixtureSettlement?.cursor === after.cursor && isDigest(fixtureSettlement.receiptSha256)
    && isDigest(fixtureSettlement.sealedCaseSha256), 'fixture_settlement_receipt_missing');
  const directory = graphObserverScope({ venue, attemptId, runId });
  const rawSettlement = await readGraphRecord(join(directory, 'fixture-settlement.json'), signal);
  requireEvidence(rawSettlement && captured.sha256 === fixtureSettlement.sealedCaseSha256
    && sha256(rawSettlement) === fixtureSettlement.receiptSha256, 'fixture_settlement_changed_case_bytes');
  const expectedCase = journalProjection(independentAfter, { attemptId, runId });
  const record = JSON.parse(rawSettlement.toString('utf8'));
  const active = expectedCase.entries.find(row => row.kind === 'child_active');
  requireEvidence(record?.schema === 'uar.b4.graph-cancel-fixture-settlement/v1' && record.attemptId === attemptId
    && record.runId === runId && record.cursor === after.cursor && record.childThreadId === expectedCase.childThreadId
    && record.sealedCaseSha256 === fixtureSettlement.sealedCaseSha256 && record.sealedOwnerSha256 === after.sha256
    && record.remoteTaskId === active?.remoteTaskId
    && record.remoteTaskId === fixtureSettlement.remoteTaskId && isId(record.resourceId)
    && Number.isSafeInteger(record.sourceShutdownPid) && record.sourceShutdownPid > 0
    && isRpc(record.lookup?.request, 'GetTask') && record.lookup.request.params?.id === record.remoteTaskId
    && record.lookup.request.id === fixtureSettlement.lookupId, 'fixture_settlement_outside_case');
  const started = captured.witnesses.get(active.witnessSha256);
  const accounting = captured.witnesses.get(expectedCase.reservation.accountingWitnessSha256);
  const sent = captured.witnesses.get(expectedCase.reservation.grantWitnessSha256);
  requireEvidence(started.capture.activeResourceIds.includes(record.resourceId)
    && started.capture.response?.result?.task?.contextId === record.lookup.response?.result?.contextId,
  'fixture_settlement_changed_owned_task');
  const target = sent.capture.request.params.metadata['uar.delegation_contract'].target_instance_id;
  const task = peerTask(record.lookup.request, record.lookup.response, record.lookup.httpStatus,
    record.childThreadId, record.remoteTaskId, target, accounting.capture.delegation.contract_digest);
  requireEvidence(task.status.state === 'TASK_STATE_CANCELED' && task.metadata['uar.cleanup_closed'] === true
    && usageProjection(task.metadata['uar.usage']) !== null, 'fixture_settlement_lacks_terminal_receipt');
  return fixtureSettlement.receiptSha256;
}

export async function checkGraphCancellationVenues(venues, fixture, mode) {
  requireEvidence(Array.isArray(venues) && isDeepStrictEqual(venues.map(row => row.venue), ['macos', 'linux']), 'graph05_venue_order');
  requireEvidence(new Set(venues.flatMap(({ local, confirmed, unresolved }) => [local?.runId, confirmed?.runId, unresolved?.runId])).size === 6,
    'graph05_runs_reused_across_venues');
  const results = [];
  for (const { venue, candidateArtifactSha256, identityArtifactSha256, databaseArtifactSha256, local, confirmed, unresolved } of venues) {
    requireEvidence([local.runId, confirmed.runId, unresolved.runId].every(isId)
      && isDigest(candidateArtifactSha256) && isDigest(identityArtifactSha256)
      && (venue === 'linux' ? isDigest(databaseArtifactSha256) : databaseArtifactSha256 === null)
      && confirmed.attemptId === fixture.attemptId && unresolved.attemptId === fixture.attemptId,
    'graph05_case_scope_changed');
    requireEvidence(local.after?.terminal?.length === 1 && local.after.terminal[0].status === 'cancelled'
      && local.provider?.closedAfterCancel === true && local.provider.childCalls === 1 && local.provider.routerCalls === 1,
    'graph05_local_case_missing');
    const comparison = compareObservedRemoteGraph05(confirmed, unresolved, mode);
    const capture = { venue, attemptId: fixture.attemptId, signal: AbortSignal.timeout(20_000) };
    await reconcileRemoteJournal({ ...capture, evidence: confirmed });
    const captured = await reconcileRemoteJournal({ ...capture, evidence: unresolved });
    const settlementSha256 = await checkSettlement({ ...capture, unresolved, captured });
    results.push({ venue, localRunId: local.runId, settlementSha256, ...comparison });
  }
  return results;
}

export async function readAmbiguousGraphAccounting({ venue, attemptId, evidence, signal }) {
  assertGraphCancellationEvidence(evidence, 'unresolved');
  const captured = await reconcileRemoteJournal({ venue, attemptId, evidence, signal });
  const settlementSha256 = await checkSettlement({ venue, attemptId, unresolved: evidence, captured, signal });
  const { journal, witnesses } = captured;
  const sent = witnesses.get(journal.reservation.grantWitnessSha256);
  const contract = sent.capture.request.params.metadata['uar.delegation_contract'];
  const closes = journal.entries.filter(row => row.kind === 'peer_terminal_unavailable');
  requireEvidence(closes.length > 0 && isDeepStrictEqual(contract.usage_grant, journal.reservation.grant),
    'ambiguous_graph_accounting_grant_changed');
  return { runId: evidence.runId, childThreadId: journal.childThreadId, reservationId: journal.reservation.id,
    grant: contract.usage_grant, snapshot: captured.ownerSnapshot, settlementSha256,
    admissions: JSON.parse(evidence.accountingAdmissions), peerRequestId: sent.capture.request.id,
    peerUnavailableRequestIds: closes.map(row => witnesses.get(row.witnessSha256).capture.request.id),
    remoteUsage: journal.reservation.observed };
}

/** Invoke only in the admitted isolated venue with its actual host/peer adapter. */
export async function observeGraphCancellation(selection, readers = graphJournalReaders(selection), supervisor) {
  const { readLifecycle, readWitness } = readers;
  const { baseUrl, workspaceId, sessionId, attemptId, agentRevision, graphNodeId, target, observationTimeoutMs } = selection;
  requireEvidence([workspaceId, sessionId, attemptId, graphNodeId].every(isId)
    && typeof agentRevision === 'string' && /^sha256:[a-f0-9]{64}$/.test(agentRevision)
    && isId(target?.agentId) && isId(target.targetInstanceId)
    && Number.isSafeInteger(observationTimeoutMs) && observationTimeoutMs > 0 && observationTimeoutMs <= 300_000
    && typeof readLifecycle === 'function' && typeof readWitness === 'function', 'owned_invocation_scope');
  const timeout = AbortSignal.timeout(observationTimeoutMs);
  const signal = selection.signal ? AbortSignal.any([selection.signal, timeout]) : timeout;
  const request = ownerClient(baseUrl, workspaceId, signal);
  const input = `GRAPH-05 held child ${attemptId}`;
  const requestBody = JSON.stringify({ agent_id: AGENT, session_id: sessionId, input });
  const evidence = { attemptId, workspaceId, sessionId, agentRevision, graphNodeId, requestSha256: sha256(requestBody) };
  let stage = 'admission';
  try {
    const admitted = await request('POST', '/api/uar/runs', requestBody);
    const runId = admitted.value.run_id;
    requireEvidence(isId(runId), 'owner_admission_run_missing');
    const path = `/api/uar/runs/${encodeURIComponent(runId)}`;
    evidence.runId = runId;
    evidence.admissionSha256 = admitted.sha256;
    requireEvidence(admitted.value.stream_url === `${path}/stream`, 'owner_admission_stream_scope');
    const readSnapshot = () => request('GET', `${path}/events?after=0`);
    const snapshot = async () => graphSnapshot(await readSnapshot(), runId, graphNodeId);
    const readRun = async () => {
      const { value, sha256 } = await request('GET', path);
      requireEvidence(value.run_id === runId && value.agent_id === AGENT && value.conversation_id === sessionId,
        'owner_run_scope');
      return { status: value.status, agentRevision: value.agent_revision, sha256 };
    };
    const verifiedWitnesses = new Map();
    const observeJournal = async terminalCursor => {
      const raw = await readLifecycle({ attemptId, runId, signal, terminalCursor });
      if (raw == null) return null;
      const journal = journalProjection(raw, { attemptId, runId });
      const digests = [journal.reservation.grantWitnessSha256, journal.reservation.accountingWitnessSha256,
        ...journal.entries.map(row => row.witnessSha256)];
      for (const digest of new Set(digests)) {
        if (verifiedWitnesses.has(digest)) continue;
        signal.throwIfAborted();
        const bytes = await readWitness({ attemptId, runId, witnessSha256: digest, signal });
        requireEvidence(bytes instanceof Uint8Array && bytes.length > 0 && bytes.length <= MAX_BYTES
          && sha256(bytes) === digest, 'independent_witness_bytes_mismatch');
        verifiedWitnesses.set(digest, witnessedRecord(bytes, { attemptId, runId }));
      }
      return { ...journal, ...checkWitnessClaims(journal, verifiedWitnesses, target) };
    };
    const independent = async terminalCursor => {
      signal.throwIfAborted();
      let onAbort;
      const expired = new Promise((_, reject) => {
        onAbort = () => reject(signal.reason);
        signal.addEventListener('abort', onAbort, { once: true });
      });
      try {
        const journal = await Promise.race([observeJournal(terminalCursor), expired]);
        signal.throwIfAborted();
        return journal;
      } finally {
        signal.removeEventListener('abort', onAbort);
      }
    };

    stage = 'held_child';
    for (;;) {
      const before = await snapshot();
      requireEvidence(before.terminal.length === 0, 'root_terminated_before_cancel');
      if (supervisor && !evidence.spawnDecisionSha256) {
        evidence.spawnDecisionSha256 = await resolveOwnedSpawnApproval(request, path, runId,
          args => args?.endpoint === target.endpoint && args.delegatedPrompt === input);
      }
      if (before.child.at(-1)?.status === 'running') {
        const activeRun = await readRun();
        const journal = await independent(null);
        if (journal && activeChild(before, journal)) {
          requireEvidence(activeRun.status === 'running' && activeRun.agentRevision === agentRevision
            && (!supervisor || isDigest(evidence.spawnDecisionSha256)), 'active_root_scope');
          evidence.activeRun = activeRun;
          evidence.before = before;
          evidence.independentBefore = journal;
          break;
        }
      }
      await delay(50, undefined, { signal });
    }

    stage = 'cancel_request';
    if (supervisor) await supervisor.recordOwnerCancellation({ runId, path: `${path}/cancel`, signal });
    const acknowledgement = await request('POST', `${path}/cancel`);
    requireEvidence(typeof acknowledgement.value.cancelled === 'boolean', 'owner_cancel_acknowledgement_shape');
    evidence.cancellation = { cancelled: acknowledgement.value.cancelled, sha256: acknowledgement.sha256 };

    stage = 'terminal_and_journal';
    for (;;) {
      const observed = await readSnapshot();
      const after = graphSnapshot(observed, runId, graphNodeId);
      if (after.terminal.length) {
        const run = await readRun();
        evidence.after = after;
        evidence.run = run;
        if (selection.scenarioId === 'GRAPH-04') {
          const admissions = await request('GET', `${path}/tool-admission-evidence`);
          evidence.accountingAdmissions = admissions.bytes.toString('utf8');
        }
        requireEvidence(run.agentRevision === agentRevision, 'terminal_root_revision');
        if (supervisor) await supervisor.sealCancellation({ runId, snapshot: observed.value, ownerBytes: observed.bytes, signal });
        const journal = await independent(after.cursor);
        if (journal?.sealedThroughCursor === after.cursor) {
          evidence.independentAfter = journal;
          verifiedCaptures.set(evidence, structuredClone(evidence));
          return evidence;
        }
      }
      await delay(50, undefined, { signal });
    }
  } catch (error) {
    const failure = error instanceof ObservationError ? error
      : new ObservationError(signal.aborted ? 'observation_deadline' : 'observation_unavailable');
    failure.stage = stage;
    failure.evidence = evidence;
    throw failure;
  }
}

/** The venue owns source startup and the secret-free durable accounting view.
 * The same peer observes cancellation and supplies the journal in this run.
 */
export async function runRemoteGraphCancellationCase({ selection, disposition, startOwnedSource, readDelegation, signal }) {
  let source;
  const peer = await startGraphCancellationPeer({ selection, disposition, readDelegation, signal,
    readOwnerSnapshot: async ({ runId, signal: readSignal }) => {
      requireEvidence(source && isId(runId), 'remote_owner_snapshot_not_bound');
      const request = ownerClient(source.baseUrl, selection.workspaceId, readSignal);
      return (await request('GET', `/api/uar/runs/${runId}/events?after=0`)).value;
    },
  });
  let observationFailure;
  let evidence;
  try {
    source = await startOwnedSource({ endpoint: peer.endpoint, target: selection.target, signal });
    requireEvidence(typeof source?.stop === 'function', 'remote_source_stop_not_bound');
    const owned = { ...selection, target: { ...selection.target, endpoint: peer.endpoint }, baseUrl: source.baseUrl,
      agentRevision: source.agentRevision, signal };
    evidence = await observeGraphCancellation(owned, graphJournalReaders(owned), peer);
    assertGraphCancellationEvidence(evidence, disposition);
    if (disposition === 'unresolved') {
      await peer.prepareFixtureSettlement({ runId: evidence.runId, cursor: evidence.after.cursor });
    }
  } catch (error) {
    observationFailure = error;
    throw error;
  } finally {
    const onUarShutdown = evidence && !observationFailure && disposition === 'unresolved' ? peer.observeSourceShutdown : undefined;
    const [sourceStop] = await Promise.allSettled([source?.stop({ onUarShutdown })]);
    const clean = result => result.status === 'fulfilled' && !result.value?.length;
    let fixtureFailure;
    if (clean(sourceStop) && evidence && !observationFailure && disposition === 'unresolved') {
      try {
        evidence.fixtureSettlement = await peer.finishFixtureSettlement({ runId: evidence.runId, cursor: evidence.after.cursor });
      } catch (error) {
        fixtureFailure = error;
      }
    }
    const [peerStop] = await Promise.allSettled([peer.close()]);
    if (![sourceStop, peerStop].every(clean) || fixtureFailure) {
      const failure = new ObservationError('remote_cancel_fixture_settlement_unconfirmed');
      failure.evidence = evidence;
      const causes = [observationFailure, fixtureFailure, sourceStop.reason, peerStop.reason].filter(Boolean);
      if (causes.length) throw new AggregateError([...causes, failure], failure.message);
      throw failure;
    }
  }
  return evidence;
}

export async function observeLocalGraphCancellation({ baseUrl, workspaceId, sessionId, input, heldChild, signal }) {
  requireEvidence([workspaceId, sessionId].every(isId) && typeof input === 'string' && input.length <= 4096,
    'local_cancel_scope_invalid');
  const request = ownerClient(baseUrl, workspaceId, signal);
  const { value: admitted, sha256: admissionSha256 } = await request('POST', '/api/uar/runs', JSON.stringify({
    agent_id: AGENT, session_id: sessionId, input,
  }));
  const runId = admitted.run_id;
  requireEvidence(isId(runId) && admitted.stream_url === `/api/uar/runs/${runId}/stream`, 'local_cancel_admission_invalid');
  const path = `/api/uar/runs/${runId}`;
  const snapshot = async () => graphSnapshot(await request('GET', `${path}/events?after=0`), runId, 'selected-agent');
  const readRun = async () => {
    const { value, sha256 } = await request('GET', path);
    requireEvidence(value.run_id === runId && value.agent_id === AGENT && value.conversation_id === sessionId
      && /^sha256:[a-f0-9]{64}$/.test(value.agent_revision), 'local_cancel_owner_scope');
    return { status: value.status, revision: value.agent_revision, sha256 };
  };
  let before;
  let spawnDecisionSha256;
  for (;;) {
    before = await snapshot();
    requireEvidence(before.terminal.length === 0, 'local_graph_terminated_without_cancel');
    if (before.child.at(-1)?.status === 'running' && heldChild.active()) break;
    if (!spawnDecisionSha256) spawnDecisionSha256 = await resolveOwnedSpawnApproval(request, path, runId,
      args => args?.artifact_id === 'general-purpose' && args.delegated_prompt === input);
    await delay(50, undefined, { signal });
  }
  const activeRun = await readRun();
  requireEvidence(activeRun.status === 'running' && isDigest(spawnDecisionSha256), 'local_graph_was_not_active');
  const providerRequestId = heldChild.markCancellation();
  const acknowledgment = await request('POST', `${path}/cancel`);
  requireEvidence(acknowledgment.value.cancelled === true, 'local_graph_cancel_unacknowledged');
  let after;
  for (;;) {
    after = await snapshot();
    if (after.terminal.length) {
      requireEvidence(!heldChild.active(), 'local_graph_terminal_preceded_provider_closure');
      break;
    }
    await delay(50, undefined, { signal });
  }
  const finalRun = await readRun();
  const active = before.child.at(-1);
  const [terminal] = after.terminal;
  const settled = after.child.filter(row => row.outcome !== null);
  requireEvidence(after.terminal.length === 1 && terminal.status === 'cancelled' && terminal.eventId === after.cursor
    && finalRun.status === 'cancelled' && finalRun.revision === activeRun.revision && settled.length === 1
    && settled[0].status === 'cancelled' && settled[0].outcome === 'cancelled' && settled[0].eventId > before.cursor
    && settled[0].eventId < terminal.eventId && after.graphUsage?.cleanupPending === false && after.graphUsage.reservations.length === 0
    && after.child.every(row => row.childThreadId === active.childThreadId && row.iteration === active.iteration)
    && isDeepStrictEqual(after.history.filter(row => row.eventId <= before.cursor), before.history),
  'local_graph_child_settlement_missing');
  const provider = await heldChild.settled({ requestId: providerRequestId, signal });
  return { runId, admissionSha256, spawnDecisionSha256, activeRun, before, cancellationSha256: acknowledgment.sha256, after, finalRun, provider };
}
