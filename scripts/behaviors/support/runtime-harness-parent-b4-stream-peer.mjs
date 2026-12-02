// Source fixture for R-12 and ROUTE-HIST-07. Only the admitted caller starts it.
import { randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { isProviderStreamError, isStreamId, observeParentB4Stream, streamObservationTime, streamSha256 } from './runtime-harness-parent-b4-stream-observer.mjs';

const MAX_REQUEST_BYTES = 1024 * 1024;
const MAX_ARRIVALS = 32;
const MAX_PROBES = 8;
const OPENAI_PATH = new Set(['/chat/completions', '/v1/chat/completions']);
const digest = value => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const text = (value, limit) => typeof value === 'string' && value.trim().length > 0 && Buffer.byteLength(value) <= limit;

function requireFixture(condition, message) {
  if (!condition) throw new Error(`parent B4 stream fixture: ${message}`);
}

function reply(response, status, body) {
  response.writeHead(status, { 'Content-Type': 'application/json' });
  response.end(JSON.stringify(body));
}

async function readRequest(request) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    requireFixture(size <= MAX_REQUEST_BYTES, 'provider request exceeds byte limit');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

function lastUserText(body) {
  const content = Array.isArray(body.messages) ? body.messages.findLast(message => message?.role === 'user')?.content : null;
  if (Array.isArray(content) && content.length === 1 && content[0]?.type === 'text') return content[0].text;
  return content;
}

function sseFrame(envelope, delta, finishReason = null) {
  return `data: ${JSON.stringify({ ...envelope, object: 'chat.completion.chunk',
    choices: [{ index: 0, delta, finish_reason: finishReason }] })}\n\n`;
}

function startSse(response) {
  response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache', 'Transfer-Encoding': 'chunked' });
}

function complete(response, envelope, content) {
  startSse(response);
  response.end(sseFrame(envelope, { role: 'assistant', content }) + sseFrame(envelope, {}, 'stop') + 'data: [DONE]\n\n');
}

function cut(request, response, row, disposition) {
  const socket = request.socket;
  requireFixture(response.socket === socket && !socket.destroyed && !response.writableEnded,
    'exact provider socket was no longer open');
  const cutAt = streamObservationTime();
  response.destroy();
  requireFixture(socket.destroyed, 'provider socket did not enter destroyed state');
  row.cut_at = cutAt;
  row.disposition = disposition;
}

async function startPeer(identity, selectState, side) {
  const { peerId, model, port = 0 } = identity;
  requireFixture(isStreamId(peerId) && text(model, 128) && Number.isInteger(port) && port >= 0 && port <= 65535,
    'invalid owned provider identity');
  const rows = [];
  const active = new Set();
  let arrivals = 0;
  let probes = 0;
  let closedAt;
  let closing;
  const server = createServer({ headersTimeout: 10_000, requestTimeout: 10_000, connectionsCheckingInterval: 1_000 },
    (request, response) => {
      active.add(response);
      response.once('close', () => active.delete(response));
      const state = selectState();
      const row = state ? captureArrival(request, response, state) : null;
      const task = row ? async () => {
        requireFixture(row.ordinal <= MAX_ARRIVALS && request.method === 'POST' && OPENAI_PATH.has(request.url),
          'unexpected provider method, path or arrival');
        const raw = await readRequest(request);
        row.request_sha256 = streamSha256(raw);
        row.request_bytes = raw.length;
        const body = JSON.parse(raw.toString('utf8'));
        const user = lastUserText(body);
        requireFixture(text(user, MAX_REQUEST_BYTES) && user.includes(state.selection.correlationId)
          && body.model === model && body.stream === true && (body.tools == null || Array.isArray(body.tools)),
        'unexpected provider model, correlation, stream or tools shape');
        row.user_text_sha256 = streamSha256(user);
        row.tools_sha256 = streamSha256(JSON.stringify(body.tools ?? []));
        const expected = state.selection.wire[side];
        requireFixture(row.user_text_sha256 === expected.userTextSha256 && row.tools_sha256 === expected.toolsSha256
          && (!expected.requestSha256 || row.request_sha256 === expected.requestSha256), 'provider request fingerprint changed');
        await state.runBound;
        requireFixture(state.runId && state.withinDeadline() && !response.destroyed, 'owned run or provider deadline unavailable');
        const envelope = { id: `chatcmpl-${state.generation}-${side}-${row.ordinal}`, model, created: 1 };
        row.frame_id = envelope.id;
        row.run_id = state.runId;
        await answer(request, response, row, state, side, envelope);
      } : async () => {
        requireFixture(++probes <= MAX_PROBES, 'provisioning probe capacity exceeded');
        if (request.method === 'GET' && request.url === '/v1/models') {
          reply(response, 200, { object: 'list', data: [{ id: model, object: 'model', owned_by: 'b4-fixture' }] });
          return;
        }
        requireFixture(request.method === 'POST' && OPENAI_PATH.has(request.url), 'unexpected provisioning path');
        const body = JSON.parse((await readRequest(request)).toString('utf8'));
        requireFixture(body.model === model && body.stream === true && lastUserText(body) === 'Reply with OK.'
          && (body.tools == null || Array.isArray(body.tools) && body.tools.length === 0), 'unexpected model verification request');
        complete(response, { id: `chatcmpl-${peerId}-verification`, model, created: 1 }, 'OK');
      };
      void task().catch(() => {
        // Refusal text and journals do not incorporate the provider body.
        if (row) row.disposition = 'refused';
        if (response.destroyed) return;
        if (response.headersSent) response.destroy();
        else reply(response, 422, { error: { message: 'parent B4 fixture request refused' } });
      });
    });

  function captureArrival(request, response, state) {
    const row = { ordinal: ++arrivals, arrived_at: streamObservationTime(), request_sha256: null,
      original_request_sha256: state.selection.originalRequestSha256, generation: state.generation,
      method_is_post: request.method === 'POST', path_is_completions: OPENAI_PATH.has(request.url),
      disposition: 'arrived', owner_acknowledgements: [] };
    // Keep a separate total even if a misbehaving runtime exceeds retention.
    if (arrivals <= MAX_ARRIVALS) rows.push(row);
    response.once('finish', () => { row.response_finished_at = streamObservationTime(); });
    response.once('close', () => { row.response_closed_at = streamObservationTime(); });
    return row;
  }

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, '127.0.0.1', () => {
      server.removeListener('error', reject);
      resolve();
    });
  });

  return {
    peerId, model, baseUrl: `http://127.0.0.1:${server.address().port}/v1`,
    readyForRun: () => !closing && active.size === 0,
    snapshot: () => ({ peer_id: peerId, run_id: selectState()?.runId ?? null,
      correlation_id: selectState()?.selection.correlationId ?? null, closed_at: closedAt ?? null,
      total_arrivals: arrivals, requests: structuredClone(rows) }),
    close() {
      closing ??= new Promise((resolve, reject) => {
        server.close(error => {
          if (error) { reject(error); return; }
          closedAt = streamObservationTime();
          resolve();
        });
        server.closeAllConnections();
      });
      return closing;
    },
  };
}

async function answer(request, response, row, state, side, envelope) {
  const { mode, scenarioId, primaryCuts, partialText, completionText } = state.selection;
  if (mode === 'postcommit' && side === 'primary') {
    requireFixture(row.ordinal === 1 && !state.awaitingOwner, 'unexpected primary replay');
    startSse(response);
    const frame = sseFrame(envelope, { role: 'assistant', content: partialText });
    row.semantic_text = partialText;
    row.semantic_frame_sha256 = streamSha256(frame);
    row.disposition = 'awaiting_owner_delta';
    state.awaitingOwner = { row, request, response };
    row.semantic_at = streamObservationTime();
    response.write(frame);
    return;
  }
  if (mode === 'precommit' && side === 'primary' && row.ordinal <= primaryCuts) {
    startSse(response);
    const frame = sseFrame(envelope, { role: 'assistant' });
    row.role_only_frame_sha256 = streamSha256(frame);
    await new Promise((resolve, reject) => response.write(frame, error => error ? reject(error) : resolve()));
    row.role_only_flushed_at = streamObservationTime();
    requireFixture(state.withinDeadline(), 'role-only flush exceeded its deadline');
    cut(request, response, row, 'role_only_cut');
    state.roleOnlyCuts++;
    return;
  }
  requireFixture(side === 'fallback'
    ? row.ordinal === 1 && (mode === 'postcommit' || scenarioId === 'ROUTE-HIST-07' && state.roleOnlyCuts === primaryCuts)
    : mode === 'precommit' && scenarioId === 'R-12' && row.ordinal === primaryCuts + 1 && state.roleOnlyCuts === primaryCuts,
  'unexpected completion destination or attempt ordinal');
  row.disposition = 'completion_sent';
  row.completion_sha256 = streamSha256(completionText);
  complete(response, envelope, completionText);
}

function bind(options) {
  const selection = { ...options, wire: structuredClone(options.wire) };
  const { scenarioId, mode, correlationId, barrierId, sessionId, requestBytes, originalRequestSha256,
    explicitModel, partialText, completionText, primaryCuts, observationTimeoutMs, providerIdleTimeoutMs, wire } = selection;
  requireFixture(['R-12', 'ROUTE-HIST-07'].includes(scenarioId) && ['postcommit', 'precommit'].includes(mode)
    && [correlationId, barrierId, sessionId].every(isStreamId), 'invalid case or observation identity');
  requireFixture(text(requestBytes, MAX_REQUEST_BYTES) && streamSha256(requestBytes) === originalRequestSha256,
    'failure to bind exact ordinary run request bytes');
  const body = JSON.parse(requestBytes);
  requireFixture(body.session_id === sessionId && text(body.input, MAX_REQUEST_BYTES) && body.input.includes(correlationId)
    && body.run_credentials == null && body.mcp_servers == null
    && (scenarioId === 'R-12' ? text(explicitModel, 256) && body.model === explicitModel : body.model == null),
  'ordinary admission does not match the owned session, correlation, or route kind');
  requireFixture(text(partialText, 4096) && text(completionText, 4096) && partialText !== completionText,
    'invalid distinct synthetic response texts');
  requireFixture(Number.isSafeInteger(observationTimeoutMs) && observationTimeoutMs > 0 && observationTimeoutMs <= 120_000
    && Number.isSafeInteger(providerIdleTimeoutMs) && observationTimeoutMs < providerIdleTimeoutMs,
  'owner deadline must be shorter than the admitted provider idle timeout');
  requireFixture(mode === 'postcommit' ? primaryCuts === 0 : Number.isSafeInteger(primaryCuts) && primaryCuts >= 1
    && primaryCuts < MAX_ARRIVALS && (scenarioId !== 'R-12' || primaryCuts === 1), 'wrong primary control attempt budget');
  for (const side of ['primary', 'fallback']) {
    requireFixture(digest(wire?.[side]?.userTextSha256) && digest(wire?.[side]?.toolsSha256)
      && text(wire[side].destinationModel, 256) && /^[^/]+\/.+$/.test(wire[side].destinationModel)
      && (wire[side].requestSha256 === undefined || digest(wire[side].requestSha256)), 'provider wire fingerprint not bound');
  }
  requireFixture(wire.primary.destinationModel !== wire.fallback.destinationModel
    && (scenarioId !== 'R-12' || wire.primary.destinationModel === explicitModel), 'qualified A/B routes differ from admission');
  return selection;
}

function verifyRoleOnlyControl(primaryRows, fallbackRows, selection, receipts) {
  const { primaryCuts, scenarioId } = selection;
  const exact = scenarioId === 'R-12';
  const cuts = primaryRows.slice(0, primaryCuts);
  const attempts = [...primaryRows, ...fallbackRows];
  const completion = attempts.at(-1);
  requireFixture(primaryRows.length === primaryCuts + Number(exact) && fallbackRows.length === Number(!exact)
    && cuts.every((row, index) => row.disposition === 'role_only_cut' && !row.response_finished_at
      && row.owner_acknowledgements.length === 0 && row.role_only_flushed_at <= row.cut_at && row.response_closed_at >= row.cut_at
      && row.cut_at < attempts[index + 1].arrived_at)
    && completion?.disposition === 'completion_sent' && completion.response_finished_at,
  'precommit control did not complete on the selected retry or fallback');

  // Product opening decisions and the peer wire journal are separate sources.
  // A provider-side write or a later success cannot establish an opening result.
  requireFixture(receipts.length === attempts.length && new Set(receipts.map(row => row.attemptId)).size === receipts.length
    && receipts.every((receipt, index) => {
      const attempt = attempts[index];
      const kind = index === 0 ? 'primary' : (!exact && index === primaryCuts ? 'fallback' : 'retry');
      const expected = selection.wire[kind === 'fallback' ? 'fallback' : 'primary'];
      return receipt.kind === kind && receipt.submission === 'submitted' && receipt.requestSha256 === attempt.request_sha256
        && receipt.destination === expected.destinationModel && receipt.requestBytes === attempt.request_bytes && (index < primaryCuts
          ? receipt.outcome === 'opening_failed' && isProviderStreamError(receipt.failureCode)
          : receipt.outcome === 'completed');
    }), 'typed candidate opening or authorized completion receipt did not match the peer attempts');
}

/** One invocation owns one case, one pair of listeners and one private ack. */
export async function startParentB4StreamPeers({ primary: primaryIdentity, fallback: fallbackIdentity }) {
  requireFixture(primaryIdentity.peerId !== fallbackIdentity.peerId, 'provider peers must have distinct identities');
  let state;
  let observation;
  const primary = await startPeer(primaryIdentity, () => state, 'primary');
  let fallback;
  try {
    fallback = await startPeer(fallbackIdentity, () => state, 'fallback');
  } catch (error) {
    await primary.close();
    throw error;
  }
  const snapshot = () => ({ primary: primary.snapshot(), fallback: fallback.snapshot() });
  const close = async () => { await Promise.all([primary.close(), fallback.close()]); };

  return {
    primary: { peerId: primary.peerId, model: primary.model, baseUrl: primary.baseUrl },
    fallback: { peerId: fallback.peerId, model: fallback.model, baseUrl: fallback.baseUrl },
    snapshot,
    close,
    async observe(options) {
      requireFixture(!state && primary.readyForRun() && fallback.readyForRun(), 'provider pair cannot be armed');
      const selection = bind(options);
      const deadline = streamObservationTime() + selection.observationTimeoutMs * 1000;
      let releaseRun;
      const runBound = new Promise(resolve => { releaseRun = resolve; });
      state = { selection, generation: randomUUID(), runBound, roleOnlyCuts: 0,
        withinDeadline: () => !state.observerFailed && streamObservationTime() < deadline };
      try {
        observation = await observeParentB4Stream(selection, {
          bindRun(runId) {
            requireFixture(!state.runId && state.withinDeadline(), 'stale or duplicate ordinary admission');
            state.runId = runId;
            releaseRun();
          },
          acknowledge({ runId, correlationId, eventId, observedAt, contentSha256 }) {
            const waiting = state.awaitingOwner;
            const receivedAt = streamObservationTime();
            requireFixture(waiting && state.withinDeadline() && runId === state.runId
              && correlationId === selection.correlationId && Number.isSafeInteger(eventId) && eventId > 0
              && waiting.row.disposition === 'awaiting_owner_delta' && observedAt > waiting.row.semantic_at
              && observedAt <= receivedAt && contentSha256 === streamSha256(selection.partialText),
            'owner delta did not match the live, one-use provider barrier');
            state.awaitingOwner = undefined;
            waiting.row.owner_acknowledgements.push({ barrier_id: selection.barrierId, run_id: runId,
              correlation_id: correlationId, event_id: eventId, content_sha256: contentSha256,
              generation: state.generation, request_sha256: waiting.row.request_sha256, frame_id: waiting.row.frame_id,
              received_at: receivedAt });
            cut(waiting.request, waiting.response, waiting.row, 'owner_confirmed_cut');
          },
        });
        return structuredClone(observation);
      } catch (error) {
        state.observerFailed = true;
        throw error;
      } finally {
        releaseRun();
      }
    },
    async seal() {
      requireFixture(observation, 'owner settlement is missing');
      await close();
      const sealed = snapshot();
      const primaryRows = sealed.primary.requests;
      const fallbackRows = sealed.fallback.requests;
      const settledAt = observation.ownerTrace.settlement_observed_at;
      for (const journal of [sealed.primary, sealed.fallback]) {
        requireFixture(journal.closed_at > settledAt && journal.total_arrivals === journal.requests.length
          && journal.requests.every(row => digest(row.request_sha256) && row.response_closed_at),
        'provider journal contains an incomplete arrival or closed before owner settlement');
      }
      if (state.selection.mode === 'postcommit') {
        const cutRow = primaryRows[0];
        const [receipt] = observation.attemptReceipts;
        requireFixture(primaryRows.length === 1 && fallbackRows.length === 0 && cutRow.disposition === 'owner_confirmed_cut'
          && cutRow.owner_acknowledgements.length === 1 && !cutRow.response_finished_at
          && cutRow.cut_at > cutRow.owner_acknowledgements[0].received_at && cutRow.response_closed_at >= cutRow.cut_at
          && observation.interruptions[0].observed_at > cutRow.cut_at
          && observation.toolEvents.every(event => event.observedAt < cutRow.cut_at),
        'post-commit cut, replay, interruption or tool dispatch sequence differs');
        requireFixture(observation.attemptReceipts.length === 1 && receipt.kind === 'primary'
          && receipt.submission === 'submitted' && receipt.outcome === 'stream_failed'
          && receipt.destination === state.selection.wire.primary.destinationModel
          && receipt.requestSha256 === cutRow.request_sha256 && receipt.requestBytes === cutRow.request_bytes,
        'typed post-commit opening and failure receipt did not match the one peer attempt');
      } else {
        verifyRoleOnlyControl(primaryRows, fallbackRows, state.selection, observation.attemptReceipts);
      }
      return sealed;
    },
  };
}
