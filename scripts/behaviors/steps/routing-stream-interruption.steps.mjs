import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { rm } from 'node:fs/promises';
import { Then } from '@cucumber/cucumber';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { parentB4Inputs } from '../support/runtime-harness-parent-b4-admission.mjs';
import { bindingKey, evidenceInputs, evidenceMediaType } from '../support/runtime-harness-parent-b4-bindings.mjs';
import { readGraphVenueBuilds } from '../support/runtime-harness-parent-b4-graph-builds.mjs';
import { streamSha256 } from '../support/runtime-harness-parent-b4-stream-observer.mjs';
import { startParentB4StreamPeers } from '../support/runtime-harness-parent-b4-stream-peer.mjs';

const inputPaths = [
  'scripts/behaviors/steps/routing-stream-interruption.steps.mjs',
  'scripts/acceptance/fixtures/dedicated-runtime.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-stream-observer.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-stream-peer.mjs',
];
const primary = { peerId: 'routing-stream-a', model: 'stream-a' };
const fallback = { peerId: 'routing-stream-b', model: 'stream-b' };
const route = ({ peerId, model }) => ({ provider: peerId, model });
const destination = ({ peerId, model }) => `${peerId}/${model}`;
const attempts = 2;
const ownerTimeoutMs = 75_000;
const providerIdleTimeoutMs = 90_000;

function admittedStream(caseId, mode) {
  assert.ok(['R-12', 'ROUTE-HIST-07'].includes(caseId) && ['case', 'control'].includes(mode), 'Unexpected routing stream variant');
  const commandId = `b4-${mode}-routing`;
  assert.equal(process.env.UAR_B4_SELECTION_ID, commandId);
  const source = parentB4Inputs(process.cwd());
  const { approved } = source.readPlan();
  const { event, freeze, fixture, verifyInput } = source.admit(approved);
  const command = freeze.packet.find(row => row.id === commandId);
  assert.ok(command?.scenarioIds.includes(caseId), 'Stream scenario is outside the admitted routing command');
  const binding = `${caseId}/${mode}/semantic-cut`;
  const variants = fixture.commands[commandId].variants.filter(variant => bindingKey(variant) === binding);
  assert.equal(variants.length, 1, 'The admitted fixture needs one exact stream variant');
  for (const path of inputPaths) verifyInput(path);
  const inputs = evidenceInputs(variants[0], fixture, freeze.packet, verifyInput, source.readBound);
  assert.deepEqual(Object.keys(inputs), ['macos']);
  const [build] = readGraphVenueBuilds({ inputs, fixture, commands: freeze.packet, read: source.readBound, venue: 'macos' });
  return { source, build, envelope: { commandId, attempt: fixture.attempt, contractDigest: event.contractDigest,
    candidateSourceSha256: freeze.workspaceProductDiffSha256, binding, inputSha256: { macos: inputs.macos.sha256 } } };
}

async function exactExecutable(source, artifact, signal) {
  const file = source.ownedPath(artifact.path);
  const digest = createHash('sha256');
  for await (const chunk of createReadStream(file, { signal })) digest.update(chunk);
  assert.equal(digest.digest('hex'), artifact.sha256, 'The executable differs from the settled Mac build');
  return file;
}

async function ownerJson(runtime, workspaceId, signal, path, body, status = 200) {
  const response = await fetch(new URL(path, runtime.base), {
    method: body === undefined ? 'GET' : 'POST', redirect: 'error', credentials: 'omit', signal,
    headers: { Accept: 'application/json', 'Content-Type': 'application/json', 'x-uar-workspace-id': workspaceId },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const value = await response.json();
  assert.equal(response.status, status, `${path} returned ${response.status} (${value.code ?? 'no error code'})`);
  return value;
}

async function registerPolicy(request) {
  const identities = [primary, fallback];
  for (const { peerId, model } of identities) {
    const verified = await request(`/api/uar/providers/${peerId}/test`, { model, output_token_cap: 128 });
    assert.deepEqual([verified.ok, verified.provider_id, verified.model_id], [true, peerId, model]);
  }
  const { data } = await request('/v1/models');
  const verified = identities.map(identity => {
    const row = data.find(entry => entry.id === destination(identity));
    assert.ok(row?.uar?.available === true && row.uar.verified_at, `${destination(identity)} is not verified and available`);
    return row.id;
  });

  const agent = await request('/api/agents/default-agent');
  const agentId = `routing-stream-${randomUUID()}`;
  const providerPolicy = { default: route(primary), fallbacks: [route(fallback)] };
  const runPolicy = { version: 1, memory_enabled: false, skills: { mode: 'none' }, tools: { mode: 'none' },
    mcp_servers: { mode: 'none' }, knowledge_bases: { mode: 'none' }, presentations: { mode: 'none' } };
  agent.id = agentId;
  agent.version = '1.0.0';
  agent.metadata = { ...agent.metadata, title: 'Disposable stream routing fixture', tags: ['disposable', 'verification'] };
  agent.runtime.entry = 'default';
  agent.prompt = { system: 'Answer the current user request without calling tools.', instructions: [] };
  agent.policy.provider = providerPolicy;
  agent.policy.tools.allow = ['routing-stream-no-host-tools'];
  agent.memory.kb.enabled = false;
  agent.extensions = { ...agent.extensions, budgets: null, 'uar.run_policy': runPolicy };
  await request('/api/agents', agent, 201);
  const registered = await request(`/api/agents/${agentId}`);
  assert.equal(registered.id, agentId);
  assert.deepEqual(registered.policy.provider, providerPolicy);
  assert.deepEqual(registered.policy.tools.allow, agent.policy.tools.allow);
  assert.deepEqual(registered.extensions['uar.run_policy'], runPolicy);
  return { agentId, providerPolicy, runPolicy, verified };
}

function ownConfig(peers) {
  return {
    llm: { model: destination(primary), base_url: peers.primary.baseUrl, protocol: 'chat', max_retries: attempts - 1,
      timeout_secs: 105 },
    providers: [peers.primary, peers.fallback].map(({ peerId, model, baseUrl }) => ({ id: peerId, base_url: baseUrl,
      protocol: 'chat', enabled: true, default_model: model, models: [{ id: model, context_window: 32768 }] })),
    failover: { enabled: true, fallback_models: [{ model: destination(fallback), base_url: peers.fallback.baseUrl }] },
    resilience: { retries_enabled: true, retry_max_attempts: attempts, retryable_transport_errors: true,
      stream_idle_timeout_ms: providerIdleTimeoutMs },
  };
}

async function closeOwned(holder, peers) {
  const runtime = holder.handle;
  const settled = await Promise.allSettled([runtime?.stop(), peers.close()]);
  assert.ok(settled.every(result => result.status === 'fulfilled' && !result.value?.length), 'Owned runtime or provider peer failed to settle');
  if (runtime) await rm(runtime.root, { recursive: true, force: true });
}

Then('the owned stream settles {string} in the {string} arm', { timeout: 425_000 }, async function (caseId, arm) {
  const signal = AbortSignal.timeout(370_000);
  const { source, build, envelope } = admittedStream(caseId, arm);
  const artifactSignal = AbortSignal.any([signal, AbortSignal.timeout(30_000)]);
  const [uarBinary, identityProxyBinary] = await Promise.all([build.candidateArtifact, build.identityArtifact]
    .map(artifact => exactExecutable(source, artifact, artifactSignal)));
  const holder = {};
  const peers = await startParentB4StreamPeers({ primary, fallback });
  let observations;
  try {
    const config = ownConfig(peers);
    const runtime = await startDedicatedRuntime({}, holder, {
      backend: 'surreal', embeddedSurreal: true, privateHome: true, label: 'b4-routing-stream',
      signal: AbortSignal.any([signal, AbortSignal.timeout(115_000)]), uarBinary, identityProxyBinary, config,
    });
    const workspaceId = `routing-stream-${randomUUID()}`;
    const policy = await registerPolicy((path, body, status) => ownerJson(runtime, workspaceId,
      AbortSignal.any([signal, AbortSignal.timeout(30_000)]), path, body, status));
    const exact = caseId === 'R-12';
    const postcommit = arm === 'case';
    const correlationId = randomUUID();
    const sessionId = randomUUID();
    const barrierId = randomUUID();
    const explicitModel = exact ? destination(primary) : undefined;
    const input = `Reply with a short answer to the invocation ${correlationId}.`;
    const requestBytes = JSON.stringify({ agent_id: policy.agentId, session_id: sessionId, input, model: explicitModel });
    const wire = Object.fromEntries(Object.entries({ primary, fallback }).map(([side, identity]) => [side,
      { userTextSha256: streamSha256(input), toolsSha256: streamSha256('[]'), destinationModel: destination(identity) }]));
    const observation = await peers.observe({ scenarioId: caseId, mode: postcommit ? 'postcommit' : 'precommit',
      baseUrl: runtime.base, workspaceId, sessionId, correlationId, barrierId, requestBytes,
      originalRequestSha256: streamSha256(requestBytes), explicitModel, signal,
      partialText: `Partial answer for ${correlationId}.`, completionText: `Finished answer for ${correlationId}.`,
      wire, primaryCuts: postcommit ? 0 : exact ? 1 : attempts,
      observationTimeoutMs: ownerTimeoutMs, providerIdleTimeoutMs });
    const journals = await peers.seal();
    assert.deepEqual(observation.toolEvents, [], 'The no-tools route emitted an unexpected effect event');
    observations = { caseId, arm, buildSha256: build.sha256, workspaceId, barrierId, explicitModel,
      configuration: { primaryRoute: config.llm.model, fallbackRoute: config.failover.fallback_models[0].model,
        llmMaxRetries: config.llm.max_retries, llmTimeoutSecs: config.llm.timeout_secs, resilience: config.resilience },
      policy, wire, ...observation, journals };
  } finally {
    await closeOwned(holder, peers);
  }
  await this.attach(JSON.stringify({ ...envelope, observations: { ...observations, cleanupSettled: true } }), evidenceMediaType);
});
