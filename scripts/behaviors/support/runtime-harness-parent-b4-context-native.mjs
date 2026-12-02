import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startProviderPeer } from './deferred-mcp-peers.mjs';
import { captureContextTokenArm, contextCountModels, contextCountTokenizerSha256 } from './runtime-harness-parent-b4-context-count.mjs';
import { checkArtifact, ownedProviderConfig } from './runtime-harness-parent-b4-graph-native-case.mjs';
import { publishContextCountWitness, serveGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const input = Array(16).fill('お誕生日おめでとう').join(' ');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const inputSha256 = sha(input);
const tokenTarget = 'universal_agent_runtime::uar::runtime::context::token_service';
const agentId = 'default-agent';

export async function installContextAgent(runtime, workspaceId, model, signal, { provider = 'openai', graph = false, terminal = false } = {}) {
  assert.ok(!(graph && terminal), 'A context fixture cannot combine graph and terminal effects');
  const target = graph ? 'orchestrator-agent' : agentId;
  const tools = graph ? ['spawn_agent', 'wait_agents'] : terminal ? ['terminal_exec'] : [];
  const url = new URL(`/api/agents/${target}`, runtime.base);
  const headers = { Accept: 'application/json', 'x-uar-workspace-id': workspaceId };
  const initial = await fetch(url, { headers, redirect: 'error', credentials: 'omit', signal });
  assert.equal(initial.status, 200, 'Context fixture agent is unavailable');
  const artifact = await initial.json();
  const revision = artifact.extensions?.['uar.catalog']?.revision;
  assert.ok(artifact.id === target && /^sha256:[a-f0-9]{64}$/.test(revision), 'Context fixture agent revision is missing');
  artifact.prompt = { system: 'Reply to the user in one short sentence.', instructions: [] };
  artifact.policy.provider = { default: { provider, model }, fallbacks: [] };
  artifact.policy.tools.allow = tools;
  artifact.policy.skills.prefer = [];
  artifact.memory.kb.enabled = false;
  artifact.extensions['uar.run_policy'] = { version: 1, memory_enabled: false, model: { provider_id: provider, model_id: model },
    tools: tools.length ? { mode: 'selected', ids: tools } : { mode: 'none' }, ...(terminal && { tool_approval: 'auto' }),
    skills: { mode: 'none' }, mcp_servers: { mode: 'none' },
    knowledge_bases: { mode: 'none' }, presentations: { mode: 'none' } };
  const updated = await fetch(url, { method: 'PUT', headers: { ...headers, 'If-Match': revision, 'Content-Type': 'application/json' },
    redirect: 'error', credentials: 'omit', signal, body: JSON.stringify(artifact) });
  assert.equal(updated.status, 200, 'Context fixture agent could not be bound');
  const readback = await updated.text();
  const saved = JSON.parse(readback);
  assert.equal(saved.id, target, 'Context fixture agent changed identity');
  assert.deepEqual(saved.policy.provider, artifact.policy.provider, 'Context fixture model policy changed');
  assert.deepEqual(saved.extensions?.['uar.run_policy']?.model, artifact.extensions['uar.run_policy'].model,
    'Context fixture effective model policy changed');
  if (graph) assert.deepEqual(saved.extensions?.['uar.run_policy']?.tools, artifact.extensions['uar.run_policy'].tools,
    'The graph fixture did not retain the exact router delegation scope');
  if (terminal) assert.deepEqual([saved.policy.tools.allow, saved.extensions?.['uar.run_policy']?.tools,
    saved.extensions?.['uar.run_policy']?.tool_approval], [tools, { mode: 'selected', ids: tools }, 'auto'],
  'The terminal fixture did not retain its single native tool scope');
  const agentRevision = saved.extensions?.['uar.catalog']?.revision;
  assert.match(agentRevision ?? '', /^sha256:[a-f0-9]{64}$/, 'Context fixture accepted agent revision is missing');
  return { agentReadbackSha256: sha(readback), agentRevision, agentId: target };
}

async function captureOwnedArm({ frozen, mode, candidatePath, identityPath, workspaceId, signal }) {
  const workSignal = AbortSignal.any([signal, AbortSignal.timeout(450_000)]);
  const model = contextCountModels[mode];
  const holder = {};
  const accepted = [];
  const completed = [];
  let provider;
  let capture;
  try {
    provider = await startProviderPeer((body, { rawBody }) => {
      assert.ok(body.model === model && typeof rawBody === 'string' && accepted.length === 0,
        'Context fixture received an unexpected provider request');
      const receiptId = randomUUID();
      accepted.push({ method: 'POST', path: '/v1/chat/completions', rawBody, receiptId });
      return { text: 'Happy birthday!', receiptId };
    }, { modelId: model, onResponseWritten: receipt => completed.push(receipt.receiptId) });
    const runtime = await startDedicatedRuntime({}, holder, { backend: 'surreal', embeddedSurreal: true,
      uarBinary: candidatePath, identityProxyBinary: identityPath, label: `b4-context-count-${frozen.venue}-${mode}`, signal: workSignal,
      env: { RUST_LOG: `info,${tokenTarget}=debug` },
      config: { harness: { mode: 'typed' }, ...ownedProviderConfig(provider.baseUrl, { provider: 'openai', model, contextWindow: 8192 }) },
    });
    const runtimeConfigSha256 = sha(await readFile(runtime.configPath, { signal: workSignal }));
    const agentEvidence = await installContextAgent(runtime, workspaceId, model, workSignal);
    capture = await captureContextTokenArm({ frozen, mode, baseUrl: runtime.base, providerBaseUrl: provider.baseUrl,
      workspaceId, sessionId: randomUUID(), agentId, input, signal: workSignal,
      async readTokenCursor() { return (await runtime.logEntries()).length; },
      async readTokenServiceLog(cursor) {
        return (await runtime.logEntries()).slice(cursor).filter(row => row.target === tokenTarget);
      },
      async readProviderCalls(runId) {
        assert.deepEqual(completed, accepted.map(row => row.receiptId), 'Context fixture provider has an unfinished response');
        return accepted.map(({ receiptId: _, ...row }) => ({ ...row, runId }));
      },
    });
    assert.equal(sha(await readFile(runtime.configPath, { signal: workSignal })), runtimeConfigSha256,
      'Context fixture configuration changed during the owner turn');
    Object.assign(capture, { runtimeConfigSha256, ...agentEvidence });
  } finally {
    const [runtimeStop] = await Promise.allSettled([holder.handle?.stop()]);
    const [peerStop] = await Promise.allSettled([provider?.close()]);
    const unresolved = [runtimeStop, peerStop].find(row => row.status === 'rejected' || row.value?.length);
    if (unresolved) throw new Error('Context count native fixture did not settle', { cause: unresolved.reason });
  }
  assert.deepEqual(provider.errors, [], 'Context fixture peer observed an unexpected or malformed request');
  assert.equal(accepted.length, 1, 'Context fixture did not receive precisely one request');
  return capture;
}

export async function serveOwnedContextCount({ selection, candidatePath, identityPath, workspaceId, signal }) {
  await checkArtifact(candidatePath, selection.candidateArtifactSha256, signal);
  await checkArtifact(identityPath, selection.identityArtifactSha256, signal);
  const scoped = { ...selection, scenarioId: 'CTX-HIST-01' };
  await serveGraphReplayVenue(scoped, async signal => {
    const frozen = { ...scoped, inputSha256, tokenizerSha256: contextCountTokenizerSha256 };
    const owned = { frozen, candidatePath, identityPath, workspaceId, signal };
    const mapped = await captureOwnedArm({ ...owned, mode: 'mapped' });
    const unknown = await captureOwnedArm({ ...owned, mode: 'unknown' });
    return publishContextCountWitness({ frozen, mapped, unknown });
  }, signal);
}
