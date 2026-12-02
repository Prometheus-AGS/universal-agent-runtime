import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { realpath } from 'node:fs/promises';
import { isAbsolute } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startProviderPeer } from './deferred-mcp-peers.mjs';
import { startGraphAccountingToolPeer, startGraphReplayToolPeer } from './runtime-harness-parent-b4-graph-peer.mjs';
import { observeOwnedGraphAccounting, observeOwnedGraphDenial, observeOwnedGraphSuccess, readOwnedGraphCheckpoint, readOwnedGraphResumeSourceHistory, readOwnedGraphRunRules, requireGraph06Response, resumeOwnedGraphCheckpoint, runNativeGraphReplayCase } from './runtime-harness-parent-b4-graph-replay.mjs';
import { graphEngineLogTarget, graphResumeRuntimeLabel, publishGraphAccountingWitness, publishGraphDenialWitness, publishGraphResumeWitness, publishGraphTraceWitness, serveGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';
import { compareRemoteGraph05, observeLocalGraphCancellation, observeOwnedUndispatchedRemote, runRemoteGraphCancellationCase } from './runtime-harness-parent-b4-graph-cancel.mjs';
import { startGraphUndispatchedPeer } from './runtime-harness-parent-b4-graph-cancel-peer.mjs';
import { checkOwnedGraphTrace } from './runtime-harness-parent-b4-graph-trace.mjs';
import { graphDenialPolicySource } from './runtime-harness-parent-b4-graph-denial.mjs';
import { bindLocalGraphAccounting, bindUndispatchedGraphAccounting, undispatchedTokenCeiling } from './runtime-harness-parent-b4-graph-accounting.mjs';

const providerId = 'b4-graph-replay';
const model = 'fixture';
const defaultDestination = { provider: providerId, model, contextWindow: 32768 };
const spawnPolicy = `permit (principal == Agent::"orchestrator-agent", action == Action::"execute_tool", resource == Tool::"spawn_agent");`;

export async function checkArtifact(path, expected, signal) {
  assert.ok(isAbsolute(path) && await realpath(path) === path && /^[a-f0-9]{64}$/.test(expected),
    'Graph venue requires its exact built candidate path and digest');
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path, { signal })) hash.update(chunk);
  assert.equal(hash.digest('hex'), expected, 'Graph venue candidate bytes differ from the admitted artifact');
}

export async function registerToolPeer(base, workspaceId, peer, signal) {
  const target = new URL(`/api/uar/mcp/servers/${peer.serverName}`, base);
  const response = await fetch(target, {
    method: 'PUT', redirect: 'error', credentials: 'omit', signal,
    headers: { 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
    body: JSON.stringify({ name: peer.serverName, enabled: true, transport: 'remote_http', url: peer.url }),
  });
  assert.equal(response.status, 200, 'The owned candidate did not register its exact graph tool peer');
  const body = await response.json();
  assert.equal(body.url, peer.url, 'Graph tool registration returned a different peer');
}

async function assertOwnedModel(base, workspaceId, providerBase, signal, destination = defaultDestination) {
  const response = await fetch(new URL('/api/uar/providers/enabled', base), {
    signal, redirect: 'error', credentials: 'omit', headers: { 'x-uar-workspace-id': workspaceId },
  });
  assert.equal(response.status, 200, 'Graph fixture could not inspect its enabled provider');
  const { providers, default_id: defaultId } = await response.json();
  assert.equal(defaultId, destination.provider, 'Graph fixture default route is not its owned provider');
  assert.deepEqual(providers.map(row => [row.id, row.base_url, row.models.map(item => item.id)]),
    [[destination.provider, providerBase, [destination.model]]], 'Graph fixture enabled an unexpected inference destination');
}

export function ownedProviderConfig(baseUrl, destination = defaultDestination) {
  return { llm: { model: `${destination.provider}/${destination.model}`, base_url: baseUrl, protocol: 'chat' },
    providers: [{ id: destination.provider, base_url: baseUrl, protocol: 'chat', enabled: true, default_model: destination.model,
      models: [{ id: destination.model, context_window: destination.contextWindow }] }] };
}

async function installGraphToolFixture(runtime, workspaceId, peer, signal, { toolApproval, budgets, contextStrategy, destination = defaultDestination } = {}) {
  const headers = { Accept: 'application/json', 'x-uar-workspace-id': workspaceId };
  for (const agentId of ['orchestrator-agent', 'general-purpose']) {
    const url = new URL(`/api/agents/${agentId}`, runtime.base);
    const current = await fetch(url, { headers, signal, redirect: 'error', credentials: 'omit' });
    assert.equal(current.status, 200, 'The owned trace fixture lacks its registered agent');
    const artifact = await current.json();
    const previous = artifact.extensions?.['uar.catalog']?.revision;
    assert.ok(artifact.id === agentId && /^sha256:[a-f0-9]{64}$/.test(previous), 'The fixture agent has no observed revision');
    const tools = agentId === 'orchestrator-agent' ? ['spawn_agent', 'wait_agents', peer.qualifiedTool] : [peer.qualifiedTool];
    artifact.extensions['uar.run_policy'] = { ...artifact.extensions['uar.run_policy'],
      mcp_servers: { mode: 'selected', ids: [peer.serverName] }, ...(toolApproval && { tool_approval: toolApproval }) };
    if (contextStrategy && agentId === 'orchestrator-agent') {
      artifact.extensions['uar.run_policy'].context_strategy = contextStrategy;
    }
    artifact.policy.tools.allow = tools;
    artifact.policy.provider = { default: { provider: destination.provider, model: destination.model }, fallbacks: [] };
    artifact.memory.kb.enabled = false;
    if (budgets) artifact.extensions.budgets = agentId === 'orchestrator-agent' ? budgets : {};
    const updated = await fetch(url, { headers: { ...headers, 'If-Match': previous, 'Content-Type': 'application/json' },
      signal, method: 'PUT', redirect: 'error', credentials: 'omit', body: JSON.stringify(artifact) });
    assert.equal(updated.status, 200, 'The owned trace tool scope was not registered');
    const saved = await updated.json();
    assert.equal(saved.id, agentId, 'The trace catalog changed agent identity');
    assert.deepEqual(saved.policy.tools.allow, tools, 'The trace catalog did not retain its scoped tools');
    assert.deepEqual(saved.extensions['uar.run_policy']?.mcp_servers, artifact.extensions['uar.run_policy'].mcp_servers,
      'The trace catalog did not retain the exact owned MCP scope');
    if (toolApproval) assert.equal(saved.extensions['uar.run_policy']?.tool_approval, toolApproval);
    if (budgets) assert.deepEqual(saved.extensions.budgets, artifact.extensions.budgets, 'Graph fixture budget readback changed');
  }
}

async function editOwnedGraphResumeRule({ baseUrl, workspaceId, signal }) {
  const url = new URL('/api/agents/orchestrator-agent', baseUrl);
  const headers = { Accept: 'application/json', 'x-uar-workspace-id': workspaceId };
  const request = { headers, signal, redirect: 'error', credentials: 'omit', cache: 'no-store' };
  const readCatalog = async operation => {
    const response = await fetch(url, request);
    await requireGraph06Response(response, 200, operation);
    const artifact = await response.json();
    assert.equal(artifact.id, 'orchestrator-agent');
    return artifact;
  };
  const observeRule = artifact => ({
    revision: artifact.extensions['uar.catalog']?.revision,
    contextStrategy: artifact.extensions['uar.run_policy']?.context_strategy,
  });
  const original = await readCatalog('read-catalog-after-restart');
  const beforeEdit = observeRule(original);
  assert.match(beforeEdit.revision ?? '', /^sha256:[a-f0-9]{64}$/);
  assert.deepEqual(beforeEdit.contextStrategy, { type: 'auto' });
  const edit = structuredClone(original);
  edit.extensions['uar.run_policy'].context_strategy = { type: 'sliding_window', max_messages: 7 };
  const updated = await fetch(url, { ...request, method: 'PUT', body: JSON.stringify(edit),
    headers: { ...headers, 'If-Match': beforeEdit.revision, 'Content-Type': 'application/json' } });
  await requireGraph06Response(updated, 200, 'save-catalog-rule');
  await updated.json();
  const current = await readCatalog('verify-saved-catalog-rule');
  const afterEdit = observeRule(current);
  delete edit.extensions['uar.catalog'].revision;
  delete current.extensions['uar.catalog'].revision;
  assert.deepEqual(current, edit, 'The catalog changed fields outside the planned resume rule');
  return { beforeEdit, afterEdit };
}

export async function serveOwnedGraphTrace(parameters) {
  const { selection, candidatePath, identityPath, workspaceId, signal } = parameters;
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const scoped = { ...selection, scenarioId: 'GRAPH-01' };
  await serveGraphReplayVenue(scoped, runSignal => runOwnedGraphTrace({
    selection: scoped, candidatePath, identityPath, workspaceId, signal: runSignal,
  }), signal);
}

async function runOwnedGraphTrace({ selection, candidatePath, identityPath, workspaceId, signal }) {
  const input = `B4 observe the completed child tool trace ${randomUUID()}`;
  const markers = { arguments: `arguments-${randomUUID()}`, result: `result-${randomUUID()}`, reasoning: `reasoning-${randomUUID()}` };
  const callId = `call-${randomUUID()}`;
  const peer = await startGraphReplayToolPeer({ venue: selection.venue, attemptId: selection.attemptId,
    marker: markers.arguments, resultMarker: markers.result, callId });
  const calls = { router: 0, childOpen: 0, childResult: 0 };
  const holder = {};
  let provider;
  let capture;
  let failure;
  let streamOpened;
  const streamReady = new Promise(resolve => { streamOpened = resolve; });
  try {
    provider = await startProviderPeer(async ({ messages, tools }) => {
      const request = JSON.stringify(messages.filter(message => message.role === 'user'));
      assert.ok(request.includes(input), 'Owned trace provider received an unrelated request');
      if (request.includes('Routing data (JSON)')) {
        assert.equal(++calls.router, 1, 'Owned trace repeated its classifier');
        await Promise.race([streamReady, delay(15_000, undefined, { signal, ref: false }).then(() => {
          throw new Error('The owner did not attach its live graph stream');
        })]);
        return { text: 'general-purpose' };
      }
      const toolMessages = messages.filter(message => message.role === 'tool');
      if (!toolMessages.length) {
        assert.ok(++calls.childOpen === 1 && tools.some(tool => (tool.function?.name ?? tool.name) === peer.qualifiedTool),
          'The actual child did not receive the exact owned tool');
        return { calls: [{ id: callId, name: peer.qualifiedTool, args: { marker: markers.arguments } }] };
      }
      assert.ok(++calls.childResult === 1 && toolMessages.length === 1 && toolMessages[0].tool_call_id === callId
        && JSON.stringify(toolMessages[0].content).includes(`Observed ${markers.result}`), 'The child did not receive its own tool effect');
      return { text: `<think>${markers.reasoning}</think>\n\nThe trace fixture completed.` };
    });
    const policy = `permit (
      principal == Agent::"orchestrator-agent",
      action == Action::"execute_tool",
      resource == Tool::"spawn_agent"
    );
    permit (
      principal == Agent::"general-purpose",
      action == Action::"execute_tool",
      resource == Tool::${JSON.stringify(peer.qualifiedTool)}
    );`;
    signal.throwIfAborted();
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-trace-${selection.venue}`, uarBinary: candidatePath, identityProxyBinary: identityPath,
      embeddedSurreal: true, signal, toolPolicy: policy,
      config: { ...ownedProviderConfig(provider.baseUrl), server: { mcp_shared_transports_enabled: true } },
    });
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal);
    await registerToolPeer(runtime.base, workspaceId, peer, signal);
    await installGraphToolFixture(runtime, workspaceId, peer, signal);
    const observed = await observeOwnedGraphSuccess({ baseUrl: runtime.base, workspaceId, sessionId: randomUUID(), input,
      callId, toolName: peer.qualifiedTool, argumentMarker: markers.arguments, observationTimeoutMs: 180_000,
      onStreamReady: streamOpened, signal });
    const exchange = await peer.readEffects({ venue: selection.venue, attemptId: selection.attemptId, runId: observed.runId,
      events: observed.retained.events, signal });
    assert.ok(exchange.sealed && exchange.effects.length === 1, 'The actual tool collaborator did not record exactly one effect');
    capture = { ...observed, callId, toolName: peer.qualifiedTool, markers: { ...markers, prompt: input }, peerEffect: exchange.effects[0] };
    checkOwnedGraphTrace(capture);
  } catch (error) {
    failure = error;
    throw error;
  } finally {
    const stopped = await Promise.allSettled([holder.handle?.stop()]);
    const results = [...stopped, ...await Promise.allSettled([provider?.close(), peer.close()])];
    if (results.some(result => result.status === 'rejected' || result.value?.length)) {
      throw new Error('The owned graph trace fixture did not settle', { cause: failure ?? results.find(row => row.reason)?.reason });
    }
  }
  assert.deepEqual(calls, { router: 1, childOpen: 1, childResult: 1 }, 'Graph trace provider sequence changed through fixture teardown');
  assert.deepEqual(provider.errors, [], 'Graph trace provider did not complete its exact exchange');
  return publishGraphTraceWitness({ ...selection, capture });
}

export async function serveOwnedGraphDenial({ selection, candidatePath, identityPath, workspaceId, signal }) {
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const scoped = { ...selection, scenarioId: 'GRAPH-03' };
  await serveGraphReplayVenue(scoped, async runSignal => {
    const arms = [];
    for (const arm of ['linear-owner', 'graph-owner', 'graph-policy']) {
      const capture = await runOwnedDenialArm({ selection: scoped, arm, candidatePath, identityPath, workspaceId, signal: runSignal });
      arms.push(await publishGraphDenialWitness({ ...scoped, capture }));
    }
    return { venue: scoped.venue, arms };
  }, signal);
}

async function runOwnedDenialArm({ selection, arm, candidatePath, identityPath, workspaceId, signal }) {
  const marker = `denial-${randomUUID()}`;
  const input = `B4 observe an owned tool denial ${marker}`;
  const calls = [`call-${randomUUID()}`, `call-${randomUUID()}`];
  const peer = await startGraphReplayToolPeer({ venue: selection.venue, attemptId: selection.attemptId, marker });
  const holder = {};
  const proposals = [];
  const denialReasons = [];
  let routers = 0;
  let completions = 0;
  let provider;
  let capture;
  try {
    provider = await startProviderPeer(({ messages, tools }) => {
      const request = JSON.stringify(messages.filter(message => message.role === 'user'));
      assert.ok(request.includes(input), 'Denial fixture received unrelated work');
      if (request.includes('Routing data (JSON)')) {
        assert.ok(arm !== 'linear-owner' && ++routers === 1, 'Denial fixture used an unexpected graph router');
        return { text: 'general-purpose' };
      }
      assert.ok(tools.some(tool => (tool.function?.name ?? tool.name) === peer.qualifiedTool), 'The owned denial tool was unavailable');
      const responses = messages.filter(message => message.role === 'tool');
      assert.deepEqual(responses.map(row => row.tool_call_id), calls.slice(0, proposals.length), 'The denial response was not causal');
      if (responses.length) {
        const text = JSON.stringify(responses.at(-1).content);
        const first = arm === 'graph-policy' ? `Tool '${peer.qualifiedTool}' is denied by governance policy` : 'Rejected by user';
        if (responses.length === 1) {
          assert.ok(text.includes(first), 'The first tool rejection had the wrong authority');
          denialReasons.push(arm === 'graph-policy' ? 'governance_policy' : 'owner');
        } else {
          assert.ok(text.includes('This action is denied for this run'), 'Repeated work did not encounter deny-final');
          denialReasons.push('deny_final');
        }
      }
      if (proposals.length === calls.length) {
        assert.equal(++completions, 1, 'Fixture repeated its denial completion');
        return { text: 'The requested tool was denied.' };
      }
      const proposal = { id: calls[proposals.length], name: peer.qualifiedTool, args: { marker } };
      proposals.push(proposal);
      return { calls: [proposal] };
    });
    const policy = graphDenialPolicySource(arm, peer.qualifiedTool);
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-denial-${selection.venue}-${arm}`, uarBinary: candidatePath,
      identityProxyBinary: identityPath, embeddedSurreal: true, signal, toolPolicy: policy,
      config: { ...ownedProviderConfig(provider.baseUrl), server: { mcp_shared_transports_enabled: true } },
    });
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal);
    await registerToolPeer(runtime.base, workspaceId, peer, signal);
    await installGraphToolFixture(runtime, workspaceId, peer, signal, { toolApproval: 'ask' });
    const observed = await observeOwnedGraphDenial({ baseUrl: runtime.base, workspaceId, sessionId: randomUUID(), input, arm,
      firstCallId: calls[0], toolName: peer.qualifiedTool, marker, observationTimeoutMs: 180_000, signal });
    // The independent peer has no admitted effects. The host lifecycle is checked separately.
    const effects = await peer.readEffects({ venue: selection.venue, attemptId: selection.attemptId, runId: observed.runId,
      events: [], signal });
    capture = { ...observed, arm, proposals, denialReasons, effects, policySha256: createHash('sha256').update(policy).digest('hex') };
  } finally {
    const stopped = await Promise.allSettled([holder.handle?.stop()]);
    const results = [...stopped, ...await Promise.allSettled([provider?.close(), peer.close()])];
    const failed = results.find(row => row.status === 'rejected' || row.value?.length);
    if (failed) throw new Error('The owned graph denial fixture did not settle', { cause: failed.reason });
  }
  assert.equal(routers, arm === 'linear-owner' ? 0 : 1);
  assert.equal(completions, 1);
  assert.deepEqual(provider.errors, []);
  return capture;
}

export async function runOwnedLocalGraphAccounting({ selection, arm, candidatePath, identityPath, workspaceId, signal }) {
  assert.ok(arm === 'shared' || arm === 'iteration', 'Unknown local graph accounting arm');
  const cap = arm === 'shared' ? 2 : 10;
  const budgets = arm === 'shared' ? { rate_limit: { requests_per_minute: cap } } : {};
  const callCount = arm === 'shared' ? 1 : cap;
  const input = `B4 observe graph ${arm} exhaustion ${randomUUID()}`;
  const calls = Array.from({ length: callCount }, () => ({ marker: `budget-${randomUUID()}`, callId: `call-${randomUUID()}` }));
  const providerOpenings = [];
  const sentUsage = [];
  let order = 0;
  const peer = await startGraphAccountingToolPeer({ expectedCalls: calls, onEffect: () => ({ order: ++order }) });
  const holder = {};
  let provider;
  let observed;
  let effects;
  try {
    provider = await startProviderPeer(({ messages, tools = [] }) => {
      const request = JSON.stringify(messages.filter(message => message.role === 'user'));
      assert.ok(request.includes(input), 'Graph accounting provider received an unrelated request');
      const scope = request.includes('Routing data (JSON)') ? 'root' : 'child';
      const index = providerOpenings.filter(row => row.scope === scope).length;
      assert.ok(index < (scope === 'root' ? 1 : callCount), 'A model request arrived after the prescribed limit');
      const receiptId = randomUUID();
      providerOpenings.push({ id: receiptId, scope, order: ++order });
      const promptTokens = scope === 'root' ? 3 : 11 + index;
      const usage = { prompt_tokens: promptTokens, completion_tokens: 2, total_tokens: promptTokens + 2 };
      if (scope === 'root') return { text: 'general-purpose', receiptId, usage };
      const previous = messages.filter(message => message.role === 'tool');
      assert.deepEqual(previous.map(row => row.tool_call_id), calls.slice(0, index).map(row => row.callId));
      assert.ok(previous.every((row, prior) => JSON.stringify(row.content).includes(`Observed ${calls[prior].marker}`))
        && tools.some(tool => (tool.function?.name ?? tool.name) === peer.qualifiedTool), 'Graph accounting tool exchange changed');
      const { callId, marker } = calls[index];
      return { calls: [{ id: callId, name: peer.qualifiedTool, args: { marker } }], receiptId, usage };
    }, { onResponseWritten: witness => sentUsage.push(witness) });
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-accounting-${selection.venue}-${arm}`, uarBinary: candidatePath,
      identityProxyBinary: identityPath, embeddedSurreal: true, signal, toolPolicy: graphDenialPolicySource('graph-owner', peer.qualifiedTool),
      config: { ...ownedProviderConfig(provider.baseUrl), server: { mcp_shared_transports_enabled: true } },
    });
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal);
    await registerToolPeer(runtime.base, workspaceId, peer, signal);
    await installGraphToolFixture(runtime, workspaceId, peer, signal, { budgets });
    observed = await observeOwnedGraphAccounting({ baseUrl: runtime.base, workspaceId, sessionId: randomUUID(), input,
      expectedCalls: calls, toolName: peer.qualifiedTool, observationTimeoutMs: 180_000, observeTerminal: () => ++order, signal });
    effects = peer.bindEffects(observed.snapshot.events, observed.runId);
  } finally {
    const stopped = await Promise.allSettled([holder.handle?.stop()]);
    const results = [...stopped, ...await Promise.allSettled([provider?.close(), peer.close()])];
    const failed = results.find(row => row.status === 'rejected' || row.value?.length);
    if (failed) throw new Error('The owned graph accounting fixture did not settle', { cause: failed.reason });
  }
  assert.deepEqual(provider.errors, []);
  assert.deepEqual(providerOpenings.map(row => row.id), sentUsage.map(row => row.receiptId), 'Graph provider usage was not put on wire');
  return bindLocalGraphAccounting({ ...observed, arm,
    caps: { providerOpenings: arm === 'shared' ? cap : null, toolIterations: arm === 'iteration' ? cap : null },
    providerOpenings, sentUsage, effects });
}

async function observeNativeGraphReplayCase({ selection, runtime, replay, retentionGap, tool, providerBase, signal }) {
  assert.ok(runtime?.uarAlive() && runtime.uarLogs.length === 1, 'Graph replay requires one owned candidate launch');
  const base = new URL(runtime.base);
  assert.ok(base.protocol === 'http:' && base.hostname === '127.0.0.1' && base.pathname === '/'
    && !base.username && !base.password && !base.search && !base.hash, 'Graph replay requires its owned identity endpoint');
  await checkArtifact(runtime.uarBinary, selection.candidateArtifactSha256, signal);
  await checkArtifact(runtime.proxyBinary, selection.identityArtifactSha256, signal);
  const scope = {
    venue: selection.venue, attemptId: selection.attemptId, candidateSourceSha256: selection.candidateSourceSha256,
    baseUrl: base.href, workspaceId: replay.workspaceId, runtimeLogPath: runtime.uarLogs[0],
  };
  await assertOwnedModel(base, scope.workspaceId, providerBase, signal);
  const peer = await startGraphReplayToolPeer({ ...tool, venue: scope.venue, attemptId: scope.attemptId });
  try {
    await registerToolPeer(base, scope.workspaceId, peer, signal);
    return await runNativeGraphReplayCase({
      replay: { ...replay, ...scope, signal },
      retentionGap: { ...retentionGap, ...scope, signal },
      readPeerEffects: peer.readEffects,
    });
  } finally {
    await peer.close();
  }
}

/** Native fixture bootstrap for the standalone, registered-agent GRAPH-02 arm.
 * Candidate paths and digests come from the already settled host build roots.
 */
export async function runOwnedGraphReplayVenue({ selection, candidatePath, identityPath, workspaceId, signal }) {
  assert.equal(process.platform, selection.venue === 'macos' ? 'darwin' : 'linux', 'Graph fixture is on the wrong native host');
  assert.equal(process.arch, 'x64', 'Graph fixture is on the wrong native architecture');
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  await serveGraphReplayVenue(selection, runSignal => runReleasedVenue({
    selection, candidatePath, identityPath, workspaceId, signal: runSignal,
  }), signal);
}

async function runReleasedVenue({ selection, candidatePath, identityPath, workspaceId, signal }) {
  const nonce = randomUUID();
  const failureInput = `B4 graph replay failure ${nonce}`;
  const gapInput = `B4 retained history ${nonce}`;
  const calls = { router: 0, gap: 0 };
  const holder = {};
  const provider = await startProviderPeer(({ messages }) => {
    const input = JSON.stringify(messages.filter(message => message.role === 'user'));
    if (input.includes(failureInput)) {
      assert.ok(input.includes('Routing data (JSON)') && ++calls.router === 1, 'Wrong graph classifier request');
      return { text: `fixture-unregistered-${nonce}` };
    }
    assert.ok(input.includes(gapInput) && ++calls.gap === 1, 'Wrong retention overrun request');
    return { textChunks: Array.from({ length: 540 }, (_, index) => `Entry${index} `) };
  });
  let evidence;
  try {
    signal.throwIfAborted();
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-replay-${selection.venue}`,
      uarBinary: candidatePath, identityProxyBinary: identityPath, embeddedSurreal: true, signal,
      env: { UAR_SERVER__LOG_FORMAT: 'json', RUST_LOG: `info,${graphEngineLogTarget}=debug` },
      config: {
        ...ownedProviderConfig(provider.baseUrl),
        server: { mcp_shared_transports_enabled: true },
      },
    });
    evidence = await observeNativeGraphReplayCase({
      selection, runtime, signal, providerBase: provider.baseUrl, tool: { marker: nonce },
      replay: { workspaceId, sessionId: randomUUID(), input: failureInput, nodeId: 'router', iteration: 1,
        failureCode: 'graph_node_failed', observationTimeoutMs: 180_000 },
      retentionGap: { sessionId: randomUUID(), input: gapInput, observationTimeoutMs: 180_000 },
    });
  } finally {
    const results = await Promise.allSettled([holder.handle?.stop(), provider.close()]);
    const failed = results.filter(result => result.status === 'rejected' || result.value?.length);
    assert.equal(failed.length, 0, 'Graph venue could not settle all owned fixture resources');
  }
  assert.deepEqual(calls, { router: 1, gap: 1 }, 'Graph fixtures did not use their exact provider observations');
  assert.deepEqual(provider.errors, [], 'The owned graph provider reported an invalid exchange');
  return evidence;
}

/** Local GRAPH-05 arm. A real local graph child reaches a fresh loopback
 * provider and holds its response until the native caller closes the exchange.
 */
export async function runOwnedLocalGraphCancellation({ selection, candidatePath, identityPath, workspaceId, signal }) {
  assert.equal(process.platform, selection.venue === 'macos' ? 'darwin' : 'linux', 'Graph cancellation is on the wrong native host');
  assert.equal(process.arch, 'x64', 'Graph cancellation is on the wrong native architecture');
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const input = `B4 cancel the running local graph child ${randomUUID()}`;
  const holder = {};
  let routerCalls = 0;
  let childCalls = 0;
  let child;
  const provider = await startProviderPeer(async ({ messages }, { clientClosed }) => {
    const prompt = JSON.stringify(messages.filter(message => message.role === 'user'));
    assert.ok(prompt.includes(input), 'Local graph cancellation sent an unrelated provider input');
    if (prompt.includes('Routing data (JSON)')) {
      assert.equal(++routerCalls, 1, 'Graph cancellation issued an extra classifier request');
      return { text: 'general-purpose' };
    }
    assert.equal(++childCalls, 1, 'Graph cancellation issued an extra local child request');
    child = { requestId: randomUUID(), active: true, cut: false, closedAfterCancel: false };
    const { responseFinished } = await clientClosed;
    child.active = false;
    child.closedAfterCancel = child.cut && !responseFinished;
    return null;
  });
  const heldChild = {
    active: () => child?.active === true,
    markCancellation() {
      assert.ok(child?.active && !child.cut, 'No actual local child is held at the cancellation cut');
      child.cut = true;
      return child.requestId;
    },
    async settled({ requestId, signal }) {
      while (child?.active) await delay(50, undefined, { signal });
      assert.ok(child?.requestId === requestId && child.closedAfterCancel && routerCalls === 1 && childCalls === 1,
        'Local child provider request did not close without a response after cancellation');
      return { requestId, routerCalls, childCalls, closedAfterCancel: child.closedAfterCancel };
    },
  };
  let evidence;
  try {
    signal.throwIfAborted();
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-local-cancel-${selection.venue}`,
      uarBinary: candidatePath, identityProxyBinary: identityPath, embeddedSurreal: true, signal, toolPolicy: spawnPolicy,
      config: { ...ownedProviderConfig(provider.baseUrl), server: { mcp_shared_transports_enabled: false } },
    });
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal);
    evidence = await observeLocalGraphCancellation({ baseUrl: runtime.base, workspaceId, sessionId: randomUUID(),
      input, heldChild, signal: AbortSignal.any([signal, AbortSignal.timeout(180_000)]) });
  } finally {
    const results = await Promise.allSettled([holder.handle?.stop(), provider.close()]);
    assert.ok(results.every(result => result.status === 'fulfilled' && !result.value?.length),
      'Local graph cancellation fixture did not settle');
  }
  assert.ok(routerCalls === 1 && childCalls === 1 && provider.errors.length === 0,
    'Local graph cancellation provider changed through fixture close');
  return evidence;
}

async function installOwnedPeerDependency(runtime, workspaceId, endpoint, agentId, signal, budgets) {
  const url = new URL('/api/agents/orchestrator-agent', runtime.base);
  const headers = { Accept: 'application/json', 'x-uar-workspace-id': workspaceId };
  const existing = await fetch(url, { headers, signal, redirect: 'error', credentials: 'omit' });
  assert.equal(existing.status, 200, 'Owned source orphaned its registered graph artifact');
  const artifact = await existing.json();
  const previous = artifact.extensions?.['uar.catalog']?.revision;
  assert.ok(artifact.id === 'orchestrator-agent' && artifact.runtime?.entry === 'orchestrator' && /^sha256:[a-f0-9]{64}$/.test(previous),
    'Owned source graph catalog identity was not captured');
  artifact.extensions.a2a = { dependencies: [{ endpoint, agent_id: agentId, required: true }] };
  if (budgets) artifact.extensions.budgets = budgets;
  const response = await fetch(url, {
    method: 'PUT', redirect: 'error', credentials: 'omit', signal,
    headers: { ...headers, 'Content-Type': 'application/json', 'If-Match': previous }, body: JSON.stringify(artifact),
  });
  assert.equal(response.status, 200, 'Owned candidate could not bind the exact graph peer dependency');
  const updated = await response.json();
  const revision = updated.extensions?.['uar.catalog']?.revision;
  assert.ok(updated.id === artifact.id && updated.runtime?.entry === 'orchestrator'
    && /^sha256:[a-f0-9]{64}$/.test(revision) && revision !== previous, 'Graph dependency was not registered in the candidate catalog');
  assert.deepEqual(updated.extensions.a2a?.dependencies, artifact.extensions.a2a.dependencies, 'Graph catalog returned the wrong peer');
  if (budgets) assert.deepEqual(updated.extensions.budgets, budgets, 'Graph catalog returned the wrong remote budget');
  return revision;
}

async function startOwnedRemoteGraphSource({ selection, candidatePath, identityPath, workspaceId, surrealArtifact,
  graphDocker, target, endpoint, label, holder, signal, budgets }) {
  let openings = 0;
  const provider = await startProviderPeer(() => {
    openings++;
    throw new Error('The remote-only graph attempted a local model request');
  });
  try {
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: `b4-graph-remote-${label}-${selection.venue}`, uarBinary: candidatePath,
      identityProxyBinary: identityPath, attestSurrealDurability: true, captureGraphAccounting: true,
      ownedGraphPeer: { ...target, endpoint }, nativeSurrealBinary: surrealArtifact?.path, graphDocker, signal, toolPolicy: spawnPolicy,
      config: ownedProviderConfig(provider.baseUrl),
    });
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal);
    const agentRevision = await installOwnedPeerDependency(runtime, workspaceId, endpoint, target.agentId, signal, budgets);
    return { baseUrl: runtime.base, agentRevision, readDelegation: runtime.readGraphDelegation, async stop(options) {
      try { return await runtime.stop(options); }
      finally {
        await provider.close();
        assert.equal(openings, 0, 'Remote-only graph unexpectedly reached a local model');
      }
    } };
  } catch (error) {
    const [stopped] = await Promise.allSettled([holder.handle?.stop()]);
    const [closed] = await Promise.allSettled([provider.close()]);
    if ([stopped, closed].some(row => row.status === 'rejected' || row.value?.length)) {
      throw new Error('Owned graph source setup could not settle', { cause: error });
    }
    throw error;
  }
}

export async function runOwnedUndispatchedGraphAccounting(parameters) {
  const { workspaceId, signal } = parameters;
  const target = { agentId: 'fixture-budget-child', targetInstanceId: `peer-${randomUUID()}` };
  const bounded = AbortSignal.any([signal, AbortSignal.timeout(180_000)]);
  const peer = await startGraphUndispatchedPeer({ target, signal: bounded });
  const holder = {};
  let source;
  try {
    source = await startOwnedRemoteGraphSource({ ...parameters, target, holder, endpoint: peer.endpoint, label: 'undispatched',
      budgets: { max_tokens_per_turn: undispatchedTokenCeiling } });
    const capture = await observeOwnedUndispatchedRemote({ baseUrl: source.baseUrl, workspaceId, sessionId: randomUUID(),
      input: `B4 observe an unused remote grant ${randomUUID()}`, target, peer, readDelegation: source.readDelegation, signal: bounded });
    return bindUndispatchedGraphAccounting(capture);
  } finally {
    const [sourceStop] = await Promise.allSettled([source?.stop()]);
    const [peerStop] = await Promise.allSettled([peer.close()]);
    assert.ok([sourceStop, peerStop].every(result => result.status === 'fulfilled' && !result.value?.length),
      'The undispatched graph accounting resources did not settle');
  }
}

/** Each remote arm uses its own source runtime, peer, and durable store. */
export async function runOwnedRemoteGraphCancellation({ selection, candidatePath, identityPath, workspaceId,
  disposition, surrealArtifact, graphDocker, signal }) {
  assert.equal(process.platform, selection.venue === 'macos' ? 'darwin' : 'linux', 'Graph cancellation is on the wrong native host');
  assert.equal(process.arch, 'x64', 'Graph cancellation is on the wrong native architecture');
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  if (selection.venue === 'linux') {
    assert.ok(surrealArtifact, 'The Linux graph venue lacks its pinned same-namespace Surreal executable');
    await checkArtifact(surrealArtifact.path, surrealArtifact.sha256, signal);
  } else {
    assert.ok(graphDocker, 'The Mac cancellation handoff lacks its qualified local database daemon');
  }
  const target = { agentId: 'fixture-cancel-child', targetInstanceId: `peer-${randomUUID()}` };
  const holder = {};
  return runRemoteGraphCancellationCase({
    selection: { ...selection, workspaceId, sessionId: randomUUID(), graphNodeId: target.agentId, target, observationTimeoutMs: 180_000 },
    disposition,
    signal,
    readDelegation: observation => holder.handle.readGraphDelegation(observation),
    startOwnedSource: ({ endpoint }) => startOwnedRemoteGraphSource({ selection, candidatePath, identityPath, workspaceId,
      surrealArtifact, graphDocker, target, endpoint, label: disposition, holder, signal }),
  });
}

export async function serveOwnedGraphCancellation(parameters) {
  const { selection, signal, surrealArtifact } = parameters;
  if (selection.venue === 'linux') {
    assert.ok(surrealArtifact, 'The Linux cancellation handoff lacks a staged database executable');
    await checkArtifact(surrealArtifact.path, surrealArtifact.sha256, signal);
  }
  const scoped = { ...selection, scenarioId: 'GRAPH-05' };
  await serveGraphReplayVenue(scoped, async runSignal => {
    const owned = { ...parameters, selection: scoped, signal: runSignal };
    const local = await runOwnedLocalGraphCancellation(owned);
    const confirmed = await runOwnedRemoteGraphCancellation({ ...owned, disposition: 'confirmed' });
    const unresolved = await runOwnedRemoteGraphCancellation({ ...owned, disposition: 'unresolved' });
    assert.equal(new Set([local.runId, confirmed.runId, unresolved.runId]).size, 3, 'Graph cancellation reused a run across arms');
    compareRemoteGraph05({ confirmed, unresolved, mode: 'case' });
    return { venue: scoped.venue, databaseArtifactSha256: surrealArtifact?.sha256 ?? null, local, confirmed, unresolved };
  }, signal);
}

export async function serveOwnedGraphAccounting(parameters) {
  const { selection, signal, candidatePath, identityPath, surrealArtifact, graphDocker } = parameters;
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  if (selection.venue === 'linux') {
    assert.ok(surrealArtifact, 'The Linux graph accounting handoff lacks a staged database executable');
    await checkArtifact(surrealArtifact.path, surrealArtifact.sha256, signal);
  } else {
    assert.ok(graphDocker, 'The Mac graph accounting handoff lacks its qualified local database daemon');
  }
  const scoped = { ...selection, scenarioId: 'GRAPH-04' };
  await serveGraphReplayVenue(scoped, async runSignal => {
    const owned = { ...parameters, selection: scoped, signal: runSignal };
    const shared = await runOwnedLocalGraphAccounting({ ...owned, arm: 'shared' });
    const iteration = await runOwnedLocalGraphAccounting({ ...owned, arm: 'iteration' });
    const undispatched = await runOwnedUndispatchedGraphAccounting(owned);
    const ambiguous = await runOwnedRemoteGraphCancellation({ ...owned, disposition: 'unresolved' });
    const capture = { shared, iteration, undispatched };
    const sealed = await publishGraphAccountingWitness({ ...scoped, capture });
    return { venue: scoped.venue, ...sealed, databaseArtifactSha256: surrealArtifact?.sha256 ?? null, ambiguous };
  }, signal);
}

// GRAPH-06 owns this dedicated loopback instance and its disposable store.
async function enableOwnedGraphResumeGovernance(runtime, signal) {
  const base = runtime.runtime;
  assert.ok(base instanceof URL && base.protocol === 'http:' && base.hostname === '127.0.0.1'
    && base.port && base.pathname === '/' && !base.username && !base.password && !base.search && !base.hash,
  'Graph resume governance requires its direct private runtime');
  const key = 'governance.enabled';
  const setting = new URL(`/api/uar/settings/${key}`, base);
  const request = { signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: 'application/json' } };
  const current = await fetch(setting, request);
  assert.equal(current.status, 200, 'Graph resume governance setting was not readable');
  const previous = await current.json();
  assert.equal(previous.key, key, 'Graph resume governance read a different setting');
  assert.match(previous.revision ?? '', /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{9}Z$/, 'Graph resume governance has no settings revision');
  const updated = await fetch(setting, { ...request, method: 'PUT',
    headers: { ...request.headers, 'Content-Type': 'application/json' },
    body: JSON.stringify({ value: true, expected_revision: previous.revision }) });
  assert.equal(updated.status, 200, 'Graph resume governance update did not commit');
  const result = await updated.json();
  assert.deepEqual([result.status, result.key, result.namespace, result.setting?.key,
    result.setting?.saved, result.setting?.effective, result.setting?.application_status],
  ['updated', key, 'governance', key, true, true, 'effective'], 'Graph resume governance was not saved and applied');
  assert.match(result.setting?.revision ?? '', /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{9}Z$/, 'Graph resume governance update has no settings revision');
  assert.notEqual(result.setting.revision, previous.revision, 'Graph resume governance revision did not advance');

  const statusUrl = new URL('/api/uar/settings/governance/status', base);
  const readBoot = async operation => {
    const response = await fetch(statusUrl, request);
    await requireGraph06Response(response, 200, operation);
    const status = await response.json();
    assert.deepEqual([status.phase, status.effective_state, status.effective_enabled, status.jwt_required],
      ['on', 'on', true, false], 'Graph resume requires governance On in its existing local authority context');
    assert.match(status.boot_instance_id ?? '', /^[a-f0-9-]{36}$/, 'Graph resume governance has no boot identity');
    return status.boot_instance_id;
  };
  return { readBoot, boot: await readBoot('read-source-governance-status') };
}

const checkpointLogStages = new Set([
  'envelope_validation', 'host_save', 'store_initialization_query', 'store_initialization_statements',
  'save_query', 'save_readback', 'save_readback_identity', 'save_transaction', 'save_conflict_readback',
  'transaction_statement',
]);
const checkpointLogClasses = new Set([
  'resume_metadata_error', 'unsupported', 'protected_metadata_invalid', 'persistence_error', 'checkpoint_conflict',
  'executor_closed', 'predecessor_uncertain', 'admission_denied', 'execution_unavailable', 'storage_error',
  'table_not_found', 'record_not_found', 'namespace_not_found', 'database_not_found', 'query_not_executed',
  'query_cancelled', 'query_timed_out', 'transaction_conflict', 'query_parse_error', 'invalid_content',
  'invalid_parameter', 'serialization_error', 'deserialization_error',
]);

async function logGraph06CheckpointFailure(runtime, venue, toolServer) {
  let checkpoint = null;
  let replacementMcpReconnectFailed = null;
  if (runtime.uarLogs.length === 2) {
    try {
      const maximumBytes = 1024 * 1024;
      const stream = createReadStream(runtime.uarLogs[1], { encoding: 'utf8', end: maximumBytes - 1 });
      let log = '';
      for await (const part of stream) log += part;
      const failure = log.split('\n').some(line => {
        try {
          const { fields } = JSON.parse(line);
          return fields?.message === 'persisted MCP server could not reconnect' && fields.server === toolServer;
        } catch {
          return false;
        }
      });
      if (failure || stream.bytesRead < maximumBytes) replacementMcpReconnectFailed = failure;
    } catch {
      // A cleaned or partial boot log leaves the reconnect outcome unavailable.
    }
  }
  try {
    checkpoint = (await runtime.logEntries()).map(row => row?.fields)
      .filter(fields => checkpointLogStages.has(fields?.checkpoint_stage)).slice(-8).map(fields => ({
        stage: fields.checkpoint_stage,
        errorClass: checkpointLogClasses.has(fields.checkpoint_error_class) ? fields.checkpoint_error_class : null,
        statement: Number.isSafeInteger(fields.checkpoint_statement_index) ? fields.checkpoint_statement_index : null,
      }));
  } catch {
    // A missing log must not replace the owner response failure.
  }
  console.error(`GRAPH-06 checkpoint runtime diagnostics ${JSON.stringify({ venue, checkpoint, replacementMcpReconnectFailed })}`);
}

async function runOwnedGraphResume({ selection, candidatePath, identityPath, workspaceId, signal }) {
  const input = `B4 resume registered graph ${randomUUID()}`;
  const answer = `The owned effect completed ${randomUUID()}.`;
  const marker = `resume-${randomUUID()}`;
  const callId = `call-${randomUUID()}`;
  // The catalog-backed model supplies a finite reservation for the local,
  // scripted provider. Only the final report closes the source's turn limit.
  const destination = { provider: 'openai', model: 'gpt-4o-mini', contextWindow: 128000 };
  const expectedUsage = [
    { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 },
    { prompt_tokens: 3, completion_tokens: 1, total_tokens: 4 },
    { prompt_tokens: 128000, completion_tokens: 16384, total_tokens: 144384 },
  ];
  const limit = expectedUsage.reduce((sum, row) => sum + row.total_tokens, 0);
  const openings = [];
  const providerReceipts = [];
  const peer = await startGraphReplayToolPeer({ venue: selection.venue, attemptId: selection.attemptId, marker, callId });
  const holder = {};
  let provider;
  let observed;
  let resumeDenial;
  let modelRequests = 0;
  let lastModelChecks;
  try {
    provider = await startProviderPeer(({ messages, model, tools = [] }) => {
      modelRequests += 1;
      const request = JSON.stringify(messages.filter(message => message.role === 'user'));
      const index = openings.length;
      lastModelChecks = { index, expectedModel: model === destination.model, hasOriginalInput: request.includes(input) };
      assert.ok(index < 3 && lastModelChecks.expectedModel && lastModelChecks.hasOriginalInput,
        'Unexpected model work in the graph resume fixture');
      const receiptId = randomUUID();
      openings.push(receiptId);
      const usage = expectedUsage[index];
      if (index === 0) {
        lastModelChecks.routesOriginalInput = request.includes('Routing data (JSON)');
        assert.ok(lastModelChecks.routesOriginalInput, 'Original graph did not classify the owned input');
        return { text: 'general-purpose', receiptId, usage };
      }
      if (index === 1) {
        lastModelChecks.advertisesTool = tools.some(tool => (tool.function?.name ?? tool.name) === peer.qualifiedTool);
        assert.ok(lastModelChecks.advertisesTool, 'Original graph child did not see the owned tool');
        return { calls: [{ id: callId, name: peer.qualifiedTool, args: { marker } }], receiptId, usage };
      }
      const results = messages.filter(message => message.role === 'tool');
      lastModelChecks.hasToolResult = results.length === 1 && results[0].tool_call_id === callId
        && JSON.stringify(results[0].content).includes(`Observed ${marker}`);
      assert.ok(lastModelChecks.hasToolResult, 'Original child did not observe its completed effect');
      return { text: answer, receiptId, usage };
    }, { modelId: destination.model, onResponseWritten: receipt => providerReceipts.push(receipt) });
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', label: graphResumeRuntimeLabel(selection.venue, workspaceId), uarBinary: candidatePath, identityProxyBinary: identityPath,
      embeddedSurreal: true, signal, toolPolicy: graphDenialPolicySource('graph-owner', peer.qualifiedTool),
      config: { ...ownedProviderConfig(provider.baseUrl, destination), server: { mcp_shared_transports_enabled: true } },
    });
    const governance = await enableOwnedGraphResumeGovernance(runtime, signal);
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal, destination);
    await registerToolPeer(runtime.base, workspaceId, peer, signal);
    await installGraphToolFixture(runtime, workspaceId, peer, signal, {
      budgets: { max_tokens_per_turn: limit }, contextStrategy: { type: 'auto' }, destination,
    });
    const scope = { baseUrl: runtime.base, workspaceId, observationTimeoutMs: 180_000, signal };
    const sessionId = randomUUID();
    const source = await observeOwnedGraphAccounting({ ...scope, sessionId, input, expectedCalls: [{ marker, callId }],
      toolName: peer.qualifiedTool, observeTerminal: () => openings.length });
    const capturePeer = (observeUnexpectedCount = false) => peer.readEffects({ venue: selection.venue,
      attemptId: selection.attemptId, runId: source.runId, events: source.snapshot.events, signal, observeUnexpectedCount });
    let beforePeer;
    try {
      beforePeer = await capturePeer();
    } catch (error) {
      if (error.code !== 'ERR_ASSERTION' || !Number.isSafeInteger(error.actual) || error.expected !== 1
        || !error.message.startsWith('Unexpected count of actual graph tool effects')) throw error;
      const terminal = snapshot => {
        const entry = snapshot.events.findLast(row => ['agui.done', 'agui.error', 'agui.cancelled'].includes(row.eventName));
        const code = entry?.data?.code;
        return { event: entry?.eventName ?? null, code: typeof code === 'string' && /^[a-z0-9_]{1,64}$/.test(code) ? code : null };
      };
      const failure = {
        venue: selection.venue, effects: error.actual, modelRequests,
        modelReplies: providerReceipts.length, lastModelChecks, providerErrors: provider.errors.map(row => row.stage),
        rootTerminal: terminal(source.snapshot), childTerminal: terminal(source.childSnapshot),
      };
      console.error(`GRAPH-06 original graph tool effects: ${JSON.stringify(failure)}`);
      throw error;
    }
    const sourceScope = { ...scope, runId: source.runId, childRunId: source.childRunId };
    const before = await readOwnedGraphCheckpoint(sourceScope, 'before-restart');
    const matches = JSON.parse(before.checkpoints).checkpoints?.filter(row => row.node_id === 'selected-agent' && row.iteration === 2);
    assert.equal(matches?.length, 1, 'Original graph did not preserve its exact post-effect checkpoint');
    const checkpointId = matches[0].id;
    let sourceActivatedSkillCount = null;
    const sourceRules = await readOwnedGraphRunRules(scope, source.runId, 'source-before-restart', count => { sourceActivatedSkillCount = count; });
    assert.ok(source.snapshot.events.at(-1)?.data?.code === 'budget_admission_failed'
      && !source.snapshot.events.some(row => row.data?.graph?.node_id === 'deliver-answer'),
    'Original graph did not stop after the effect and before delivery');
    await runtime.restartUar();
    assert.notEqual(await governance.readBoot('read-governance-status-after-restart'), governance.boot, 'Graph resume governance did not load on a new runtime boot');
    await assertOwnedModel(runtime.base, workspaceId, provider.baseUrl, signal, destination);
    const catalogRules = await editOwnedGraphResumeRule(scope);
    const reopened = await readOwnedGraphCheckpoint(sourceScope, 'after-restart');
    assert.deepEqual(provider.errors, []);
    const resumed = await resumeOwnedGraphCheckpoint({
      ...sourceScope, sessionId, checkpointId, reopenedCheckpoints: reopened.checkpoints, sourceActivatedSkillCount,
      sourceAdmissionEvidence: source.admissions,
    });
    const continuationRules = await readOwnedGraphRunRules(scope, resumed.runId, 'continuation');
    const after = await readOwnedGraphCheckpoint(sourceScope, 'after-resume');
    const retainedSourceHistory = await readOwnedGraphResumeSourceHistory(sourceScope);
    const afterPeer = await capturePeer(true);
    observed = { source, before, reopened, resumed, after, beforePeer, afterPeer, answer, callId,
      toolName: peer.qualifiedTool, checkpointId, limit, restart: runtime.lastUarRestart, providerReceipts,
      catalogRules, sourceRules, continuationRules, retainedSourceHistory };
  } catch (error) {
    if (error?.graph06OwnerResponse && holder.handle) await logGraph06CheckpointFailure(holder.handle, selection.venue, peer.serverName);
    resumeDenial = error?.graphResumeDenial;
    throw error;
  } finally {
    const [stopped] = await Promise.allSettled([holder.handle?.stop()]);
    const results = [stopped, ...await Promise.allSettled([provider?.close(), peer.close()])];
    const failed = results.find(row => row.status === 'rejected' || row.value?.length);
    if (resumeDenial) resumeDenial.cleanup = failed ? 'unsettled' : 'settled';
    else if (failed) throw new Error('The owned graph resume fixture did not settle', { cause: failed.reason });
  }
  assert.deepEqual(openings, providerReceipts.map(row => row.receiptId), 'Graph resume model exchanges did not settle');
  return { ...observed, modelRequests, providerErrors: provider.errors };
}

export async function serveOwnedGraphResume(parameters) {
  const { selection, signal, candidatePath, identityPath } = parameters;
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const scoped = { ...selection, scenarioId: 'GRAPH-06' };
  await serveGraphReplayVenue(scoped, async runSignal => {
    const capture = await runOwnedGraphResume({ ...parameters, selection: scoped, signal: runSignal });
    return publishGraphResumeWitness({ ...scoped, capture });
  }, signal);
}
