import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { setTimeout as wait } from 'node:timers/promises';
import { changed, compareParts, digest, summarize } from './capability-fixture.mjs';

export const contextMediaImage = Object.freeze({
  path: 'scripts/behaviors/fixtures/capability-dispatch/synthetic.png',
  sha256: 'abb052a97dde1d814840e556c20b348009f7eb10dbc6d9998145b211a4234bc3',
});
const MAX_BODY = 2 * 1024 * 1024;
const id = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const revision = /^sha256:[a-f0-9]{64}$/;
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const unsupportedImageBound = 'Finite accounting requires a proven token bound for the image';
const sha256 = /^[a-f0-9]{64}$/;
const imageCountingRevision = 'synthetic-image-envelope-v1';

function loopback(value, pathname) {
  const url = new URL(value);
  assert.ok(url.protocol === 'http:' && ['127.0.0.1', '[::1]'].includes(url.hostname) && url.port
    && url.pathname === pathname && !url.username && !url.password && !url.search && !url.hash,
  'Context media requires the owned native loopback endpoint');
  return url;
}

async function readBody(response, expectedType, expectedStatus = 200) {
  if (response.status !== expectedStatus || !response.headers.get('content-type')?.startsWith(expectedType) || !response.body) {
    await response.body?.cancel();
    assert.fail(`Context media owner response did not match the expected ${expectedType} shape`);
  }
  const parts = [];
  let size = 0;
  for await (const part of response.body) {
    size += part.length;
    assert.ok(size <= MAX_BODY, 'Context media owner response exceeded the capture bound');
    parts.push(part);
  }
  return new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(parts));
}

function ownerRequest({ baseUrl, workspaceId, sessionId, signal }) {
  const base = loopback(baseUrl, '/');
  assert.ok([workspaceId, sessionId].every(value => typeof value === 'string' && id.test(value)),
    'Context media requires a named owned workspace and session');
  return (path, accept, body) => fetch(new URL(path, base), {
    method: body === undefined ? 'GET' : 'POST', redirect: 'error', credentials: 'omit', cache: 'no-store', signal,
    headers: { Accept: accept, 'x-uar-workspace-id': workspaceId, 'X-UAR-Session-ID': sessionId,
      ...(body !== undefined && { 'Content-Type': 'application/json' }) },
    ...(body !== undefined && { body: JSON.stringify(body) }),
  });
}

function assertTypedMediaSeed(seed) {
  assert.ok(seed.parts?.length === 2 && seed.parts[0]?.type === 'text' && seed.parts[1]?.type === 'image_url'
    && seed.parts[1].mime === 'image/png' && seed.parts[1].sha256 === contextMediaImage.sha256,
  'The source seed does not bind the exact original typed image');
}

function retainedMedia(history, seed) {
  assertTypedMediaSeed(seed);
  assert.equal(history.history_version, 1, 'Canonical context media history version changed');
  assert.equal(history.id, seed.sessionId, 'Context media history changed sessions');
  const rows = history.history.filter(row => row.message_id === seed.userMessageId);
  assert.ok(rows.length === 1 && rows[0].role === 'user' && rows[0].client_turn_id === seed.turnId
    && rows[0].run_id === seed.seedRunId && Array.isArray(rows[0].content), 'Original typed media record lost its owner-turn identity');
  compareParts(summarize(rows[0].content), seed.parts);
  assert.ok(history.history.some(row => row.role === 'assistant' && row.run_id === seed.seedRunId && row.status === 'complete'),
    'The source media admission did not retain a completed assistant');
}

async function observedPeers(peers, signal) {
  return Object.fromEntries(await Promise.all([...peers].map(async ([id, peer]) => {
    const url = new URL('/__uar_fixture/status', peer.statusOrigin);
    const response = await fetch(url, { signal, credentials: 'omit', redirect: 'error', headers: { Accept: 'application/json' } });
    const snapshot = JSON.parse(await readBody(response, 'application/json'));
    assert.ok(Number.isSafeInteger(snapshot.observation_count) && snapshot.observation_count >= 0
      && Number.isSafeInteger(snapshot.counts?.chat_arrivals) && snapshot.counts.chat_arrivals >= 0
      && Array.isArray(snapshot.observations), 'The owned peer omitted its unfiltered arrival cursor');
    return [id, snapshot];
  })));
}

function peerArrivalWindow(before, after, peerId) {
  const counts = snapshot => ({ arrivals: snapshot[peerId].counts.chat_arrivals, cursor: snapshot[peerId].observation_count });
  return { before: counts(before), after: counts(after) };
}

function contextMediaPeers(ownedPeers) {
  assert.ok(Array.isArray(ownedPeers) && ownedPeers.length > 0, 'Context media requires explicit owned peers');
  const peers = new Map(ownedPeers.map(peer => {
    assert.match(peer.id, id, 'Invalid context media peer identity');
    const statusOrigin = loopback(peer.url, '/').href;
    const wireUrl = loopback(peer.wireBaseUrl, '/v1').href;
    assert.equal(new URL(statusOrigin).origin, new URL(wireUrl).origin, 'The observer must belong to the actual peer endpoint');
    return [peer.id, { statusOrigin, wireUrl }];
  }));
  assert.equal(peers.size, ownedPeers.length, 'Duplicate context media peer identity');
  assert.equal(new Set([...peers.values()].map(peer => peer.wireUrl)).size, peers.size, 'Duplicate context media peer endpoint');
  return peers;
}

async function readOwnedProviderInventory(request, peers) {
  const raw = await readBody(await request('/api/uar/providers/enabled', 'application/json'), 'application/json');
  const { providers } = JSON.parse(raw);
  const endpoints = new Set([...peers.values()].map(peer => peer.wireUrl));
  assert.ok(Array.isArray(providers) && providers.length > 0
    && providers.every(entry => endpoints.has(entry.base_url) && entry.credential_configured === false),
  'Context media provider inventory escaped the owned peers');
  return { raw, providers };
}

async function readOwnedMediaHistory(scope, seed) {
  assert.equal(scope.sessionId, seed.sessionId, 'Context media witness is outside the original session');
  assert.equal(scope.workspaceId, seed.workspaceId, 'Context media witness is outside the original workspace');
  assert.equal(digest(loopback(scope.baseUrl, '/').href), seed.ownerEndpointSha256,
    'Context media witness is outside the original owner endpoint');
  const request = ownerRequest(scope);
  const raw = await readBody(await request(`/api/uar/sessions/${seed.sessionId}`, 'application/json'), 'application/json');
  const history = JSON.parse(raw);
  retainedMedia(history, seed);
  return { raw, history };
}

/** The owner-scoped session read supplies the actual partition key to host setup. */
export async function captureMediaGraphGrantSource(scope, seed) {
  const { history } = await readOwnedMediaHistory(scope, seed);
  assert.ok(typeof history.owner_id === 'string' && history.owner_id.length > 0
    && history.protected_history === undefined && Array.isArray(history.messages),
  'Graph media needs the settled owner partition before its first protected enrollment');
  assert.deepEqual(history.messages.map(row => row.role), ['user', 'assistant'], 'The graph media source must be its one isolated seed turn');
  const [user, assistant] = history.messages;
  assert.ok(Array.isArray(user.content) && typeof assistant.content === 'string'
    && history.messages.every(row => Object.keys(row).length === 2), 'The graph seed prefix has unexpected tool or message fields');
  compareParts(summarize(user.content), seed.parts);
  // The owner JSON projection can reorder keys. Reconstruct the two exact
  // Rust Message rows and their occurrence tuples in host serialization order.
  const canonical = [{ role: user.role, content: user.content.map(part => part.type === 'text'
    ? { type: part.type, text: part.text }
    : { type: part.type, image_url: { url: part.image_url.url, detail: part.image_url.detail } }) },
  { role: assistant.role, content: assistant.content }];
  const knowledge = [];
  const occurrences = canonical.map((row, index) => {
    const metadata = history.message_metadata?.[index];
    assert.ok(typeof metadata?.message_id === 'string' && metadata.message_id.length > 0
      && metadata.run_id === seed.seedRunId && (metadata.knowledge_origin === undefined || metadata.knowledge_origin === 'host_checked')
      && metadata.knowledge_run_id === undefined, 'The graph seed lost its original source-free occurrence metadata');
    if (metadata.knowledge_origin) knowledge.push([index, metadata.run_id, metadata.knowledge_origin, null, { sources: [] }]);
    return [index, true, metadata.message_id, row];
  });
  assert.equal(occurrences[0][2], seed.userMessageId, 'The protected prefix does not begin with the verified image record');
  assert.notEqual(occurrences[0][2], occurrences[1][2], 'The protected prefix occurrence identities must remain distinct');
  const prefix = [history.owner_id, seed.sessionId, occurrences];
  if (knowledge.length > 0) prefix.push(knowledge);
  return { ownerId: history.owner_id, sessionId: seed.sessionId, prefixLength: canonical.length,
    prefixSha256: digest(JSON.stringify(prefix)) };
}

/** Re-read the original record after a later attempt in the same owned session. */
export async function observeRetainedContextMedia(scope, seed, graphGrant) {
  const { raw, history } = await readOwnedMediaHistory(scope, seed);
  const witness = { retainedHistorySha256: digest(raw), userMessageId: seed.userMessageId, imageSha256: contextMediaImage.sha256 };
  if (graphGrant) {
    const seal = history.protected_history;
    assert.ok(seal?.owner_id === history.owner_id && sha256.test(seal.prefix_sha256 ?? ''), 'Graph media lost its durable protected history seal');
    const observed = { ownerSha256: digest(seal.owner_id), sessionId: seal.session_id, agentRevision: seal.agent_revision,
      grantSha256: seal.grant_sha256, prefixLength: seal.prefix_len, prefixSha256: seal.prefix_sha256 };
    assert.deepEqual(observed, graphGrant, 'Graph media enrollment differs from the exact owner and startup grant');
    witness.graphGrant = observed;
  }
  return witness;
}

async function readOwnedRun(request, { runId, sessionId, agentId, agentRevision, signal, status }) {
  for (;;) {
    signal.throwIfAborted();
    const raw = await readBody(await request(`/api/uar/runs/${runId}`, 'application/json'), 'application/json');
    const run = JSON.parse(raw);
    assert.deepEqual([run.run_id, run.conversation_id, run.agent_id], [runId, sessionId, agentId],
      'The owner run changed while waiting for refusal status');
    if (run.status === 'pending' || run.status === 'running') {
      // The ordinary stream closes on the error before the runtime settles
      // cleanup and publishes the final status. Stay within this work signal.
      await wait(100, undefined, { signal });
      continue;
    }
    assert.deepEqual([run.agent_revision, run.status], [agentRevision, status],
      'The owner did not observe the expected context media terminal status');
    return raw;
  }
}

async function readSessionBudget(request, sessionId) {
  const response = await request(`/api/uar/accounting/scopes/session/${sessionId}`, 'application/json');
  const absent = response.status === 404;
  const budget = JSON.parse(await readBody(response, 'application/json', absent ? 404 : 200));
  if (absent) assert.deepEqual(budget, { error: 'accounting_record_missing' }, 'The session balance was unavailable');
  return absent ? null : budget;
}

const terminalEventNames = ['agui.done', 'agui.error', 'agui.cancelled'];

function retainedRunEvents(raw, runId) {
  const history = JSON.parse(raw);
  assert.ok(history.runId === runId && history.after === 0 && history.firstAvailableEventId === 1
    && history.gapReason === null && Array.isArray(history.events) && history.events.length > 0
    && history.events.every((row, index) => Number.isSafeInteger(row.eventId)
      && row.eventId > (history.events[index - 1]?.eventId ?? 0)),
  'Context media needs the complete retained owner event sequence');
  return history.events;
}

async function readRetainedTerminalEvents(request, runId, signal) {
  for (;;) {
    signal.throwIfAborted();
    const raw = await readBody(await request(`/api/uar/runs/${runId}/events?after=0`, 'application/json'), 'application/json');
    const history = JSON.parse(raw);
    assert.ok(history.runId === runId && Array.isArray(history.events) && history.gapReason === null,
      'The owner terminal poll lost its retained run');
    if (history.events.some(row => terminalEventNames.includes(row.eventName))) return raw;
    await wait(100, undefined, { signal });
  }
}

function completedPrimaryAttempts(raw, runId, reply, count) {
  const events = retainedRunEvents(raw, runId);
  const terminals = events.filter(row => terminalEventNames.includes(row.eventName));
  assert.ok(terminals.length === 1 && terminals[0] === events.at(-1) && terminals[0].eventName === 'agui.done'
    && terminals[0].data?.request_id === runId, 'The image turn did not finish for the owner');
  const deltas = events.filter(row => row.eventName === 'agui.message.delta');
  assert.ok(deltas.length > 0 && deltas.every(row => row.data?.request_id === runId
    && typeof row.data?.delta?.text === 'string'), 'The image reply lost its owner run');
  assert.equal(deltas.map(row => row.data.delta.text).join(''), reply, 'The owner did not receive the metered peer reply');
  const artifacts = events.filter(row => row.eventName === 'agui.artifact' && row.data?.artifact_type === 'attempt_manifest');
  assert.equal(artifacts.length, count, 'The image turn has an unexpected number of provider attempts');
  const attempts = artifacts.map(({ data }) => {
    assert.ok(data.request_id === runId && typeof data.content === 'string', 'The bounded attempt lost its owner run');
    const attempt = JSON.parse(data.content);
    assert.ok(attempt.schema_version === 'uar.attempt-manifest.v1' && typeof attempt.attempt_id === 'string'
      && uuid.test(attempt.attempt_id) && attempt.attempt_id === data.metadata?.attempt_id
      && attempt.attempt_kind === 'primary' && attempt.outcome === 'completed' && attempt.submission === 'submitted',
    'The owner attempt is not a completed primary send');
    return attempt;
  });
  assert.equal(new Set(attempts.map(attempt => attempt.attempt_id)).size, count, 'A provider attempt was duplicated');
  return { attempts, events };
}

function completedPrimaryAttempt(raw, runId, reply) {
  return completedPrimaryAttempts(raw, runId, reply, 1).attempts[0];
}

function boundedPeerMeter(peer, expected) {
  assert.ok(peer?.peer === expected.peerId && peer.case === expected.caseId && peer.truncated === false
    && peer.model_sha256 === digest(expected.wireModel) && peer.stream === true
    && peer.messages_shape === 'array' && peer.messages.every(row => row.truncated === false),
  'The bounded wire observation came from a different endpoint, case or model');
  const images = peer.messages.flatMap(row => row.parts.filter(part => part.type === 'image_url'));
  assert.deepEqual(images.map(part => [part.mime, part.sha256, part.detail]),
    [['image/png', contextMediaImage.sha256, 'low']], 'The bounded peer did not receive the single original typed image');
  const meter = peer.bounded_image_meter;
  assert.ok(meter?.counting_revision === imageCountingRevision && sha256.test(meter.wire_sha256)
    && Number.isSafeInteger(meter.wire_bytes) && meter.wire_bytes > 0 && meter.wire_bytes <= 1024 * 1024
    && meter.image_sha256 === contextMediaImage.sha256 && meter.image_pixels === 4
    && meter.input_units === meter.wire_bytes + meter.image_pixels
    && meter.output_units === Buffer.byteLength(expected.reply)
    && Number.isSafeInteger(meter.output_ceiling) && meter.output_ceiling > 0
    && meter.output_units <= meter.output_ceiling && meter.output_ceiling <= expected.outputLimit,
  'The independently metered image and envelope do not fit the declared output policy');
  const ceilings = [peer.max_tokens, peer.max_completion_tokens].filter(value => value !== null);
  assert.deepEqual(ceilings, [meter.output_ceiling], 'The meter is outside the actual wire output ceiling');
  return meter;
}

export function checkContextMediaAllowances({ expected, runId, calls, dispatches, runBudget, sessionBudgetBefore, sessionBudgetAfter }) {
  function boundScope(call, scopeRow, scope, scopeId, tokenLimit) {
    const { owner, run_id: callRun } = call.admission.identity;
    assert.ok(typeof owner === 'string' && owner.length > 0 && callRun === runId && Array.isArray(call.admission.scopes),
      'The reservation omitted its owner accounting scopes');
    const matches = call.admission.scopes.filter(row => row.identity?.scope === scope && row.identity.scope_id === scopeId);
    assert.ok(matches.length === 1 && scopeRow?.identity?.owner === owner
      && matches[0].identity.owner === owner && scopeRow.identity.scope === scope
      && scopeRow.identity.scope_id === scopeId && Number.isSafeInteger(scopeRow.generation)
      && scopeRow.generation > 0 && scopeRow.generation === matches[0].generation
      && scopeRow.limits?.tokens === tokenLimit && scopeRow.reconciled === true,
    `The ${scope} accounting scope differs from the finite policy used by the call`);
  }
  const settledBefore = sessionBudgetBefore === null ? 0 : sessionBudgetBefore.settled_tokens;
  const reservedBefore = sessionBudgetBefore === null ? 0 : sessionBudgetBefore.reserved_tokens;
  assert.ok(calls.length > 0 && calls.length === dispatches.length
    && [settledBefore, reservedBefore].every(value => Number.isSafeInteger(value) && value >= 0),
  'The bounded sends did not retain their starting finite allowances');
  let used = 0;
  for (const [index, call] of calls.entries()) {
    const { reserved, reservationIdentitySha256 } = dispatches[index];
    assert.ok(durableCallIdentitySha256(call.admission.identity) === reservationIdentitySha256
      && call.admission.reserved_tokens === reserved && call.state === 'settled'
      && Number.isSafeInteger(call.observed_tokens) && call.observed_tokens >= 0,
    'The bounded send and settled reservation identify different calls');
    boundScope(call, runBudget, 'run', runId, expected.runTokenLimit);
    boundScope(call, sessionBudgetAfter, 'session', expected.sessionId, expected.sessionTokenLimit);
    if (sessionBudgetBefore !== null) boundScope(call, sessionBudgetBefore, 'session', expected.sessionId, expected.sessionTokenLimit);
    const sessionNeeded = settledBefore + reservedBefore + used + reserved;
    assert.ok(used + reserved <= expected.runTokenLimit && Number.isSafeInteger(sessionNeeded)
      && (expected.sessionTokenLimit === null || sessionNeeded <= expected.sessionTokenLimit),
    'The reservation exceeds the remaining run or session allowance');
    used += call.observed_tokens;
  }
  assert.ok(runBudget.settled_tokens === used && runBudget.reserved_tokens === 0 && runBudget.pending_calls === 0
    && sessionBudgetAfter.settled_tokens === settledBefore + used && sessionBudgetAfter.reserved_tokens === reservedBefore,
  'The run or session allowance did not reconcile with the bounded sends');
}

function checkBoundedExpectation(expected) {
  assert.ok(typeof expected?.sessionId === 'string' && uuid.test(expected.sessionId)
    && [expected.destination, expected.pricingModel, expected.wireModel, expected.profileId, expected.profileRevision,
      expected.modelRevision, expected.endpointKind, expected.settingsRevision, expected.wireContractId,
      expected.peerId, expected.caseId, expected.reply]
      .every(value => typeof value === 'string' && value.length > 0)
    && [expected.connectionFingerprint, expected.endpointFingerprint].every(value => sha256.test(value))
    && [expected.outputLimit, expected.runTokenLimit].every(value => Number.isSafeInteger(value) && value > 0)
    && /^[A-Za-z0-9_-]{1,64}$/.test(expected.caseId) && expected.reply === `controlled-success:${expected.caseId}`
    && (expected.sessionTokenLimit === null || (Number.isSafeInteger(expected.sessionTokenLimit) && expected.sessionTokenLimit > 0)),
  'The bounded image expectation lacks the exact route or admitted finite limits');
}

function durableCallIdentitySha256(identity) {
  const fields = [identity?.owner, identity?.run_id, identity?.call_id];
  assert.ok(fields.every(value => typeof value === 'string' && value.length > 0)
    && Number.isSafeInteger(identity.attempt) && identity.attempt > 0,
  'The owner accounting call identity is incomplete');
  // CallIdentity::key in persistence/accounting.rs records UTF-8 byte lengths.
  return digest([...fields.flatMap(value => [Buffer.byteLength(value), value]), identity.attempt].join(':'));
}

/** Reconcile three independent witnesses for the successful finite owned send. */
function checkBoundedDispatch({ expected, runId, attempt, meter, call }) {
  assert.deepEqual([attempt.destination_model, attempt.wire_model_alias, attempt.connection_fingerprint,
    attempt.profile?.id, attempt.profile?.revision, attempt.profile?.model_revision, attempt.profile?.endpoint_fingerprint,
    attempt.profile?.endpoint_kind, attempt.settings_revision, attempt.template?.wire_contract_id],
  [expected.destination, expected.wireModel, expected.connectionFingerprint, expected.profileId, expected.profileRevision,
    expected.modelRevision, expected.endpointFingerprint, expected.endpointKind, expected.settingsRevision,
    expected.wireContractId], 'The bounded send differs from the trusted host capture');
  const wire = attempt.final_wire;
  assert.ok(wire?.fit_guarantee === true && wire.serialized_request === true && wire.output_ceiling_enforced === true
    && wire.count_quality === 'exact' && wire.counting_revision === imageCountingRevision
    && wire.destination_model === expected.destination, 'The owner attempt lacks a proven image-and-envelope wire receipt');
  assert.deepEqual([wire.serialized_sha256, wire.serialized_bytes, wire.counted_input_tokens, wire.reserved_output_tokens],
    [meter.wire_sha256, meter.wire_bytes, meter.input_units, meter.output_ceiling], 'The owner wire proof disagrees with the peer meter');
  assert.deepEqual([attempt.actual_usage?.status, attempt.actual_usage?.input_tokens, attempt.actual_usage?.output_tokens],
    ['reported', meter.input_units, meter.output_units], 'The peer-declared actual usage was not retained by the owner');
  const reserves = [attempt.budgeting?.count_uncertainty_tokens, attempt.budgeting?.reserved_reasoning_tokens];
  assert.ok(reserves.every(value => Number.isSafeInteger(value) && value >= 0), 'The bounded attempt lost its policy reserves');
  const reserved = meter.input_units + meter.output_ceiling + reserves[0] + reserves[1];
  const ack = wire.durable_reservation;
  assert.ok(Number.isSafeInteger(reserved) && ack?.reserved_tokens === reserved
    && Number.isSafeInteger(ack.revision) && ack.revision >= 0, 'The host did not acknowledge the full pre-send reservation');
  assert.ok(call?.admission?.identity?.run_id === runId && typeof call.admission.identity.call_id === 'string'
    && call.admission.model === expected.pricingModel && call.admission.reserved_tokens === reserved
    && !call.admission.source_reservation && call.state === 'settled' && Number.isSafeInteger(call.revision)
    && call.revision > ack.revision && call.observed_tokens === meter.input_units + meter.output_units,
  'The durable owner record does not settle the acknowledged pre-send reservation');
  assert.equal(durableCallIdentitySha256(call.admission.identity), ack.call_identity_sha256,
    'The owner attempt acknowledged a different durable call identity');
  return { runId, attemptId: attempt.attempt_id, wireSha256: meter.wire_sha256, imageSha256: meter.image_sha256,
    countingRevision: meter.counting_revision, inputUnits: meter.input_units, outputUnits: meter.output_units,
    outputCeiling: meter.output_ceiling, reserved, reservationRevision: ack.revision,
    reservationIdentitySha256: ack.call_identity_sha256 };
}

export function checkContextMediaBoundedReceipt({ expected, runId, ownerEvents, peer, accountingCalls,
  runBudget, sessionBudgetBefore, sessionBudgetAfter }) {
  checkBoundedExpectation(expected);
  assert.ok(typeof runId === 'string' && id.test(runId), 'The bounded image capture is missing its owned run');
  const attempt = completedPrimaryAttempt(ownerEvents, runId, expected.reply);
  const meter = boundedPeerMeter(peer, expected);
  assert.ok(Array.isArray(accountingCalls) && accountingCalls.length === 1, 'The positive needs one owner accounting call');
  const [call] = accountingCalls;
  const dispatch = checkBoundedDispatch({ expected, runId, attempt, meter, call });
  checkContextMediaAllowances({ expected, runId, calls: [call], dispatches: [dispatch], runBudget, sessionBudgetBefore, sessionBudgetAfter });
  return dispatch;
}

function rewriteBoundedAttempt(copy, mutate) {
  const history = JSON.parse(copy.ownerEvents);
  const { data } = history.events.find(row => row.eventName === 'agui.artifact' && row.data?.artifact_type === 'attempt_manifest');
  const manifest = JSON.parse(data.content);
  mutate(manifest);
  data.content = JSON.stringify(manifest);
  copy.ownerEvents = JSON.stringify(history);
}

/** Challenge copies of the already collected native positive. This issues
 * no request and uses the same admission-bound expectation as the case. */
export function challengeContextMediaBoundedReceipt(capture) {
  const observation = checkContextMediaBoundedReceipt(capture);
  const controls = [
    ['text_estimate', copy => rewriteBoundedAttempt(copy, row => {
      row.final_wire.count_quality = 'approximate';
      row.final_wire.counting_revision = 'approximate-cl100k-json-v1';
    }), /lacks a proven image-and-envelope wire receipt/],
    ['substituted_endpoint', copy => rewriteBoundedAttempt(copy, row => {
      row.profile.endpoint_fingerprint = digest(`different:${row.profile.endpoint_fingerprint}`);
    }), /differs from the trusted host capture/],
    ['changed_image', copy => {
      copy.peer.messages.find(row => row.parts.some(part => part.type === 'image_url'))
        .parts.find(part => part.type === 'image_url').sha256 = digest('substituted image');
    }, /did not receive the single original typed image/],
    ['changed_detail', copy => {
      copy.peer.messages.find(row => row.parts.some(part => part.type === 'image_url'))
        .parts.find(part => part.type === 'image_url').detail = 'high';
    }, /did not receive the single original typed image/],
    ['altered_final_bytes', copy => rewriteBoundedAttempt(copy, row => {
      row.final_wire.serialized_sha256 = digest(`altered:${row.final_wire.serialized_sha256}`);
    }), /wire proof disagrees with the peer meter/],
    ['altered_output_ceiling', copy => rewriteBoundedAttempt(copy, row => {
      row.final_wire.reserved_output_tokens += 1;
    }), /wire proof disagrees with the peer meter/],
    ['unsupported_revision', copy => rewriteBoundedAttempt(copy, row => {
      row.final_wire.counting_revision = 'synthetic-image-envelope-v0';
    }), /lacks a proven image-and-envelope wire receipt/],
    ['short_reservation', copy => {
      rewriteBoundedAttempt(copy, row => { row.final_wire.durable_reservation.reserved_tokens -= 1; });
      copy.accountingCalls[0].admission.reserved_tokens -= 1;
    }, /did not acknowledge the full pre-send reservation/],
    ['substituted_reservation', copy => {
      copy.accountingCalls[0].admission.identity.call_id += '-copy';
    }, /acknowledged a different durable call identity/],
    ['nonfinancial_send', copy => { copy.runBudget.limits.tokens = null; }, /differs from the finite policy used by the call/],
  ];
  const rejections = controls.map(([name, mutate, reason]) => {
    const copy = structuredClone(capture);
    mutate(copy);
    assert.throws(() => checkContextMediaBoundedReceipt(copy), reason, `The copied control did not reject ${name}`);
    return name;
  });
  return { ...observation, rejections };
}

const rootAttemptKinds = ['primary', 'graph_router', 'non_streaming'];
const auxiliaryAttemptKinds = ['classifier', 'summary', 'knowledge_claims'];

function refusalAttempts(events, runId, terminalEventId, expectedRootAttemptKind, expectedRootRoute) {
  const attempts = [];
  const identities = new Set();
  for (const event of events) {
    const { data } = event;
    if (event.eventName !== 'agui.artifact' || data?.artifact_type !== 'attempt_manifest') continue;
    assert.ok(event.eventId < terminalEventId && data.request_id === runId && typeof data.content === 'string',
      'The attempt receipt must precede the matching owner refusal');
    const row = JSON.parse(data.content);
    assert.ok(row.schema_version === 'uar.attempt-manifest.v1' && typeof row.attempt_id === 'string' && uuid.test(row.attempt_id)
      && row.attempt_id === data.metadata?.attempt_id && !identities.has(row.attempt_id),
    'The retained attempt journal lost its original identity');
    identities.add(row.attempt_id);
    assert.ok([...rootAttemptKinds, ...auxiliaryAttemptKinds].includes(row.attempt_kind),
      'The finite-image refusal entered a retry, failover or unknown attempt path');
    assert.equal(row.submission, 'not_submitted', 'The owner receipt did not establish a local refusal');
    if (rootAttemptKinds.includes(row.attempt_kind)) {
      assert.equal(row.outcome, 'local_refusal', 'A selected root needs its positive local-refusal receipt');
      assert.ok(expectedRootRoute && row.destination_model === expectedRootRoute.destination
        && row.connection_fingerprint === expectedRootRoute.connectionFingerprint,
      'The selected local refusal used a different destination or connection');
    }
    attempts.push({ eventId: event.eventId, attemptId: row.attempt_id, kind: row.attempt_kind,
      outcome: row.outcome, submission: row.submission, receiptSha256: digest(data.content),
      destination: row.destination_model, connectionFingerprint: row.connection_fingerprint });
  }
  assert.deepEqual(attempts.filter(attempt => rootAttemptKinds.includes(attempt.kind)).map(attempt => attempt.kind),
    expectedRootAttemptKind === null ? [] : [expectedRootAttemptKind],
    'The owner attempt journal does not match the admitted refusal path');
  return attempts;
}

function refusalOwnerEvidence(ownerEvents, runId, expectedRootAttemptKind, expectedRootRoute) {
  const events = retainedRunEvents(ownerEvents, runId);
  const [error, closure, ...otherTerminals] = events.filter(row => terminalEventNames.includes(row.eventName));
  // Ordinary runs can publish a bare RunDone to close after a refusal.
  // A cancel, a second diagnostic, or any usage-bearing close contradicts this refusal.
  assert.ok(error?.eventName === 'agui.error' && otherTerminals.length === 0 && (!closure
    || (closure.eventName === 'agui.done' && closure === events.at(-1)
      && closure.data?.kind === 'done' && closure.data?.request_id === runId && closure.data?.usage === undefined)),
  'The context media refusal contains a conflicting terminal');
  const { eventId, data } = error;
  assert.deepEqual([data?.request_id, data?.code, data?.message], [runId, 'unsupported_count', unsupportedImageBound],
    'The owner-visible refusal did not report the missing image counting bound');
  const attempts = refusalAttempts(events, runId, eventId, expectedRootAttemptKind, expectedRootRoute);
  return { eventId, code: data.code, message: data.message, eventsSha256: digest(ownerEvents), attempts };
}

/** Reconcile the individually sealed owner, retained-media and zero-arrival
 * observations. Entry, effective policy and venue are supplied by the case. */
export function checkContextMediaRefusalReceipt({ capture, seed, agentId = seed.agentId, agentRevision, contextStrategy,
  graphGrant, expectedRootAttemptKind, expectedRootRoute, expectedPeers }) {
  const { runId, ownerEvents, ownerRun, ownerRunSha256, ownerRefusal, original, history, dispatchSettlementSha256,
    observedProtocol, peerGenerations, arrivals } = capture;
  assert.ok(id.test(runId ?? '') && runId !== seed.seedRunId && sha256.test(ownerRunSha256 ?? '')
    && sha256.test(dispatchSettlementSha256 ?? '') && observedProtocol === 'chat_completions',
  'The media refusal lacks its separate owner run or joined dispatch evidence');
  const run = JSON.parse(ownerRun);
  assert.ok(revision.test(agentRevision) && digest(ownerRun) === ownerRunSha256
    && run.agent_revision === agentRevision && run.status === 'error' && run.run_id === runId
    && run.conversation_id === seed.sessionId && run.agent_id === agentId,
  'The settled owner run does not confirm this exact refusal');
  if (contextStrategy !== undefined) {
    assert.deepEqual([run.effective_run_policy?.context_strategy, run.effective_run_policy?.provenance?.context_strategy],
      [contextStrategy, 'agent'], 'The owner run did not use the exact roster strategy from its agent');
  }
  assertTypedMediaSeed(seed);
  assert.ok([original, history].every(witness => witness?.imageSha256 === contextMediaImage.sha256
      && witness.userMessageId === seed.userMessageId && sha256.test(witness.retainedHistorySha256)),
  'The exact original typed image was not retained across the refusal');
  const observed = refusalOwnerEvidence(ownerEvents, runId, expectedRootAttemptKind, expectedRootRoute);
  assert.deepEqual(ownerRefusal, observed, 'The refusal projection does not match the retained owner events');
  assert.equal(Boolean(graphGrant), expectedRootAttemptKind === 'graph_router', 'The graph refusal must bind its protected owner history');
  if (graphGrant) {
    assert.ok(agentId === 'orchestrator-agent' && expectedRootAttemptKind === 'graph_router'
      && graphGrant.agentRevision === agentRevision && graphGrant.sessionId === seed.sessionId,
    'Graph media refusal is outside the admitted graph owner and agent');
    assert.deepEqual(history.graphGrant, graphGrant, 'The graph refusal lacks its durable enrollment observation');
    const events = retainedRunEvents(ownerEvents, runId);
    const graph = events.filter(row => row.eventName === 'agui.runtime.step');
    assert.deepEqual(graph.map(({ eventId, data }) => [data.request_id, data.graph?.run_id, data.graph?.node_id,
      data.graph?.iteration, data.step, data.status, eventId < observed.eventId]), [
      [runId, runId, 'router', 1, 1, 'started', true],
      [runId, runId, 'router', 1, 1, 'failed', true],
    ], 'The graph router did not start and refuse on its actual node');
    assert.ok(events.every(row => !row.eventName.startsWith('agui.subagent.')), 'The refused graph started a child');
  }
  assert.ok(expectedPeers.length > 0 && new Set(expectedPeers).size === expectedPeers.length
    && expectedPeers.every(peer => id.test(peer)), 'The refusal case needs exact owned peers');
  assert.deepEqual(Object.keys(peerGenerations).sort(), [...expectedPeers].sort(), 'The refusal evidence lost an owned peer generation');
  assert.ok(Object.values(peerGenerations).every(generation => sha256.test(generation)), 'The refusal peer generation is missing');
  assert.deepEqual(arrivals.map(row => row.peer), expectedPeers, 'The refusal evidence lost an independent peer counter');
  for (const { before, after, cursorBefore, cursorAfter } of arrivals) {
    assert.ok(Number.isSafeInteger(before) && before >= 0 && after === before
      && Number.isSafeInteger(cursorBefore) && cursorBefore >= 0 && cursorAfter === cursorBefore,
    'The failed context media run reached an owned provider or lost the observation cursor');
  }
  return { runId, ownerRefusal: observed, imageSha256: history.imageSha256, arrivals };
}

export function challengeContextMediaRefusalReceipt(input) {
  const observation = checkContextMediaRefusalReceipt(input);
  function rewriteEvents(copy, mutate) {
    const raw = JSON.parse(copy.ownerEvents);
    mutate(raw.events);
    copy.ownerEvents = JSON.stringify(raw);
  }
  const controls = [
    ['stripped_image', ({ seed }) => { seed.parts[1].type = 'text'; }, /source seed does not bind the exact original typed image/],
    ['lost_history_image', ({ capture }) => { delete capture.history.imageSha256; }, /exact original typed image was not retained/],
    ['generic_error', ({ capture }) => rewriteEvents(capture, events => {
      events.find(row => row.eventName === 'agui.error').data.code = 'provider_error';
    }), /did not report the missing image counting bound/],
    ['conflicting_terminal', ({ capture }) => rewriteEvents(capture, events => {
      events.push({ eventId: events.at(-1).eventId + 1, eventName: 'agui.cancelled',
        data: { request_id: capture.runId, kind: 'cancelled' } });
    }), /contains a conflicting terminal/],
    ['observed_send', ({ capture }) => { capture.arrivals[0].after += 1; }, /reached an owned provider/],
    ...['retry', 'fallback'].map(kind => [`unadmitted_${kind}`, ({ capture }) => rewriteEvents(capture, events => {
      const index = events.findIndex(row => row.eventName === 'agui.error');
      const eventId = events[index].eventId;
      const attemptId = '00000000-0000-0000-0000-000000000000';
      for (const row of events.slice(index)) row.eventId += 1;
      events.splice(index, 0, { eventId, eventName: 'agui.artifact', data: { request_id: capture.runId,
        artifact_type: 'attempt_manifest', metadata: { attempt_id: attemptId }, content: JSON.stringify({
          schema_version: 'uar.attempt-manifest.v1', attempt_id: attemptId, attempt_kind: kind,
        }) } });
    }), /entered a retry, failover or unknown attempt path/]),
  ];
  if (input.graphGrant) {
    controls.push(['changed_graph_grant', ({ capture }) => { capture.history.graphGrant.sessionId = 'other-session'; },
      /lacks its durable enrollment observation/]);
    controls.push(['changed_graph_prefix_digest', ({ capture }) => {
      capture.history.graphGrant.prefixSha256 = digest('substituted image-bearing prefix');
    }, /lacks its durable enrollment observation/]);
    controls.push(['changed_graph_node', ({ capture }) => {
      rewriteEvents(capture, events => {
        events.find(row => row.eventName === 'agui.runtime.step').data.graph.node_id = 'selected-agent';
      });
      capture.ownerRefusal.eventsSha256 = digest(capture.ownerEvents);
    }, /did not start and refuse on its actual node/]);
  }
  const rejections = controls.map(([name, mutate, reason]) => {
    const copy = structuredClone(input);
    mutate(copy);
    assert.throws(() => checkContextMediaRefusalReceipt(copy), reason,
      `The copied refusal control did not reject ${name}`);
    return name;
  });
  return { ...observation, rejections };
}

/** Collect image retention and arrivals at the owned Chat Completions peers.
 * Before invoking, the host qualifies the effective root and fallback routes
 * and confines them to these peers. The invocation returns its run ID after
 * the owner terminal. The host settles even if admission returned no ID. */
export async function captureWarmContextMediaRefusalArrivals({ scope, seed, ownedPeers, agentId, agentRevision,
  contextStrategy, graphGrant, expectedRootAttemptKind, expectedRootRoute, invokeOwnedAttempt, settleOwnedAttempt,
  observePeerGenerations, terminalSignal, expectedPeerBaseline, observeToolLoop }) {
  const { signal } = scope;
  signal.throwIfAborted();
  assert.ok(typeof agentId === 'string' && id.test(agentId) && revision.test(agentRevision)
    && (expectedRootAttemptKind === null || rootAttemptKinds.includes(expectedRootAttemptKind))
    && (expectedRootAttemptKind === null ? expectedRootRoute === null
      : typeof expectedRootRoute?.destination === 'string' && sha256.test(expectedRootRoute.connectionFingerprint))
    && terminalSignal instanceof AbortSignal && terminalSignal !== signal
    && [invokeOwnedAttempt, settleOwnedAttempt, observePeerGenerations].every(value => typeof value === 'function'),
  'Context media refusal is missing its owned action, settlement or peer identities');
  const peers = contextMediaPeers(ownedPeers);
  const request = ownerRequest(scope);
  const original = await observeRetainedContextMedia(scope, seed);
  const inventoryBefore = await readOwnedProviderInventory(request, peers);
  const generations = structuredClone(await observePeerGenerations(signal));
  assert.deepEqual(Object.keys(generations).sort(), [...peers.keys()].sort(), 'The peer owner omitted a generation identity');
  assert.ok(Object.values(generations).every(value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value)),
    'The peer owner must bind each counter to an exact process generation');
  const before = await observedPeers(peers, signal);
  if (expectedPeerBaseline) {
    const { peerId, generation, arrivals, cursor } = expectedPeerBaseline;
    assert.ok(peers.size === 1 && peers.has(peerId) && generations[peerId] === generation
      && before[peerId].counts.chat_arrivals === arrivals && before[peerId].observation_count === cursor,
    'The provider peer received another request after the bounded source');
  }
  const routeInventory = providers => providers.map(({ id, base_url, models }) =>
    [id, base_url, models.map(model => [model.id, model.enabled, model.supports_vision])]);
  let runId = null;
  let ownerRun;
  let ownerEvents;
  let ownerRefusal;
  let toolLoop;
  let history;
  let settlement;
  let workFailure;
  let workCompleted = false;
  try {
    const admitted = await invokeOwnedAttempt(signal);
    assert.ok(typeof admitted === 'string' && id.test(admitted) && admitted !== seed.seedRunId,
      'The context media refusal must identify its actual later run');
    runId = admitted;
    ownerRun = await readOwnedRun(request, { runId, sessionId: scope.sessionId, agentId, agentRevision, signal, status: 'error' });
    ownerEvents = await readRetainedTerminalEvents(request, runId, signal);
    ownerRefusal = refusalOwnerEvidence(ownerEvents, runId, expectedRootAttemptKind, expectedRootRoute);
    if (observeToolLoop) toolLoop = await observeToolLoop(request, runId);
    history = await observeRetainedContextMedia(scope, seed, graphGrant);
    const inventoryAfter = await readOwnedProviderInventory(request, peers);
    assert.deepEqual(routeInventory(inventoryAfter.providers), routeInventory(inventoryBefore.providers),
      'The enabled media routes changed during the potential send window');
    signal.throwIfAborted();
    workCompleted = true;
  } catch (error) {
    workFailure = error;
    throw error;
  } finally {
    try {
      settlement = await settleOwnedAttempt(runId, terminalSignal, { workCompleted });
      assert.ok(settlement?.runId === runId && settlement?.dispatchSettled === true
        && /^[a-f0-9]{64}$/.test(settlement.evidenceSha256),
      'Context media needs the native host to settle dispatch before the final peer readback');
    } catch (error) {
      if (workFailure !== undefined) {
        throw new AggregateError([workFailure, error], 'Context media observation failed and dispatch settlement is unresolved');
      }
      throw error;
    }
  }
  terminalSignal.throwIfAborted();
  const after = await observedPeers(peers, terminalSignal);
  assert.deepEqual(await observePeerGenerations(terminalSignal), generations, 'An owned peer restarted during the refusal observation');
  assert.deepEqual(changed({ peers, evidence: { observations: [] } }, before, after), [],
    'The failed context media run reached an owned provider');
  const capture = { runId, ownerRun, ownerRunSha256: digest(ownerRun), ownerEvents, ownerRefusal, original, history,
    ...(observeToolLoop && { toolLoop }),
    dispatchSettlementSha256: settlement.evidenceSha256,
    observedProtocol: 'chat_completions',
    peerGenerations: generations,
    arrivals: [...peers.keys()].map(peer => ({ peer, before: before[peer].counts.chat_arrivals, after: after[peer].counts.chat_arrivals,
      cursorBefore: before[peer].observation_count, cursorAfter: after[peer].observation_count })) };
  checkContextMediaRefusalReceipt({ capture, seed, agentId, agentRevision, contextStrategy, graphGrant,
    expectedRootAttemptKind, expectedRootRoute, expectedPeers: [...peers.keys()] });
  return capture;
}

/** Collect a finite positive from the same original typed history. The native
 * supervisor owns the exact startup manifest, peer and settlement callbacks. */
export async function captureWarmContextMediaBounded({ scope, seed, ownedPeers, agentId, agentRevision, expected,
  readOwnedBinding, invokeOwnedAttempt, settleOwnedAttempt, observePeerGenerations, terminalSignal }) {
  const { signal } = scope;
  signal.throwIfAborted();
  checkBoundedExpectation(expected);
  assert.ok(expected?.sessionId === scope.sessionId && id.test(agentId) && revision.test(agentRevision)
    && terminalSignal instanceof AbortSignal && terminalSignal !== signal
    && [readOwnedBinding, invokeOwnedAttempt, settleOwnedAttempt, observePeerGenerations].every(value => typeof value === 'function'),
  'The bounded image fixture is outside its owned session or lifecycle');
  const peers = contextMediaPeers(ownedPeers);
  assert.ok(peers.has(expected.peerId), 'The bounded media endpoint is not an owned peer');
  const base = peers.get(expected.peerId).wireUrl;
  assert.equal(digest(base.replace(/\/$/, '')), expected.endpointFingerprint,
    'The bounded media profile is for a different loopback endpoint');
  const startup = await readOwnedBinding(signal);
  const readbackKeys = ['destination', 'pricingModel', 'wireModel', 'connectionFingerprint', 'endpointFingerprint', 'profileId',
    'profileRevision', 'modelRevision', 'endpointKind', 'settingsRevision', 'wireContractId',
    'outputLimit', 'runTokenLimit', 'sessionTokenLimit'];
  assert.deepEqual(readbackKeys.map(key => startup?.[key]), readbackKeys.map(key => expected[key]),
    'The native host did not qualify the exact profile and finite policy before the send');
  assert.ok(startup.agentId === agentId && startup.agentRevision === agentRevision
    && startup.countingRevision === imageCountingRevision && startup.transportMaxRetries === 0
    && sha256.test(startup.policyManifestSha256)
    && sha256.test(startup.runtimeConfigSha256), 'The native bounded-image startup binding is incomplete');
  const request = ownerRequest(scope);
  const original = await observeRetainedContextMedia(scope, seed);
  const inventory = await readOwnedProviderInventory(request, peers);
  const [providerId, modelId] = expected.destination.split('/');
  assert.ok(modelId === expected.wireModel && inventory.providers.some(provider => provider.id === providerId
    && provider.base_url === base && provider.models?.some(model => model.id === modelId && model.enabled && model.supports_vision)),
  'The bounded media model is not enabled on its exact owned peer');
  const sessionPath = `/api/uar/accounting/scopes/session/${scope.sessionId}`;
  const sessionBudgetBefore = await readSessionBudget(request, scope.sessionId);
  const generations = structuredClone(await observePeerGenerations(signal));
  assert.deepEqual(Object.keys(generations).sort(), [...peers.keys()].sort(), 'Expected one generation identity per owned peer');
  assert.ok(Object.values(generations).every(value => sha256.test(value)), 'Owned peer generation identity is missing');
  const before = await observedPeers(peers, signal);
  let runId = null;
  let run;
  let ownerEvents;
  let accountingCalls;
  let runBudget;
  let sessionBudgetAfter;
  let history;
  let settlement;
  let workFailure;
  let workCompleted = false;
  const jsonAt = async path => JSON.parse(await readBody(await request(path, 'application/json'), 'application/json'));
  try {
    const admitted = await invokeOwnedAttempt(signal);
    assert.ok(typeof admitted === 'string' && id.test(admitted) && admitted !== seed.seedRunId,
      'The bounded media positive needs an independent later run');
    runId = admitted;
    run = await readOwnedRun(request, { runId, sessionId: scope.sessionId, agentId, agentRevision, signal, status: 'done' });
    const runReadback = JSON.parse(run);
    assert.deepEqual([runReadback.effective_model?.provider_id, runReadback.effective_model?.model_id], [providerId, modelId],
      'The completed owner run changed the bounded destination');
    ownerEvents = await readRetainedTerminalEvents(request, runId, signal);
    [accountingCalls, runBudget, sessionBudgetAfter, history] = await Promise.all([
      jsonAt(`/api/uar/accounting/calls/${runId}`),
      jsonAt(`/api/uar/accounting/scopes/run/${runId}`),
      jsonAt(sessionPath),
      observeRetainedContextMedia(scope, seed),
    ]);
    const current = await readOwnedProviderInventory(request, peers);
    assert.equal(digest(current.raw), digest(inventory.raw), 'The bounded provider inventory changed during the send');
    workCompleted = true;
  } catch (error) {
    workFailure = error;
    throw error;
  } finally {
    try {
      settlement = await settleOwnedAttempt(runId, terminalSignal, { workCompleted });
      assert.ok(settlement?.runId === runId && settlement.dispatchSettled === true && sha256.test(settlement.evidenceSha256),
        'The bounded fixture owner did not settle the actual dispatch');
    } catch (error) {
      if (workFailure !== undefined) throw new AggregateError([workFailure, error], 'Bounded media work and dispatch settlement failed');
      throw error;
    }
  }
  terminalSignal.throwIfAborted();
  const after = await observedPeers(peers, terminalSignal);
  assert.deepEqual(await observePeerGenerations(terminalSignal), generations, 'An owned media peer restarted during the send');
  const arrivals = changed({ peers, evidence: { observations: [] } }, before, after);
  assert.equal(arrivals.length, 1, 'The bounded image positive needs exactly one captured HTTP arrival');
  const evidence = { runId, ownerEvents, peer: arrivals[0], accountingCalls, runBudget, sessionBudgetBefore, sessionBudgetAfter };
  const observation = checkContextMediaBoundedReceipt({ expected, ...evidence });
  return { ...evidence, observation, original, history, ownerRun: run, ownerRunSha256: digest(run), peerGenerations: generations,
    arrivalWindow: peerArrivalWindow(before, after, expected.peerId),
    startupPolicySha256: startup.policyManifestSha256, runtimeConfigSha256: startup.runtimeConfigSha256,
    providerInventorySha256: digest(inventory.raw), dispatchSettlementSha256: settlement.evidenceSha256 };
}

/** Produce the bounded source turn for one durable resume. The owned peer
 * must see the original image in both openings and a complete tool exchange. */
export async function captureBoundedMediaCheckpointSource({ scope, seed, agentRevision, expected, peer, tool, marker,
  invokeOwnedAttempt, observeToolLoop }) {
  checkBoundedExpectation(expected);
  const { signal, sessionId } = scope;
  assert.equal(sessionId, expected.sessionId, 'The bounded checkpoint source changed its image session');
  const peers = contextMediaPeers([peer]);
  assert.equal(digest(peers.get(peer.id).wireUrl), expected.endpointFingerprint, 'The checkpoint provider changed endpoints');
  const request = ownerRequest(scope);
  await observeRetainedContextMedia(scope, seed);
  await readOwnedProviderInventory(request, peers);
  const sessionBudgetBefore = observeToolLoop ? await readSessionBudget(request, sessionId) : null;
  const generation = peer.liveGeneration();
  const before = await observedPeers(peers, signal);
  const runId = await invokeOwnedAttempt(signal);
  assert.ok(id.test(runId ?? '') && runId !== seed.seedRunId, 'The bounded checkpoint source has no distinct native run');
  const inspection = await readOwnedRun(request, { runId, sessionId, agentId: seed.agentId, agentRevision, signal, status: 'done' });
  const ownerEvents = await readRetainedTerminalEvents(request, runId, signal);
  const { attempts, events } = completedPrimaryAttempts(ownerEvents, runId, expected.reply, 2);
  const toolEvents = events.filter(row => row.eventName === 'agui.tool_result');
  assert.ok(toolEvents.length === 1 && toolEvents[0].data?.request_id === runId
    && toolEvents[0].data.id === tool.callId && toolEvents[0].data.name === tool.name && toolEvents[0].data.success === true,
  'The bounded source did not complete its sole owned tool in this run');
  const iteration = observeToolLoop && {
    projection: await observeToolLoop(request, runId),
    attemptSteps: attempts.map(attempt => ({ attemptId: attempt.attempt_id, step: attempt.step })),
    toolResultEventId: toolEvents[0].eventId,
    terminalEventId: events.at(-1).eventId,
    ownerRun: inspection,
  };
  const jsonAt = async path => JSON.parse(await readBody(await request(path, 'application/json'), 'application/json'));
  const [accounting, runBudget, after, sessionBudgetAfter] = await Promise.all([
    jsonAt(`/api/uar/accounting/calls/${runId}`), jsonAt(`/api/uar/accounting/scopes/run/${runId}`), observedPeers(peers, signal),
    observeToolLoop && readSessionBudget(request, sessionId),
  ]);
  const arrivals = changed({ peers, evidence: { observations: [] } }, before, after);
  assert.ok(arrivals.length === 2 && accounting.length === 2 && peer.liveGeneration() === generation,
    'The bounded source did not retain both independent arrivals and settled calls');
  const toolReply = JSON.stringify([{ index: 0, id: tool.callId, type: 'function',
    function: { name: tool.name, arguments: JSON.stringify({ marker }) } }]);
  const outputs = [['tool_calls', toolReply], ['stop', expected.reply]];
  let used = 0;
  const orderedCalls = [];
  const dispatches = arrivals.map((arrival, index) => {
    const [kind, reply] = outputs[index];
    const meter = boundedPeerMeter(arrival, { ...expected, reply });
    assert.deepEqual([meter.output_kind, meter.output_sha256], [kind, digest(reply)], 'The provider peer did not meter the exact checkpoint reply');
    const matching = attempts.filter(attempt => attempt.final_wire?.serialized_sha256 === meter.wire_sha256);
    assert.equal(matching.length, 1, 'The checkpoint wire is outside its actual owner attempt');
    const [attempt] = matching;
    const call = accounting.find(call => durableCallIdentitySha256(call.admission?.identity)
      === attempt.final_wire.durable_reservation?.call_identity_sha256);
    const dispatch = checkBoundedDispatch({ expected, runId, attempt, meter, call });
    orderedCalls.push(call);
    const scope = call.admission.scopes.find(row => row.identity?.scope === 'run' && row.identity.scope_id === runId);
    assert.ok(scope?.identity.owner === runBudget.identity?.owner && scope.generation === runBudget.generation
      && dispatch.reserved + used <= expected.runTokenLimit, 'The checkpoint source overspent its remaining run allowance');
    used += call.observed_tokens;
    return dispatch;
  });
  assert.ok(new Set(dispatches.map(row => row.reservationIdentitySha256)).size === 2 && runBudget.identity?.scope === 'run'
    && runBudget.identity.scope_id === runId && runBudget.limits?.tokens === expected.runTokenLimit && runBudget.reconciled === true
    && runBudget.settled_tokens === used && runBudget.reserved_tokens === 0 && runBudget.pending_calls === 0,
  'The bounded checkpoint source reused a call or has unresolved durable liability');
  if (iteration) {
    assert.ok(sessionBudgetAfter, 'The bounded iteration did not settle a session budget');
    iteration.accounting = { calls: orderedCalls, runBudget, sessionBudgetBefore, sessionBudgetAfter };
    checkContextMediaAllowances({ expected, runId, dispatches, ...iteration.accounting });
  }
  return { runId, dispatches, ownerRunSha256: digest(inspection), ownerEventsSha256: digest(ownerEvents),
    ...(iteration && { iteration }),
    peerBaseline: { peerId: peer.id, generation, arrivals: after[peer.id].counts.chat_arrivals, cursor: after[peer.id].observation_count } };
}

export function checkContextMediaTextReceipt({ expected, agentId, agentRevision, capture }) {
  checkBoundedExpectation(expected);
  const { runId, ownerRun, ownerEvents, peer, accountingCalls, runBudget, sessionBudgetAfter } = capture;
  assert.ok(typeof runId === 'string' && id.test(runId) && revision.test(agentRevision),
    'Finite text control omitted its native run or agent revision');
  const run = JSON.parse(ownerRun);
  assert.deepEqual([run.run_id, run.conversation_id, run.agent_id, run.agent_revision, run.status],
    [runId, expected.sessionId, agentId, agentRevision, 'done'], 'The finite text owner run changed');
  const attempt = completedPrimaryAttempt(ownerEvents, runId, expected.reply);
  const wire = attempt.final_wire;
  assert.deepEqual([attempt.destination_model, attempt.connection_fingerprint, attempt.profile?.endpoint_fingerprint],
    [expected.destination, expected.connectionFingerprint, expected.endpointFingerprint],
    'The finite text control used a different selected route');
  assert.ok(wire?.fit_guarantee === true && wire.output_ceiling_enforced === true && wire.count_quality === 'exact'
    && wire.counting_revision === 'exact-cl100k-json-v1' && wire.reserved_output_tokens === expected.outputLimit
    && Number.isSafeInteger(wire.counted_input_tokens) && wire.counted_input_tokens > 0 && sha256.test(wire.serialized_sha256),
  'The finite text control lacks its exact bounded text preparation');
  assert.ok(peer?.peer === expected.peerId && peer.case === expected.caseId
    && peer.model_sha256 === digest(expected.wireModel) && peer.stream === true
    && peer.truncated === false && peer.messages_shape === 'array' && peer.messages.length > 0
    && peer.messages.every(row => row.truncated === false && row.parts.every(part => part.type === 'text')),
  'The finite text control needs one text-only arrival at the exact owned peer');
  const [call] = accountingCalls;
  const reserved = wire.counted_input_tokens + wire.reserved_output_tokens;
  assert.ok(Number.isSafeInteger(reserved) && accountingCalls.length === 1 && call.state === 'settled'
    && call.admission?.identity?.run_id === runId && call.admission.model === expected.pricingModel
    && !call.admission.source_reservation && call.admission.reserved_tokens === reserved && call.observed_tokens === 2
    && attempt.actual_usage?.status === 'reported' && attempt.actual_usage.input_tokens === 1 && attempt.actual_usage.output_tokens === 1,
  'The finite text control lacks its settled owner liability');
  checkContextMediaAllowances({ expected, runId, calls: [call], runBudget, sessionBudgetBefore: null, sessionBudgetAfter,
    dispatches: [{ reserved, reservationIdentitySha256: durableCallIdentitySha256(call.admission.identity) }] });
  return { runId, attemptId: attempt.attempt_id, reserved, wireSha256: wire.serialized_sha256,
    ownerRunSha256: digest(ownerRun), ownerEventsSha256: digest(ownerEvents),
    peerSha256: digest(JSON.stringify(peer)), accountingSha256: digest(JSON.stringify(accountingCalls)) };
}

/** Observe a successful text turn under the refusal arm's exact finite policy. */
export async function captureFiniteContextTextControl({ scope, ownedPeers, agentId, agentRevision, expected, invokeOwnedAttempt }) {
  const { signal, sessionId } = scope;
  assert.equal(expected.sessionId, sessionId, 'Finite text control changed its independent owner session');
  checkBoundedExpectation(expected);
  signal.throwIfAborted();
  const peers = contextMediaPeers(ownedPeers);
  const request = ownerRequest(scope);
  const before = await observedPeers(peers, signal);
  const runId = await invokeOwnedAttempt(signal);
  assert.ok(typeof runId === 'string' && id.test(runId), 'Finite text control omitted its native run ID');
  const ownerRun = await readOwnedRun(request, { runId, sessionId, agentId, agentRevision, signal, status: 'done' });
  const ownerEvents = await readRetainedTerminalEvents(request, runId, signal);
  const after = await observedPeers(peers, signal);
  const arrivals = changed({ peers, evidence: { observations: [] } }, before, after);
  const [peer] = arrivals;
  assert.equal(arrivals.length, 1, 'The finite text control needs exactly one owned arrival');
  const jsonAt = async path => JSON.parse(await readBody(await request(path, 'application/json'), 'application/json'));
  const [accountingCalls, runBudget, sessionBudgetAfter] = await Promise.all([
    jsonAt(`/api/uar/accounting/calls/${runId}`),
    jsonAt(`/api/uar/accounting/scopes/run/${runId}`),
    jsonAt(`/api/uar/accounting/scopes/session/${sessionId}`),
  ]);
  const capture = { runId, sessionId, ownerRun, ownerEvents, peer, accountingCalls, runBudget, sessionBudgetAfter,
    arrivalWindow: peerArrivalWindow(before, after, expected.peerId) };
  const observation = checkContextMediaTextReceipt({ expected, agentId, agentRevision, capture });
  return { ...capture, observation };
}

/** Seed real typed history in the separately admitted media-capability lane.
 * The owned peer supplies its independent arrival journal. Its successful
 * seed does not certify a finite media accounting bound. */
export async function captureContextMediaSeed({ baseUrl, workspaceId, sessionId, agentId, agentRevision,
  providerId, wireModel, selectedPeerId, ownedPeers, imageBytes, seedCaseId, signal }) {
  signal.throwIfAborted();
  assert.ok([agentId, providerId, wireModel].every(value => typeof value === 'string' && id.test(value))
    && uuid.test(sessionId) && revision.test(agentRevision) && imageBytes instanceof Uint8Array
    && digest(imageBytes) === contextMediaImage.sha256,
  'Context media seed is outside the frozen candidate fixture');
  const peers = contextMediaPeers(ownedPeers);
  assert.ok(peers.has(selectedPeerId), 'The selected media peer is outside the admitted fixture');
  const scope = { baseUrl, workspaceId, sessionId, signal };
  const request = ownerRequest(scope);
  const { raw: inventory, providers } = await readOwnedProviderInventory(request, peers);
  const selected = providers.filter(entry => entry.id === providerId);
  assert.ok(selected.length === 1 && selected[0].base_url === peers.get(selectedPeerId).wireUrl
    && selected[0].models.some(model => model.id === wireModel && model.enabled && model.supports_vision),
  'The selected bound media model is unavailable on its named peer');
  const providerReadback = await readBody(await request(`/api/uar/providers/${providerId}`, 'application/json'), 'application/json');
  const provider = JSON.parse(providerReadback);
  assert.deepEqual([provider.id, provider.base_url, provider.enabled, provider.credential_configured],
    [providerId, peers.get(selectedPeerId).wireUrl, true, false], 'The registered model verification is outside the selected peer');
  const verification = provider.model_verifications?.[wireModel];
  assert.match(verification?.configuration_digest ?? '', /^[a-f0-9]{64}$/,
    'Native chat requires an independently provisioned current model verification');
  const agentReadback = await readBody(await request(`/api/agents/${agentId}`, 'application/json'), 'application/json');
  const agent = JSON.parse(agentReadback);
  assert.deepEqual([agent.id, agent.extensions?.['uar.catalog']?.revision, agent.policy?.provider],
    [agentId, agentRevision, { default: { provider: providerId, model: wireModel }, fallbacks: [] }],
  'The registered media agent is outside its admitted provider route');

  const fresh = await request(`/api/uar/sessions/${sessionId}`, 'application/json');
  await fresh.body?.cancel();
  assert.equal(fresh.status, 404, 'Context media seed session already exists or could not be read');
  // Native model verification can make an earlier probe. Measure the delta
  // from the admission boundary instead of demanding a pristine peer log.
  const before = await observedPeers(peers, signal);
  const turnId = randomUUID();
  const userMessageId = randomUUID();
  const caseId = seedCaseId ?? turnId;
  assert.ok(typeof caseId === 'string' && /^[A-Za-z0-9_-]{1,64}$/.test(caseId), 'Invalid context media seed case identity');
  const message = `UAR_CASE:${caseId} Describe the colors in this synthetic image.`;
  const imageUrl = `data:image/png;base64,${Buffer.from(imageBytes).toString('base64')}`;
  const content = [{ type: 'text', text: message }, { type: 'image_url', image_url: { url: imageUrl, detail: 'low' } }];
  const response = await request('/api/chat/completion', 'text/event-stream', {
    agent_id: agentId, model: `${providerId}/${wireModel}`, session_id: sessionId, client_turn_id: turnId, user_message_id: userMessageId,
    messages: [{ role: 'user', content }],
    memory_enabled: false, stream: true, stream_mode: 'agui_spec',
  });
  const stream = await readBody(response, 'text/event-stream');
  const seedRunId = response.headers.get('x-uar-run-id');
  assert.ok(seedRunId && id.test(seedRunId), 'The native chat transport omitted its source run ID');
  assert.equal(response.headers.get('x-uar-session-id'), sessionId, 'The native chat transport changed sessions');
  const frames = stream.split(/\r?\n\r?\n/).flatMap(frame => {
    const data = frame.split(/\r?\n/).filter(line => line.startsWith('data:')).map(line => line.slice(5).trimStart()).join('\n');
    return data && data !== '[DONE]' ? [JSON.parse(data)] : [];
  });
  const terminal = frames.filter(frame => ['RUN_FINISHED', 'RUN_ERROR', 'RUN_CANCELLED'].includes(frame.type));
  assert.ok(terminal.length === 1 && terminal[0].type === 'RUN_FINISHED' && terminal[0].runId === seedRunId,
    'The owned media seed did not finish on its admitted run');
  const turn = JSON.parse(await readBody(await request(`/api/uar/chat-turns/${turnId}?session_id=${sessionId}`, 'application/json'),
    'application/json'));
  assert.deepEqual([turn.run_id, turn.client_turn_id, turn.user_message_id, turn.session_id, turn.state],
    [seedRunId, turnId, userMessageId, sessionId, 'complete'], 'The persisted media seed differs from its transport');
  const run = JSON.parse(await readBody(await request(`/api/uar/runs/${seedRunId}`, 'application/json'), 'application/json'));
  assert.deepEqual([run.run_id, run.agent_id, run.agent_revision, run.effective_model?.provider_id, run.effective_model?.model_id],
    [seedRunId, agentId, agentRevision, providerId, wireModel], 'The seed used a different candidate agent route');

  const after = await observedPeers(peers, signal);
  const calls = changed({ peers, evidence: { observations: [] } }, before, after);
  assert.ok(calls.length === 1 && calls[0].peer === selectedPeerId && calls[0].case === caseId
    && calls[0].model_sha256 === digest(wireModel) && calls[0].truncated === false,
  'The media seed needs exactly one independently captured provider arrival');
  const parts = calls[0].messages?.findLast(row => row.role === 'user')?.parts;
  compareParts(parts, summarize(content));
  const ownerEvents = await readRetainedTerminalEvents(request, seedRunId, signal);
  const attempt = completedPrimaryAttempt(ownerEvents, seedRunId, `controlled-success:${caseId}`);
  assert.ok(attempt.destination_model === `${providerId}/${wireModel}` && sha256.test(attempt.connection_fingerprint),
    'The media seed did not retain the actual root connection fingerprint');
  const seed = { workspaceId, sessionId, turnId, userMessageId, seedRunId, agentId, agentRevision, caseId,
    connectionFingerprint: attempt.connection_fingerprint, ownerEventsSha256: digest(ownerEvents),
    destination: attempt.destination_model, peerId: selectedPeerId,
    endpointFingerprint: digest(peers.get(selectedPeerId).wireUrl.replace(/\/$/, '')),
    ownerEndpointSha256: digest(loopback(baseUrl, '/').href),
    agentReadbackSha256: digest(agentReadback), providerInventorySha256: digest(inventory),
    providerReadbackSha256: digest(providerReadback),
    providerVerificationSha256: verification.configuration_digest,
    providerObservationSha256: digest(JSON.stringify(calls[0])), parts };
  return { ...seed, ...await observeRetainedContextMedia(scope, seed) };
}
