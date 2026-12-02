import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import { link, lstat, mkdir, open, realpath, rename, unlink } from 'node:fs/promises';
import { dirname, isAbsolute, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { graphJournalReaders, graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';

const MAX_BYTES = 1024 * 1024;
const MAX_ENTRIES = 512;
const MAX_RUNTIME_LOG = 4 * MAX_BYTES;
export const graphEngineLogTarget = 'universal_agent_runtime::uar::runtime::graph::engine';
const digest = bytes => createHash('sha256').update(bytes).digest('hex');

export function graphResumeRuntimeLabel(venue, workspaceId) {
  assert.ok(['macos', 'linux'].includes(venue) && /^[a-f0-9-]{36}$/.test(workspaceId));
  return `b4-graph-resume-${venue}-${workspaceId}`;
}

async function ensureDirectory(path, exclusive = false) {
  try {
    await mkdir(path, { mode: 0o700 });
  } catch (error) {
    if (error.code === 'ENOENT' && !exclusive) {
      await ensureDirectory(dirname(path));
      return ensureDirectory(path);
    }
    if (error.code !== 'EEXIST' || exclusive) throw error;
  }
  const info = await lstat(path);
  assert.ok(info.isDirectory() && info.uid === process.getuid()
    && (exclusive ? (info.mode & 0o077) === 0 : (info.mode & 0o022) === 0), 'Graph capture directory is not private and owned');
  assert.equal(await realpath(path), path, 'Graph capture path crosses a symbolic link');
}

async function sealFile(path, bytes, replace = false) {
  assert.ok(bytes.length > 0 && bytes.length <= MAX_BYTES, 'Graph capture exceeds the journal bound');
  const scratch = join(dirname(path), `.pending-${randomUUID()}`);
  const file = await open(scratch, 'wx', 0o600);
  try {
    try {
      await file.writeFile(bytes);
      await file.sync();
    } finally {
      await file.close();
    }
    if (replace) await rename(scratch, path);
    else await link(scratch, path);
  } finally {
    try {
      await unlink(scratch);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }
}

export { sealFile as sealGraphCapture };

async function openRunDirectory(directory) {
  await ensureDirectory(dirname(directory));
  await ensureDirectory(directory, true);
  await ensureDirectory(join(directory, 'witnesses'), true);
}

function replayVenueChannel(selection) {
  const { venue, attemptId, contractDigest, candidateSourceSha256 } = selection;
  const scenarioId = selection.scenarioId ?? 'GRAPH-02';
  const { contextMediaGroup, rosterPlacementSha256 } = selection;
  const mediaGroup = contextMediaGroup !== undefined;
  assert.ok(!mediaGroup || (scenarioId === 'CTX-HIST-02'
    && ['initial', 'iteration', 'retry', 'failover', 'graph', 'resume'].includes(contextMediaGroup)
    && /^[a-f0-9]{64}$/.test(rosterPlacementSha256)), 'Unknown context media group handoff');
  const channel = mediaGroup ? `image-roster-${contextMediaGroup}` : {
    'GRAPH-01': 'trace-case', 'GRAPH-02': 'replay-case', 'GRAPH-03': 'denial-case', 'GRAPH-04': 'accounting-case', 'GRAPH-05': 'cancel-case',
    'GRAPH-06': 'resume-case', 'CTX-HIST-01': 'token-count-case', 'CTX-HIST-02': 'image-proof-case',
    'CTX-HIST-03': 'terminal-output-case', 'CTX-HIST-04': 'terminal-in-policy-case',
    'PROMPT-01': 'prompt-audit-case',
  }[scenarioId];
  assert.ok(channel, 'Unknown graph venue handoff');
  const scope = { venue, attemptId, contractDigest, candidateSourceSha256, scenarioId,
    ...(mediaGroup && { contextMediaGroup, rosterPlacementSha256 }) };
  assert.ok([contractDigest, candidateSourceSha256]
    .every(value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value)), 'Graph venue channel requires exact input digests');
  const directory = graphObserverScope({ venue, attemptId, runId: channel });
  const write = (name, value) => sealFile(join(directory, `${name}.json`), Buffer.from(JSON.stringify(value)));
  async function read(name, signal) {
    for (;;) {
      const bytes = await readGraphRecord(join(directory, `${name}.json`), signal);
      if (bytes) {
        const value = JSON.parse(bytes);
        assert.deepEqual(value.scope, scope, `Graph venue ${name} record has the wrong scope`);
        return value;
      }
      await delay(50, undefined, { signal });
    }
  }
  return { scope, directory, write, read };
}

export async function publishGraphTraceWitness({ venue, attemptId, candidateSourceSha256, capture }) {
  const { runId } = capture;
  assert.ok(typeof runId === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(runId), 'Graph trace run is missing');
  const directory = graphObserverScope({ venue, attemptId, runId });
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-trace/v1', venue, attemptId, candidateSourceSha256, capture }));
  await sealFile(join(directory, 'graph-trace.json'), bytes);
  return { venue, runId, traceSha256: digest(bytes) };
}

export async function publishGraphDenialWitness({ venue, attemptId, candidateSourceSha256, capture }) {
  const { runId, arm } = capture;
  const directory = graphObserverScope({ venue, attemptId, runId });
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-denial/v1', venue, attemptId, candidateSourceSha256, capture }));
  await sealFile(join(directory, 'graph-denial.json'), bytes);
  return { runId, arm, denialSha256: digest(bytes) };
}

export async function publishGraphAccountingWitness({ venue, attemptId, candidateSourceSha256, capture }) {
  const runId = capture.shared.runId;
  const directory = graphObserverScope({ venue, attemptId, runId });
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-accounting/v1', venue, attemptId, candidateSourceSha256, capture }));
  await sealFile(join(directory, 'graph-accounting.json'), bytes);
  return { runId, accountingSha256: digest(bytes) };
}

export async function publishGraphResumeWitness({ venue, attemptId, candidateSourceSha256, capture }) {
  const runId = capture.source.runId;
  const directory = graphObserverScope({ venue, attemptId, runId });
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-resume/v1', venue, attemptId, candidateSourceSha256, capture }));
  await sealFile(join(directory, 'graph-resume.json'), bytes);
  return { venue, runId, resumeSha256: digest(bytes) };
}

export async function publishContextCountWitness(capture) {
  const { frozen, mapped } = capture;
  const directory = graphObserverScope({ venue: frozen.venue, attemptId: frozen.attemptId, runId: mapped.runId });
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify(capture));
  await sealFile(join(directory, 'context-token-count.json'), bytes);
  return { venue: frozen.venue, runId: mapped.runId, captureSha256: digest(bytes) };
}

export async function publishContextMediaWitness(capture, limits, signal) {
  const { contextMediaPeerJournalFile, contextMediaProofPairFile, readContextMediaProofPair } =
    await import('./runtime-harness-parent-b4-context-media-case.mjs');
  const { frozen, pair, peerStop } = capture;
  assert.equal(frozen.scenarioId, 'CTX-HIST-02', 'Wrong context media witness');
  const { runId } = pair.bounded;
  const directory = graphObserverScope({ venue: frozen.venue, attemptId: frozen.attemptId, runId });
  const peerJournal = await readGraphRecord(peerStop.journalPath, signal);
  assert.ok(peerJournal && digest(peerJournal) === peerStop.journalSha256, 'The stopped media peer journal changed before sealing');
  await openRunDirectory(directory);
  const bytes = Buffer.from(JSON.stringify(capture));
  await sealFile(join(directory, contextMediaPeerJournalFile), peerJournal);
  await sealFile(join(directory, contextMediaProofPairFile), bytes);
  const venue = { venue: frozen.venue, runId, captureSha256: digest(bytes), rosterPlacementSha256: frozen.rosterPlacementSha256 };
  await readContextMediaProofPair({ venue, selection: frozen, limits, signal });
  return venue;
}

export async function publishContextMediaRowWitness({ frozen, capture }, signal) {
  const { caseId, entryPoint } = capture.row;
  const refusal = entryPoint === 'resume' ? capture.resume.refusal : capture.refusal;
  const { runId } = refusal;
  assert.ok(frozen.scenarioId === 'CTX-HIST-02' && frozen.contextMediaGroup === entryPoint,
    'The native media row capture changed its group');
  const failover = entryPoint === 'failover';
  assert.ok(capture.peerStop && Boolean(capture.fallbackPeerStop) === failover && Boolean(capture.fallbackSeed) === failover,
    'The native media row omitted or added a selected peer settlement');
  const peers = [['primary', capture.seed.peerId, capture.peerStop]];
  if (failover) peers.push(['fallback', capture.fallbackSeed.peerId, capture.fallbackPeerStop]);
  assert.deepEqual(refusal.arrivals.map(row => row.peer), peers.map(([, id]) => id),
    'The native media refusal counters differ from its selected peers');
  const directory = graphObserverScope({ venue: frozen.venue, attemptId: frozen.attemptId, runId });
  await openRunDirectory(directory);
  for (const [index, [name, , peer]] of peers.entries()) {
    const journal = await readGraphRecord(peer.journalPath, signal);
    assert.ok(journal && digest(journal) === peer.journalSha256, 'The native media row peer journal changed before sealing');
    const stopped = JSON.parse(journal.toString('utf8').trimEnd().split('\n').at(-1));
    const { after, cursorAfter } = refusal.arrivals[index];
    assert.deepEqual([peer.code, peer.signal, stopped.event, stopped.status?.stopping,
      stopped.status?.counts?.chat_arrivals, stopped.status?.observation_count, peer.counts],
    [0, null, 'stopped', true, after, cursorAfter, { arrivals: after, cursor: cursorAfter }],
    'The native media row peer stopped with an arrival outside the refusal window');
    await sealFile(join(directory, `context-media-roster-${name}.jsonl`), journal);
  }
  signal.throwIfAborted();
  const bytes = Buffer.from(JSON.stringify({ frozen, capture }));
  await sealFile(join(directory, 'context-media-roster-row.json'), bytes);
  signal.throwIfAborted();
  return { caseId, runId, captureSha256: digest(bytes) };
}

export async function publishContextTerminalWitness({ selection, capture }, signal) {
  const { runId } = capture;
  const { venue, attemptId, scenarioId } = selection;
  assert.ok(['CTX-HIST-03', 'CTX-HIST-04'].includes(scenarioId) && capture.scenarioId === scenarioId && capture.joined === true,
    'The original terminal witness is outside its settled venue');
  const directory = graphObserverScope({ venue, attemptId, runId });
  await openRunDirectory(directory);
  signal.throwIfAborted();
  const bytes = Buffer.from(JSON.stringify({ selection, capture }));
  await sealFile(join(directory, 'context-terminal.json'), bytes);
  return { venue, runId, captureSha256: digest(bytes), ...(capture.databaseArtifactSha256 && { databaseArtifactSha256: capture.databaseArtifactSha256 }) };
}

// Run inside the owned native venue. The controller releases exactly one
// admitted case through a private attempt directory shared with that venue.
// Readiness here acknowledges the invocation slot and verified artifact.
export async function serveGraphReplayVenue(selection, run, signal, scheduledRelease) {
  const { scope, directory, write, read } = replayVenueChannel(selection);
  const { candidateArtifactSha256, identityArtifactSha256 } = selection;
  const artifactDigests = { candidateArtifactSha256, identityArtifactSha256 };
  assert.ok(Object.values(artifactDigests).every(value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value)),
    'The graph venue requires the admitted candidate and identity artifact digests');
  assert.equal(process.platform, scope.venue === 'macos' ? 'darwin' : 'linux', 'Wrong native graph venue');
  assert.equal(process.arch, 'x64', 'Wrong native graph architecture');
  signal.throwIfAborted();
  await ensureDirectory(dirname(directory));
  await ensureDirectory(directory, true);
  await write('ready', { scope, artifactDigests });
  const request = await read('request', signal);
  assert.ok(typeof request.id === 'string' && /^[a-f0-9-]{36}$/.test(request.id), 'Invalid graph case request identity');
  let evidence;
  try {
    let activeSignal = signal;
    if (['CTX-HIST-02', 'CTX-HIST-03', 'CTX-HIST-04'].includes(scope.scenarioId)) {
      assert.ok(Number.isSafeInteger(request.deadlineEpochMs) && Number.isSafeInteger(scheduledRelease?.windowMs)
        && typeof scheduledRelease.remainingMs === 'function', 'The context release has no qualified native deadline');
      const remainingMs = scheduledRelease.remainingMs(request.deadlineEpochMs);
      assert.ok(remainingMs > 0 && remainingMs <= scheduledRelease.windowMs, 'The context release exceeded its native operation window');
      activeSignal = AbortSignal.any([signal, AbortSignal.timeout(remainingMs)]);
    } else {
      assert.equal(request.deadlineEpochMs, undefined, 'An unrelated graph release carried a media deadline');
    }
    activeSignal.throwIfAborted();
    evidence = await run(activeSignal);
    activeSignal.throwIfAborted();
    if (scheduledRelease) assert.ok(scheduledRelease.remainingMs(request.deadlineEpochMs) > 0, 'The native context release expired');
  } catch (error) {
    await write('result', { scope, id: request.id, status: 'failure' });
    throw error;
  }
  signal.throwIfAborted();
  await write('result', { scope, id: request.id, status: 'observed', artifactDigests, evidence });
}

async function checkReady(selection, read, signal) {
  const ready = await read('ready', signal);
  const { candidateArtifactSha256, identityArtifactSha256 } = selection;
  assert.deepEqual(ready.artifactDigests, { candidateArtifactSha256, identityArtifactSha256 },
    'The graph venue differs from the separately settled build receipts');
  return ready;
}

export async function awaitGraphReplayVenueReady(selection, signal) {
  await checkReady(selection, replayVenueChannel(selection).read, signal);
}

export async function requestGraphReplayVenue(selection, signal, deadline) {
  const { scope, write, read } = replayVenueChannel(selection);
  const ready = await checkReady(selection, read, signal);
  const id = randomUUID();
  signal.throwIfAborted();
  if (['CTX-HIST-02', 'CTX-HIST-03', 'CTX-HIST-04'].includes(scope.scenarioId)) {
    assert.ok(Number.isSafeInteger(deadline?.epochMs) && typeof deadline.monotonicNs === 'bigint'
      && process.hrtime.bigint() < deadline.monotonicNs,
      'The controller media deadline elapsed before the native release');
  } else {
    assert.equal(deadline, undefined, 'An unrelated graph release carried a media deadline');
  }
  await write('request', { scope, id, ...(deadline && { deadlineEpochMs: deadline.epochMs }) });
  const result = await read('result', signal);
  assert.ok(result.id === id && result.status === 'observed', `${scope.scenarioId} ${scope.venue} did not produce a live case result`);
  assert.deepEqual(result.artifactDigests, ready.artifactDigests, 'Graph result changed artifact identity');
  return { ...result.evidence, ...result.artifactDigests };
}

async function ownerHistory(base, workspaceId, runId, signal) {
  const response = await fetch(new URL(`/api/uar/runs/${encodeURIComponent(runId)}/events?after=0`, base), {
    signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId },
  });
  if (response.status !== 200 || !response.body) {
    await response.body?.cancel();
    throw new Error(`Graph supervisor owner history returned HTTP ${response.status}`);
  }
  let size = 0;
  const chunks = [];
  for await (const chunk of response.body) {
    size += chunk.length;
    assert.ok(size <= MAX_BYTES, 'Graph supervisor owner history exceeded the capture bound');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

function completeHistory(history, runId, nativeTerminal) {
  assert.ok(history?.version === 1 && history.runId === runId && history.after === 0
    && history.gapReason === null && history.firstAvailableEventId === 1 && history.cursor === nativeTerminal
    && Array.isArray(history.events) && history.events.length <= MAX_ENTRIES,
  'Graph supervisor cannot seal incomplete owner history');
  assert.ok(history.events.every((event, index) => Number.isSafeInteger(event.eventId)
    && event.eventId <= nativeTerminal && event.eventId > (history.events[index - 1]?.eventId ?? 0)),
  'Graph supervisor observed unordered owner history');
  const terminal = history.events.at(-1);
  assert.ok(terminal?.eventName === 'agui.error' && terminal.data?.request_id === runId
    && terminal.eventId === nativeTerminal, 'Graph supervisor did not observe the exact failed terminal');
  return history.events;
}

// Read the existing graph engine trace, which is emitted before the runtime
// event sink. A dispatch omitted from the owner history still changes this log.
async function runtimeDispatches(path, runId, scope, signal) {
  assert.ok(typeof path === 'string' && isAbsolute(path) && await realpath(path) === path,
    'Graph supervisor requires the dedicated candidate log');
  const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const info = await file.stat();
    assert.ok(info.isFile() && info.uid === process.getuid() && (info.mode & 0o077) === 0
      && info.size > 0 && info.size <= MAX_RUNTIME_LOG, 'Graph candidate log is not private and bounded');
    if (scope.log) assert.ok(scope.log.dev === info.dev && scope.log.ino === info.ino && scope.log.size <= info.size,
      'Graph candidate log was replaced or truncated between captures');
    const bytes = Buffer.alloc(info.size);
    let length = 0;
    while (length < bytes.length) {
      signal.throwIfAborted();
      const { bytesRead } = await file.read(bytes, length, bytes.length - length, length);
      assert.ok(bytesRead > 0, 'Graph candidate log truncated during capture');
      length += bytesRead;
    }
    if (scope.log) assert.equal(digest(bytes.subarray(0, scope.log.size)), scope.log.sha256,
      'Graph candidate log prefix changed between captures');
    scope.log = { dev: info.dev, ino: info.ino, size: info.size, sha256: digest(bytes) };
    const completeLines = bytes.subarray(0, bytes.lastIndexOf(10) + 1).toString('utf8');
    return completeLines.split('\n').flatMap(line => {
      if (!line.includes('Executing graph node')) return [];
      const entry = JSON.parse(line);
      return entry.target === graphEngineLogTarget && entry.fields?.message === 'Executing graph node'
        && entry.fields.run_id === runId ? [entry] : [];
    });
  } finally {
    await file.close();
  }
}

// The owned host calls this on the venue that owns the loopback candidate and
// tool peer. The reader sees only sealed records. Each stage performs fresh I/O.
export function createGraphReplaySupervisor(selection, readPeerEffects) {
  const { venue, attemptId, candidateSourceSha256, workspaceId, runtimeLogPath } = selection;
  assert.equal(process.platform, venue === 'macos' ? 'darwin' : 'linux', 'Graph capture belongs on the admitted native venue');
  assert.ok(typeof candidateSourceSha256 === 'string' && /^[a-f0-9]{64}$/.test(candidateSourceSha256),
    'Graph supervisor requires the candidate source digest');
  assert.ok(typeof workspaceId === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(workspaceId),
    'Graph supervisor requires the admitted workspace');
  const base = new URL(selection.baseUrl);
  assert.ok(['http:', 'https:'].includes(base.protocol) && ['127.0.0.1', '[::1]'].includes(base.hostname)
    && base.pathname === '/' && !base.username && !base.password && !base.search && !base.hash,
  'Graph supervisor must use the owned loopback identity boundary');
  assert.equal(typeof readPeerEffects, 'function', 'Graph supervisor requires the independent tool peer reader');
  const readers = graphJournalReaders({ venue, attemptId });
  const scopes = new Map();

  async function capture({ runId, attemptId: requestedAttempt, stage, nativeTerminal, signal }) {
    assert.ok(requestedAttempt === attemptId && Number.isSafeInteger(nativeTerminal) && nativeTerminal > 0,
      'Graph supervisor capture request changed attempt or terminal');
    assert.ok(stage === 'before_reconnect' || stage === 'after_reconnect', 'Unexpected graph capture stage');
    signal.throwIfAborted();
    const directory = graphObserverScope({ venue, attemptId, runId });
    let scope = scopes.get(runId);
    if (stage === 'before_reconnect') {
      assert.ok(!scope, 'Graph supervisor already opened this run');
      scope = { captureId: randomUUID(), nativeTerminal, stage: null, witnesses: new Set() };
      scopes.set(runId, scope);
      await openRunDirectory(directory);
    } else {
      assert.ok(scope?.stage === 'before_reconnect' && scope.nativeTerminal === nativeTerminal,
        'Graph supervisor requires the earlier exact capture');
      scope.stage = null;
    }

    const history = await ownerHistory(base, workspaceId, runId, signal);
    const events = completeHistory(history, runId, nativeTerminal);
    const dispatches = await runtimeDispatches(runtimeLogPath, runId, scope, signal);
    const invocations = events.flatMap(event => {
      if (event.eventName !== 'agui.runtime.step' || event.data?.status !== 'started'
        || !event.data.graph || event.data.tool != null) return [];
      const { run_id, node_id, iteration } = event.data.graph;
      assert.ok(run_id === runId && event.data.request_id === runId,
        'Graph supervisor observed a node outside this root run');
      return [{ id: `native-${event.eventId}`, kind: 'node_invocation', runId, nodeId: node_id,
        iteration, source: 'node-observer', observation: event }];
    });
    assert.equal(dispatches.length, invocations.length, 'Graph dispatch count differs from retained node starts');
    for (const [index, row] of invocations.entries()) {
      const dispatch = dispatches[index];
      assert.ok(dispatch.fields.node_id === row.nodeId && dispatch.fields.iteration === row.iteration,
        'Graph dispatch identity differs from retained node start');
      row.observation = { dispatch, event: row.observation };
    }
    const peer = await readPeerEffects({ venue, attemptId, runId, events, signal });
    signal.throwIfAborted();
    assert.ok(peer?.venue === venue && peer.runId === runId && peer.attemptId === attemptId && peer.sealed === true
      && Array.isArray(peer.effects) && invocations.length + peer.effects.length <= MAX_ENTRIES,
    'Graph supervisor cannot prove the scope or completeness of the peer effect journal');
    const effects = peer.effects.map(({ runId: effectRunId, nodeId, iteration, request, response, effectId, nativeCallId, issuingRunId }) => {
      assert.ok(effectRunId === runId && invocations.some(row => row.nodeId === nodeId && row.iteration === iteration),
        'Graph peer effect is outside the captured root dispatches');
      return { id: effectId, kind: 'tool_effect', runId, nodeId, iteration,
        source: 'tool-peer', observation: { request, response, effectId, nativeCallId, issuingRunId } };
    });
    const entries = [];
    for (const { kind, source, observation, ...identity } of [...invocations, ...effects]) {
      signal.throwIfAborted();
      const sequence = entries.length + 1;
      const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-replay-witness/v1',
        captureId: scope.captureId, attemptId, rootRunId: runId, ...identity, source, sequence, observation }));
      const witnessSha256 = digest(bytes);
      if (!scope.witnesses.has(witnessSha256)) {
        await sealFile(join(directory, 'witnesses', `${witnessSha256}.json`), bytes);
        scope.witnesses.add(witnessSha256);
      }
      entries.push({ ...identity, kind, sequence, witnessSha256 });
    }
    signal.throwIfAborted();
    await sealFile(join(directory, `${stage}.json`), Buffer.from(JSON.stringify({
      runId, attemptId, candidateSourceSha256, captureId: scope.captureId, stage, nativeTerminal, entries,
    })));
    scope.stage = stage;
  }

  return {
    readers,
    capture,
  };
}

const cancellationSources = new Map([
  ['child_send', ['peer-ingress']],
  ['child_active', ['peer-exchange', 'peer-stream']],
  ['cancel_request', ['owner-ingress']],
  ['peer_cancel', ['peer-ingress']],
  ['cleanup_pending', ['resource-supervisor']],
  ['peer_drained', ['resource-supervisor']],
  ['peer_cancelled', ['peer-exchange']],
  ['peer_terminal_unavailable', ['peer-exchange']],
]);

// The host opens once using the observed first SendMessage and typed source
// accounting link. Venue adapters must keep their ingress open through seal.
export async function openGraphCancellationJournal({ venue, attemptId, runId, firstSend, delegation }) {
  assert.equal(process.platform, venue === 'macos' ? 'darwin' : 'linux', 'Graph capture belongs on the admitted native venue');
  const directory = graphObserverScope({ venue, attemptId, runId });
  const contract = firstSend?.params?.metadata?.['uar.delegation_contract'];
  const childThreadId = contract?.child_thread_id;
  const id = delegation?.source?.call_id;
  assert.ok(firstSend?.jsonrpc === '2.0' && firstSend.method === 'SendMessage'
    && contract?.root_run_id === runId && contract.usage_grant
    && typeof childThreadId === 'string' && childThreadId.length > 0
    && delegation?.source?.run_id === runId && delegation.source.attempt === 1
    && typeof id === 'string' && id.length > 0 && /^[a-f0-9]{64}$/.test(delegation.contract_digest),
  'Graph cancellation requires the observed, bound dispatch and durable accounting link');
  await openRunDirectory(directory);
  let sealedThroughCursor = null;
  let sealedCaseSha256;
  let sealedOwnerSha256;
  let queuedRows = 1;
  let pending = Promise.resolve();
  const entries = [];

  async function witness(source, capture, sequence, observedChild = childThreadId) {
    const bytes = Buffer.from(JSON.stringify({ schema: 'uar.b4.graph-cancel-witness/v1',
      attemptId, runId, childThreadId: observedChild, source, sequence, capture }));
    const sha256 = digest(bytes);
    await sealFile(join(directory, 'witnesses', `${sha256}.json`), bytes);
    return sha256;
  }
  const reservation = {
    id, childThreadId, grant: contract.usage_grant, observed: null,
    grantWitnessSha256: await witness('peer-ingress', { request: firstSend }, 1),
    accountingWitnessSha256: await witness('source-accounting-store', { delegation }),
  };
  entries.push({ kind: 'child_send', sequence: 1, childThreadId, witnessSha256: reservation.grantWitnessSha256 });
  async function publish() {
    const bytes = Buffer.from(JSON.stringify({
      attemptId, runId, childThreadId, sealedThroughCursor, entries, reservation,
    }));
    await sealFile(join(directory, 'cancellation.json'), bytes, true);
    if (sealedThroughCursor !== null) sealedCaseSha256 = digest(bytes);
  }
  function append(operation) {
    pending = pending.then(async () => {
      assert.equal(sealedThroughCursor, null, 'Graph cancellation ingress arrived after the journal was sealed');
      await operation();
      await publish();
    });
    return pending;
  }
  await publish();
  return {
    record({ kind, source, capture, remoteTaskId, childThreadId: observedChild = childThreadId }) {
      assert.ok(cancellationSources.get(kind)?.includes(source) && capture && typeof capture === 'object',
        'Graph cancellation observation has the wrong source');
      assert.ok(queuedRows < 64, 'Graph cancellation journal exceeds its capture bound');
      const encoded = JSON.stringify(capture);
      assert.ok(Buffer.byteLength(encoded) <= MAX_BYTES, 'Graph cancellation witness exceeds its capture bound');
      const observation = JSON.parse(encoded);
      queuedRows += 1;
      return append(async () => {
        const sequence = entries.length + 1;
        const witnessSha256 = await witness(source, observation, sequence, observedChild);
        entries.push({ kind, sequence, childThreadId: observedChild, remoteTaskId, witnessSha256 });
        if (kind === 'child_active' || kind === 'peer_cancelled') {
          const result = observation.response?.result;
          const task = result?.task ?? result?.statusUpdate ?? result;
          reservation.observed = task?.metadata?.['uar.usage'] ?? null;
        }
      });
    },
    seal(ownerSnapshot, ownerBytes) {
      return append(async () => {
        const kinds = entries.map(row => row.kind);
        const confirmed = kinds.includes('peer_cancelled') && kinds.includes('peer_drained')
          && !kinds.includes('peer_terminal_unavailable');
        const unresolved = kinds.includes('peer_terminal_unavailable') && !kinds.includes('peer_cancelled')
          && !kinds.includes('peer_drained');
        const terminal = ownerSnapshot?.events?.at(-1);
        assert.ok(ownerSnapshot?.version === 1 && ownerSnapshot.runId === runId && ownerSnapshot.after === 0
          && ownerSnapshot.gapReason === null && Number.isSafeInteger(ownerSnapshot.cursor)
          && ownerSnapshot.cursor > 0 && Array.isArray(ownerSnapshot.events)
          && terminal?.data?.request_id === runId && terminal.eventId === ownerSnapshot.cursor
          && ((confirmed && terminal.eventName === 'agui.cancelled') || (unresolved
            && terminal.eventName === 'agui.error' && terminal.data.code === 'thread_cleanup_unconfirmed')),
        'Graph cancellation journal needs the exact owner terminal and peer disposition');
        assert.ok(Buffer.isBuffer(ownerBytes) && JSON.stringify(JSON.parse(ownerBytes.toString('utf8'))) === JSON.stringify(ownerSnapshot),
          'Graph cancellation owner bytes changed before sealing');
        await sealFile(join(directory, 'owner-cancellation-terminal.json'), ownerBytes);
        sealedOwnerSha256 = digest(ownerBytes);
        sealedThroughCursor = ownerSnapshot.cursor;
      });
    },
    async publishSettlement({ runId: settledRun, cursor, remoteTaskId, resourceId, lookup, sourceShutdownPid }) {
      assert.ok(settledRun === runId && cursor === sealedThroughCursor && sealedCaseSha256
        && entries.some(entry => entry.kind === 'peer_terminal_unavailable')
        && lookup?.request?.method === 'GetTask' && lookup.request.params?.id === remoteTaskId
        && lookup.response?.id === lookup.request.id && Number.isSafeInteger(sourceShutdownPid) && sourceShutdownPid > 0,
      'Fixture settlement does not belong to the sealed unresolved case');
      const casePath = join(directory, 'cancellation.json');
      const actual = await readGraphRecord(casePath, AbortSignal.timeout(2_000));
      assert.ok(actual && digest(actual) === sealedCaseSha256, 'Fixture settlement cannot replace the sealed case journal');
      const owner = await readGraphRecord(join(directory, 'owner-cancellation-terminal.json'), AbortSignal.timeout(2_000));
      assert.ok(owner && digest(owner) === sealedOwnerSha256, 'Fixture settlement cannot replace the sealed owner history');
      const capture = { schema: 'uar.b4.graph-cancel-fixture-settlement/v1', attemptId, runId,
        cursor, childThreadId, remoteTaskId, resourceId, sealedCaseSha256, sealedOwnerSha256, sourceShutdownPid, lookup };
      const bytes = Buffer.from(JSON.stringify(capture));
      await sealFile(join(directory, 'fixture-settlement.json'), bytes);
      return { cursor, sealedCaseSha256, receiptSha256: digest(bytes), remoteTaskId, lookupId: lookup.request.id };
    },
  };
}
