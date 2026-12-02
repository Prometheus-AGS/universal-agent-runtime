import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parentB4Schedule } from './runtime-harness-parent-b4-admission.mjs';
import { challengeContextMediaBoundedReceipt, challengeContextMediaRefusalReceipt, checkContextMediaBoundedReceipt,
  checkContextMediaAllowances, checkContextMediaRefusalReceipt, checkContextMediaTextReceipt, contextMediaImage } from './runtime-harness-parent-b4-context-media.mjs';
import { contextMediaRetryPolicy } from './runtime-harness-parent-b4-context-media-host.mjs';
import { challengeContextMediaResumeReceipt, checkContextMediaResumeReceipt } from './runtime-harness-parent-b4-context-media-resume.mjs';
import { contextMediaGroupSeconds, contextMediaRosterInputs, contextMediaWorkerWindows,
  projectContextMediaRosterPlacement, readContextMediaRoster } from './runtime-harness-parent-b4-context-media-roster.mjs';
import { readGraphVenueBuilds } from './runtime-harness-parent-b4-graph-builds.mjs';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';
import { requestGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const sha256 = /^[a-f0-9]{64}$/;
const scenarioId = 'CTX-HIST-02';
export const contextMediaProofPairFile = 'context-media-proof-pair.json';
export const contextMediaPeerJournalFile = 'context-media-peer.jsonl';
export const contextMediaStepTimeoutMs = Object.freeze({ case: 44_910_000, control: 2_820_000 });

function checkPeerArrival(capture) {
  const { before, after } = capture.arrivalWindow;
  assert.ok([before.arrivals, before.cursor, after.arrivals, after.cursor].every(value => Number.isSafeInteger(value) && value >= 0)
    && after.arrivals === before.arrivals + 1 && after.cursor === before.cursor + 1
    && capture.peer.ordinal === after.cursor, 'The successful media control needs exactly one independently counted arrival');
}

function checkOwnedRestart(restart) {
  assert.deepEqual(restart.predecessorExit, { code: 0, signal: null }, 'The media restart did not join its predecessor');
  assert.deepEqual(restart.storeBefore, restart.storeAfter, 'The media restart changed the owned store');
  assert.ok(/^\d+$/.test(restart.storeAfter?.device) && /^\d+$/.test(restart.storeAfter?.inode)
    && sha256.test(restart.predecessorLogSha256) && restart.shutdownMarker === 'UAR_SHUTDOWN outcome=graceful_complete'
    && [restart.predecessorPid, restart.replacementPid].every(pid => Number.isSafeInteger(pid) && pid > 0)
    && restart.predecessorPid !== restart.replacementPid, 'The media restart lost its native settlement evidence');
}

function checkOwnedRestarts({ refusal, bounded }, runtimeStop) {
  for (const restart of [refusal, bounded]) checkOwnedRestart(restart);
  assert.deepEqual(refusal.storeAfter, bounded.storeBefore, 'The media controls did not use the same owned store');
  assert.ok([refusal.predecessorPid, refusal.replacementPid, bounded.replacementPid, runtimeStop.proxyPid]
    .every(pid => Number.isSafeInteger(pid) && pid > 0)
    && refusal.predecessorPid !== refusal.replacementPid && refusal.replacementPid === bounded.predecessorPid
    && bounded.predecessorPid !== bounded.replacementPid && bounded.replacementPid === runtimeStop.uarPid
    && runtimeStop.started === true && runtimeStop.joined === true, 'The media controls did not settle the exact owned processes');
}

function readStoppedPeer(journal, peerStop) {
  assert.ok(journal && digest(journal) === peerStop.journalSha256, 'The stopped media peer journal bytes changed');
  const events = journal.toString('utf8').trimEnd().split('\n').map(line => JSON.parse(line));
  const stopped = events.at(-1);
  assert.ok(events.every((row, index) => row.sequence === index + 1)
    && events[0]?.event === 'started' && stopped?.event === 'stopped' && stopped.status?.stopping === true,
  'The media peer journal lacks its complete native lifetime');
  const requests = events.filter(row => row.event === 'model_request');
  const counts = {
    arrivals: stopped.status.counts?.chat_arrivals,
    cursor: stopped.status.observation_count,
  };
  assert.deepEqual(counts, { arrivals: events.filter(row => row.event === 'chat_arrival').length, cursor: requests.length },
    'The peer terminal counters do not agree with its retained journal');
  assert.deepEqual([peerStop.code, peerStop.signal, peerStop.counts], [0, null, counts],
    'The owned media peer did not stop cleanly at the recorded counters');
  return { counts, requests };
}

function checkStoppedPeer(journal, peerStop, text, bounded) {
  const { counts, requests } = readStoppedPeer(journal, peerStop);
  for (const proof of [text, bounded]) {
    const observation = requests[proof.peer.ordinal - 1]?.observation;
    assert.deepEqual({ peer: proof.peer.peer, ...observation }, proof.peer,
      'The sealed media arrival does not match the independent stopped peer journal');
  }
  assert.deepEqual(counts, bounded.arrivalWindow.after,
    'The media peer did not stop at the final bounded arrival');
}

function checkProofPair({ refusalSeed, boundedSeed, pair, runtimeStop, peerStop }, limits, peerJournal, challenge) {
  const { expected, text, refusal, bounded, refusalStartup, boundedStartup, agentTransition, peerGeneration,
    policySha256, restarts } = pair;
  const { agentId, afterRevision: agentRevision, workspaceId } = agentTransition;
  const seedKeys = ['agentId', 'agentRevision', 'workspaceId', 'caseId', 'parts', 'peerId', 'destination',
    'endpointFingerprint', 'connectionFingerprint', 'providerVerificationSha256'];
  assert.deepEqual(seedKeys.map(key => boundedSeed[key]), seedKeys.map(key => refusalSeed[key]),
    'The sealed media arms do not have equivalent seeds');
  assert.deepEqual([refusalSeed.agentId, refusalSeed.agentRevision, refusalSeed.workspaceId,
    refusalSeed.destination, refusalSeed.peerId, refusalSeed.endpointFingerprint, refusalSeed.connectionFingerprint,
    boundedSeed.sessionId],
  [agentId, agentTransition.beforeRevision, workspaceId, expected.destination, expected.peerId,
    expected.endpointFingerprint, expected.connectionFingerprint, expected.sessionId],
  'The sealed media seeds changed ownership, route or positive session');
  assert.ok(new Set([refusalSeed.sessionId, boundedSeed.sessionId, text.sessionId]).size === 3
    && new Set([refusalSeed.seedRunId, boundedSeed.seedRunId, text.runId, refusal.runId, bounded.runId]).size === 5,
  'The sealed media controls reused a session or run');

  const { countingRevision: refusalRevision, policyManifestSha256: refusalPolicy, ...refusalBinding } = refusalStartup;
  const { countingRevision: boundedRevision, policyManifestSha256: boundedPolicy, ...boundedBinding } = boundedStartup;
  assert.deepEqual(refusalBinding, boundedBinding, 'The sealed startup bindings differ outside the trusted image proof');
  assert.deepEqual([refusalRevision, boundedRevision, refusalPolicy, boundedPolicy],
    [undefined, 'synthetic-image-envelope-v1', policySha256.refusal, policySha256.bounded],
    'The sealed media arms changed their counting proof identity');
  assert.ok(refusalPolicy !== boundedPolicy && [refusalPolicy, boundedPolicy, refusalBinding.pairedManifestSha256,
    refusalBinding.runtimeConfigSha256, agentTransition.readbackSha256, peerGeneration, peerStop.journalSha256]
    .every(value => sha256.test(value)), 'The sealed media pair lacks the exact fixture lineage');
  const bindingKeys = ['destination', 'wireModel', 'pricingModel', 'connectionFingerprint', 'endpointFingerprint',
    'profileId', 'profileRevision', 'modelRevision', 'endpointKind', 'settingsRevision', 'wireContractId',
    'outputLimit', 'runTokenLimit', 'sessionTokenLimit'];
  assert.deepEqual(bindingKeys.map(key => refusalBinding[key]), bindingKeys.map(key => expected[key]),
    'The sealed media pair changed its route or finite policy');
  assert.deepEqual([expected.outputLimit, expected.runTokenLimit, expected.sessionTokenLimit],
    [limits.outputLimit, limits.runTokenLimit, limits.sessionTokenLimit], 'The sealed media pair changed the frozen limits');
  assert.deepEqual([refusalBinding.agentId, refusalBinding.agentRevision, refusalBinding.transportMaxRetries],
    [agentId, agentRevision, 0], 'The sealed media pair changed the bound owner agent or retry policy');
  assert.deepEqual([bounded.startupPolicySha256, bounded.runtimeConfigSha256],
    [boundedPolicy, boundedBinding.runtimeConfigSha256], 'The bounded receipt belongs to another startup binding');

  checkOwnedRestarts(restarts, runtimeStop);
  for (const [capture, cleanup] of [[refusal, restarts.bounded], [bounded, runtimeStop]]) {
    assert.equal(capture.dispatchSettlementSha256, digest(JSON.stringify({ runId: capture.runId, cleanup })),
      'The sealed run does not match its joined dispatch');
    assert.deepEqual(capture.peerGenerations, { [expected.peerId]: peerGeneration },
      'A sealed image arm used a different peer generation');
  }
  const textEvidence = checkContextMediaTextReceipt({
    expected: { ...expected, sessionId: text.sessionId, caseId: 'finite-text-control', reply: 'controlled-success:finite-text-control' },
    agentId, agentRevision, capture: text,
  });
  assert.deepEqual(text.observation, textEvidence, 'The finite text projection differs from its sealed inputs');
  const refusalInput = {
    capture: refusal, seed: refusalSeed, agentId, agentRevision, expectedRootAttemptKind: 'primary',
    expectedRootRoute: { destination: expected.destination, connectionFingerprint: expected.connectionFingerprint },
    expectedPeers: [expected.peerId],
  };
  const refusalEvidence = checkContextMediaRefusalReceipt(refusalInput);
  const boundedRun = JSON.parse(bounded.ownerRun);
  const [provider, model] = expected.destination.split('/');
  assert.deepEqual([digest(bounded.ownerRun), boundedRun.run_id, boundedRun.conversation_id, boundedRun.agent_id,
    boundedRun.agent_revision, boundedRun.status, boundedRun.effective_model?.provider_id, boundedRun.effective_model?.model_id],
  [bounded.ownerRunSha256, bounded.runId, boundedSeed.sessionId, agentId, agentRevision, 'done', provider, model],
  'The sealed bounded owner run changed its route, session or terminal');
  for (const witness of [bounded.original, bounded.history]) {
    assert.ok(witness.imageSha256 === contextMediaImage.sha256 && witness.userMessageId === boundedSeed.userMessageId
      && sha256.test(witness.retainedHistorySha256), 'The bounded arm lost the original typed owner record');
  }
  const boundedEvidence = checkContextMediaBoundedReceipt({ ...bounded, expected });
  assert.deepEqual(bounded.observation, boundedEvidence, 'The bounded projection differs from its sealed inputs');

  checkPeerArrival(text);
  checkPeerArrival(bounded);
  const [quiet] = refusalEvidence.arrivals;
  assert.deepEqual(text.arrivalWindow.after, { arrivals: quiet.before, cursor: quiet.cursorBefore },
    'A peer arrival escaped between the text and refusal windows');
  assert.deepEqual(bounded.arrivalWindow.before, { arrivals: quiet.after, cursor: quiet.cursorAfter },
    'A peer arrival escaped between the refusal and bounded windows');
  checkStoppedPeer(peerJournal, peerStop, text, bounded);
  return { text: textEvidence, refusal: refusalEvidence, bounded: boundedEvidence, peerJournalSha256: peerStop.journalSha256,
    ...(challenge && { rejections: {
      refusal: challengeContextMediaRefusalReceipt(refusalInput).rejections,
      bounded: challengeContextMediaBoundedReceipt({ ...bounded, expected }).rejections,
    } }) };
}

export async function readContextMediaProofPair({ venue, selection, limits, signal, challenge = false }) {
  assert.equal(selection.scenarioId, scenarioId, 'The proof pair is outside the context media case');
  assert.ok(sha256.test(selection.rosterPlacementSha256) && selection.rosterPlacementSha256 === venue.rosterPlacementSha256,
    'The native media receipt did not qualify the frozen roster');
  const directory = graphObserverScope({ venue: selection.venue, attemptId: selection.attemptId, runId: venue.runId });
  const bytes = await readGraphRecord(join(directory, contextMediaProofPairFile), signal);
  assert.ok(bytes && digest(bytes) === venue.captureSha256, 'The sealed media pair differs from the native receipt');
  const capture = JSON.parse(bytes);
  const keys = ['scenarioId', 'venue', 'attemptId', 'contractDigest', 'candidateSourceSha256',
    'candidateArtifactSha256', 'identityArtifactSha256', 'rosterPlacementSha256'];
  assert.deepEqual(keys.map(key => capture.frozen[key]), keys.map(key => selection[key]),
    'The sealed media pair belongs to another venue, candidate or contract');
  assert.deepEqual([capture.frozen.venue, capture.pair.bounded.runId], [venue.venue, venue.runId],
    'The sealed media pair changed the brokered venue or run');
  const peerJournal = await readGraphRecord(join(directory, contextMediaPeerJournalFile), signal);
  return checkProofPair(capture, limits, peerJournal, challenge);
}

function readPinned(path, expected) {
  const bytes = readFileSync(path);
  assert.equal(digest(bytes), expected, 'Controller context media input changed after freeze');
  return bytes;
}

function checkRetryPolicy(startup) {
  const { settings, inheritedAgentSettings, allowedAttempts } = startup.retry;
  const expected = {
    'llm.max_retries': contextMediaRetryPolicy.transportConfigMaxRetries,
    'resilience.retries_enabled': contextMediaRetryPolicy.retriesEnabled,
    'resilience.retry_max_attempts': contextMediaRetryPolicy.retryMaxAttempts,
  };
  assert.deepEqual(Object.fromEntries(Object.entries(settings).map(([key, value]) => [key, value.effective])),
    expected, 'The original retry row did not use the configured retry policy');
  assert.ok(allowedAttempts === contextMediaRetryPolicy.retryMaxAttempts
    && Object.values(settings).every(value => typeof value.revision === 'string' && value.revision.length > 0)
    && inheritedAgentSettings.every(value => value.revision === null
      || typeof value.revision === 'string' && value.revision.length > 0), 'The original retry policy lost its effective revisions');
  assert.deepEqual(inheritedAgentSettings.map(value => value.key), ['agent_config.default-agent', 'agent_config.orchestrated'],
    'The original retry row lost an owned agent policy scope');
}

function checkFailoverRoutes({ seed, fallbackSeed, startup, agentTransition }) {
  const seeds = [seed, fallbackSeed];
  assert.ok(fallbackSeed.workspaceId === seed.workspaceId && fallbackSeed.sessionId !== seed.sessionId
    && fallbackSeed.seedRunId !== seed.seedRunId && fallbackSeed.destination !== seed.destination
    && fallbackSeed.peerId !== seed.peerId && fallbackSeed.endpointFingerprint !== seed.endpointFingerprint
    && agentTransition.fallbackDestination === fallbackSeed.destination, 'The original failover row lacks a separate owned alternate');
  assert.ok(fallbackSeed.parts.length === 2 && fallbackSeed.parts[0].type === 'text',
    'The original failover seed lost its typed media record');
  assert.deepEqual(fallbackSeed.parts[1], seed.parts[1], 'The original failover seed did not preserve the same image');
  assert.deepEqual(startup.failoverRoutes.map(row => [row.destination, row.connectionFingerprint, row.endpointFingerprint, row.verification]),
    seeds.map(row => [row.destination, row.connectionFingerprint, row.endpointFingerprint, row.providerVerificationSha256]),
    'The original failover row changed an independently verified endpoint');
  assert.ok(startup.failoverRoutes.every(({ health, verification }) => sha256.test(verification)
    && (health === null || health?.healthy === true && health.consecutive_errors === 0 && health.cooldown_remaining_secs === null)),
    'The original failover destinations were unavailable at admission');
}

function checkResumeSource({ source, sourceRestart, resume, toolPeerStopSha256 }, limits) {
  checkOwnedRestart(sourceRestart);
  assert.equal(sourceRestart.replacementPid, resume.restart.predecessorPid, 'The original resume used another source process');
  assert.deepEqual(sourceRestart.storeAfter, resume.restart.storeBefore, 'The original resume used another source store');
  assert.ok(source.runId === resume.checkpoint.sourceRunId && sha256.test(source.ownerRunSha256)
    && sha256.test(source.ownerEventsSha256) && sha256.test(toolPeerStopSha256)
    && toolPeerStopSha256 === resume.toolPeerAfter, 'The original resume lost its source run or joined tool observation');
  assert.deepEqual(source.peerBaseline, resume.sourcePeerBaseline, 'The original resume lost the source peer cursor');
  checkTwoBoundedSends(source, limits);
}

function checkTwoBoundedSends(source, limits) {
  const { dispatches } = source;
  assert.ok(dispatches.length === 2 && new Set(dispatches.map(row => row.attemptId)).size === 2
    && new Set(dispatches.map(row => row.reservationIdentitySha256)).size === 2
    && dispatches.every(row => row.runId === source.runId && row.imageSha256 === contextMediaImage.sha256
      && row.countingRevision === 'synthetic-image-envelope-v1' && sha256.test(row.wireSha256)
      && sha256.test(row.reservationIdentitySha256) && Number.isSafeInteger(row.inputUnits) && row.inputUnits > 0
      && Number.isSafeInteger(row.outputCeiling) && row.outputCeiling > 0 && row.outputCeiling <= limits.outputLimit
      && Number.isSafeInteger(row.reservationRevision) && row.reservationRevision >= 0
      && Number.isSafeInteger(row.reserved) && row.reserved >= row.inputUnits + row.outputCeiling && row.reserved <= limits.runTokenLimit),
  'The bounded ToolLoop source lacks two images with distinct pre-send reservations');
}

function checkBoundedSourcePeer({ row, source, resume, iteration }, requests) {
  const { cursor } = source.peerBaseline;
  assert.ok(Number.isSafeInteger(cursor) && cursor >= 2, 'The original resume source has no two-send peer cursor');
  const observations = requests.map(request => request.observation).filter(({ ordinal }) => ordinal > cursor - 2 && ordinal <= cursor);
  assert.deepEqual(observations.map(({ ordinal }) => ordinal), [cursor - 1, cursor],
    'The original resume source lost its ordered peer observations');
  const caseId = row.caseId.replace(/^FAIL-unknown_media_count-([a-z-]+)-(?:resume|iteration)$/, 'media-source-$1');
  const { sourceBinding } = resume ?? iteration;
  for (const [index, observation] of observations.entries()) {
    const { bounded_image_meter: meter } = observation;
    const dispatch = source.dispatches[index];
    assert.ok(observation.case === caseId && observation.model_sha256 === digest(sourceBinding.wireModel)
      && meter?.output_kind === ['tool_calls', 'stop'][index] && meter.image_pixels === 4
      && meter.input_units === meter.wire_bytes + meter.image_pixels,
    'The independent peer did not meter the original checkpoint source sequence');
    assert.deepEqual([meter.wire_sha256, meter.image_sha256, meter.input_units, meter.output_units, meter.output_ceiling, meter.counting_revision],
      [dispatch.wireSha256, dispatch.imageSha256, dispatch.inputUnits, dispatch.outputUnits, dispatch.outputCeiling, dispatch.countingRevision],
      'A checkpoint source dispatch differs from its independent peer meter');
  }
}

function checkIterationSource(capture, limits) {
  const { seed, boundedSeed, source, sourceRestart, startup, restart, refusal, iteration, toolPeerStopSha256 } = capture;
  const shared = ['caseId', 'workspaceId', 'agentId', 'agentRevision', 'parts', 'destination', 'peerId', 'endpointFingerprint',
    'connectionFingerprint', 'ownerEndpointSha256', 'providerVerificationSha256'];
  assert.deepEqual(shared.map(key => boundedSeed[key]), shared.map(key => seed[key]),
    'The iteration arms did not start with equivalent typed history and route');
  assert.ok(seed.sessionId !== boundedSeed.sessionId
    && new Set([seed.seedRunId, boundedSeed.seedRunId, source.runId, refusal.runId]).size === 4,
  'The iteration bounded and refused owner runs are not distinct');
  checkOwnedRestart(sourceRestart);
  assert.equal(restart.predecessorPid, sourceRestart.replacementPid, 'The refusal did not replace the bounded owner process');
  assert.deepEqual(restart.storeBefore, sourceRestart.storeAfter, 'The iteration arms did not use the same owned store');
  const { sourceBinding, tool, toolPeerBefore, toolPeerAfter } = iteration;
  assert.deepEqual(sourceBinding, { ...startup, countingRevision: 'synthetic-image-envelope-v1',
    policyManifestSha256: sourceBinding.policyManifestSha256 }, 'The iteration changed more than the trusted counting binding');
  assert.ok(tool?.name === 'b4media__lookup' && startup.checkpointTool === tool.name
    && sha256.test(sourceBinding.policyManifestSha256) && sourceBinding.policyManifestSha256 !== startup.policyManifestSha256
    && sha256.test(toolPeerBefore) && toolPeerBefore === toolPeerAfter && toolPeerAfter === toolPeerStopSha256,
  'The iteration did not preserve its one permitted tool exchange through settlement');
  const { iteration: trace, peerBaseline, runId } = source;
  assert.ok(trace && !capture.resume, 'The bounded iteration requires the original ToolLoop run');
  const run = JSON.parse(trace.ownerRun);
  assert.ok(run.run_id === runId && run.conversation_id === boundedSeed.sessionId && run.status === 'done'
    && run.agent_id === startup.agentId && run.agent_revision === startup.agentRevision
    && sha256.test(source.ownerEventsSha256) && digest(trace.ownerRun) === source.ownerRunSha256,
  'The iteration success was taken from another owner run');
  assert.deepEqual([run.effective_run_policy?.context_strategy, run.effective_run_policy?.provenance?.context_strategy],
    [capture.row.contextStrategy, 'agent'], 'The bounded iteration used another context strategy');

  const { steps, toolEvents, terminals } = trace.projection;
  const [first, firstEnd, second, secondEnd] = steps;
  assert.ok((steps.length === 3 || steps.length === 4) && steps.every(step => step.runId === runId && Number.isSafeInteger(step.eventId))
    && first.step === 1 && first.kind === 'STEP_STARTED' && firstEnd.step === 1 && firstEnd.kind === 'STEP_FINISHED'
    && second.step === 2 && second.kind === 'STEP_STARTED' && first.eventId < firstEnd.eventId && firstEnd.eventId < second.eventId
    && (!secondEnd || (secondEnd.step === 2 && secondEnd.kind === 'STEP_FINISHED' && secondEnd.eventId > second.eventId))
    && steps.at(-1).eventId < trace.terminalEventId, 'The bounded ToolLoop did not reach its actual second step');
  assert.deepEqual(terminals, [{ eventId: trace.terminalEventId, runId, name: 'RUN_FINISHED', code: null }],
    'The bounded iteration has no matching successful terminal');
  assert.ok(toolEvents.every(event => event.runId === runId && event.toolCallId === tool.callId
    && event.eventId > first.eventId && event.eventId < firstEnd.eventId), 'The bounded ToolLoop observed an out-of-step tool');
  assert.deepEqual(toolEvents.filter(event => event.name === 'TOOL_CALL_RESULT').map(event => event.eventId),
    [trace.toolResultEventId], 'The bounded ToolLoop lacks its single owner tool result');
  checkTwoBoundedSends(source, limits);
  assert.deepEqual(trace.attemptSteps, source.dispatches.map(({ attemptId }, index) => ({ attemptId, step: index + 1 })),
    'The provider attempts are outside their original ToolLoop steps');
  checkContextMediaAllowances({ expected: { ...limits, sessionId: boundedSeed.sessionId }, runId,
    dispatches: source.dispatches, ...trace.accounting });

  const { toolLoop, ownerRefusal, arrivals, peerGenerations } = refusal;
  assert.deepEqual(toolLoop.terminals, [{ eventId: ownerRefusal.eventId, runId: refusal.runId, name: 'RUN_ERROR', code: 'unsupported_count' }],
    'The unproven iteration did not retain the owner counting refusal');
  assert.ok(toolLoop.steps.every(step => step.runId === refusal.runId && step.step === 1
    && step.eventId < ownerRefusal.eventId) && toolLoop.steps.length <= 2,
  'The unproven iteration entered a later ToolLoop step');
  assert.ok(toolLoop.toolEvents.length === 0 && !JSON.parse(refusal.ownerEvents).events.some(event =>
    /^agui\.(?:tool_call\.|tool_result$|client_tools\.)/.test(event.eventName)), 'The unproven iteration observed a tool effect');
  assert.deepEqual([arrivals.length, arrivals[0].peer, arrivals[0].before, arrivals[0].cursorBefore, peerGenerations[seed.peerId]],
    [1, peerBaseline.peerId, peerBaseline.arrivals, peerBaseline.cursor, peerBaseline.generation],
    'The iteration refusal lost the bounded peer cursor');
  assert.deepEqual([arrivals[0].before, arrivals[0].cursorBefore], [arrivals[0].after, arrivals[0].cursorAfter],
    'The unproven iteration reached the provider');
}

function challengeIterationSource(capture, limits) {
  const controls = [
    ['substituted_iteration_run', copy => { copy.source.iteration.projection.steps[1].runId = copy.refusal.runId; }, /actual second step/],
    ['missing_iteration_step', copy => { copy.source.iteration.projection.steps.splice(2); }, /actual second step/],
    ['cold_resume_for_iteration', copy => { copy.resume = { runId: copy.source.runId }; }, /requires the original ToolLoop run/],
    ['missing_iteration_reservation', copy => { delete copy.source.dispatches[1].reservationRevision; }, /pre-send reservations/],
    ['missing_iteration_session_scope', copy => {
      const admission = copy.source.iteration.accounting.calls[1].admission;
      admission.scopes = admission.scopes.filter(row => row.identity.scope !== 'session');
    }, /session accounting scope differs/],
    ['unproven_iteration_arrival', copy => { copy.refusal.arrivals[0].after += 1; }, /reached the provider/],
    ['unproven_iteration_tool', copy => { copy.refusal.toolLoop.toolEvents.push({ name: 'TOOL_CALL_RESULT' }); }, /observed a tool effect/],
    ['unproven_later_step', copy => { copy.refusal.toolLoop.steps.push({ step: 2 }); }, /entered a later ToolLoop step/],
  ];
  return controls.map(([label, mutate, error]) => {
    const copy = structuredClone(capture);
    mutate(copy);
    assert.throws(() => checkIterationSource(copy, limits), error);
    return label;
  });
}

function originalRowEvidence({ capture, expected, limits, challenge }) {
  assert.deepEqual(capture.row, expected, 'The native row changed the original corpus identity or strategy');
  const { entryPoint, contextStrategy } = expected;
  assert.ok(['initial', 'retry', 'failover', 'graph', 'resume', 'iteration'].includes(entryPoint),
    'The original roster entry has no adopted receipt comparator');
  const { seed, agentTransition, runtimeStop } = capture;
  const resumed = entryPoint === 'resume';
  const graph = entryPoint === 'graph';
  const failover = entryPoint === 'failover';
  const startup = resumed ? capture.resume.resumedBinding : capture.startup;
  const restart = resumed ? capture.resume.restart : capture.restart;
  const refusal = resumed ? capture.resume.refusal : capture.refusal;
  const agentId = graph ? 'orchestrator-agent' : 'default-agent';
  const agentRevision = agentTransition.afterRevision;
  assert.deepEqual([seed.agentId, agentTransition.agentId, agentTransition.workspaceId, agentTransition.destination,
    agentTransition.runTokenLimit, agentTransition.sessionTokenLimit, agentTransition.contextStrategy],
  ['default-agent', agentId, seed.workspaceId, seed.destination, limits.runTokenLimit, limits.sessionTokenLimit, contextStrategy],
  'The native media row did not retain the finite owner and exact strategy');
  assert.deepEqual(graph ? [agentTransition.seedAgentId, agentTransition.seedAgentRevision] :
    [agentTransition.agentId, agentTransition.beforeRevision], [seed.agentId, seed.agentRevision],
  'The native media agent transition did not start from the qualified seed');
  assert.ok(sha256.test(agentTransition.readbackSha256) && agentRevision !== agentTransition.beforeRevision,
    'The native media row did not retain its separate finite agent revision');
  assert.deepEqual([startup.agentId, startup.agentRevision, startup.destination, startup.connectionFingerprint, startup.endpointFingerprint,
    startup.outputLimit, startup.runTokenLimit, startup.sessionTokenLimit, startup.contextStrategy, startup.countingRevision],
  [agentId, agentRevision, seed.destination, seed.connectionFingerprint, seed.endpointFingerprint,
    limits.outputLimit, limits.runTokenLimit, limits.sessionTokenLimit, contextStrategy, undefined],
  'The native media row startup did not bind the same finite route without an image proof');
  assert.ok([startup.policyManifestSha256, startup.pairedManifestSha256, startup.runtimeConfigSha256].every(value => sha256.test(value)),
    'The native media row startup lost its sealed host inputs');
  if (entryPoint === 'retry') checkRetryPolicy(startup);
  else assert.equal(startup.transportMaxRetries, 0, 'A native media row enabled unassigned transport retry');
  if (failover) checkFailoverRoutes(capture);
  else assert.equal(startup.failoverRoutes, undefined, 'A native media row enabled unassigned failover');
  if (graph) {
    const { ownerSha256, sessionId, prefixLength, prefixSha256 } = startup.graphGrant;
    assert.deepEqual({ ownerSha256, sessionId, prefixLength, prefixSha256 }, capture.graphSource,
      'The graph refusal changed its original image-bearing prefix');
    assert.ok(sessionId === seed.sessionId && prefixLength === 2 && [ownerSha256, prefixSha256, startup.graphGrant.grantSha256]
      .every(value => sha256.test(value)), 'The graph refusal lost its admitted owner prefix');
  }
  checkOwnedRestart(restart);
  assert.ok(runtimeStop.started === true && runtimeStop.joined === true && runtimeStop.uarPid === restart.replacementPid
    && Number.isSafeInteger(runtimeStop.proxyPid) && runtimeStop.proxyPid > 0, 'The native media row did not settle its exact process');
  const { runId } = refusal;
  const settlement = resumed ? { runId, stopped: runtimeStop } : { runId, cleanup: runtimeStop };
  assert.equal(digest(JSON.stringify(settlement)), refusal.dispatchSettlementSha256, 'The native media row did not retain its joined dispatch');
  if (resumed) {
    checkResumeSource(capture, limits);
    const checkResume = challenge ? challengeContextMediaResumeReceipt : checkContextMediaResumeReceipt;
    return checkResume({ capture: capture.resume, seed, contextStrategy, peerId: seed.peerId });
  }
  const checkRefusal = challenge ? challengeContextMediaRefusalReceipt : checkContextMediaRefusalReceipt;
  const observed = checkRefusal({ capture: refusal, seed, agentId, agentRevision, contextStrategy,
    graphGrant: startup.graphGrant, expectedRootAttemptKind: failover ? null : graph ? 'graph_router' : 'primary',
    expectedRootRoute: failover ? null : { destination: seed.destination, connectionFingerprint: seed.connectionFingerprint },
    expectedPeers: failover ? [seed.peerId, capture.fallbackSeed.peerId] : [seed.peerId] });
  if (entryPoint === 'iteration') {
    checkIterationSource(capture, limits);
    if (challenge) observed.rejections.push(...challengeIterationSource(capture, limits));
  }
  return observed;
}

async function verifyOriginalRow({ directory, capture, expected, limits, signal, challenge }) {
  const evidence = originalRowEvidence({ capture, expected, limits, challenge });
  const failover = expected.entryPoint === 'failover';
  const peers = [['primary', capture.peerStop]];
  if (failover) peers.push(['fallback', capture.fallbackPeerStop]);
  assert.equal(Boolean(capture.fallbackPeerStop), failover, 'The native media row changed its selected peer journals');
  for (const [index, [name, peer]] of peers.entries()) {
    const bytes = await readGraphRecord(join(directory, `context-media-roster-${name}.jsonl`), signal);
    const { counts, requests } = readStoppedPeer(bytes, peer);
    const { after, cursorAfter } = evidence.arrivals[index];
    assert.deepEqual(counts, { arrivals: after, cursor: cursorAfter },
      'A provider arrival escaped between original-row refusal and peer settlement');
    if (['resume', 'iteration'].includes(expected.entryPoint)) {
      checkBoundedSourcePeer(capture, requests);
      if (challenge) {
        const copy = structuredClone(capture);
        copy.source.dispatches[1].wireSha256 = digest(`substituted:${copy.source.dispatches[1].wireSha256}`);
        assert.throws(() => checkBoundedSourcePeer(copy, requests), /checkpoint source dispatch differs from its independent peer meter/);
        evidence.rejections.push('substituted_checkpoint_wire');
      }
    }
  }
  return evidence;
}

function contextMediaPlan({ inputs, fixture, commands, schedule = JSON.parse(readPinned(parentB4Schedule.path, parentB4Schedule.sha256)) }) {
  const { starts } = schedule;
  const caseStarts = starts.filter(row => row.id === 'macos/controller/b4-case-context');
  assert.equal(caseStarts.length, 1, 'Context media controller lost its scheduled root');
  const pinned = Object.fromEntries(Object.entries(contextMediaRosterInputs).map(([name, { path, sha256 }]) =>
    [name, readPinned(path, sha256)]));
  const originalRows = new Map(readContextMediaRoster(pinned).rows.map(row => [row.caseId, row]));
  const placement = projectContextMediaRosterPlacement(pinned, caseStarts[0]);
  const { limits, rosterPlacement } = fixture.contextMedia;
  assert.deepEqual(placement, rosterPlacement, 'The context media controller changed the frozen placement');
  const rosterPlacementSha256 = digest(JSON.stringify(placement));
  const windows = contextMediaWorkerWindows(placement, caseStarts[0]);
  const builds = readGraphVenueBuilds({ inputs, fixture, commands, read: readPinned });
  const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
  const selections = new Map(builds.map(({ venue, candidateArtifact, identityArtifact }) => [venue, {
    venue, attemptId, contractDigest, candidateSourceSha256, scenarioId, rosterPlacementSha256,
    candidateArtifactSha256: candidateArtifact.sha256, identityArtifactSha256: identityArtifact.sha256,
  }]));
  assert.deepEqual([...selections.keys()], ['macos', 'linux'], 'Context media build venues changed');
  return { originalRows, placement, limits, rosterPlacementSha256, windows, attemptId, selections };
}

const copiedOperations = ['paired-proof', 'original-refusals', 'protected-context'];
const copiedGroupOperations = {
  initial: 'original-refusals', retry: 'original-refusals', failover: 'original-refusals',
  graph: 'protected-context', iteration: 'protected-context', resume: 'protected-context',
};

function contextMediaReadClock(venue, operation, caseWindowMs, control, caseRun) {
  if (!control) {
    const started = process.hrtime.bigint();
    const operationDeadline = started + BigInt(caseWindowMs) * 1_000_000n;
    const deadline = operationDeadline < caseRun.deadline ? operationDeadline : caseRun.deadline;
    caseRun.signal.throwIfAborted();
    assert.ok(started < deadline, 'The context media case deadline elapsed before the next release');
    const remainingMs = Number((deadline - started + 999_999n) / 1_000_000n);
    const signal = AbortSignal.any([caseRun.signal, AbortSignal.timeout(remainingMs)]);
    return { signal, releaseDeadline: { epochMs: caseRun.epochAt(deadline), monotonicNs: deadline }, finish() {
      signal.throwIfAborted();
      assert.ok(process.hrtime.bigint() < deadline, 'The context media case exceeded its operation or aggregate deadline');
    } };
  }
  const key = `${venue}/${operation}`;
  const remainingOperation = control.remainingOperations.get(key);
  const remainingVenue = control.remainingVenues.get(venue);
  assert.ok(typeof remainingOperation === 'bigint' && remainingOperation > 0n && remainingVenue > 0n,
    'The copied context media operation lacks its frozen allowance');
  const allowance = remainingOperation < remainingVenue ? remainingOperation : remainingVenue;
  const started = process.hrtime.bigint();
  const signal = AbortSignal.any([control.signal, AbortSignal.timeout(Number((allowance + 999_999n) / 1_000_000n))]);
  return { signal, finish() {
    signal.throwIfAborted();
    const elapsed = process.hrtime.bigint() - started;
    assert.ok(elapsed < allowance && process.hrtime.bigint() < control.rootDeadline,
      'The copied context media evidence exceeded its operation, venue, or root allocation');
    control.remainingOperations.set(key, remainingOperation - elapsed);
    control.remainingVenues.set(venue, remainingVenue - elapsed);
  } };
}

async function reconcileContextMediaReceipts(plan, { readPair, readGroup, control, caseRun }) {
  const { originalRows, placement, limits, rosterPlacementSha256, windows, attemptId, selections } = plan;
  const challenge = control !== undefined;
  const venues = [];
  const runIds = new Set();
  function rememberRun(runId) {
    assert.ok(typeof runId === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(runId) && !runIds.has(runId),
      'The original context media roster reused or omitted a run');
    runIds.add(runId);
  }
  for (const selection of selections.values()) {
    const { setupWindowMs, workWindowMs, settlementWindowMs } = windows.pair[selection.venue];
    const clock = contextMediaReadClock(selection.venue, 'paired-proof', setupWindowMs + workWindowMs + settlementWindowMs, control, caseRun);
    const { signal } = clock;
    const venue = await readPair(selection, signal, venues.length, clock.releaseDeadline);
    const evidence = await readContextMediaProofPair({ venue, selection, limits, signal, challenge });
    for (const arm of [evidence.text, evidence.refusal, evidence.bounded]) rememberRun(arm.runId);
    clock.finish();
    venues.push(challenge ? { ...venue, rejections: evidence.rejections } : venue);
  }
  const groups = [];
  for (const group of placement.groups) {
    const selection = { ...selections.get(group.venue), contextMediaGroup: group.entryPoint };
    const totalSeconds = contextMediaGroupSeconds(group);
    const clock = contextMediaReadClock(group.venue, copiedGroupOperations[group.entryPoint], totalSeconds * 1_000, control, caseRun);
    const { signal } = clock;
    const evidence = await readGroup(selection, signal, groups.length, clock.releaseDeadline);
    assert.deepEqual([evidence.venue, evidence.contextMediaGroup, evidence.rosterPlacementSha256],
      [group.venue, group.entryPoint, rosterPlacementSha256], 'The context media group result changed its admitted identity');
    assert.deepEqual(evidence.rows.map(row => row.caseId), group.caseIds, 'The context media group receipt omitted or reordered a row');
    for (const [value, seconds] of [[evidence.elapsedNanos, totalSeconds],
      [evidence.fixtureSetupNanos, group.groupSetupSeconds], [evidence.fixtureSettlementNanos, group.groupTerminalSeconds]]) {
      assert.ok(typeof value === 'string' && /^[1-9][0-9]{0,18}$/.test(value) && BigInt(value) < BigInt(seconds) * 1_000_000_000n,
        'The context media group exceeded its frozen reservation');
    }
    const rows = [];
    for (const row of evidence.rows) {
      rememberRun(row.runId);
      const directory = graphObserverScope({ venue: group.venue, attemptId, runId: row.runId });
      const bytes = await readGraphRecord(join(directory, 'context-media-roster-row.json'), signal);
      assert.ok(bytes && digest(bytes) === row.captureSha256, 'The context media row differs from the private native seal');
      const { frozen, capture } = JSON.parse(bytes);
      assert.deepEqual(frozen, selection, 'The native context media row belongs to another group, candidate or contract');
      const observed = await verifyOriginalRow({ directory, capture, expected: originalRows.get(row.caseId), limits, signal, challenge });
      assert.equal(observed.runId, row.runId, 'The sealed context media row changed the brokered run');
      rememberRun(capture.seed.seedRunId);
      if (capture.boundedSeed) rememberRun(capture.boundedSeed.seedRunId);
      if (capture.fallbackSeed) rememberRun(capture.fallbackSeed.seedRunId);
      if (capture.source) rememberRun(capture.source.runId);
      rows.push(challenge ? { ...row, rejections: observed.rejections } : row);
    }
    clock.finish();
    groups.push({ ...evidence, rows });
  }
  control?.signal.throwIfAborted();
  return { venues, groups };
}

/** Release the paired controls and original roster in one controller order. */
export async function collectNativeContextMediaReceipts({ inputs, fixture, commands, started = process.hrtime.bigint() }) {
  const anchorEpochMs = Date.now();
  const anchorNs = process.hrtime.bigint();
  const plan = contextMediaPlan({ inputs, fixture, commands });
  const caseMs = plan.windows.workMs - plan.windows.countMs;
  assert.equal(caseMs, contextMediaStepTimeoutMs.case, 'The context media case timeout differs from indexed plan reservations');
  const deadline = started + BigInt(caseMs) * 1_000_000n;
  const remaining = deadline - process.hrtime.bigint();
  assert.ok(remaining > 0n, 'Case qualification exhausted the context media deadline');
  const caseRun = {
    deadline, signal: AbortSignal.timeout(Number((remaining + 999_999n) / 1_000_000n)),
    epochAt: time => anchorEpochMs + Number((time - anchorNs + 999_999n) / 1_000_000n),
  };
  const release = (selection, signal, _index, deadline) => requestGraphReplayVenue(selection, signal, deadline);
  return reconcileContextMediaReceipts(plan, {
    readPair: release, readGroup: release, caseRun,
  });
}

export async function challengeContextMediaPredecessor({ inputs, fixture, commands, started = process.hrtime.bigint() }) {
  const schedule = JSON.parse(readPinned(parentB4Schedule.path, parentB4Schedule.sha256));
  const starts = schedule.starts.filter(row => row.id === 'macos/controller/b4-control-context');
  assert.equal(starts.length, 1, 'The copied control lost its scheduled root');
  function reservation(id, stage) {
    const rows = starts[0].reservations.filter(row => row.id === id && row.stage === stage);
    assert.ok(rows.length === 1 && Number.isSafeInteger(rows[0].secondsPerReservation) && rows[0].secondsPerReservation > 0
      && rows[0].totalSeconds === rows[0].secondsPerReservation * rows[0].count,
    'The copied control lost its original allocation');
    return rows[0];
  }
  const setup = reservation('root-input-selection-and-identity', 'fixtureSetup');
  assert.equal(setup.count, 1, 'The copied control has multiple input selection windows');
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId, commandId: 'b4-case-context', includeResolvedInputs: true });
  const plan = contextMediaPlan({ inputs: record.resolvedInputs, fixture, commands, schedule });
  assert.equal(record.guard.contextMediaRosterSha256, plan.rosterPlacementSha256, 'The copied control changed the predecessor roster');
  assert.deepEqual(record.evidence.venues.map(venue => venue.venue), [...plan.selections.keys()],
    'The copied control requires both reconciled paired proofs');
  assert.deepEqual(record.evidence.groups.map(group => [group.venue, group.contextMediaGroup]),
    plan.placement.groups.map(group => [group.venue, group.entryPoint]), 'The copied control requires every reconciled original group');
  const windows = [...plan.selections.keys()].map(venue => {
    const row = reservation(`${venue}/CTX-HIST-02/unshared-predicate-actions`, 'work');
    assert.equal(row.count, copiedOperations.length, 'The copied control changed its number of operations');
    return [venue, row];
  });
  const preparationElapsed = process.hrtime.bigint() - started;
  assert.ok(preparationElapsed < BigInt(setup.totalSeconds) * 1_000_000_000n,
    'The copied control exceeded its input selection allocation');
  const allowance = windows.reduce((total, [, row]) => total + row.totalSeconds, 0);
  assert.equal((setup.totalSeconds + allowance) * 1_000, contextMediaStepTimeoutMs.control,
    'The context media control timeout differs from indexed plan reservations');
  const rootDeadline = started + BigInt(setup.totalSeconds + allowance) * 1_000_000_000n;
  const workStarted = process.hrtime.bigint();
  const workDeadline = workStarted + BigInt(allowance) * 1_000_000_000n;
  const deadline = workDeadline < rootDeadline ? workDeadline : rootDeadline;
  const confirmed = await reconcileContextMediaReceipts(plan, {
    control: {
      signal: AbortSignal.timeout(Number((deadline - workStarted + 999_999n) / 1_000_000n)),
      rootDeadline: deadline,
      remainingVenues: new Map(windows.map(([venue, row]) => [venue, BigInt(row.totalSeconds) * 1_000_000_000n])),
      remainingOperations: new Map(windows.flatMap(([venue, row]) => copiedOperations.map(operation =>
        [`${venue}/${operation}`, BigInt(row.secondsPerReservation) * 1_000_000_000n]))),
    },
    readPair: (_selection, _signal, index) => record.evidence.venues[index],
    readGroup: (_selection, _signal, index) => record.evidence.groups[index],
  });
  return { caseAttemptId: record.cucumberAttemptId, ...confirmed };
}
