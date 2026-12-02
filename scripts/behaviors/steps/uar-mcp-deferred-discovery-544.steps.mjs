import assert from 'node:assert/strict';
import { createReadStream } from 'node:fs';
import { createHash, randomUUID } from 'node:crypto';
import { mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { After, Given, Then, When, setDefaultTimeout } from '@cucumber/cucumber';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startEmbeddingStub } from '../../acceptance/fixtures/embedding-stub.mjs';
import { startMcpPeer, startProviderPeer } from '../support/deferred-mcp-peers.mjs';

setDefaultTimeout(520_000);

const phase = 'uar-mcp-deferred-discovery-544';
const receiptSubdir = process.env.UAR_MCP_544_RECEIPT_SUBDIR ?? '';
assert.ok(receiptSubdir === '' || receiptSubdir === 'b5-attempt-001', 'unexpected receipt directory');
const reviewRoot = resolve('.prometheus/verification', phase, receiptSubdir);
const serverName = 'mcpfixture';
const serversPath = '/api/uar/mcp/servers';
const modelName = 'fixture';
const providerId = 'mcp-discovery-fixture';
const searchName = 'search_tools';
const successStatuses = new Set(['done', 'completed']);
const failureStatuses = new Set(['error', 'failed', 'cancelled']);
const qualify = name => `${serverName}__${name}`;
const catalogPart = (prefix, count, start = 0) =>
  Array.from({ length: count }, (_, index) => `${prefix}_${String(index + start).padStart(3, '0')}`);
const eager = catalogPart('a', 32);
const other = catalogPart('b', 156);
const matching = catalogPart('zyxmatch', 12, 1);
const smaller = eager.slice(0, 3);
const hidden = 'zyxmatch_000';
const deferred = matching[0];
const resultFor = (name, args) => `result:${name}:${args.marker}`;

function catalog(names, replacement = false) {
  return names.map(name => ({
    name, description: `Synthetic read-only lookup ${name}`,
    inputSchema: {
      type: 'object',
      properties: {
        marker: { type: 'string' },
        ...(replacement && name === deferred ? { changed: { type: 'boolean' } } : {}),
      },
      required: ['marker'],
      additionalProperties: false,
    },
    annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false },
  }));
}

async function digestFile(path) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest('hex');
}

async function request(world, path, { method = 'GET', body, statuses = [200], deadline = Infinity } = {}) {
  const timeLeft = Math.floor(deadline - performance.now());
  assert.ok(timeLeft > 0, 'fixture run deadline expired');
  const response = await fetch(new URL(path, world.runtime.base), {
    method, redirect: 'error', signal: AbortSignal.timeout(Math.min(10_000, timeLeft)),
    headers: {
      'x-uar-workspace-id': world.workspace,
      ...(body === undefined ? {} : { 'content-type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  assert.ok(statuses.includes(response.status), `${method} ${path}: HTTP ${response.status}`);
  return text ? JSON.parse(text) : null;
}

async function registerServer(world, peer) {
  const stored = await request(world, `${serversPath}/${serverName}`, {
    method: 'PUT', body: { name: serverName, enabled: true, transport: 'remote_http', url: peer.url },
  });
  assert.equal(stored.url, peer.url);
}

async function mutate(world, replacement) {
  if (replacement) {
    await registerServer(world, world.replacement);
  } else {
    const reply = await request(world, `${serversPath}/${serverName}`, { method: 'DELETE' });
    assert.equal(reply.deleted, true);
  }
  const registry = await request(world, serversPath);
  const actual = registry.servers.filter(server => server.name === serverName);
  if (replacement) {
    assert.equal(actual.length, 1);
    assert.equal(actual[0].url, world.replacement.url);
    assert.ok(world.replacement.events.some(event => event.method === 'tools/list'));
  } else {
    assert.deepEqual(actual, []);
  }
}

function selectedCase(world, body) {
  const current = (body.messages ?? []).filter(message => message.role === 'user').at(-1);
  const marker = /uar-mcp-case:[a-f0-9-]{36}/.exec(JSON.stringify(current?.content ?? ''))?.[0];
  if (!marker) return null;
  const state = world.cases.get(marker);
  assert.ok(state, 'Provider request carries an unknown scenario marker');
  return state;
}

async function startFixture(world, large) {
  world.workspace = randomUUID();
  world.agent = `mcp-fixture-${randomUUID()}`;
  world.cases = new Map();
  world.runObservations = [];
  world.holder = {};
  world.peers = [];
  world.allowed = large ? [...eager, ...other, ...matching] : smaller;
  const all = large ? [...world.allowed, hidden] : smaller;
  world.original = await startMcpPeer(catalog(all), resultFor);
  world.peers.push(world.original);
  world.replacement = large ? await startMcpPeer(catalog(all, true), resultFor) : null;
  if (world.replacement) world.peers.push(world.replacement);
  world.provider = await startProviderPeer(async (body, { toolsBytes }) => {
    const state = selectedCase(world, body);
    if (!state) return { text: 'Fixture provider is ready.' };
    const names = (body.tools ?? []).map(tool => tool.function?.name ?? tool.name);
    const mcpDefinitions = (body.tools ?? []).filter(tool =>
      (tool.function?.name ?? tool.name)?.startsWith(`${serverName}__`));
    const step = { names, toolsBytes, mcpDefinitions, messages: body.messages, time: performance.now() };
    state.steps.push(step);
    return state.respond(step, state.steps.length);
  });
  world.embedding = await startEmbeddingStub(384);
  assert.ok(process.env.UAR_SURREAL_TARGET, 'boundary candidate directory is required');
  const binary = resolve(process.env.UAR_SURREAL_TARGET, 'universal-agent-runtime');
  world.binarySha256 = await digestFile(binary);
  world.frozenCatalogSha256 = createHash('sha256').update(JSON.stringify(catalog(all))).digest('hex');
  const toolPolicy = world.allowed.map(name => `permit (
    principal == Agent::${JSON.stringify(world.agent)},
    action == Action::"execute_tool",
    resource == Tool::${JSON.stringify(qualify(name))}
);`).join('\n');
  world.runtime = await startDedicatedRuntime({}, world.holder, {
    backend: 'surreal', label: phase, uarBinary: binary,
    attestSurrealDurability: true, toolPolicy,
    config: {
      server: { mcp_shared_transports_enabled: true },
      llm: {
        model: `${providerId}/${modelName}`,
        embedding: {
          backend: 'openai', model: 'fixture-embedding',
          base_url: `http://127.0.0.1:${world.embedding.address().port}/v1`,
          vector_dimension: 384, send_dimensions: false,
        },
      },
      providers: [{
        id: providerId, base_url: world.provider.baseUrl, protocol: 'chat', enabled: true,
        default_model: modelName, models: [{ id: modelName, context_window: 32768 }],
      }],
    },
  });
  await registerServer(world, world.original);
  const artifact = structuredClone(await request(world, '/api/agents/default-agent'));
  artifact.id = world.agent;
  artifact.version = '1.0.0';
  artifact.runtime.entry = 'default';
  artifact.extensions = { 'uar.run_policy': { mcp_servers: { mode: 'selected', ids: [serverName] } } };
  artifact.prompt = { system: 'Use only the tools selected for this fixture run.', instructions: [] };
  artifact.policy.provider = { default: { provider: providerId, model: modelName }, fallbacks: [] };
  artifact.policy.tools.allow = [searchName, ...world.allowed.map(qualify)];
  artifact.memory.kb.enabled = false;
  const saved = await request(world, '/api/agents', { method: 'POST', body: artifact, statuses: [201] });
  assert.equal(saved.id, world.agent);
}

function caseState(world) {
  const unique = randomUUID();
  const state = {
    marker: `uar-mcp-case:${unique}`, id: `call_${unique.replaceAll('-', '')}`,
    steps: [], respondingTo: null, mutationConfirmed: false,
  };
  world.cases.set(state.marker, state);
  return state;
}

const call = (id, name, args) => ({ id, name, args });
const discoveryCall = state => call(`${state.id}_search`, searchName, { query: 'zyxmatch' });
const continuationCall = state => call(`${state.id}_continue`, searchName, { query: 'no-fixture-match' });
const targetCall = (state, name) => call(state.id, qualify(name), { marker: state.marker });
const toolNames = step => step.names.filter(name => name?.startsWith(`${serverName}__`));
const orderedEqual = (a, b) => JSON.stringify([...a].sort()) === JSON.stringify([...b].sort());

function toolMessages(step, id) {
  return step.messages.filter(message => message.role === 'tool' && message.tool_call_id === id);
}

function checkModelResult(step, state, name) {
  const result = resultFor(name, { marker: state.marker });
  assert.ok(toolMessages(step, state.id).some(message => JSON.stringify(message.content).includes(result)),
    'Provider continuation did not contain the correlated real MCP result');
}

async function completeRun(world, state) {
  state.start = performance.now();
  const deadline = state.start + 120_000;
  const create = await request(world, '/api/uar/runs', {
    method: 'POST', statuses: [200, 201, 202], deadline,
    body: { agent_id: world.agent, input: state.marker, session_id: randomUUID() },
  });
  const runId = create.run_id ?? create.runId;
  assert.ok(runId);
  const observation = { runId, status: 'created', providerRequests: 0 };
  world.runObservations.push(observation);
  const runPath = `/api/uar/runs/${runId}`;
  const approved = new Set();
  while (performance.now() < deadline) {
    const run = await request(world, runPath, { deadline });
    observation.status = run.status;
    observation.providerRequests = state.steps.length;
    if (successStatuses.has(run.status) || failureStatuses.has(run.status)) {
      const history = await request(world, `${runPath}/events`, { deadline });
      assert.ok(Array.isArray(history.events));
      observation.errorCodes = [...new Set(history.events.filter(isError)
        .map(event => event.data?.code)
        .filter(code => typeof code === 'string' && /^[a-z0-9_-]{1,96}$/i.test(code)))].slice(0, 8);
      return { runId, status: run.status, events: history.events };
    }
    const pending = (await request(world, `${runPath}/tool-approval/pending`, { deadline })).pending;
    if (pending && !approved.has(pending.approvalId)) {
      assert.ok(pending.approvalId && approved.size < 4);
      assert.ok(pending.name === searchName || world.allowed.some(name => qualify(name) === pending.name));
      await request(world, `${runPath}/tool-approval`, {
        method: 'POST', deadline, body: { approved: true, approval_id: pending.approvalId },
      });
      approved.add(pending.approvalId);
    }
    await delay(250);
  }
  assert.fail('run did not reach a terminal status');
}

const isError = event => ['error', 'agui.error', 'run_error'].includes(event.eventName) ||
  (event.data?.kind === 'error');
const isDone = event => ['done', 'agui.done', 'agui.run.done'].includes(event.eventName) ||
  (event.data?.kind === 'done');
const toolResult = (event, id) => event.eventName === 'agui.tool_result' && event.data?.id === id;

function successReceipt(run, state, name) {
  const marker = resultFor(name, { marker: state.marker });
  const resultIndex = run.events.findIndex(event =>
    event.data?.request_id === run.runId && toolResult(event, state.id) &&
    event.data.success === true && event.data.content.includes(marker));
  const terminalIndex = run.events.findIndex(event => event.data?.request_id === run.runId && isDone(event));
  return {
    matchingResult: resultIndex >= 0,
    matchingRunTerminalSuccessful: successStatuses.has(run.status) && terminalIndex >= 0,
    resultBeforeMatchingRunTerminal: resultIndex >= 0 && terminalIndex > resultIndex,
    matchingRunTerminalError: run.events.some(isError),
  };
}

function matchingCalls(world, state, name) {
  return world.peers.flatMap(peer => peer.events).filter(event =>
    event.method === 'tools/call' && event.name === name && event.arguments?.marker === state.marker);
}

async function runDiscovery(world) {
  const state = caseState(world);
  state.respond = (step, index) => {
    if (index === 1) return { calls: [discoveryCall(state)] };
    if (index === 2) {
      assert.ok(step.names.includes(qualify(deferred)));
      return { calls: [targetCall(state, deferred)] };
    }
    assert.equal(index, 3);
    checkModelResult(step, state, deferred);
    return { text: 'The selected tool returned the expected lookup.' };
  };
  const run = await completeRun(world, state);
  assert.equal(state.steps.length, 3);
  return { state, run };
}

function hitsFrom(run, state) {
  const event = run.events.find(entry => toolResult(entry, `${state.id}_search`));
  assert.ok(event?.data.success);
  const response = JSON.parse(event.data.content);
  const body = typeof response === 'string' ? JSON.parse(response) : response;
  return body.tools.map(tool => tool.function.name);
}

async function discoveryEvidence(world) {
  const large = await runDiscovery(world);
  const independent = await runDiscovery(world);
  assert.notEqual(large.run.runId, independent.run.runId);
  successful(successReceipt(independent.run, independent.state, deferred));
  const sameStep = caseState(world);
  sameStep.respond = (_, index) => index === 1
    ? { calls: [discoveryCall(sameStep), targetCall(sameStep, deferred)] }
    : { text: 'The fixture will not make another call.' };
  const control = await completeRun(world, sameStep);
  const denied = control.events.some(event =>
    (toolResult(event, sameStep.id) && event.data.success === false) ||
    (isError(event) && JSON.stringify(event.data).includes('UNKNOWN_TOOL_STATE_UNRECOVERED') &&
      JSON.stringify(event.data).includes(qualify(deferred))));
  const initial = large.state.steps[0];
  const expanded = large.state.steps[1];
  const separate = independent.state.steps[0];
  const hits = hitsFrom(large.run, large.state);
  const newestCatalogNames = catalog([...world.allowed, hidden]).map(tool => tool.name);
  const allRequests = [...large.state.steps, ...independent.state.steps, ...sameStep.steps];
  return {
    runIds: [large.run.runId, independent.run.runId, control.runId],
    initialMcpCount: toolNames(initial).length,
    initialMcpSetMatchesManifest: orderedEqual(toolNames(initial), eager.map(qualify)),
    initialDiscoveryControls: initial.names.filter(name => name === searchName).length,
    eligibleDeferredMatches: matching.length,
    searchHitCount: hits.length,
    searchHitsMatchManifest: orderedEqual(hits, matching.slice(0, 8).map(qualify)),
    initialTargetAbsent: !initial.names.includes(qualify(deferred)),
    independentTargetAbsent: !separate.names.includes(qualify(deferred)),
    sameOwnerAndCatalog: orderedEqual(toolNames(initial), toolNames(separate)),
    independentRequestAfterFirstSelection: separate.time > expanded.time,
    sameStepDecision: denied ? 'refused' : 'unobserved',
    sameStepInvocations: matchingCalls(world, sameStep, deferred).length,
    excludedMatchObservedInCatalog: world.original.events.some(event => event.method === 'tools/list') &&
      newestCatalogNames.includes(hidden),
    excludedMatchAdvertised: allRequests.some(step => step.names.includes(qualify(hidden))),
    excludedMatchReturned: hits.includes(qualify(hidden)),
    excludedMatchWouldRankInHits: [hidden, ...matching].sort().slice(0, 8).includes(hidden),
    nextStepTargetAdvertised: expanded.names.includes(qualify(deferred)),
    matchingInvocations: matchingCalls(world, large.state, deferred).length,
    initialModelMcpBytes: Buffer.byteLength(JSON.stringify(initial.mcpDefinitions)),
    expandedModelMcpBytes: Buffer.byteLength(JSON.stringify(expanded.mcpDefinitions)),
    descriptorBytesSource: 'reencoded-mcp-definitions-from-observed-provider-request',
    initialAllToolBytes: initial.toolsBytes,
    expandedAllToolBytes: expanded.toolsBytes,
    timeToMcpResultMs: large.state.steps[2].time - large.state.start,
    timeToMcpResultEndpoint: 'first_provider_continuation_with_correlated_mcp_result',
    enumerationRequests: world.original.events.filter(event => event.method === 'tools/list').length,
    providerInputTokensSource: 'unavailable-synthetic-provider',
    ...successReceipt(large.run, large.state, deferred),
  };
}

async function lifecycleRun(world, replacement, dispatch) {
  await registerServer(world, world.original);
  const state = caseState(world);
  state.respond = async (step, index) => {
    if (index === 1) return { calls: [discoveryCall(state)] };
    if (index === 2) {
      assert.ok(step.names.includes(qualify(deferred)), 'a real selected descriptor reached the held step');
      await mutate(world, replacement);
      state.mutationConfirmed = true;
      return { calls: dispatch ? [targetCall(state, deferred)] : [continuationCall(state)] };
    }
    assert.equal(index, 3);
    return { text: 'The controlled lifecycle observation is complete.' };
  };
  const run = await completeRun(world, state);
  return { run, state };
}

async function lifecycleEvidence(world) {
  const variants = [];
  for (const kind of ['withdrawal', 'changed-schema']) {
    const changed = kind === 'changed-schema';
    const advertising = await lifecycleRun(world, changed, false);
    const dispatch = await lifecycleRun(world, changed, true);
    const fresh = advertising.state.steps[2];
    const refusal = dispatch.run.events.find(event =>
      (toolResult(event, dispatch.state.id) && event.data.success === false) ||
      (event.eventName === 'agui.tool_call.denied' && event.data?.id === dispatch.state.id));
    variants.push({
      kind,
      runIds: [advertising.run.runId, dispatch.run.runId],
      independentSelectedRuns: advertising.run.runId !== dispatch.run.runId &&
        [advertising, dispatch].every(item => item.state.steps[1]?.names.includes(qualify(deferred))),
      bothMutationsConfirmed: advertising.state.mutationConfirmed && dispatch.state.mutationConfirmed,
      postMutationAdvertisementObserved: Boolean(fresh),
      staleSelectionAdvertised: fresh?.names.includes(qualify(deferred)) ?? null,
      staleAttemptCorrelated: Boolean(refusal),
      staleDecision: refusal ? 'refused' : 'unobserved',
      matchingStaleInvocations: matchingCalls(world, dispatch.state, deferred).length,
    });
  }
  return { variants };
}

async function directEvidence(world) {
  const state = caseState(world);
  const eagerName = smaller[0];
  state.respond = (step, index) => {
    if (index === 1) return { calls: [targetCall(state, eagerName)] };
    assert.equal(index, 2);
    checkModelResult(step, state, eagerName);
    return { text: 'The eager tool returned the expected lookup.' };
  };
  const run = await completeRun(world, state);
  return {
    runId: run.runId,
    initialTargetAdvertised: state.steps[0]?.names.includes(qualify(eagerName)),
    discoveryCalls: run.events.filter(event =>
      event.eventName === 'agui.tool_call.complete' && event.data?.name === searchName).length,
    matchingInvocations: matchingCalls(world, state, eagerName).length,
    ...successReceipt(run, state, eagerName),
  };
}

Given('an isolated standalone runtime and a large eligible MCP catalog', async function () {
  await startFixture(this, true);
});
Given('an isolated standalone runtime and a small eligible MCP catalog', async function () {
  await startFixture(this, false);
});
When('two runs independently discover and use a late catalog tool', async function () {
  this.evidence = await discoveryEvidence(this);
});
When('the trusted host withdraws and replaces selected bindings in separate runs', async function () {
  this.evidence = await lifecycleEvidence(this);
});
When('a normal run directly calls an eager tool', async function () {
  this.evidence = await directEvidence(this);
});

function successful(receipt) {
  assert.equal(receipt.matchingResult, true);
  assert.equal(receipt.matchingRunTerminalSuccessful, true);
  assert.equal(receipt.resultBeforeMatchingRunTerminal, true);
  assert.equal(receipt.matchingRunTerminalError, false);
}

Then('the intended result, discovery limits, and isolation are evidenced', function () {
  const receipt = this.evidence;
  assert.equal(receipt.initialMcpCount, 32);
  assert.equal(receipt.initialDiscoveryControls, 1);
  assert.equal(receipt.eligibleDeferredMatches, 12);
  assert.equal(receipt.searchHitCount, 8);
  for (const field of [
    'initialMcpSetMatchesManifest', 'searchHitsMatchManifest', 'initialTargetAbsent',
    'independentTargetAbsent', 'sameOwnerAndCatalog', 'independentRequestAfterFirstSelection',
    'excludedMatchObservedInCatalog', 'excludedMatchWouldRankInHits', 'nextStepTargetAdvertised',
  ]) assert.equal(receipt[field], true, field);
  assert.equal(receipt.sameStepDecision, 'refused');
  assert.equal(receipt.sameStepInvocations, 0);
  assert.equal(receipt.excludedMatchAdvertised, false);
  assert.equal(receipt.excludedMatchReturned, false);
  assert.equal(receipt.matchingInvocations, 1);
  assert.ok(receipt.initialModelMcpBytes > 2 && receipt.expandedModelMcpBytes > 2);
  assert.ok(receipt.timeToMcpResultMs >= 0 && receipt.timeToMcpResultMs <= 120_000);
  successful(receipt);
});
Then('fresh advertisement and refused stale dispatch are both evidenced', function () {
  assert.deepEqual(this.evidence.variants.map(variant => variant.kind), ['withdrawal', 'changed-schema']);
  for (const variant of this.evidence.variants) {
    assert.equal(variant.independentSelectedRuns, true);
    assert.equal(variant.bothMutationsConfirmed, true);
    assert.equal(variant.postMutationAdvertisementObserved, true);
    assert.equal(variant.staleSelectionAdvertised, false);
    assert.equal(variant.staleAttemptCorrelated, true);
    assert.equal(variant.staleDecision, 'refused');
    assert.equal(variant.matchingStaleInvocations, 0);
  }
});
Then('its result reaches that same successfully completed run without search', function () {
  assert.equal(this.evidence.initialTargetAdvertised, true);
  assert.equal(this.evidence.discoveryCalls, 0);
  assert.equal(this.evidence.matchingInvocations, 1);
  successful(this.evidence);
});

After(async function ({ pickle, result }) {
  const scenarioId = pickle.tags.map(tag => tag.name.slice(1)).find(name => /^SCN-MCP-00[123]$/.test(name));
  const cleanup = [];
  const capture = async (label, dispose) => {
    try { await dispose(); } catch { cleanup.push(label); }
  };
  if (this.holder?.handle) {
    await capture('dedicated runtime', async () => {
      assert.deepEqual(await this.holder.handle.stop(), []);
    });
  }
  if (this.embedding) {
    await capture('embedding fixture', () => new Promise((done, reject) => {
      this.embedding.close(error => error ? reject(error) : done());
      this.embedding.closeAllConnections();
    }));
  }
  if (this.provider) await capture('provider fixture', () => this.provider.close());
  for (const peer of this.peers ?? []) await capture('MCP fixture', () => peer.close());
  if (scenarioId) {
    await mkdir(reviewRoot, { recursive: true });
    const receipt = {
      scenarioId, binarySha256: this.binarySha256, fixtureCatalogSha256: this.frozenCatalogSha256,
      status: result?.status ?? 'unknown', cleanupErrors: cleanup,
      providerFixtureErrors: this.provider?.errors?.length ?? 0,
      runObservations: this.runObservations ?? [],
      ...this.evidence,
    };
    await writeFile(resolve(reviewRoot, `${scenarioId}.json`), `${JSON.stringify(receipt, null, 2)}\n`,
      { flag: 'wx', mode: 0o600 });
  }
  assert.deepEqual(cleanup, []);
  assert.equal(this.provider?.errors?.length ?? 0, 0);
});
