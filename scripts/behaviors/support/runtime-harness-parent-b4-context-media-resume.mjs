import assert from 'node:assert/strict';
import { isDeepStrictEqual } from 'node:util';
import { startMcpPeer } from './deferred-mcp-peers.mjs';
import { compareParts, digest, summarize } from './capability-fixture.mjs';
import { captureWarmContextMediaRefusalArrivals, checkContextMediaRefusalReceipt, contextMediaImage } from './runtime-harness-parent-b4-context-media.mjs';

const identifier = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const sha256 = /^[a-f0-9]{64}$/;
const node = 'tool_loop_1';
const maxReadBytes = 2 * 1024 * 1024;
const boundedImageRevision = 'synthetic-image-envelope-v1';
const toolServer = 'b4media';
const toolName = 'lookup';
const qualifiedTool = `${toolServer}__${toolName}`;

/** Own the single read-only effect used to materialize the source checkpoint. */
export async function startContextMediaResumeToolPeer({ marker, caseId }) {
  assert.ok(typeof marker === 'string' && /^[A-Za-z0-9_-]{1,64}$/.test(marker)
    && typeof caseId === 'string' && /^media-source-(sliding-window|keep-first-last|progressive-summarization)$/.test(caseId),
  'The checkpoint peer requires its exact owned source marker');
  const resultText = `Observed ${marker}`;
  const expected = { marker };
  let exchange;
  let failed = false;
  const peer = await startMcpPeer([{
    name: toolName, description: 'Read the value for the isolated media checkpoint fixture',
    inputSchema: { type: 'object', required: ['marker'], additionalProperties: false, properties: { marker: { type: 'string' } } },
    annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false },
  }], (name, args) => {
    assert.ok(name === toolName && isDeepStrictEqual(args, expected), 'Incorrect media checkpoint tool input');
    return resultText;
  }, {
    maxEvents: 64,
    recordExchange(request, response) {
      if (exchange || request.method !== 'tools/call' || request.params?.name !== toolName
        || !isDeepStrictEqual(request.params.arguments, expected) || response.result?.isError !== false
        || !isDeepStrictEqual(response.result.content, [{ type: 'text', text: resultText }])) {
        failed = true;
        return;
      }
      exchange = { id: request.id, markerSha256: digest(marker), resultTextSha256: digest(resultText) };
    },
    recordCaptureFailure() { failed = true; },
  });
  const tool = { callId: `call-${caseId}`, name: qualifiedTool, resultTextSha256: digest(resultText) };
  let observed = false;
  function snapshot() {
    assert.ok(!failed && exchange && peer.activeRequests() === 0
      && peer.events.filter(row => row.method === 'tools/call').length === 1,
    'The owned checkpoint tool has no single settled exchange');
    return digest(JSON.stringify({ tool, exchange }));
  }
  return { serverName: toolServer, url: peer.url, tool,
    readEffect(signal) {
      signal.throwIfAborted();
      const readback = snapshot();
      observed = true;
      return readback;
    },
    async close() {
      await peer.close();
      return observed ? snapshot() : null;
    },
  };
}

function readOwner(scope, path, input) {
  const url = new URL(scope.baseUrl);
  assert.ok(url.protocol === 'http:' && url.hostname === '127.0.0.1' && url.port && url.pathname === '/'
    && !url.username && !url.password && !url.search && !url.hash
    && [scope.workspaceId, scope.sessionId].every(id => identifier.test(id ?? '')), 'Media resume must use its exact owned identity proxy');
  return fetch(new URL(path, url), {
    signal: scope.signal, credentials: 'omit', redirect: 'error', cache: 'no-store',
    headers: { Accept: 'application/json', 'x-uar-workspace-id': scope.workspaceId, 'X-UAR-Session-ID': scope.sessionId,
      ...(input !== undefined && { 'Content-Type': 'application/json' }) },
    ...(input !== undefined && { method: 'POST', body: JSON.stringify(input) }),
  });
}

async function readJson(scope, path, input) {
  const response = await readOwner(scope, path, input);
  if (response.status !== 200 || !response.headers.get('content-type')?.startsWith('application/json') || !response.body) {
    await response.body?.cancel();
    assert.fail(`Media resume owner endpoint returned ${response.status} for ${path}`);
  }
  const chunks = [];
  let bytes = 0;
  for await (const chunk of response.body) {
    bytes += chunk.length;
    assert.ok(bytes <= maxReadBytes, 'Media resume owner read exceeded the capture bound');
    chunks.push(chunk);
  }
  return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks)));
}

/** Verify the actual native ToolLoop cut. Keep only digests and owner-scoped
 * identities outside the private image-bearing source response. */
export async function readOwnedMediaToolCheckpoint({ scope, seed, sourceRunId, agentRevision, tool }) {
  assert.ok(identifier.test(sourceRunId ?? '') && sourceRunId !== seed.seedRunId
    && scope.sessionId === seed.sessionId && scope.workspaceId === seed.workspaceId
    && digest(new URL(scope.baseUrl).href) === seed.ownerEndpointSha256
    && identifier.test(tool.callId ?? '') && tool.name === qualifiedTool && sha256.test(tool.resultTextSha256 ?? ''),
  'The media checkpoint source is outside its image seed and owned tool identity');
  const base = `/api/uar/runs/${sourceRunId}`;
  const [run, list, outcomes] = await Promise.all([
    readJson(scope, base), readJson(scope, `${base}/checkpoints`), readJson(scope, `${base}/tool-outcomes`),
  ]);
  assert.deepEqual([run.run_id, run.conversation_id, run.agent_id, run.agent_revision, run.status],
    [sourceRunId, seed.sessionId, seed.agentId, agentRevision, 'done'], 'The source checkpoint has no completed native owner run');
  assert.ok(list.run_id === sourceRunId && list.execution_restorable === true && list.unavailable_reason === undefined
    && Array.isArray(list.checkpoints) && list.checkpoints.length === 1, 'The source must expose the one real restorable ToolLoop cut');
  const [checkpoint] = list.checkpoints;
  const protection = checkpoint.protection;
  assert.ok(identifier.test(checkpoint.id ?? '') && checkpoint.run_id === sourceRunId && checkpoint.thread_id === seed.sessionId
    && checkpoint.node_id === node && checkpoint.iteration === 1 && protection?.schema_version === 1
    && protection.completeness === 'complete' && sha256.test(protection.authorization_sha256)
    && protection.authorization_sha256 === checkpoint.state?._checkpoint_authorization_digest
    && digest(protection.raw_history_json) === protection.raw_history_sha256
    && digest(protection.raw_state_json) === protection.raw_state_sha256,
  'The exact ToolLoop cut lacks its complete host-protected image history');
  const messages = JSON.parse(protection.raw_history_json);
  assert.ok(isDeepStrictEqual(messages, checkpoint.messages), 'The displayed ToolLoop checkpoint changed its protected history');
  assert.ok(isDeepStrictEqual(JSON.parse(protection.raw_state_json), checkpoint.state), 'The displayed ToolLoop checkpoint changed its protected state');
  const withImage = messages.filter(row => Array.isArray(row.content) && row.content.some(part => part.type === 'image_url'));
  assert.ok(withImage.length === 1 && withImage[0].role === 'user' && seed.parts[1]?.sha256 === contextMediaImage.sha256,
    'The durable checkpoint lacks its unique original image-bearing user record');
  compareParts(summarize(withImage[0].content), seed.parts);
  const callIndex = messages.findIndex(row => row.tool_calls?.some(call => call.id === tool.callId));
  const caller = messages[callIndex];
  const result = messages[callIndex + 1];
  assert.ok(caller?.role === 'assistant' && caller.tool_calls.length === 1 && caller.tool_calls[0].function?.name === tool.name
    && result?.role === 'tool' && result.tool_call_id === tool.callId && typeof result.content === 'string',
  'The protected media checkpoint changed the completed tool call and result');
  const projectedResult = JSON.parse(result.content);
  assert.ok(projectedResult.isError === false && projectedResult.content?.length === 1
    && projectedResult.content[0]?.type === 'text' && typeof projectedResult.content[0].text === 'string'
    && digest(projectedResult.content[0].text) === tool.resultTextSha256,
  'The projected tool result no longer matches the single owned text effect');
  const [effect] = outcomes.receipts ?? [];
  assert.ok(outcomes.run_id === sourceRunId && outcomes.receipts?.length === 1 && effect.call_id === tool.callId
    && effect.tool === tool.name && effect.outcome === 'succeeded' && effect.completeness === 'complete'
    && effect.legacy_uncertain === false, 'The checkpoint is missing its single canonical completed effect');
  return { checkpointId: checkpoint.id, sourceRunId, sessionId: checkpoint.thread_id, agentRevision,
    authorizationSha256: protection.authorization_sha256, historySha256: protection.raw_history_sha256,
    stateSha256: protection.raw_state_sha256, messageCount: messages.length,
    stateKeys: Object.keys(checkpoint.state).length, imageSha256: seed.parts[1].sha256, effect };
}

function exactResumeAdmission(admission, checkpoint) {
  assert.ok(identifier.test(admission.run_id ?? '') && admission.run_id !== checkpoint.sourceRunId
    && admission.resumed_from_run_id === checkpoint.sourceRunId && admission.checkpoint_id === checkpoint.checkpointId
    && admission.checkpoint_node_id === node && admission.checkpoint_iteration === 1
    && admission.restored_messages === checkpoint.messageCount && admission.restored_state_keys === checkpoint.stateKeys
    && admission.stream_url === `/api/uar/runs/${admission.run_id}/stream`, 'Owner resume did not restore the exact durable ToolLoop checkpoint');
  return admission.run_id;
}

function exactResumeBindings({ sourceBinding, resumedBinding, checkpoint, seed, contextStrategy }) {
  const { countingRevision: bounded, policyManifestSha256: sourceManifest, ...source } = sourceBinding;
  const { countingRevision: absent, policyManifestSha256: resumedManifest, ...resumed } = resumedBinding;
  assert.ok(bounded === boundedImageRevision && absent === undefined && sha256.test(sourceManifest) && sha256.test(resumedManifest)
    && sourceManifest !== resumedManifest && sha256.test(source.pairedManifestSha256) && sha256.test(source.runtimeConfigSha256)
    && source.agentRevision === checkpoint.agentRevision && source.agentId === seed.agentId
    && source.destination === seed.destination && source.connectionFingerprint === seed.connectionFingerprint
    && Number.isSafeInteger(source.runTokenLimit) && source.runTokenLimit > 0,
  'Source and resume need the same finite owner route with only the trusted image bound removed');
  assert.deepEqual(source.contextStrategy, contextStrategy, 'The checkpoint setup changed the frozen resume strategy');
  assert.deepEqual(resumed, source, 'The cold resume changed a startup input beyond the image counting proof');
}

function exactOwnedRestart(restart) {
  assert.ok(restart?.predecessorExit?.code === 0 && restart.predecessorExit.signal === null
    && Number.isSafeInteger(restart.predecessorPid) && Number.isSafeInteger(restart.replacementPid)
    && restart.predecessorPid > 0 && restart.replacementPid > 0 && restart.predecessorPid !== restart.replacementPid
    && restart.shutdownMarker === 'UAR_SHUTDOWN outcome=graceful_complete' && sha256.test(restart.predecessorLogSha256)
    && /^\d+$/.test(restart.storeBefore?.device) && /^\d+$/.test(restart.storeBefore?.inode),
  'Media resume lacks confirmed predecessor retirement and an owned store');
  assert.deepEqual(restart.storeBefore, restart.storeAfter, 'Media resume changed the owned durable store');
}

/** Bind the cold owner resume and the local refusal to one checkpoint and run. */
export function checkContextMediaResumeReceipt({ capture, seed, contextStrategy, peerId }) {
  const { checkpoint, reopened, after, admission, resumedOutcomes, restart, refusal, toolPeerBefore, toolPeerAfter,
    sourceBinding, resumedBinding, sourcePeerBaseline } = capture;
  exactResumeBindings({ sourceBinding, resumedBinding, checkpoint, seed, contextStrategy });
  assert.deepEqual(reopened, checkpoint, 'The original media checkpoint or effect changed on restart');
  assert.deepEqual(after, checkpoint, 'The continuation changed the original media checkpoint or tool effect');
  exactOwnedRestart(restart);
  const runId = exactResumeAdmission(admission, checkpoint);
  assert.ok(runId === refusal.runId && runId !== seed.seedRunId && checkpoint.sessionId === seed.sessionId
    && checkpoint.imageSha256 === contextMediaImage.sha256, 'Media resume refusal is detached from the reconstructed owner run');
  assert.deepEqual(resumedOutcomes, { run_id: runId, receipts: [] }, 'The refused resume acquired another canonical tool receipt');
  assert.ok(sha256.test(toolPeerBefore) && toolPeerAfter === toolPeerBefore, 'The refused resume repeated or lost the independent tool effect');
  const baseline = refusal.arrivals.find(row => row.peer === peerId);
  assert.deepEqual(sourcePeerBaseline, { peerId, generation: refusal.peerGenerations[peerId],
    arrivals: baseline?.before, cursor: baseline?.cursorBefore },
  'The provider peer received another request between the checkpoint source and cold resume');
  return checkContextMediaRefusalReceipt({ capture: refusal, seed, agentRevision: checkpoint.agentRevision, contextStrategy,
    expectedRootAttemptKind: 'primary', expectedRootRoute: { destination: seed.destination, connectionFingerprint: seed.connectionFingerprint },
    expectedPeers: [peerId] });
}

export function challengeContextMediaResumeReceipt(input) {
  const confirmed = checkContextMediaResumeReceipt(input);
  const changes = [
    ['changed_checkpoint_history', copy => { copy.reopened.historySha256 = digest('different protected history'); }, /checkpoint or effect changed on restart/],
    ['substituted_checkpoint', copy => { copy.admission.checkpoint_id = 'other-checkpoint'; }, /did not restore the exact durable ToolLoop checkpoint/],
    ['repeated_tool_effect', copy => { copy.toolPeerAfter = digest('other tool effects'); }, /repeated or lost the independent tool effect/],
    ['substituted_store', copy => { copy.restart.storeAfter.inode = `${copy.restart.storeBefore.inode}0`; }, /changed the owned durable store/],
    ['arrival_during_restart', copy => {
      const [peer] = copy.refusal.arrivals;
      peer.before += 1;
      peer.after += 1;
      peer.cursorBefore += 1;
      peer.cursorAfter += 1;
    }, /another request between the checkpoint source and cold resume/],
  ];
  const rejections = changes.map(([name, mutate, reason]) => {
    const copy = structuredClone(input.capture);
    mutate(copy);
    assert.throws(() => checkContextMediaResumeReceipt({ ...input, capture: copy }), reason, `The copied resume did not reject ${name}`);
    return name;
  });
  return { ...confirmed, rejections };
}

/** The venue supplies an already restored candidate with the same finite
 * policy and an absent image bound. Never send caller-supplied history. */
export async function captureColdContextMediaResume({ stopRuntime, restart, ...inputs }) {
  assert.equal(typeof stopRuntime, 'function', 'The cold resume fixture requires its owned runtime stop');
  let stop;
  function joinRuntime() {
    stop ??= Promise.resolve().then(async () => {
      const stopped = await stopRuntime();
      assert.ok(stopped?.joined === true && stopped.uarPid === restart?.replacementPid,
        'The resumed runtime was not joined before independent peer readback');
      return stopped;
    });
    return stop;
  }
  try {
    return await observeColdContextMediaResume({ ...inputs, restart, stopRuntime: joinRuntime });
  } catch (error) {
    // Once the refusal collector has taken ownership of the join, its
    // settlement callback already reports failures from that same promise.
    if (!stop) {
      try { await joinRuntime(); } catch (cleanup) {
        throw new AggregateError([error, cleanup], 'Cold media resume observation and native runtime settlement failed');
      }
    }
    throw error;
  }
}

async function observeColdContextMediaResume({ scope, seed, caseId, checkpoint, restart, tool, contextStrategy, sourceBinding, resumedBinding,
  peer, sourcePeerBaseline, observeToolPeer, toolPeerBefore, beginSettlement, stopRuntime, terminalSignal }) {
  exactResumeBindings({ sourceBinding, resumedBinding, checkpoint, seed, contextStrategy });
  exactOwnedRestart(restart);
  assert.ok(typeof caseId === 'string' && /^FAIL-unknown_media_count-[a-z-]+-resume$/.test(caseId) && caseId.length <= 64
    && sha256.test(toolPeerBefore) && typeof observeToolPeer === 'function' && sourcePeerBaseline?.peerId === peer.id
    && sha256.test(sourcePeerBaseline.generation) && Number.isSafeInteger(sourcePeerBaseline.arrivals)
    && Number.isSafeInteger(sourcePeerBaseline.cursor),
  'The native resume needs its original roster identity, tool peer and owned runtime');
  const checkpointArgs = { scope, seed, sourceRunId: checkpoint.sourceRunId, agentRevision: checkpoint.agentRevision, tool };
  const reopened = await readOwnedMediaToolCheckpoint(checkpointArgs);
  assert.deepEqual(reopened, checkpoint, 'The source checkpoint is unavailable after the controlled restart');
  assert.equal(await observeToolPeer(scope.signal), toolPeerBefore, 'The checkpoint tool peer changed before resume');
  let admission;
  let after;
  let resumedOutcomes;
  const refusal = await captureWarmContextMediaRefusalArrivals({ scope, seed, ownedPeers: [peer], agentId: seed.agentId,
    agentRevision: checkpoint.agentRevision, contextStrategy, expectedRootAttemptKind: 'primary',
    expectedRootRoute: { destination: seed.destination, connectionFingerprint: seed.connectionFingerprint },
    observePeerGenerations: async () => ({ [peer.id]: peer.liveGeneration() }), terminalSignal, expectedPeerBaseline: sourcePeerBaseline,
    async invokeOwnedAttempt(signal) {
      const route = `/api/uar/runs/${checkpoint.sourceRunId}/resume/${checkpoint.checkpointId}`;
      admission = await readJson({ ...scope, signal }, route,
        { input: `UAR_CASE:${caseId} Continue the original image task.`, session_id: seed.sessionId });
      return exactResumeAdmission(admission, checkpoint);
    },
    async settleOwnedAttempt(runId, cleanupSignal, { workCompleted }) {
      beginSettlement();
      let stopped;
      let readFailure;
      try {
        if (workCompleted) {
          const readScope = { ...scope, signal: cleanupSignal };
          [after, resumedOutcomes] = await Promise.all([
            readOwnedMediaToolCheckpoint({ ...checkpointArgs, scope: readScope }),
            readJson(readScope, `/api/uar/runs/${runId}/tool-outcomes`),
          ]);
        }
      } catch (error) {
        readFailure = error;
      }
      try {
        stopped = await stopRuntime();
      } catch (error) {
        if (readFailure) throw new AggregateError([readFailure, error], 'Resume observation and native runtime settlement failed');
        throw error;
      }
      if (readFailure) throw readFailure;
      return { runId, dispatchSettled: true, evidenceSha256: digest(JSON.stringify({ runId, stopped })) };
    },
  });
  const toolPeerAfter = await observeToolPeer(terminalSignal);
  const capture = { checkpoint, reopened, after, admission, resumedOutcomes, restart, refusal,
    toolPeerBefore, toolPeerAfter, sourceBinding, resumedBinding, sourcePeerBaseline };
  checkContextMediaResumeReceipt({ capture, seed, contextStrategy, peerId: peer.id });
  return capture;
}
