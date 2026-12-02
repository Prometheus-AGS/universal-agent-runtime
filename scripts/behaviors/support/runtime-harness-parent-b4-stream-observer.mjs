// Paired with the invocation-owned stream peer. Importing this module does no I/O.
import { createHash } from 'node:crypto';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';

const MAX_BYTES = 1024 * 1024;
const MAX_EVENTS = 512;
const DONE = 'agui.done';
const ERROR = 'agui.error';
const DELTA = 'agui.message.delta';
export const isProviderStreamError = code => code === 'provider_transport_failed' || code === 'provider_stream_failed';
const TERMINAL = new Set(['done', 'error', 'cancelled']);
const INTERRUPTED_SUFFIX = '\n\n<uar-host-content>\n[TurnInterrupted: provider_error]\n'
  + 'The preceding assistant content is partial, not a completed response.\n</uar-host-content>';

export const streamSha256 = value => createHash('sha256').update(value).digest('hex');
export const streamObservationTime = () => Math.floor(performance.now() * 1000);
export const isStreamId = value => typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(value);

function requireObservation(condition, message) {
  if (!condition) throw new Error(`parent B4 stream observation: ${message}`);
}

function isToolEvent(event) {
  return /^agui\.(?:tool_call\.|tool_result$|client_tools\.)/.test(event.eventName);
}

async function* boundedBody(response) {
  let size = 0;
  requireObservation(response.body, 'owner response body missing');
  for await (const chunk of response.body) {
    size += chunk.length;
    requireObservation(size <= MAX_BYTES, 'owner response exceeds byte limit');
    yield Buffer.from(chunk);
  }
}

async function readJson(response, statuses) {
  if (!statuses.includes(response.status)) {
    await response.body?.cancel();
    throw new Error(`parent B4 stream observation: owner HTTP ${response.status}`);
  }
  const chunks = [];
  for await (const chunk of boundedBody(response)) chunks.push(chunk);
  const body = Buffer.concat(chunks);
  return { value: JSON.parse(body.toString('utf8')), sha256: streamSha256(body) };
}

function parseEvent(block) {
  const fields = new Map();
  for (const line of block.split(/\r?\n/)) {
    const match = /^(id|event|data): ?(.*)$/.exec(line);
    if (!match) continue;
    const [, field, value] = match;
    const previous = fields.get(field);
    requireObservation(previous === undefined || field === 'data', 'ambiguous owner SSE fields');
    fields.set(field, previous === undefined ? value : `${previous}\n${value}`);
  }
  if (!fields.has('data')) return null;
  const id = fields.get('id');
  const name = fields.get('event');
  requireObservation(typeof name === 'string' && /^[1-9]\d*$/.test(id ?? '') && Number.isSafeInteger(Number(id)),
    'default owner SSE must carry a stable native event ID');
  return { eventId: Number(id), eventName: name, data: JSON.parse(fields.get('data')) };
}

export async function* ownerEvents(response) {
  if (response.status !== 200 || !/^text\/event-stream\b/i.test(response.headers.get('content-type') ?? '')) {
    await response.body?.cancel();
    throw new Error('parent B4 stream observation: default owner SSE unavailable');
  }
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let pending = '';
  for await (const chunk of boundedBody(response)) {
    pending += decoder.decode(chunk, { stream: true });
    let boundary;
    while ((boundary = /\r?\n\r?\n/.exec(pending))) {
      const block = pending.slice(0, boundary.index);
      pending = pending.slice(boundary.index + boundary[0].length);
      const event = parseEvent(block);
      if (event) yield event;
    }
  }
  pending += decoder.decode();
  requireObservation(!pending.trim(), 'owner SSE ended with a partial frame');
}

function rawPartial(session, runId, sessionId, partialText) {
  requireObservation(session.id === sessionId && Array.isArray(session.messages) && session.message_metadata,
    'raw owner session scope missing');
  const expected = partialText + INTERRUPTED_SUFFIX;
  const matches = session.messages.flatMap((message, index) => {
    const metadata = session.message_metadata[index];
    if (metadata?.run_id !== runId || message.role !== 'assistant') return [];
    requireObservation(metadata.status !== 'complete', 'interrupted run persisted a completed assistant response');
    return [{ run_id: metadata.run_id, session_id: session.id, role: message.role,
      status: metadata.status, content: message.content }];
  });
  requireObservation(matches.length <= 1, 'raw interrupted assistant message duplicated');
  const [partial] = matches;
  return partial?.status === 'error' && partial.content === expected ? partial : undefined;
}

function attemptReceipts(snapshot, runId) {
  return snapshot.events.flatMap(event => {
    if (event.eventName !== 'agui.artifact' || event.data?.artifact_type !== 'attempt_manifest') return [];
    requireObservation(event.data.request_id === runId && typeof event.data.content === 'string', 'attempt manifest scope missing');
    const row = JSON.parse(event.data.content);
    requireObservation(isStreamId(row.attempt_id) && row.attempt_id === event.data.metadata?.attempt_id,
      'attempt manifest identity missing');
    if (!['primary', 'retry', 'fallback'].includes(row.attempt_kind)) return [];
    return [{ eventId: event.eventId, attemptId: row.attempt_id, kind: row.attempt_kind, outcome: row.outcome,
      submission: row.submission, failureCode: row.failure_code, destination: row.destination_model,
      requestSha256: row.final_wire?.serialized_sha256, requestBytes: row.final_wire?.serialized_bytes }];
  });
}

/** Called by the stream peer with its private, one-use socket barrier. */
export async function observeParentB4Stream(selection, barrier) {
  const { baseUrl, workspaceId, sessionId, correlationId, requestBytes, originalRequestSha256,
    partialText, completionText, mode } = selection;
  const url = new URL(baseUrl);
  requireObservation(['http:', 'https:'].includes(url.protocol) && ['127.0.0.1', '[::1]'].includes(url.hostname)
    && url.pathname === '/' && !url.username && !url.password && !url.search && !url.hash,
  'owned loopback identity endpoint required');
  requireObservation(isStreamId(workspaceId) && isStreamId(sessionId), 'owned workspace or session identity missing');
  requireObservation(streamSha256(requestBytes) === originalRequestSha256, 'ordinary run request changed');
  const deadline = AbortSignal.timeout(selection.observationTimeoutMs);
  const signal = selection.signal ? AbortSignal.any([selection.signal, deadline]) : deadline;
  function request(path, body) {
    return fetch(new URL(path, url), {
      method: body === undefined ? 'GET' : 'POST', body, signal, redirect: 'error', credentials: 'omit',
      headers: { 'x-uar-workspace-id': workspaceId, ...(body === undefined
        ? { Accept: path.endsWith('/stream') ? 'text/event-stream' : 'application/json' }
        : { 'Content-Type': 'application/json', Accept: 'application/json' }) },
    });
  }
  const admitted = await readJson(await request('/api/uar/runs', requestBytes), [200, 201, 202]);
  const runId = admitted.value.run_id;
  requireObservation(isStreamId(runId), 'ordinary admission omitted the run');
  const runPath = `/api/uar/runs/${encodeURIComponent(runId)}`;
  requireObservation(admitted.value.stream_url === `${runPath}/stream`, 'ordinary admission returned a different stream');
  barrier.bindRun(runId);

  let previousId = 0;
  let count = 0;
  let ownerDelta;
  let liveTerminal;
  let text = '';
  const interruptions = [];
  const toolEvents = [];
  const stream = await request(`${runPath}/stream`);
  for await (const event of ownerEvents(stream)) {
    requireObservation(++count <= MAX_EVENTS && event.eventId > previousId && liveTerminal === undefined,
      'owner SSE events exceeded bounds or arrived outside terminal order');
    previousId = event.eventId;
    const { eventId, eventName, data } = event;
    const observedAt = streamObservationTime();
    if (eventName === DELTA || eventName === ERROR || eventName === DONE) {
      requireObservation(data?.request_id === runId, 'owner SSE run correlation changed');
    }
    if (eventName === DELTA) {
      requireObservation(typeof data.delta?.text === 'string' && data.delta.text.length > 0, 'owner text delta missing');
      text += data.delta.text;
      if (mode === 'postcommit') {
        requireObservation(!ownerDelta && interruptions.length === 0 && text === partialText,
          'owner stream did not commit the exact single partial frame');
        ownerDelta = { runId, correlationId, eventId, observedAt, contentSha256: streamSha256(data.delta.text) };
        barrier.acknowledge(ownerDelta);
      }
    }
    if (eventName === ERROR) interruptions.push({ event_id: eventId, observed_at: observedAt, code: data.code });
    if (eventName === ERROR || eventName === DONE) liveTerminal = event;
    if (isToolEvent(event)) toolEvents.push({ eventId, eventName, observedAt });
  }

  requireObservation(mode === 'postcommit'
    ? liveTerminal?.eventName === ERROR && ownerDelta && interruptions.length === 1 && isProviderStreamError(interruptions[0].code)
    : liveTerminal?.eventName === DONE && text === completionText, 'owner stream did not reach the selected terminal outcome');

  // The live subscription stops at Error. The retained event snapshot also
  // contains the later RunDone boundary once ordinary cleanup settles.
  let snapshotRead;
  let snapshotAt;
  let snapshot;
  let terminal;
  do {
    snapshotRead = await readJson(await request(`${runPath}/events?after=0`), [200]);
    snapshotAt = streamObservationTime();
    snapshot = snapshotRead.value;
    requireObservation(snapshot.version === 1 && snapshot.runId === runId && snapshot.after === 0
      && Number.isSafeInteger(snapshot.cursor) && Array.isArray(snapshot.events), 'terminal owner snapshot scope changed');
    terminal = snapshot.events.at(-1);
    if (snapshot.gapReason === null && terminal?.eventName === DONE) break;
    await delay(25, undefined, { signal });
  } while (!signal.aborted);
  signal.throwIfAborted();
  requireObservation(terminal.data?.request_id === runId && snapshot.cursor >= terminal.eventId
    && snapshot.events.filter(event => event.eventName === DONE).length === 1
    && (mode === 'postcommit' ? terminal.eventId > liveTerminal.eventId : terminal.eventId === liveTerminal.eventId),
  'terminal owner snapshot boundary changed');
  const snapshotErrors = snapshot.events.filter(event => event.eventName === ERROR);
  requireObservation(snapshotErrors.length === interruptions.length && snapshotErrors.every((event, index) =>
    event.eventId === interruptions[index].event_id && event.data?.code === interruptions[index].code
    && event.data.request_id === runId), 'live and retained interruption receipts differ');
  const retainedDeltas = snapshot.events.filter(event => event.eventName === DELTA);
  const retainedTools = snapshot.events.filter(isToolEvent);
  requireObservation(!snapshot.events.some(event => ['agui.cancelled', 'agui.thinking.delta', 'agui.reasoning.delta'].includes(event.eventName))
    && retainedTools.length === toolEvents.length && retainedTools.every((event, index) =>
      event.eventId === toolEvents[index].eventId && event.eventName === toolEvents[index].eventName),
  'retained snapshot contains cancellation, unexpected reasoning, or an unobserved tool event');
  requireObservation(ownerDelta
    ? retainedDeltas.length === 1 && retainedDeltas[0].eventId === ownerDelta.eventId
      && retainedDeltas[0].data?.request_id === runId && retainedDeltas[0].data?.delta?.text === partialText
    : retainedDeltas.every(event => event.data?.request_id === runId && typeof event.data?.delta?.text === 'string')
      && retainedDeltas.map(event => event.data.delta.text).join('') === completionText,
  'live and retained delta receipts differ');

  // Terminal publication can precede durable owner session readback.
  const expectedStatus = mode === 'postcommit' ? 'error' : 'done';
  let runRead;
  let sessionRead;
  let persistedHistory;
  do {
    runRead = await readJson(await request(runPath), [200]);
    const run = runRead.value;
    requireObservation(run.run_id === runId && run.conversation_id === sessionId
      && (!TERMINAL.has(run.status) || run.status === expectedStatus), 'run settled outside the selected owner outcome');
    if (run.status === expectedStatus) {
      if (mode === 'precommit') break;
      const response = await request(`/api/uar/sessions/${encodeURIComponent(sessionId)}`);
      if (response.status === 404) await response.body?.cancel();
      else {
        sessionRead = await readJson(response, [200]);
        persistedHistory = rawPartial(sessionRead.value, runId, sessionId, partialText);
        if (persistedHistory) break;
      }
    }
    await delay(25, undefined, { signal });
  } while (!signal.aborted);
  signal.throwIfAborted();
  const settledAt = streamObservationTime();

  return {
    runId, sessionId, ownerDelta, interruptions, terminalEventId: terminal.eventId, terminalCursor: snapshot.cursor,
    persistedHistory, persistedPartialSha256: persistedHistory && streamSha256(partialText), toolEvents,
    attemptReceipts: attemptReceipts(snapshot, runId),
    ownerTrace: {
      correlation_id: correlationId, original_request_sha256: originalRequestSha256,
      owner_delta_observed_at: ownerDelta?.observedAt ?? null, interruption_observed_at: interruptions.map(row => row.observed_at),
      terminal_snapshot_observed_at: snapshotAt, settlement_observed_at: settledAt,
      snapshot, settled_run: { run_id: runRead.value.run_id, conversation_id: runRead.value.conversation_id, status: runRead.value.status },
    },
    readbackReceipts: { admission: admitted.sha256, snapshot: snapshotRead.sha256, settledRun: runRead.sha256,
      rawSession: sessionRead?.sha256 ?? null },
  };
}
