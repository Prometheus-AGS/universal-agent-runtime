import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { setTimeout as delay } from 'node:timers/promises';
import { openGraphCancellationJournal } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const id = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const MAX_REQUEST = 256 * 1024;
const terminalNames = new Set(['agui.cancelled', 'agui.done', 'agui.error']);
const zeroUsage = { total_tokens: 0, model_requests: 0, tool_calls: 0, cost_usd: 0 };

async function readRpc(request) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    assert.ok(size <= MAX_REQUEST, 'Graph peer request is too large');
    chunks.push(chunk);
  }
  const rpc = JSON.parse(Buffer.concat(chunks).toString('utf8'));
  assert.ok(rpc?.jsonrpc === '2.0' && typeof rpc.id === 'string' && id.test(rpc.id) && rpc.params,
    'Invalid graph peer RPC');
  return rpc;
}

function json(response, value) {
  response.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
  response.end(JSON.stringify(value));
}

function envelope(request, result) {
  return { jsonrpc: '2.0', id: request.id, result };
}

function cancelledTask(task) {
  return { ...task, status: { state: 'TASK_STATE_CANCELED' },
    metadata: { ...task.metadata, 'uar.cleanup_closed': true, 'uar.usage': zeroUsage } };
}

async function writeSettledLookup(response, reply) {
  const finished = new Promise(resolve => response.once('close', () => resolve(response.writableFinished)));
  json(response, reply);
  assert.ok(await finished, 'Shutdown reconciliation did not finish its response');
}

function heldWork(signal) {
  const resourceId = `work-${randomUUID()}`;
  const controller = new AbortController();
  const lifetime = AbortSignal.any([signal, controller.signal]);
  let active = true;
  const settled = delay(120_000, undefined, { signal: lifetime }).catch(error => {
    if (error.name !== 'AbortError') throw error;
  }).finally(() => { active = false; });
  return { resourceId, active: () => active, async close() { controller.abort(); await settled; } };
}

// The first v1 discovery admits the exact peer. A second discovery remains
// open after the host reserves the child and before SendMessage can start.
export async function startGraphUndispatchedPeer({ target, signal }) {
  assert.ok(id.test(target?.agentId ?? '') && id.test(target?.targetInstanceId ?? ''), 'Unbound graph accounting peer');
  signal.throwIfAborted();
  const route = `/a2a/v1/agents/${target.agentId}`;
  const discovery = '/.well-known/agent-card.json';
  let endpoint;
  let held;
  let failure;
  const events = [];
  const record = (kind, detail = {}) => events.push({ kind, order: events.length + 1, ...detail });
  const server = createServer({ requestTimeout: 15_000, headersTimeout: 5_000 }, (request, response) => {
    if (request.method !== 'GET' || request.url !== discovery || events.length > 2 || held) {
      failure ??= new Error('Unexpected request reached the undispatched graph peer');
      record('unexpected_request', { method: request.method });
      response.writeHead(409).end();
      return;
    }
    if (events.length === 0) {
      record('discovery_served');
      json(response, { capabilities: { streaming: true },
        supportedInterfaces: [{ url: endpoint, protocolVersion: '1.0', protocolBinding: 'JSONRPC' }] });
      return;
    }
    held = response;
    record('discovery_held');
    response.once('close', () => record('discovery_closed', { responseWritten: response.writableFinished }));
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  endpoint = `http://127.0.0.1:${server.address().port}${route}`;
  return {
    endpoint,
    active() {
      if (failure) throw failure;
      return Boolean(held && !held.destroyed && !held.writableFinished);
    },
    markCancellation({ runId, childThreadId }) {
      assert.ok(this.active() && id.test(runId) && id.test(childThreadId) && events.length === 2,
        'The owner must cancel during the separately observed discovery hold');
      record('owner_cancel', { runId, childThreadId });
    },
    async seal() {
      while (events.length < 4 && !failure) await delay(50, undefined, { signal });
      if (failure) throw failure;
      assert.deepEqual(events.map(row => row.kind), ['discovery_served', 'discovery_held', 'owner_cancel', 'discovery_closed']);
      assert.equal(events[3].responseWritten, false, 'The peer supplied a second admission response before cancellation');
      return structuredClone(events);
    },
    async close() {
      const drained = new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
      server.closeAllConnections();
      await drained;
      if (failure) throw failure;
    },
  };
}

/** A one-task, loopback external collaborator for the held-child cases. Its
 * host supplies the typed accounting link and independent owner snapshots.
 */
export async function startGraphCancellationPeer({ selection, disposition, readDelegation, readOwnerSnapshot, signal }) {
  const { venue, attemptId, target } = selection;
  assert.ok(['confirmed', 'unresolved'].includes(disposition) && id.test(target?.agentId ?? '')
    && id.test(target?.targetInstanceId ?? '') && typeof readDelegation === 'function' && typeof readOwnerSnapshot === 'function',
  'Graph cancellation peer lacks its admitted host inputs');
  signal.throwIfAborted();
  const route = `/a2a/v1/agents/${target.agentId}`;
  let endpoint;
  let state;
  let error;
  let rpcCount = 0;
  const requests = new Set();

  function requireScope(runId) {
    if (error) throw error;
    assert.ok(state?.runId === runId && state?.journal, 'Graph peer has no journal for this owner run');
    return state;
  }

  function record(kind, source, capture) {
    return state.journal.record({ kind, source, capture,
      remoteTaskId: kind === 'cancel_request' ? undefined : state.task.id });
  }

  async function send(rpc, response) {
    const contract = rpc.params.metadata?.['uar.delegation_contract'];
    assert.ok(contract?.version === 2 && contract.target_agent_id === target.agentId
      && contract.target_instance_id === target.targetInstanceId && id.test(contract.root_run_id ?? '')
      && id.test(contract.child_thread_id ?? ''), 'Graph peer dispatch changed contract scope');
    assert.ok(!state, 'Graph peer observed an additional SendMessage');
    const runId = contract.root_run_id;
    state = { runId, contract, work: heldWork(signal) };
    const delegation = await readDelegation({ runId, childThreadId: contract.child_thread_id, signal });
    state.journal = await openGraphCancellationJournal({ venue, attemptId, runId, firstSend: rpc, delegation });
    assert.ok(state.work.active(), 'Peer received no live work to hold');
    const task = {
      id: randomUUID(), contextId: randomUUID(), status: { state: 'TASK_STATE_WORKING' },
      metadata: { 'uar.delegation_ack': { version: 2, target_instance_id: target.targetInstanceId,
        child_thread_id: contract.child_thread_id, contract_digest: delegation.contract_digest, remote_thread_id: randomUUID() } },
    };
    state.task = task;
    const reply = envelope(rpc, { task });
    json(response, reply);
    await record('child_active', 'peer-exchange', {
      request: rpc, response: reply, httpStatus: 200, activeResourceIds: [state.work.resourceId],
    });
  }

  async function awaitPending() {
    const deadline = AbortSignal.any([signal, AbortSignal.timeout(15_000)]);
    for (;;) {
      const ownerSnapshot = await readOwnerSnapshot({ runId: state.runId, signal: deadline });
      assert.ok(ownerSnapshot?.runId === state.runId && ownerSnapshot?.gapReason === null
        && Array.isArray(ownerSnapshot.events) && !ownerSnapshot.events.some(event => terminalNames.has(event.eventName)),
      'Owner graph settled before the peer drained');
      if (ownerSnapshot.events.some(({ eventName, data }) => eventName === 'agui.state.patch'
        && data?.request_id === state.runId && data.patch?.some(patch => patch.path === '/graph_usage'
          && patch.value?.cancellation_cleanup_pending === true))) {
        assert.ok(state.work.active(), 'Peer work was not held at the owner pending observation');
        await record('cleanup_pending', 'resource-supervisor', { ownerSnapshot,
          taskId: state.task.id, activeResourceIds: [state.work.resourceId] });
        return;
      }
      await delay(50, undefined, { signal: deadline });
    }
  }

  async function cancel(rpc, response) {
    assert.ok(state.ownerCancel && !state.cancelRequest, 'Graph peer cancel did not follow the one owner request');
    state.cancelRequest = rpc.id;
    await record('peer_cancel', 'peer-ingress', { request: rpc });
    if (disposition === 'unresolved') {
      state.lostCancel = { requestId: rpc.id, response: null, transport: 'closed-without-receipt' };
      response.destroy();
      return;
    }
    await awaitPending();
    await state.work.close();
    assert.ok(!state.work.active(), 'Graph peer resource did not settle');
    await record('peer_drained', 'resource-supervisor', { taskId: state.task.id, activeResourceIds: [state.work.resourceId],
      settledResources: [{ id: state.work.resourceId, state: 'closed' }] });
    state.task = cancelledTask(state.task);
    const reply = envelope(rpc, state.task);
    await record('peer_cancelled', 'peer-exchange', { request: rpc, response: reply, httpStatus: 200 });
    json(response, reply);
  }

  async function handle(request, response) {
    if (request.method === 'GET' && request.url === '/.well-known/agent-card.json') {
      json(response, { capabilities: { streaming: true },
        supportedInterfaces: [{ url: endpoint, protocolVersion: '1.0', protocolBinding: 'JSONRPC' }] });
      return;
    }
    if (request.method !== 'POST' || request.url !== route) { response.writeHead(404).end(); return; }
    assert.ok(++rpcCount <= 12, 'Graph peer RPC limit exceeded');
    const rpc = await readRpc(request);
    if (state?.fixtureSettlement) {
      assert.ok(state.sourceShutdownPid && rpc.method === 'GetTask' && rpc.params.id === state.task.id && !state.settlementLookup,
        'Fixture shutdown may only reconcile the one exact task');
      const reply = envelope(rpc, cancelledTask(state.task));
      state.settlementLookup = { request: rpc, response: reply, httpStatus: 200 };
      await writeSettledLookup(response, reply);
      return;
    }
    signal.throwIfAborted();
    if (rpc.method === 'SendMessage') { await send(rpc, response); return; }
    assert.ok(state?.task && rpc.params.id === state.task.id, 'Graph peer request changed task identity');
    if (rpc.method === 'SubscribeToTask') {
      assert.ok(!state.subscription, 'Graph peer observed a repeated subscription');
      state.subscription = response;
      response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      response.write(`data: ${JSON.stringify(envelope(rpc, { task: state.task }))}\n\n`);
    } else if (rpc.method === 'CancelTask') {
      await cancel(rpc, response);
    } else {
      assert.ok(rpc.method === 'GetTask' && state.lostCancel && (state.failedLookups ?? 0) < 4,
        'Graph peer saw an unexpected task lookup');
      state.failedLookups = (state.failedLookups ?? 0) + 1;
      await record('peer_terminal_unavailable', 'peer-exchange', { request: rpc, response: null,
        failedCancellation: state.lostCancel, transport: 'closed-without-receipt' });
      response.destroy();
    }
  }

  const server = createServer({ requestTimeout: 15_000, headersTimeout: 5_000 }, (request, response) => {
    const held = handle(request, response).catch(cause => {
      error ??= new Error('Graph cancellation peer did not preserve its expected ingress order', { cause });
      if (!response.headersSent && !response.destroyed) response.writeHead(409).end();
      else if (!response.destroyed) response.destroy();
    }).finally(() => requests.delete(held));
    requests.add(held);
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  endpoint = `http://127.0.0.1:${server.address().port}${route}`;
  return {
    endpoint,
    async recordOwnerCancellation({ runId, path, signal }) {
      signal.throwIfAborted();
      const task = requireScope(runId);
      assert.ok(task.work.active() && task.task && !task.ownerCancel && path === `/api/uar/runs/${runId}/cancel`,
        'Graph owner cancelled outside the held task');
      await record('cancel_request', 'owner-ingress', { request: { method: 'POST', path } });
      task.ownerCancel = true;
    },
    async sealCancellation({ runId, snapshot, ownerBytes, signal }) {
      signal.throwIfAborted();
      const task = requireScope(runId);
      await Promise.all(requests);
      if (error) throw error;
      await task.journal.seal(snapshot, ownerBytes);
      task.sealedCursor = snapshot.cursor;
    },
    async prepareFixtureSettlement({ runId, cursor }) {
      const task = requireScope(runId);
      assert.ok(disposition === 'unresolved' && task.sealedCursor === cursor && !task.fixtureSettlement
        && task.failedLookups > 0 && task.work.active(), 'Fixture settlement requires the sealed unresolved hold');
      await task.work.close();
      assert.ok(!task.work.active(), 'The synthetic fixture work did not close');
      task.fixtureSettlement = true;
    },
    async finishFixtureSettlement({ runId, cursor }) {
      const task = requireScope(runId);
      await Promise.all(requests);
      assert.ok(!error && task.fixtureSettlement && task.sealedCursor === cursor && task.settlementLookup,
        'Shutdown did not reconcile the retired synthetic task');
      return task.journal.publishSettlement({ runId, cursor, remoteTaskId: task.task.id, resourceId: task.work.resourceId,
        lookup: task.settlementLookup, sourceShutdownPid: task.sourceShutdownPid });
    },
    observeSourceShutdown(pid) {
      assert.ok(state?.fixtureSettlement && !state.sourceShutdownPid && Number.isSafeInteger(pid) && pid > 0,
        'Fixture did not signal its owned source exactly once');
      state.sourceShutdownPid = pid;
    },
    async close() {
      const settled = new Promise((resolve, reject) => server.close(failure => failure ? reject(failure) : resolve()));
      server.closeAllConnections();
      await state?.work.close();
      await settled;
      await Promise.all(requests);
      if (error) throw error;
    },
  };
}
