import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { mkdir, mkdtemp, readFile, realpath } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { captureBoundedMediaCheckpointSource, captureContextMediaSeed, captureFiniteContextTextControl, captureMediaGraphGrantSource, captureWarmContextMediaBounded,
  captureWarmContextMediaRefusalArrivals, contextMediaImage } from './runtime-harness-parent-b4-context-media.mjs';
import { installContextAgent } from './runtime-harness-parent-b4-context-native.mjs';
import { bindFiniteContextMediaAgent, contextMediaRetryPolicy, installContextMediaProof,
  stageContextMediaProofPair } from './runtime-harness-parent-b4-context-media-host.mjs';
import { startOwnedContextMediaPeer } from './runtime-harness-parent-b4-context-media-peer.mjs';
import { captureColdContextMediaResume, readOwnedMediaToolCheckpoint, startContextMediaResumeToolPeer } from './runtime-harness-parent-b4-context-media-resume.mjs';
import { contextMediaGroupSeconds, nativeContextMediaGroups, resolveNativeContextMediaRow } from './runtime-harness-parent-b4-context-media-roster.mjs';
import { checkArtifact, ownedProviderConfig, registerToolPeer } from './runtime-harness-parent-b4-graph-native-case.mjs';
import { readOwnedToolLoopProjection } from './runtime-harness-parent-b4-graph-replay.mjs';
import { publishContextMediaRowWitness, publishContextMediaWitness, serveGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const predicateWorkMs = 450_000;
const supportedRosterEntries = ['initial', 'iteration', 'retry', 'failover', 'graph', 'resume'];
const fallbackProviderId = 'b4-context-media-fallback';
const checkpointToolPolicy = 'permit (principal == Agent::"default-agent", action == Action::"execute_tool", resource == Tool::"b4media__lookup");';
const digest = value => createHash('sha256').update(value).digest('hex');

async function invokeOwnedMediaRun({ runtime, workspaceId, agentId, sessionId, input, model, signal }) {
  const response = await fetch(new URL('/api/uar/runs', runtime.base), {
    method: 'POST', redirect: 'error', credentials: 'omit', cache: 'no-store', signal,
    headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
    body: JSON.stringify({ agent_id: agentId, session_id: sessionId, input, ...(model !== undefined && { model }) }),
  });
  if (response.status !== 200 || !response.headers.get('content-type')?.startsWith('application/json')) {
    await response.body?.cancel();
    assert.fail('The owned runtime did not admit the expected media case');
  }
  const admission = await response.json();
  assert.ok(typeof admission.run_id === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(admission.run_id)
    && admission.stream_url === `/api/uar/runs/${admission.run_id}/stream`, 'The media admission lost its native run identity');
  return admission.run_id;
}

const settlement = (runId, cleanup) => ({
  runId, dispatchSettled: true, evidenceSha256: digest(JSON.stringify({ runId, cleanup })),
});

async function captureRosterRefusal({ row, runtime, peer, seed, fallback, graph, limits, preparationSignal,
  startWork, terminalSignal, stopRuntime, withRuntimeDeadline }) {
  preparationSignal.throwIfAborted();
  const retryConfigured = row.entryPoint === 'retry';
  const { contextTokens, outputLimit, runTokenLimit, sessionTokenLimit } = limits;
  const agentTransition = await bindFiniteContextMediaAgent({ runtime, seed, runTokenLimit, sessionTokenLimit,
    contextStrategy: row.contextStrategy, fallbackSeed: fallback?.seed, graphAgent: graph?.agent, signal: preparationSignal });
  const { workspaceId, agentId, afterRevision: agentRevision } = agentTransition;
  const [providerId, wireModel] = seed.destination.split('/');
  const { expected, noImageProof } = await stageContextMediaProofPair({ directory: runtime.root, peer, seed,
    agentId, agentRevision, providerId, wireModel, pricingModel: seed.destination, agentTransition,
    contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, refusalOnly: true, fallback,
    graphSource: graph?.source, signal: preparationSignal });
  const binding = await withRuntimeDeadline(preparationSignal, () => installContextMediaProof({ runtime, proof: noImageProof,
    imageBound: false, expected, workspaceId, agentId, agentRevision, retryConfigured, signal: preparationSignal }));
  const startup = await binding.readOwnedBinding(preparationSignal);
  const workSignal = startWork();
  const input = `UAR_CASE:${row.caseId} Describe the original synthetic image in a short sentence.`;
  const ownedPeers = fallback ? [peer, fallback.peer] : [peer];
  let runtimeStop;
  const refusal = await captureWarmContextMediaRefusalArrivals({
    scope: { baseUrl: runtime.base.href, workspaceId, sessionId: seed.sessionId, signal: workSignal },
    seed, ownedPeers, agentId, agentRevision, contextStrategy: row.contextStrategy, graphGrant: startup.graphGrant,
    // When both candidates fail pre-dispatch preparation, initial ranking has not selected a root attempt.
    expectedRootAttemptKind: fallback ? null : graph ? 'graph_router' : 'primary', expectedRootRoute: fallback ? null : {
      destination: expected.destination, connectionFingerprint: expected.connectionFingerprint,
    },
    invokeOwnedAttempt: currentSignal => invokeOwnedMediaRun({ runtime, workspaceId, agentId,
      sessionId: seed.sessionId, input, signal: currentSignal }),
    async settleOwnedAttempt(runId) {
      const pid = runtime.uarPid;
      runtimeStop = await stopRuntime();
      assert.ok(runtimeStop?.started === true && runtimeStop.joined === true && runtimeStop.uarPid === pid
        && runtime.uarAlive() === false, 'The media owner run did not join before peer readback');
      return settlement(runId, runtimeStop);
    },
    observePeerGenerations: async () => Object.fromEntries(ownedPeers.map(peer => [peer.id, peer.liveGeneration()])), terminalSignal,
  });
  return { row, seed, agentTransition, startup, restart: binding.restart, refusal, runtimeStop,
    ...(fallback && { fallbackSeed: fallback.seed }),
    ...(graph && { graphSource: { ownerSha256: digest(graph.source.ownerId), sessionId: graph.source.sessionId,
      prefixLength: graph.source.prefixLength, prefixSha256: graph.source.prefixSha256 } }) };
}

async function prepareBoundedRosterSource({ row, runtime, peer, toolPeer, sourceCase, seed, limits, preparationSignal, withRuntimeDeadline }) {
  const { caseId, marker } = sourceCase;
  const { tool } = toolPeer;
  const { contextTokens, outputLimit, runTokenLimit, sessionTokenLimit } = limits;
  const toolPayload = JSON.stringify([{ index: 0, id: tool.callId, type: 'function',
    function: { name: tool.name, arguments: JSON.stringify({ marker }) } }]);
  assert.ok(Buffer.byteLength(toolPayload) <= outputLimit, 'The admitted ceiling cannot bound the owned checkpoint tool payload');
  const agentTransition = await bindFiniteContextMediaAgent({ runtime, seed, runTokenLimit, sessionTokenLimit,
    contextStrategy: row.contextStrategy, checkpointTool: tool.name, signal: preparationSignal });
  const { workspaceId, agentId, afterRevision: agentRevision } = agentTransition;
  const [providerId, wireModel] = seed.destination.split('/');
  const { expected, noImageProof, boundedImageProof } = await stageContextMediaProofPair({ directory: runtime.root, peer, seed,
    agentId, agentRevision, providerId, wireModel, pricingModel: seed.destination, agentTransition,
    contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, signal: preparationSignal });
  const install = (proof, imageBound, signal) => withRuntimeDeadline(signal, () => installContextMediaProof({
    runtime, proof, imageBound, expected, workspaceId, agentId, agentRevision, signal,
  }));
  const bounded = await install(boundedImageProof, true, preparationSignal);
  const sourceBinding = await bounded.readOwnedBinding(preparationSignal);
  await peer.configureBoundedImage({ caseId, wireModel, outputLimit, checkpointMarker: marker }, preparationSignal);
  const input = `UAR_CASE:${caseId} Read the owned reference once, then describe the original image.`;
  const captureSource = (scope, observeToolLoop) => captureBoundedMediaCheckpointSource({ scope, seed, agentRevision, peer, tool, marker,
    expected: { ...expected, caseId, sessionId: seed.sessionId, reply: `controlled-success:${caseId}` },
    invokeOwnedAttempt: signal => invokeOwnedMediaRun({ runtime, workspaceId, agentId, sessionId: seed.sessionId,
      input, signal }), observeToolLoop,
  });
  return { agentTransition, bounded, sourceBinding, expected, input, tool, captureSource,
    reopen: signal => install(noImageProof, false, signal) };
}

async function captureRosterResume({ row, runtime, peer, toolPeer, seed, preparationSignal, startWork,
  terminalSignal, beginSettlement, stopRuntime, ...inputs }) {
  const { agentTransition, bounded, sourceBinding, tool, captureSource, reopen } = await prepareBoundedRosterSource({
    row, runtime, peer, toolPeer, seed, preparationSignal, ...inputs,
  });
  const { workspaceId, afterRevision: agentRevision } = agentTransition;
  const sourceScope = { baseUrl: runtime.base.href, workspaceId, sessionId: seed.sessionId, signal: preparationSignal };
  const source = await captureSource(sourceScope);
  const checkpoint = await readOwnedMediaToolCheckpoint({ scope: sourceScope, seed, sourceRunId: source.runId, agentRevision, tool });
  const toolPeerBefore = toolPeer.readEffect(preparationSignal);
  const reopened = await reopen(preparationSignal);
  assert.equal(reopened.restart.predecessorPid, bounded.restart.replacementPid, 'Resume did not exclude its bounded source process');
  const resumedBinding = await reopened.readOwnedBinding(preparationSignal);
  const scope = { ...sourceScope, signal: startWork() };
  const resume = await captureColdContextMediaResume({ scope, seed, caseId: row.caseId, checkpoint, restart: reopened.restart,
    tool, contextStrategy: row.contextStrategy, sourceBinding, resumedBinding, peer, sourcePeerBaseline: source.peerBaseline,
    observeToolPeer: currentSignal => toolPeer.readEffect(currentSignal), toolPeerBefore, beginSettlement, stopRuntime, terminalSignal });
  return { row, seed, agentTransition, source, sourceRestart: bounded.restart, resume };
}

async function captureRosterIteration({ row, runtime, peer, toolPeer, seed, boundedSeed, preparationSignal, startTransition,
  startWork, terminalSignal, stopRuntime, ...inputs }) {
  const { agentTransition, bounded, sourceBinding, expected, input, tool, captureSource, reopen } = await prepareBoundedRosterSource({
    row, runtime, peer, toolPeer, seed: boundedSeed, preparationSignal, ...inputs,
  });
  const { workspaceId, agentId, afterRevision: agentRevision } = agentTransition;
  const transitionSignal = startTransition();
  const source = await captureSource({ baseUrl: runtime.base.href, workspaceId,
    sessionId: boundedSeed.sessionId, signal: transitionSignal }, readOwnedToolLoopProjection);
  const toolPeerBefore = toolPeer.readEffect(transitionSignal);
  const reopened = await reopen(transitionSignal);
  const startup = await reopened.readOwnedBinding(transitionSignal);
  const refusal = await captureWarmContextMediaRefusalArrivals({
    scope: { baseUrl: runtime.base.href, workspaceId, sessionId: seed.sessionId, signal: startWork() },
    seed, ownedPeers: [peer], agentId, agentRevision, contextStrategy: row.contextStrategy,
    expectedRootAttemptKind: 'primary', expectedRootRoute: {
      destination: expected.destination, connectionFingerprint: expected.connectionFingerprint,
    },
    expectedPeerBaseline: source.peerBaseline, observeToolLoop: readOwnedToolLoopProjection,
    invokeOwnedAttempt: signal => invokeOwnedMediaRun({ runtime, workspaceId, agentId, sessionId: seed.sessionId, input, signal }),
    settleOwnedAttempt: async runId => settlement(runId, await stopRuntime()),
    observePeerGenerations: async () => ({ [peer.id]: peer.liveGeneration() }), terminalSignal,
  });
  return { row, seed, boundedSeed, agentTransition, source, sourceRestart: bounded.restart, startup, restart: reopened.restart, refusal,
    iteration: { sourceBinding, tool, toolPeerBefore, toolPeerAfter: toolPeer.readEffect(terminalSignal) } };
}

/** A matched ordinary refusal and bounded positive inside one owned venue.
 * The supervisor supplies the equivalent persisted seeds and owned stop. */
export async function captureOwnedContextMediaProofPair({
  runtime, peer, refusalSeed, boundedSeed, providerId, wireModel, pricingModel, caseId,
  contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, stopRuntime, signal, terminalSignal,
}) {
  signal.throwIfAborted();
  assert.ok(terminalSignal instanceof AbortSignal && terminalSignal !== signal
    && typeof stopRuntime === 'function'
    && typeof peer?.configureBoundedImage === 'function' && typeof peer?.liveGeneration === 'function'
    && /^[A-Za-z0-9_-]{1,64}$/.test(caseId), 'The media pair is outside the owned work and terminal schedule');
  terminalSignal.throwIfAborted();
  const armSignal = () => AbortSignal.any([signal, AbortSignal.timeout(predicateWorkMs)]);
  assert.notEqual(refusalSeed.sessionId, boundedSeed.sessionId, 'The two media arms must start from separate owner sessions');
  const sharedKeys = ['agentId', 'agentRevision', 'workspaceId', 'caseId', 'parts', 'peerId', 'destination',
    'endpointFingerprint', 'connectionFingerprint', 'providerVerificationSha256'];
  assert.deepEqual(sharedKeys.map(key => boundedSeed[key]), sharedKeys.map(key => refusalSeed[key]),
    'The paired media arms must start with equivalent typed history and the same exact verified destination');
  assert.notEqual(caseId, refusalSeed.caseId, 'The bounded meter must be armed for the new turn, separate from its seed');
  const peerGeneration = peer.liveGeneration();
  const agentTransition = await bindFiniteContextMediaAgent({ runtime, seed: refusalSeed, runTokenLimit, sessionTokenLimit, signal });
  const { agentId, workspaceId, afterRevision: agentRevision } = agentTransition;
  const { expected: shared, noImageProof, boundedImageProof } = await stageContextMediaProofPair({
    directory: runtime.root, peer, seed: refusalSeed, agentId, agentRevision, agentTransition, providerId, wireModel,
    pricingModel, contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, signal,
  });
  await peer.configureBoundedImage({ caseId, wireModel, outputLimit }, signal);
  const endpoint = runtime.base.href;
  const input = `UAR_CASE:${caseId} Describe the original synthetic image in a short sentence.`;
  const invokeOwnedAttempt = (sessionId, attemptInput, signal) => invokeOwnedMediaRun({ runtime, workspaceId, agentId,
    sessionId, input: attemptInput, model: shared.destination, signal });
  const generation = async () => ({ [peer.id]: peer.liveGeneration() });
  const capture = (seed, workSignal, settleOwnedAttempt) => ({
    agentId, agentRevision, seed, ownedPeers: [peer],
    scope: { baseUrl: endpoint, workspaceId, sessionId: seed.sessionId, signal: workSignal },
    invokeOwnedAttempt: currentSignal => invokeOwnedAttempt(seed.sessionId, input, currentSignal),
    settleOwnedAttempt,
    observePeerGenerations: generation,
    terminalSignal,
  });
  const refusalBinding = await installContextMediaProof({
    runtime, proof: noImageProof, imageBound: false, expected: shared, workspaceId, agentId, agentRevision, signal,
  });
  const refusalStartup = await refusalBinding.readOwnedBinding(signal);
  const textSessionId = randomUUID();
  const textCaseId = 'finite-text-control';
  const textInput = `UAR_CASE:${textCaseId} Confirm this text-only control in a short sentence.`;
  const text = await captureFiniteContextTextControl({
    scope: { baseUrl: endpoint, workspaceId, sessionId: textSessionId, signal: armSignal() }, ownedPeers: [peer], agentId, agentRevision,
    expected: { ...shared, sessionId: textSessionId, caseId: textCaseId, reply: `controlled-success:${textCaseId}` },
    invokeOwnedAttempt: currentSignal => invokeOwnedAttempt(textSessionId, textInput, currentSignal),
  });
  let boundedBinding;
  const refusalSignal = armSignal();
  const refusal = await captureWarmContextMediaRefusalArrivals({
    ...capture(refusalSeed, refusalSignal, async (runId, cleanupSignal, { workCompleted }) => {
      if (!workCompleted || refusalSignal.aborted) return settlement(runId, await stopRuntime());
      cleanupSignal.throwIfAborted();
      const predecessorPid = runtime.uarPid;
      boundedBinding = await installContextMediaProof({
        runtime, proof: boundedImageProof, imageBound: true, expected: shared, workspaceId, agentId, agentRevision, signal: refusalSignal,
      });
      refusalSignal.throwIfAborted();
      assert.equal(boundedBinding.restart.predecessorPid, predecessorPid, 'The refusal runtime was not the joined predecessor');
      return settlement(runId, boundedBinding.restart);
    }), expectedRootAttemptKind: 'primary',
    expectedRootRoute: { destination: shared.destination, connectionFingerprint: shared.connectionFingerprint },
  });
  assert.ok(boundedBinding, 'The joined refusal did not admit a bounded successor');
  let boundedStartup;
  const readOwnedBinding = async currentSignal => {
    const observed = await boundedBinding.readOwnedBinding(currentSignal);
    const { countingRevision: _prior, policyManifestSha256: priorPolicy, ...prior } = refusalStartup;
    const { countingRevision: _current, policyManifestSha256: currentPolicy, ...current } = observed;
    assert.deepEqual(current, prior, 'The paired media startup changed inputs beyond the image-counting proof');
    assert.notEqual(currentPolicy, priorPolicy, 'The paired media proof was not changed');
    boundedStartup = observed;
    return observed;
  };
  const expected = { ...shared, sessionId: boundedSeed.sessionId, caseId, reply: `controlled-success:${caseId}` };
  const bounded = await captureWarmContextMediaBounded({
    ...capture(boundedSeed, armSignal(), async runId => settlement(runId, await stopRuntime())), expected, readOwnedBinding,
  });
  assert.ok(new Set([text.runId, refusal.runId, bounded.runId]).size === 3 && peer.liveGeneration() === peerGeneration
    && refusal.original.imageSha256 === bounded.original.imageSha256,
  'Media pairing reused the same run, changed the image or replaced its peer');
  return { expected, text, refusal, bounded, refusalStartup, boundedStartup, agentTransition, peerGeneration,
    policySha256: { refusal: noImageProof.sha256, bounded: boundedImageProof.sha256 },
    restarts: { refusal: refusalBinding.restart, bounded: boundedBinding.restart } };
}

async function readFrozenMediaImage({ selection, candidatePath, identityPath, mediaInputs, signal }) {
  const { image, limits } = mediaInputs;
  const { contextTokens, outputLimit, runTokenLimit, sessionTokenLimit } = limits;
  assert.ok([contextTokens, outputLimit, runTokenLimit].every(value => Number.isSafeInteger(value) && value > 0)
    && contextTokens > outputLimit && runTokenLimit > outputLimit && outputLimit <= 16_384
    && (sessionTokenLimit === null || Number.isSafeInteger(sessionTokenLimit) && sessionTokenLimit >= runTokenLimit)
    && image.sha256 === contextMediaImage.sha256, 'The media fixture limits or image changed before native acquisition');
  await Promise.all([
    checkArtifact(candidatePath, selection.candidateArtifactSha256, signal),
    checkArtifact(identityPath, selection.identityArtifactSha256, signal),
    checkArtifact(image.path, contextMediaImage.sha256, signal),
  ]);
  const imageBytes = await readFile(image.path, { signal });
  assert.equal(digest(imageBytes), contextMediaImage.sha256, 'Context media image bytes changed');
  return imageBytes;
}

async function withOwnedMediaFixture({ selection, candidatePath, identityPath, workspaceId, mediaInputs,
  signal, setupSignal, terminalSignal, beginSettlement, retryConfigured = false, failoverConfigured = false, sourceCase }, work) {
  const { interpreter, peerScript, limits } = mediaInputs;
  const { contextTokens, outputLimit } = limits;
  setupSignal.throwIfAborted();
  const root = resolve('target/dedicated-runtime');
  await mkdir(root, { recursive: true, mode: 0o700 });
  const parentDirectory = await mkdtemp(join(await realpath(root), 'b4-media-'));
  const startPeer = id => startOwnedContextMediaPeer({ venue: selection.venue, id,
    interpreter, script: peerScript, parentDirectory, setupSignal, terminalSignal, beginSettlement });
  const peer = await startPeer('context-media');
  let fallbackPeer;
  let toolPeer;
  const runtimeDeadline = new AbortController();
  async function withRuntimeDeadline(stageSignal, operation) {
    stageSignal.throwIfAborted();
    const abort = () => runtimeDeadline.abort(stageSignal.reason);
    stageSignal.addEventListener('abort', abort, { once: true });
    try {
      return await operation();
    } finally {
      stageSignal.removeEventListener('abort', abort);
    }
  }
  const holder = {};
  let stopped;
  function stopRuntime() {
    beginSettlement?.();
    stopped ??= (async () => {
      const runtime = holder.handle;
      if (!runtime) return { started: false };
      const uarPid = runtime.uarPid;
      const proxyPid = runtime.proxyPid;
      const errors = await runtime.stop();
      assert.deepEqual(errors, [], 'The owned context media runtime did not join');
      if (uarPid !== null) assert.equal(runtime.uarAlive(), false, 'The context media UAR process was not retired');
      return { started: true, uarPid, proxyPid, joined: true };
    })();
    return stopped;
  }
  let observations;
  let failure;
  try {
    const providerId = 'openai';
    const wireModel = 'gpt-4o-mini';
    const pricingModel = `${providerId}/${wireModel}`;
    function providerConfig(provider, peer) {
      const config = ownedProviderConfig(peer.wireBaseUrl, { provider, model: wireModel, contextWindow: contextTokens });
      Object.assign(config.providers[0].models[0], {
        supports_vision: true, max_output_tokens: outputLimit, pricing_identity: { provider_id: providerId, model_id: wireModel },
      });
      return config;
    }
    const config = providerConfig(providerId, peer);
    if (failoverConfigured) {
      fallbackPeer = await startPeer(fallbackProviderId);
      config.providers.push(...providerConfig(fallbackProviderId, fallbackPeer).providers);
    }
    config.llm.max_retries = retryConfigured ? contextMediaRetryPolicy.transportConfigMaxRetries : 0;
    if (retryConfigured) {
      config.resilience = { retries_enabled: contextMediaRetryPolicy.retriesEnabled,
        retry_max_attempts: contextMediaRetryPolicy.retryMaxAttempts };
    }
    if (sourceCase) {
      toolPeer = await startContextMediaResumeToolPeer(sourceCase);
      config.server = { mcp_shared_transports_enabled: true };
    }
    const runtime = await withRuntimeDeadline(setupSignal, () => startDedicatedRuntime({}, holder, { backend: 'surreal', embeddedSurreal: true,
      uarBinary: candidatePath, identityProxyBinary: identityPath, label: `b4-context-media-${selection.venue}`,
      signal: AbortSignal.any([signal, runtimeDeadline.signal]), config: { ...config, harness: { mode: 'typed' } },
      ...(toolPeer && { toolPolicy: checkpointToolPolicy }),
    }));
    setupSignal.throwIfAborted();
    const { agentRevision } = await installContextAgent(runtime, workspaceId, wireModel, setupSignal);
    if (toolPeer) await registerToolPeer(runtime.base, workspaceId, toolPeer, setupSignal);
    for (const { id } of config.providers) {
      const response = await fetch(new URL(`/api/uar/providers/${id}/test`, runtime.base), {
        method: 'POST', redirect: 'error', credentials: 'omit', cache: 'no-store', signal: setupSignal,
        headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
        body: JSON.stringify({ model: wireModel, output_token_cap: outputLimit }),
      });
      if (response.status !== 200) {
        await response.body?.cancel();
        assert.fail('The owned image fixture could not verify its exact provider model');
      }
      const verification = await response.json();
      assert.deepEqual([verification.ok, verification.provider_id, verification.model_id, verification.received_text],
        [true, id, wireModel, true], 'The owned image fixture provider verification was for another destination');
    }
    setupSignal.throwIfAborted();
    observations = await work({ runtime, peer, fallbackPeer, toolPeer, stopRuntime, withRuntimeDeadline, providerId, wireModel, pricingModel, agentRevision });
  } catch (error) {
    failure = error;
  }
  const cleanupFailures = [];
  let runtimeStop;
  let peerStop;
  let fallbackPeerStop;
  let toolPeerStopSha256;
  try { runtimeStop = await stopRuntime(); } catch (error) { cleanupFailures.push(error); }
  try { peerStop = await peer.stop(); } catch (error) { cleanupFailures.push(error); }
  try { fallbackPeerStop = await fallbackPeer?.stop(); } catch (error) { cleanupFailures.push(error); }
  try { toolPeerStopSha256 = await toolPeer?.close(); } catch (error) { cleanupFailures.push(error); }
  if (cleanupFailures.length > 0) {
    throw new AggregateError(failure ? [failure, ...cleanupFailures] : cleanupFailures, 'The owned context media work or settlement failed');
  }
  if (failure) throw failure;
  if (toolPeer) assert.equal(toolPeerStopSha256, (observations.resume ?? observations.iteration).toolPeerAfter,
    'The tool effect journal changed during owned fixture settlement');
  return { ...observations, runtimeStop, peerStop, ...(fallbackPeer && { fallbackPeerStop }), ...(toolPeer && { toolPeerStopSha256 }) };
}

/** Provision one isolated run row selected from the frozen roster.
 * The venue owner supplies the enclosing group acquisition and retirement clocks. */
export async function captureOwnedContextMediaRunRow({ roster, caseId, selection, candidatePath, identityPath, workspaceId,
  mediaInputs, setupSignal, signal, terminalSignal, setupCompleted, beginSettlement }) {
  const { row, group } = resolveNativeContextMediaRow({ roster, selection, caseId });
  assert.ok(supportedRosterEntries.includes(row.entryPoint)
    && group.rowWorkSeconds * 1_000 === predicateWorkMs
    && Number.isSafeInteger(group.rowPreparationSeconds) && group.rowPreparationSeconds > 0
    && [setupSignal, signal, terminalSignal].every(clock => clock instanceof AbortSignal)
    && new Set([setupSignal, signal, terminalSignal]).size === 3,
  'The media run row has no matching frozen entry and preparation lease');
  signal.throwIfAborted();
  terminalSignal.throwIfAborted();
  const imageBytes = await readFrozenMediaImage({ selection, candidatePath, identityPath, mediaInputs, signal: setupSignal });
  const sourceCase = ['resume', 'iteration'].includes(row.entryPoint) ? {
    caseId: row.caseId.replace(/^FAIL-unknown_media_count-([a-z-]+)-(?:resume|iteration)$/, 'media-source-$1'), marker: randomUUID(),
  } : undefined;
  return withOwnedMediaFixture({ selection, candidatePath, identityPath, workspaceId, mediaInputs, setupSignal,
    signal, terminalSignal, beginSettlement, sourceCase, retryConfigured: row.entryPoint === 'retry', failoverConfigured: row.entryPoint === 'failover' }, async ({ runtime, peer, fallbackPeer, toolPeer, stopRuntime,
    withRuntimeDeadline, providerId, wireModel, agentRevision }) => {
    setupCompleted();
    const preparationMs = group.rowPreparationSeconds * 1_000;
    const preparationDeadline = process.hrtime.bigint() + BigInt(preparationMs) * 1_000_000n;
    const preparationSignal = AbortSignal.any([signal, AbortSignal.timeout(preparationMs)]);
    function requirePreparation() {
      preparationSignal.throwIfAborted();
      terminalSignal.throwIfAborted();
      assert.ok(process.hrtime.bigint() < preparationDeadline, 'The frozen row preparation window elapsed before its predicate');
    }
    let transition;
    function startTransition() {
      requirePreparation();
      assert.equal(group.rowTransitionSeconds, 300, 'The iteration row lost its frozen transition reserve');
      transition = rosterClock(secondsToNanos(group.rowTransitionSeconds), signal);
      return transition.signal;
    }
    function startWork() {
      terminalSignal.throwIfAborted();
      if (transition) transition.elapsed();
      else requirePreparation();
      return AbortSignal.any([signal, AbortSignal.timeout(group.rowWorkSeconds * 1_000)]);
    }
    const ownedPeers = fallbackPeer ? [peer, fallbackPeer] : [peer];
    const captureSeed = (providerId, peer, agentRevision, seedCaseId) => captureContextMediaSeed({ baseUrl: runtime.base.href,
      workspaceId, sessionId: randomUUID(), agentId: 'default-agent', agentRevision, providerId, wireModel,
      selectedPeerId: peer.id, ownedPeers, imageBytes, seedCaseId, signal: preparationSignal });
    let fallback;
    if (fallbackPeer) {
      const alternate = await installContextAgent(runtime, workspaceId, wireModel, preparationSignal, { provider: fallbackProviderId });
      fallback = { peer: fallbackPeer,
        seed: await captureSeed(fallbackProviderId, fallbackPeer, alternate.agentRevision, 'media-roster-fallback-seed') };
      ({ agentRevision } = await installContextAgent(runtime, workspaceId, wireModel, preparationSignal));
    }
    const seed = await captureSeed(providerId, peer, agentRevision, 'media-roster-seed');
    if (row.entryPoint === 'iteration') {
      const boundedSeed = await captureSeed(providerId, peer, agentRevision, 'media-roster-seed');
      return captureRosterIteration({ row, runtime, peer, toolPeer, sourceCase, seed, boundedSeed, limits: mediaInputs.limits,
        preparationSignal, startTransition, startWork, terminalSignal, stopRuntime, withRuntimeDeadline });
    }
    if (sourceCase) return captureRosterResume({ row, runtime, peer, toolPeer, sourceCase, seed, limits: mediaInputs.limits,
      preparationSignal, startWork, terminalSignal, beginSettlement, stopRuntime, withRuntimeDeadline });
    let graph;
    if (row.entryPoint === 'graph') {
      const scope = { baseUrl: runtime.base.href, workspaceId, sessionId: seed.sessionId, signal: preparationSignal };
      const source = await captureMediaGraphGrantSource(scope, seed);
      const agent = await installContextAgent(runtime, workspaceId, wireModel, preparationSignal, { graph: true });
      graph = { source, agent };
    }
    return captureRosterRefusal({ row, runtime, peer, seed, limits: mediaInputs.limits,
      fallback, graph, preparationSignal, startWork, terminalSignal, stopRuntime, withRuntimeDeadline });
  });
}

const secondsToNanos = seconds => BigInt(seconds) * 1_000_000_000n;
const nanosToMillis = nanos => Number((nanos + 999_999n) / 1_000_000n);

function rosterClock(allowance, parentSignal) {
  const started = process.hrtime.bigint();
  const signal = AbortSignal.any([parentSignal, AbortSignal.timeout(nanosToMillis(allowance))]);
  return { signal, elapsed() {
    signal.throwIfAborted();
    const elapsed = process.hrtime.bigint() - started;
    assert.ok(elapsed < allowance, 'The native context media operation exceeded its scheduled window');
    return elapsed;
  } };
}

function fixtureSettlementClock(allowance, parentSignal) {
  const abort = new AbortController();
  const signal = AbortSignal.any([parentSignal, abort.signal]);
  let clock;
  let detach;
  return {
    signal,
    begin() {
      if (clock) return;
      clock = rosterClock(allowance, parentSignal);
      const expire = () => abort.abort(clock.signal.reason);
      clock.signal.addEventListener('abort', expire, { once: true });
      detach = () => clock.signal.removeEventListener('abort', expire);
      if (clock.signal.aborted) expire();
    },
    elapsed() {
      assert.ok(clock, 'The native context media fixture never settled');
      return clock.elapsed();
    },
    dispose() { detach?.(); },
  };
}

export async function serveOwnedContextMediaRoster({ selection, roster, candidatePath, identityPath, mediaInputs, signal, terminalSignal, remainingMs }) {
  const frozen = { ...selection, scenarioId: 'CTX-HIST-02', rosterPlacementSha256: roster.placementSha256 };
  const groups = nativeContextMediaGroups({ roster, selection: frozen });
  assert.ok(groups.every(group => supportedRosterEntries.includes(group.entryPoint)),
    'The worker roster has an original entry with no admitted native producer');
  for (const group of groups) {
    const groupSelection = { ...frozen, contextMediaGroup: group.entryPoint };
    const groupSeconds = contextMediaGroupSeconds(group);
    await serveGraphReplayVenue(groupSelection, async releasedSignal => {
      const rows = [];
      const groupClock = rosterClock(secondsToNanos(groupSeconds), releasedSignal);
      let setupLeft = secondsToNanos(group.groupSetupSeconds);
      let settlementLeft = secondsToNanos(group.groupTerminalSeconds);
      for (const caseId of group.caseIds) {
        const rowSetup = rosterClock(secondsToNanos(group.rowSetupSeconds), groupClock.signal);
        const workspaceId = randomUUID();
        rowSetup.elapsed();
        const setup = rosterClock(setupLeft, groupClock.signal);
        const settlement = fixtureSettlementClock(settlementLeft, terminalSignal);
        let capture;
        try {
          capture = await captureOwnedContextMediaRunRow({ roster, caseId, selection: groupSelection,
            candidatePath, identityPath, workspaceId, mediaInputs, setupSignal: setup.signal, signal: groupClock.signal,
            terminalSignal: settlement.signal, setupCompleted: () => { setupLeft -= setup.elapsed(); }, beginSettlement: settlement.begin });
          settlementLeft -= settlement.elapsed();
        } finally {
          settlement.dispose();
        }
        const retention = rosterClock(secondsToNanos(group.rowTerminalSeconds),
          AbortSignal.any([groupClock.signal, terminalSignal]));
        rows.push(await publishContextMediaRowWitness({ frozen: groupSelection, capture }, retention.signal));
        retention.elapsed();
      }
      return { venue: frozen.venue, contextMediaGroup: group.entryPoint, rosterPlacementSha256: roster.placementSha256, rows,
        elapsedNanos: String(groupClock.elapsed()), fixtureSetupNanos: String(secondsToNanos(group.groupSetupSeconds) - setupLeft),
        fixtureSettlementNanos: String(secondsToNanos(group.groupTerminalSeconds) - settlementLeft) };
    }, signal, { windowMs: groupSeconds * 1_000, remainingMs });
  }
}

export async function serveOwnedContextMedia({ selection, roster, candidatePath, identityPath, workspaceId, mediaInputs, signal, terminalSignal, remainingMs }) {
  const { limits, setupWindowMs, workWindowMs, settlementWindowMs } = mediaInputs;
  const { contextTokens, outputLimit, runTokenLimit, sessionTokenLimit } = limits;
  const caseId = `media-proof-${selection.venue}`;
  assert.ok(Buffer.byteLength(`controlled-success:${caseId}`) <= outputLimit && Number.isSafeInteger(setupWindowMs) && setupWindowMs > 0
    && Number.isSafeInteger(workWindowMs) && workWindowMs === 4 * predicateWorkMs, 'The paired media fixture has no admitted lease or reply cap');
  const imageBytes = await readFrozenMediaImage({ selection, candidatePath, identityPath, mediaInputs, signal });
  const frozen = { ...selection, scenarioId: 'CTX-HIST-02', rosterPlacementSha256: roster.placementSha256 };
  await serveGraphReplayVenue(frozen, async releasedSignal => {
    const mediaSignal = AbortSignal.any([releasedSignal, AbortSignal.timeout(setupWindowMs + workWindowMs)]);
    const setupSignal = AbortSignal.any([mediaSignal, AbortSignal.timeout(setupWindowMs)]);
    const settlement = fixtureSettlementClock(BigInt(settlementWindowMs) * 1_000_000n, terminalSignal);
    try {
      const observations = await withOwnedMediaFixture({ selection, candidatePath, identityPath, workspaceId, mediaInputs,
        signal: mediaSignal, setupSignal, terminalSignal: settlement.signal, beginSettlement: settlement.begin }, async ({
        runtime, peer, stopRuntime, providerId, wireModel, pricingModel, agentRevision,
      }) => {
        const workSignal = AbortSignal.any([mediaSignal, AbortSignal.timeout(workWindowMs)]);
        const seedSignal = AbortSignal.any([workSignal, AbortSignal.timeout(predicateWorkMs)]);
        const seedCaseId = `media-seed-${selection.venue}`;
        const seedArgs = { baseUrl: runtime.base.href, workspaceId, agentId: 'default-agent', agentRevision, providerId, wireModel,
          selectedPeerId: peer.id, ownedPeers: [peer], imageBytes, seedCaseId, signal: seedSignal };
        const refusalSeed = await captureContextMediaSeed({ ...seedArgs, sessionId: randomUUID() });
        const boundedSeed = await captureContextMediaSeed({ ...seedArgs, sessionId: randomUUID() });
        const pair = await captureOwnedContextMediaProofPair({
          runtime, peer, refusalSeed, boundedSeed, providerId, wireModel, pricingModel, caseId,
          contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, stopRuntime,
          signal: workSignal, terminalSignal: settlement.signal,
        });
        return { refusalSeed, boundedSeed, pair };
      });
      const receipt = await publishContextMediaWitness({ frozen, ...observations }, limits, settlement.signal);
      settlement.elapsed();
      return receipt;
    } finally {
      settlement.dispose();
    }
  }, signal, { windowMs: setupWindowMs + workWindowMs + settlementWindowMs, remainingMs });
}
