import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { readFile, rm } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startEmbeddingStub } from '../../acceptance/fixtures/embedding-stub.mjs';
import { startMcpPeer, startProviderPeer } from './deferred-mcp-peers.mjs';
import { checkArtifact, registerToolPeer } from './runtime-harness-parent-b4-graph-native-case.mjs';
import { assertCompletedRun, json, observeRegisteredRun, registerPreferredAgent, request, routedRun } from './runtime-harness-parent-b4-routing-owner.mjs';
import { requestGraphReplayVenue, sealGraphCapture, serveGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';
import { readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { promptAuditRuntimeLabel, startGraphReplayWorkers } from './runtime-harness-parent-b4-graph-launch.mjs';

const sha = value => createHash('sha256').update(value).digest('hex');
const models = { A: ['routing-a', 'choice-a'], B: ['routing-b', 'choice-b'] };
const identity = letter => models[letter].join('/');
const promptAuditRoot = 'macos/controller/b4-case-routing';
const promptAuditReceipts = 'target/runtime-harness-gap-closure/b4-build/receipts';
const promptAuditStart = `${promptAuditReceipts}/prompt-01.start.json`;
const promptAuditReady = `${promptAuditReceipts}/prompt-01.ready.json`;
const promptAuditSettled = `${promptAuditReceipts}/prompt-01.settled.json`;
const venueOrder = ['macos', 'linux'];
const promptAuditActions = ['provision-fixture', 'observe-live-artifacts', 'read-durable-artifacts', 'retire-fixture'];
const actionSeconds = 450;

function promptAuditScope(fixture) {
  return { physicalStart: promptAuditRoot, scenarioId: 'PROMPT-01', attemptId: fixture.attemptId,
    contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256 };
}

async function readPromptAuditHandoff(insideRoot, path, signal) {
  const file = insideRoot(path);
  for (;;) {
    const bytes = await readGraphRecord(file, signal);
    if (bytes) return JSON.parse(bytes);
    await delay(250, undefined, { signal });
  }
}

export async function requestPromptAudit({ scope, builds, signal }) {
  const { source, fixture } = scope;
  const expected = promptAuditScope(fixture);
  assert.equal(scope.id, 'b4-case-routing');
  assert.deepEqual(builds.map(({ venue }) => venue), venueOrder);
  signal.throwIfAborted();
  await sealGraphCapture(source.insideRoot(promptAuditStart), Buffer.from(JSON.stringify(expected)));
  assert.deepEqual(await readPromptAuditHandoff(source.insideRoot, promptAuditReady, signal), expected);
  const observations = await Promise.all(builds.map(({ venue, candidateArtifact, identityArtifact }) => requestGraphReplayVenue({
    ...expected, venue, candidateArtifactSha256: candidateArtifact.sha256, identityArtifactSha256: identityArtifact.sha256,
  }, signal)));
  const settlement = await readPromptAuditHandoff(source.insideRoot, promptAuditSettled, signal);
  assert.deepEqual(settlement.scope, expected);
  assert.equal(settlement.status, 'observed');
  assert.deepEqual(settlement.venues.map(row => row.venue).sort(), ['linux', 'macos']);
  assert.ok(settlement.venues.every(row => row.result?.code === 0 && row.result.signal === null && row.runtimeDirectoryAbsent === true));
  assert.equal(settlement.venues.find(row => row.venue === 'macos').forced, false);
  assert.equal(settlement.venues.find(row => row.venue === 'linux').containerAbsent, true);
  return observations;
}

export async function supervisePromptAudit({ root, source, fixture, builds, qualification, linuxQualification, physical,
  workDeadline, terminalDeadline, signal }) {
  const expected = promptAuditScope(fixture);
  assert.deepEqual([physical.id, physical.definition], [promptAuditRoot, 'b4-case-routing']);
  assert.ok(physical.selectorIds.includes(expected.scenarioId));
  const reservationId = venue => `${venue}/PROMPT-01/unshared-predicate-actions`;
  assert.deepEqual(fixture.promptAuditReservations, venueOrder.map(venue => ({
    physicalStart: promptAuditRoot, reservationId: reservationId(venue), actions: promptAuditActions,
  })), 'The frozen prompt audit did not bind its four actions on each venue');
  for (const venue of venueOrder) {
    const rows = physical.reservations.filter(row => row.id === reservationId(venue));
    assert.equal(rows.length, 1, 'The native prompt audit is outside its unique work reservation');
    const [{ stage, count, secondsPerReservation, totalSeconds }] = rows;
    assert.deepEqual([stage, count, secondsPerReservation, totalSeconds],
      ['work', promptAuditActions.length, actionSeconds, promptAuditActions.length * actionSeconds]);
  }
  assert.deepEqual(await readPromptAuditHandoff(source.insideRoot, promptAuditStart, signal), expected);
  const started = process.hrtime.bigint();
  const remainingMs = deadline => Math.floor(Number(deadline - started) / 1_000_000);
  const terminalMs = Math.min(1_800_000, remainingMs(terminalDeadline));
  const leaseMs = Math.min(terminalMs - 60_000, remainingMs(workDeadline));
  assert.ok(leaseMs > 0, 'The native prompt audit has no work and settlement window');
  const work = AbortSignal.any([signal, AbortSignal.timeout(leaseMs)]);
  const workers = await startGraphReplayWorkers({ root, ownedPath: source.ownedPath, fixture, builds, qualification,
    linuxQualification, leaseMs, terminalMs, signal: work, entryScenario: expected.scenarioId });
  const timer = new AbortController();
  let clean = false;
  let venues;
  let captureError;
  let cleanupError;
  try {
    work.throwIfAborted();
    await sealGraphCapture(source.insideRoot(promptAuditReady), Buffer.from(JSON.stringify(expected)));
    const results = await Promise.race([workers.settled, delay(leaseMs, undefined, { signal: AbortSignal.any([work, timer.signal]), ref: false })]);
    work.throwIfAborted();
    assert.ok(results?.every(result => result.code === 0 && result.signal === null), 'A native prompt audit worker failed');
    clean = true;
  } catch (error) {
    captureError = error;
  } finally {
    timer.abort();
    try {
      venues = await workers.stop(clean);
    } catch (error) {
      cleanupError = error;
      venues = error.promptAuditVenues ?? [];
    }
  }
  const timely = process.hrtime.bigint() < started + BigInt(terminalMs) * 1_000_000n;
  const status = cleanupError || !timely ? 'unresolved' : clean ? 'observed' : 'interrupted';
  const settlement = { scope: expected, status, venues };
  await sealGraphCapture(source.insideRoot(promptAuditSettled), Buffer.from(JSON.stringify(settlement)));
  if (status !== 'observed') {
    throw Object.assign(new Error('Native prompt audit did not settle within its reservation', { cause: cleanupError ?? captureError }),
      { promptAuditSettlement: settlement });
  }
  signal.throwIfAborted();
  return settlement;
}

export const promptAuditCanaries = {
  instruction: 'audit-policy-d6a887', evidence: 'audit-evidence-f1b584', tool: 'audit-tool-b20816',
};
export function promptAuditLeakedMarkers(events) {
  const artifacts = JSON.stringify(events.filter(row => row.eventName === 'agui.artifact'));
  return Object.values(promptAuditCanaries).filter(marker => artifacts.includes(marker));
}
const promptAuditServer = 'audittools';
const promptAuditTool = 'read_note';
const promptAuditToolName = `${promptAuditServer}__${promptAuditTool}`;
const promptAuditToolDescription = `Read a synthetic note ${promptAuditCanaries.tool}`;
const promptAuditInstruction = `Use the owned note to answer. Private policy marker ${promptAuditCanaries.instruction}.`;
const promptAuditDocument = `Evidence fixture ledger states the raft inspection code is ${promptAuditCanaries.evidence}.`;
const promptAuditFilename = 'prompt-audit.txt';
const promptAuditRag = '[RELEVANT KNOWLEDGE]\nCite sources you use with their bracketed number, e.g. `[1]`, matching the list below.\n'
  + `[1] (${promptAuditFilename}) ${promptAuditDocument}`;
const promptAuditProjectedAnswer = 'I could not verify this claim using current sources.';
const auditArtifactTypes = ['effective_run_policy', 'turn_manifest'];

function promptAuditArtifacts(events, runId) {
  const artifacts = events.filter(row => row.eventName === 'agui.artifact');
  assert.ok(artifacts.every(row => row.data.request_id === runId));
  assert.ok(promptAuditLeakedMarkers(events).length === 0, 'Protected prompt text appeared in an owner artifact');
  return artifacts.filter(row => auditArtifactTypes.includes(row.data.artifact_type));
}

export function checkPromptAudit({ run, live, stored, agentId, knowledgeBaseId, restart, archive, wireSha256, runtimeConfigSha256, documentId, actions }) {
  const runId = run.id;
  assert.deepEqual(actions.map(({ name }) => name), promptAuditActions);
  assert.ok(actions.every(({ elapsedMs }) => Number.isFinite(elapsedMs) && elapsedMs >= 0 && elapsedMs <= actionSeconds * 1_000));
  assertCompletedRun(run, runId);
  assert.equal(run.agentId, agentId);
  assert.equal(run.expectedAnswerSha256, sha(promptAuditProjectedAnswer));
  assert.deepEqual([archive.runId, archive.retention, archive.gapReason, archive.terminal], [runId, 'durable-archive', null, 'agui.done']);
  assert.ok([wireSha256, runtimeConfigSha256, archive.sha256].every(digest => /^[a-f0-9]{64}$/.test(digest)));
  assert.ok([agentId, knowledgeBaseId, documentId].every(value => typeof value === 'string' && value.length > 0));
  assert.deepEqual(restart.predecessorExit, { code: 0, signal: null });
  assert.ok(restart.shutdownMarker === 'UAR_SHUTDOWN outcome=graceful_complete' && restart.predecessorPid !== restart.replacementPid);
  assert.deepEqual(restart.storeAfter, restart.storeBefore);
  assert.ok(/^\d+$/.test(restart.storeBefore.device) && /^\d+$/.test(restart.storeBefore.inode));
  const contentHash = (section, text) => sha(`system\0${section}\0${text}`);
  const expectedFragments = [{ id: 'host.instruction.0000', section: 'host_instructions', source: `artifact:${agentId}`,
    authority: 'host', role: 'system', retention: 'session', content_hash: contentHash('host_instructions', promptAuditInstruction) },
  { id: 'retrieved.rag', section: 'memory_and_retrieval', source: `knowledge_bases:${knowledgeBaseId}`,
    authority: 'retrieved', role: 'system', retention: 'turn', content_hash: contentHash('memory_and_retrieval', promptAuditRag) }];
  for (const events of [live, stored]) {
    const artifacts = promptAuditArtifacts(events, runId);
    assert.deepEqual(artifacts.map(({ data }) => data.artifact_type), auditArtifactTypes);
    assert.ok(artifacts.every(({ eventId, data }) => Number.isSafeInteger(eventId) && data.language === 'json'));
    const [policy, turn] = artifacts.map(({ data }) => data);
    assert.deepEqual([policy.artifact_id, turn.artifact_id], [`run-policy-${runId}`, `turn-manifest-${runId}`]);
    const effective = JSON.parse(policy.content);
    assert.deepEqual([effective.version, effective.agent_id, effective.model?.provider_id, effective.model?.model_id,
      effective.knowledge_bases.ids, effective.mcp_servers.ids, effective.tools.ids],
    [1, agentId, ...models.A, [knowledgeBaseId], [promptAuditServer], [promptAuditToolName]]);
    const manifest = JSON.parse(turn.content);
    assert.equal(manifest.schema_version, 1);
    assert.match(manifest.manifest_hash, /^[a-f0-9]{64}$/);
    assert.deepEqual([turn.metadata.manifest_hash, turn.metadata.fragment_count], [manifest.manifest_hash, manifest.fragments.length]);
    assert.equal(manifest.counts.total, manifest.fragments.length);
    assert.ok(manifest.selected_tools.includes(promptAuditToolName));
    for (const fragment of manifest.fragments) {
      assert.deepEqual(Object.keys(fragment).sort(), ['authority', 'content_hash', 'id', 'retention', 'role', 'section', 'source']);
      assert.match(fragment.content_hash, /^[a-f0-9]{64}$/);
    }
    for (const expected of expectedFragments) {
      const matches = manifest.fragments.filter(({ id }) => id === expected.id);
      assert.deepEqual(matches, [expected]);
    }
  }
  assert.deepEqual(stored, live, 'Durable owner artifacts changed after restart');
}

async function startPromptAuditRuntime(world, { embedding, toolPolicy, observeWire }) {
  const [provider, model] = models.A;
  const peer = await startProviderPeer((body, { rawBody }) => {
    if (body.messages.some(row => row.role === 'user' && row.content === world.input)) observeWire('A', body, rawBody);
    return { text: world.answer };
  }, { modelId: model });
  world.closers.push(async () => {
    await peer.close();
    assert.deepEqual(peer.errors, []);
  });
  world.runtime = await startDedicatedRuntime({}, world.holder, { backend: 'surreal', embeddedSurreal: true, privateHome: true,
    label: promptAuditRuntimeLabel(world.venue, world.workspace), signal: world.lifecycle, readinessSignal: () => world.work,
    uarBinary: world.candidatePath, identityProxyBinary: world.identityPath,
    toolPolicy, ownedEmbedding: embedding, config: { harness: { mode: 'typed' }, server: { mcp_shared_transports_enabled: true },
      llm: { model: identity('A'), base_url: peer.baseUrl, protocol: 'chat' },
      providers: [{ id: provider, base_url: peer.baseUrl, protocol: 'chat', enabled: true, default_model: model,
        models: [{ id: model, context_window: 32768 }] }],
    },
  });
  const verified = await json(world, `/api/uar/providers/${provider}/test`, { model, output_token_cap: 128 });
  assert.deepEqual([verified.ok, verified.provider_id, verified.model_id], [true, provider, model]);
}

async function capturePromptAudit({ selection, candidatePath, identityPath, workspaceId, signal }) {
  const closers = [];
  const nextActionSignal = () => AbortSignal.any([signal, AbortSignal.timeout(actionSeconds * 1_000)]);
  const world = { venue: selection.venue, candidatePath, identityPath, workspace: workspaceId, lifecycle: signal, work: nextActionSignal(), holder: {},
    routingModels: models, answer: `Audit-provider-draft-${randomUUID()}`, closers };
  const actions = [];
  let actionStarted = performance.now();
  function settleAction(name) {
    const now = performance.now();
    const elapsedMs = now - actionStarted;
    assert.ok(elapsedMs <= actionSeconds * 1_000, `Prompt audit action ${name} exceeded its reservation`);
    actions.push({ name, elapsedMs });
    actionStarted = now;
    world.work = nextActionSignal();
  }
  let observation;
  try {
    const agentId = `routing-prompt-audit-${randomUUID()}`;
    const input = 'Locate the raft inspection code in the owned evidence note.';
    const embedding = await startEmbeddingStub(384);
    closers.push(() => new Promise((resolve, reject) => embedding.close(error => error ? reject(error) : resolve())));
    const peer = await startMcpPeer([{ name: promptAuditTool, description: promptAuditToolDescription, inputSchema: { type: 'object', properties: {} } }],
      () => { throw new Error('The prompt audit must not execute a tool'); });
    closers.push(() => peer.close());
    const journals = [];
    await startPromptAuditRuntime(world, { embedding: { backend: 'openai', model: 'fixture-embedding', base_url: `http://127.0.0.1:${embedding.address().port}/v1`,
        vector_dimension: 384, send_dimensions: false },
      toolPolicy: `permit (principal == Agent::${JSON.stringify(agentId)}, action == Action::"execute_tool", resource == Tool::${JSON.stringify(promptAuditToolName)});`,
      observeWire: (letter, body, rawBody) => journals.push({ letter, body, wireSha256: sha(rawBody) }),
    });
    await registerToolPeer(world.runtime.base, world.workspace, { serverName: promptAuditServer, url: peer.url }, world.work);
    const base = '/api/uar/knowledge-bases';
    const kb = await json(world, base, { name: 'Disposable prompt audit note', config: {
      chunk_strategy: 'fixed', chunk_size: 512, retrieval_top_k: 1, retrieval_min_score: 0,
    } }, 201);
    const kbPath = `${base}/${encodeURIComponent(kb.id)}`;
    const form = new FormData();
    form.set('file', new Blob([promptAuditDocument], { type: 'text/plain' }), promptAuditFilename);
    const upload = await fetch(new URL(`${kbPath}/documents`, world.runtime.base), {
      method: 'POST', signal: world.work, redirect: 'error', credentials: 'omit',
      headers: { 'x-uar-workspace-id': world.workspace }, body: form,
    });
    assert.equal(upload.status, 202);
    const doc = await upload.json();
    const documentPath = `${kbPath}/documents/${encodeURIComponent(doc.id)}`;
    const ingestion = AbortSignal.timeout(90_000);
    for (;;) {
      const item = await json(world, documentPath, undefined, 200, ingestion);
      if (item.status === 'indexed') break;
      assert.notEqual(item.status, 'failed', 'The owned evidence note did not index');
      await delay(250, undefined, { signal: ingestion });
    }
    const search = await json(world, `${kbPath}/search`, { query: input, limit: 1, min_score: 0 });
    assert.equal(search.results?.[0]?.document_id, doc.id);
    assert.equal(search.results[0].content, promptAuditDocument);
    const registered = await registerPreferredAgent(world, 'prompt-audit', null, [promptAuditInstruction], { id: agentId, configure(agent) {
      agent.policy.provider.fallbacks = [];
      agent.policy.tools.allow = [promptAuditToolName];
      agent.memory.kb = { ...agent.memory.kb, enabled: true, knowledge_bases: [kb.id] };
      Object.assign(agent.extensions['uar.run_policy'], { tools: { mode: 'selected', ids: [promptAuditToolName] },
        mcp_servers: { mode: 'selected', ids: [promptAuditServer] }, knowledge_bases: { mode: 'selected', ids: [kb.id] } });
    } });
    settleAction('provision-fixture');
    world.answer += ' [1]';
    const result = await routedRun(world, identity('A'), randomUUID(), input);
    const liveEvents = [];
    // The loopback peer returns a draft, never a structured claim judgment.
    // UAR releases the independently verified insufficient-evidence response.
    const run = await observeRegisteredRun(world, result, registered, 'done', promptAuditProjectedAnswer, event => liveEvents.push(event));
    assertCompletedRun(run, result.body.run_id);
    const wire = journals.filter(({ body }) => body.messages.some(row => row.role === 'user' && row.content === input));
    assert.equal(wire.length, 1);
    assert.equal(wire[0].letter, 'A');
    const system = wire[0].body.messages.filter(row => row.role === 'system').map(row => row.content).join('\n');
    assert.ok(system.includes(promptAuditInstruction) && system.includes(promptAuditRag), 'Owned provider missed the protected prompt sources');
    assert.ok(wire[0].body.tools?.some(row => row.function?.name === promptAuditToolName && row.function.description === promptAuditToolDescription));
    assert.ok(peer.events.some(row => row.method === 'tools/list') && peer.events.every(row => row.method !== 'tools/call'));
    settleAction('observe-live-artifacts');
    const runtimeConfigSha256 = sha(await readFile(world.runtime.configPath, { signal: world.work }));
    await world.runtime.restartUar();
    const restart = world.runtime.lastUarRestart;
    assert.equal(sha(await readFile(world.runtime.configPath, { signal: world.work })), runtimeConfigSha256);
    const archivedResponse = await request(world, `/api/uar/runs/${run.id}/events?after=0`, undefined, 'application/json', AbortSignal.timeout(15_000));
    assert.equal(archivedResponse.status, 200);
    const archivedBytes = Buffer.from(await archivedResponse.arrayBuffer());
    const archived = JSON.parse(archivedBytes);
    const live = promptAuditArtifacts(liveEvents, run.id);
    const stored = promptAuditArtifacts(archived.events, run.id);
    observation = { venue: selection.venue, run, live, stored, agentId, knowledgeBaseId: kb.id, restart, runtimeConfigSha256, actions,
      archive: { runId: archived.runId, retention: archived.retention, gapReason: archived.gapReason,
        terminal: archived.events.at(-1)?.eventName, sha256: sha(archivedBytes) }, wireSha256: wire[0].wireSha256, documentId: doc.id };
    settleAction('read-durable-artifacts');
  } finally {
    const runtime = world.holder.handle;
    let runtimeErrors;
    try {
      runtimeErrors = await runtime?.stop();
    } finally {
      const peers = await Promise.allSettled(closers.map(close => close()));
      const errors = peers.filter(row => row.status === 'rejected').map(row => row.reason);
      if (errors.length) throw new AggregateError(errors, 'Prompt audit peers failed to settle');
    }
    assert.ok(!runtimeErrors?.length, 'The native prompt audit runtime did not settle');
    if (runtime) await rm(runtime.root, { recursive: true, force: true });
  }
  settleAction('retire-fixture');
  checkPromptAudit(observation);
  return observation;
}

export async function serveOwnedPromptAudit({ selection, candidatePath, identityPath, workspaceId, signal }) {
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const prompt = { ...selection, scenarioId: 'PROMPT-01' };
  await serveGraphReplayVenue(prompt, ownedSignal => capturePromptAudit({ selection: prompt, candidatePath, identityPath,
    workspaceId, signal: ownedSignal }), signal);
}
