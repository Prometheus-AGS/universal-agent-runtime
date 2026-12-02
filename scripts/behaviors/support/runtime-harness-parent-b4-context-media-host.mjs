import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { lstat, realpath, writeFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';

const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const sha256 = /^[a-f0-9]{64}$/;
const agentRevisionPattern = /^sha256:[a-f0-9]{64}$/;
const label = /^[A-Za-z0-9_-]{1,64}$/;
const routeIdentity = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;
const countingRevision = 'synthetic-image-envelope-v1';
export const contextMediaRetryPolicy = Object.freeze({
  transportConfigMaxRetries: 1,
  retriesEnabled: true,
  retryMaxAttempts: 2,
});

async function readContextMediaRetry({ runtime, workspaceId, agentId, signal }) {
  const settings = {
    'llm.max_retries': contextMediaRetryPolicy.transportConfigMaxRetries,
    'resilience.retries_enabled': contextMediaRetryPolicy.retriesEnabled,
    'resilience.retry_max_attempts': contextMediaRetryPolicy.retryMaxAttempts,
  };
  async function readSetting(key, allowAbsent = false) {
    const response = await fetch(new URL(`/api/uar/settings/${encodeURIComponent(key)}`, runtime.base), {
      signal, cache: 'no-store', redirect: 'error', credentials: 'omit',
      headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId },
    });
    if (allowAbsent && response.status === 404) {
      await response.body?.cancel();
      return null;
    }
    if (response.status !== 200) {
      await response.body?.cancel();
      assert.fail(`The owned runtime did not expose effective retry setting ${key}`);
    }
    const setting = await response.json();
    assert.ok(setting.key === key && typeof setting.revision === 'string' && setting.revision.length > 0
      && setting.application_status === 'effective', 'A saved or unidentified retry setting does not establish the effective policy');
    return setting;
  }
  const values = await Promise.all(Object.entries(settings).map(async ([key, value]) => {
    const { effective, revision } = await readSetting(key);
    assert.equal(effective, value, `The owned runtime did not enable the expected retry setting ${key}`);
    return [key, { effective, revision }];
  }));
  const overrideKeys = [`agent_config.${agentId}`, ...(agentId === 'default-agent' ? ['agent_config.orchestrated'] : [])];
  const inheritedAgentSettings = await Promise.all(overrideKeys.map(async key => {
    const result = await readSetting(key, true);
    for (const policy of [result?.saved, result?.effective]) {
      assert.ok(policy?.resilience === undefined || policy.resilience?.mode === 'inherit',
        'An agent override prevents proving the configured retry allowance');
    }
    return { key, revision: result?.revision ?? null };
  }));
  return { settings: Object.fromEntries(values), inheritedAgentSettings, allowedAttempts: 2 };
}

/** Install the finite limits, roster strategy and qualified fallback after saving the image. */
export async function bindFiniteContextMediaAgent({ runtime, seed, runTokenLimit, sessionTokenLimit, contextStrategy,
  fallbackSeed, graphAgent, checkpointTool, signal }) {
  assert.ok(label.test(seed?.workspaceId) && label.test(seed?.agentId)
    && agentRevisionPattern.test(seed?.agentRevision) && routeIdentity.test(seed?.destination)
    && Number.isSafeInteger(runTokenLimit) && runTokenLimit > 0
    && (sessionTokenLimit === null || (Number.isSafeInteger(sessionTokenLimit) && sessionTokenLimit >= runTokenLimit)),
  'The finite media agent needs its observed seed revision and limits');
  if (graphAgent) assert.ok(seed.agentId === 'default-agent' && graphAgent.agentId === 'orchestrator-agent'
    && agentRevisionPattern.test(graphAgent.agentRevision) && fallbackSeed === undefined,
  'The graph fixture requires its separate registered agent on the same owner history');
  const agentId = graphAgent?.agentId ?? seed.agentId;
  const beforeRevision = graphAgent?.agentRevision ?? seed.agentRevision;
  const url = new URL(`/api/agents/${agentId}`, runtime.base);
  assert.ok(url.protocol === 'http:' && url.hostname === '127.0.0.1' && url.port && !url.username && !url.password,
    'The media agent transition escaped the owned identity proxy');
  const headers = { Accept: 'application/json', 'x-uar-workspace-id': seed.workspaceId };
  async function agentRead(options) {
    const response = await fetch(url, { signal, cache: 'no-store', redirect: 'error', credentials: 'omit', headers, ...options });
    if (response.status !== 200) {
      await response.body?.cancel();
      assert.fail('Could not read or conditionally update the exact owned media agent');
    }
    const raw = await response.text();
    return { raw, agent: JSON.parse(raw) };
  }
  const { agent: original } = await agentRead();
  const [provider, model] = seed.destination.split('/');
  const revisionOf = agent => agent.extensions?.['uar.catalog']?.revision;
  assert.deepEqual([original.id, revisionOf(original), original.policy?.provider],
    [agentId, beforeRevision, { default: { provider, model }, fallbacks: [] }],
    'The media seed revision or root connection changed before finite policy installation');
  const originalBudgets = original.extensions.budgets ?? {};
  assert.deepEqual(originalBudgets, {}, 'The media seed did not start with a nonfinancial agent policy');
  const budgets = { max_tokens_per_turn: runTokenLimit,
    ...(sessionTokenLimit === null ? {} : { max_tokens_per_session: sessionTokenLimit }) };
  const updated = structuredClone(original);
  updated.extensions.budgets = budgets;
  if (checkpointTool !== undefined) {
    assert.ok(checkpointTool === 'b4media__lookup' && !fallbackSeed && !graphAgent && seed.agentId === 'default-agent',
      'The checkpoint source must use its sole owned native ToolLoop tool');
    updated.policy.tools.allow = [checkpointTool];
    Object.assign(updated.extensions['uar.run_policy'], {
      tools: { mode: 'selected', ids: [checkpointTool] }, mcp_servers: { mode: 'selected', ids: ['b4media'] }, tool_approval: 'auto',
    });
  }
  if (fallbackSeed !== undefined) {
    assert.ok(routeIdentity.test(fallbackSeed.destination) && fallbackSeed.destination.split('/')[0] !== provider
      && fallbackSeed.workspaceId === seed.workspaceId && fallbackSeed.agentId === seed.agentId
      && fallbackSeed.ownerEndpointSha256 === seed.ownerEndpointSha256 && fallbackSeed.sessionId !== seed.sessionId
      && fallbackSeed.peerId !== seed.peerId && fallbackSeed.endpointFingerprint !== seed.endpointFingerprint
      && fallbackSeed.connectionFingerprint !== seed.connectionFingerprint,
    'The fallback must be separately qualified on the same owned native fixture');
    const [fallbackProvider, fallbackModel] = fallbackSeed.destination.split('/');
    updated.policy.provider.fallbacks = [{ provider: fallbackProvider, model: fallbackModel }];
  }
  if (contextStrategy !== undefined) {
    assert.ok(original.extensions['uar.run_policy']?.version === 1
      && original.extensions['uar.run_policy'].context_strategy === undefined,
    'The media seed already has an explicit context strategy');
    updated.extensions['uar.run_policy'].context_strategy = structuredClone(contextStrategy);
  }
  const accepted = await agentRead({ method: 'PUT', headers: { ...headers, 'Content-Type': 'application/json',
    'If-Match': beforeRevision }, body: JSON.stringify(updated) });
  const observed = await agentRead();
  const afterRevision = revisionOf(observed.agent);
  assert.ok(agentRevisionPattern.test(afterRevision) && afterRevision !== beforeRevision
    && revisionOf(accepted.agent) === afterRevision, 'The finite agent revision was not durably observed');
  const comparable = agent => {
    const copy = structuredClone(agent);
    delete copy.extensions['uar.catalog'];
    return copy;
  };
  assert.deepEqual(comparable(observed.agent), comparable(updated), 'The stored media agent differs from its exact conditional update');
  return { agentId, beforeRevision, afterRevision, destination: seed.destination,
    workspaceId: seed.workspaceId, runTokenLimit, sessionTokenLimit, readbackSha256: digest(observed.raw),
    ...(graphAgent && { seedAgentId: seed.agentId, seedAgentRevision: seed.agentRevision }),
    ...(fallbackSeed !== undefined && { fallbackDestination: fallbackSeed.destination }),
    ...(checkpointTool !== undefined && { checkpointTool }),
    ...(contextStrategy !== undefined && { contextStrategy: observed.agent.extensions['uar.run_policy'].context_strategy }) };
}

/** Bind both startup manifests to the route observed on the owned seed.
 * The host is the only writer of these immutable fixture files. */
export async function stageContextMediaProofPair({
  directory, peer, seed, agentId, agentRevision, providerId, wireModel, pricingModel,
  agentTransition, contextTokens, outputLimit, runTokenLimit, sessionTokenLimit, refusalOnly = false, fallback, graphSource, signal,
}) {
  signal.throwIfAborted();
  assert.ok(isAbsolute(directory) && await realpath(directory) === directory,
    'Context media manifest directory must be canonical');
  const folder = await lstat(directory);
  assert.ok(folder.isDirectory() && folder.uid === process.getuid() && (folder.mode & 0o077) === 0,
    'Context media manifest directory must be private and owned');
  assert.ok(label.test(agentId) && agentRevisionPattern.test(agentRevision)
    && label.test(providerId) && label.test(wireModel) && routeIdentity.test(pricingModel)
    && label.test(peer?.id) && sha256.test(seed?.connectionFingerprint)
    && seed?.destination === `${providerId}/${wireModel}` && seed?.peerId === peer.id,
  'Context media exact preparation lacks an observed owned connection');
  assert.ok(agentTransition?.agentId === agentId
    && agentTransition.afterRevision === agentRevision && agentTransition.destination === seed.destination
    && agentTransition.workspaceId === seed.workspaceId && agentTransition.runTokenLimit === runTokenLimit
    && agentTransition.sessionTokenLimit === sessionTokenLimit && sha256.test(agentTransition.readbackSha256),
  'The finite agent did not descend from the exact nonfinancial seed revision');
  if (graphSource) {
    assert.ok(refusalOnly && !fallback && agentId === 'orchestrator-agent' && agentTransition.seedAgentId === 'default-agent'
      && agentTransition.seedAgentId === seed.agentId && agentTransition.seedAgentRevision === seed.agentRevision
      && graphSource.sessionId === seed.sessionId && typeof graphSource.ownerId === 'string' && graphSource.ownerId.length > 0
      && Number.isSafeInteger(graphSource.prefixLength) && graphSource.prefixLength > 0 && sha256.test(graphSource.prefixSha256),
    'The graph history startup is outside the exact original owned session and finite agent');
  } else {
    assert.ok(seed.agentId === agentId && agentTransition.beforeRevision === seed.agentRevision,
      'The finite media policy is not bound to its original agent');
  }
  assert.ok([contextTokens, outputLimit, runTokenLimit].every(value => Number.isSafeInteger(value) && value > 0)
    && contextTokens > outputLimit && runTokenLimit > outputLimit && outputLimit <= 65536
    && (sessionTokenLimit === null || Number.isSafeInteger(sessionTokenLimit) && sessionTokenLimit >= runTokenLimit),
  'Context media exact preparation lacks compatible finite limits');
  const url = new URL(peer.wireBaseUrl);
  assert.ok(url.protocol === 'http:' && url.hostname === '127.0.0.1' && url.port
    && url.pathname === '/v1' && !url.username && !url.password && !url.search && !url.hash,
  'Context media exact preparation escaped the pinned IPv4 loopback Chat Completions peer');
  const endpoint = url.href;
  assert.equal(digest(endpoint), seed.endpointFingerprint, 'The seed came from a different peer endpoint');
  const expected = {
    destination: seed.destination, wireModel, pricingModel, connectionFingerprint: seed.connectionFingerprint,
    endpointFingerprint: seed.endpointFingerprint, profileId: 'ctx-bounded-media', profileRevision: 'ctx-bounded-media-v1',
    modelRevision: 'ctx-owned-peer-model-v1', endpointKind: 'ctx-owned-chat-completions',
    settingsRevision: 'ctx-chat-settings-v1', wireContractId: 'openai-compatible-chat-v1',
    outputLimit, runTokenLimit, sessionTokenLimit, peerId: peer.id,
    ...(agentTransition.contextStrategy !== undefined && { contextStrategy: agentTransition.contextStrategy }),
    ...(agentTransition.checkpointTool !== undefined && { checkpointTool: agentTransition.checkpointTool }),
  };
  const preparation = {
    destination: { model: expected.destination, endpoint, connection_fingerprint: expected.connectionFingerprint },
    endpoint_kind: expected.endpointKind, model_revision: expected.modelRevision, wire_model: wireModel,
    profile_id: expected.profileId, profile_revision: expected.profileRevision, settings_revision: expected.settingsRevision,
    allowed_request_fields: ['model', 'messages', 'stream', 'stream_options', 'max_completion_tokens'],
    template: {
      id: 'ctx-preserved-dialogue', revision: 'ctx-preserved-dialogue-v1', layout: 'plain', required_slots: [],
      supported_roles: ['system', 'user', 'assistant', 'tool'], wire_contract_id: expected.wireContractId,
      selector: { scope: 'exact', provider_id: providerId, model_id: wireModel,
        endpoint_kind: expected.endpointKind, model_revision: expected.modelRevision },
    },
    context_tokens: contextTokens, output_tokens: outputLimit, additional_reasoning_tokens: 0,
    count_uncertainty_tokens: 0, output_ceiling: 'max_completion_tokens',
  };
  if (expected.checkpointTool) {
    assert.ok(expected.checkpointTool === 'b4media__lookup' && !refusalOnly && !fallback && !graphSource,
      'Bounded checkpoint preparation is outside its owned tool pair');
    preparation.allowed_request_fields.push('tools', 'tool_choice', 'parallel_tool_calls');
  }
  const refusalRows = [preparation];
  if (fallback !== undefined) {
    const { seed: captured, peer: alternate } = fallback;
    const [provider, model] = captured.destination.split('/');
    const url = new URL(alternate.wireBaseUrl);
    assert.ok(refusalOnly && agentTransition.fallbackDestination === captured.destination && model === wireModel
      && captured.peerId === alternate.id && sha256.test(captured.connectionFingerprint)
      && sha256.test(captured.providerVerificationSha256) && digest(url.href) === captured.endpointFingerprint
      && url.protocol === 'http:' && url.hostname === '127.0.0.1' && url.port && url.pathname === '/v1'
      && !url.username && !url.password && !url.search && !url.hash,
    'The fallback preparation is outside the exact alternate owned connection');
    expected.fallback = { destination: captured.destination, peerId: captured.peerId,
      endpointFingerprint: captured.endpointFingerprint, connectionFingerprint: captured.connectionFingerprint,
      providerVerificationSha256: captured.providerVerificationSha256 };
    expected.primaryVerificationSha256 = seed.providerVerificationSha256;
    refusalRows.push({ ...preparation, profile_id: 'ctx-fallback-media', profile_revision: 'ctx-fallback-media-v1',
      destination: { model: captured.destination, endpoint: url.href, connection_fingerprint: captured.connectionFingerprint },
      template: { ...preparation.template, selector: { ...preparation.template.selector, provider_id: provider } } });
  }
  const historyGrant = graphSource && { owner_id: graphSource.ownerId, session_id: graphSource.sessionId, occurrences: [] };
  if (historyGrant) {
    expected.graphGrant = {
      ownerSha256: digest(historyGrant.owner_id), sessionId: historyGrant.session_id, agentRevision,
      grantSha256: digest(JSON.stringify([agentId, agentRevision, historyGrant])), prefixLength: graphSource.prefixLength,
      prefixSha256: graphSource.prefixSha256,
    };
  }
  const manifest = rows => ({
    schema_version: 1,
    agents: [{ agent_id: agentId, agent_revision: agentRevision, exact_preparations: rows,
      ...(historyGrant && { history_prose: [historyGrant] }) }],
  });
  async function seal(name, value) {
    signal.throwIfAborted();
    const file = join(directory, name);
    const bytes = Buffer.from(JSON.stringify(value));
    await writeFile(file, bytes, { flag: 'wx', mode: 0o400, signal });
    const persisted = await readGraphRecord(file, signal);
    assert.deepEqual(persisted, bytes, 'Context media startup policy changed during staging');
    return { path: file, sha256: digest(bytes) };
  }
  const noImageProof = await seal('context-media-without-image-proof.json', manifest(refusalRows));
  if (refusalOnly) return { expected, noImageProof };
  const boundedImageProof = await seal('context-media-with-image-proof.json',
    manifest([{ ...preparation, counting_revision: countingRevision }]));
  return { expected, noImageProof, boundedImageProof };
}

/** Apply one sealed proof through the existing owned restart. The runtime
 * configuration and stored agent decision must survive unchanged. */
export async function installContextMediaProof({
  runtime, proof, imageBound, expected, workspaceId, agentId, agentRevision, retryConfigured = false, signal,
}) {
  assert.ok(typeof imageBound === 'boolean' && typeof runtime?.restartUar === 'function'
    && typeof runtime?.uarAlive === 'function' && runtime.uarAlive()
    && label.test(workspaceId) && label.test(agentId) && agentRevisionPattern.test(agentRevision),
  'Context media proof needs the live owned runtime and exact owner route');
  assert.ok(proof?.path?.startsWith(`${runtime.root}/`) && runtime.configPath?.startsWith(`${runtime.root}/`)
    && sha256.test(proof.sha256),
  'Context media proof escaped the dedicated runtime store');
  const initial = await readGraphRecord(runtime.configPath, signal);
  assert.ok(initial, 'The owned runtime configuration is missing');
  const configurationSha256 = digest(initial);
  const predecessorPid = runtime.uarPid;
  const proofBytes = await readGraphRecord(proof.path, signal);
  assert.ok(proofBytes && digest(proofBytes) === proof.sha256, 'Context media startup proof no longer has its sealed bytes');
  const manifest = JSON.parse(proofBytes);
  const agentBinding = manifest.agents?.[0];
  const [profile, alternate, ...additional] = agentBinding?.exact_preparations ?? [];
  assert.ok(manifest.schema_version === 1 && manifest.agents.length === 1
    && agentBinding.agent_id === agentId && agentBinding.agent_revision === agentRevision
    && additional.length === 0 && profile?.destination?.model === expected.destination
    && profile.counting_revision === (imageBound ? countingRevision : undefined),
  'The sealed proof has the wrong agent, exact destination or image-counting arm');
  const fallback = expected.fallback;
  assert.ok(fallback ? (!imageBound && !retryConfigured && alternate?.destination?.model === fallback.destination
    && digest(alternate.destination.endpoint) === fallback.endpointFingerprint
    && alternate.destination.connection_fingerprint === fallback.connectionFingerprint && alternate.counting_revision === undefined)
    : alternate === undefined, 'The sealed proof has the wrong unbounded fallback connection');
  const historyGrant = agentBinding.history_prose?.[0];
  if (expected.graphGrant) {
    assert.ok(!imageBound && !retryConfigured && !fallback && agentId === 'orchestrator-agent'
      && agentBinding.history_prose?.length === 1 && Array.isArray(historyGrant?.occurrences) && historyGrant.occurrences.length === 0
      && historyGrant.session_id === expected.graphGrant.sessionId && digest(historyGrant.owner_id) === expected.graphGrant.ownerSha256
      && digest(JSON.stringify([agentId, agentRevision, historyGrant])) === expected.graphGrant.grantSha256,
    'Graph media must preserve every original occurrence under the exact owned startup grant');
  } else {
    assert.equal(agentBinding.history_prose, undefined, 'An ordinary media row unexpectedly installed a graph history grant');
  }
  const pairedManifest = structuredClone(manifest);
  delete pairedManifest.agents[0].exact_preparations[0].counting_revision;
  const pairedManifestSha256 = digest(JSON.stringify(pairedManifest));
  const configuration = JSON.parse(initial);
  const [providerId, wireModel] = expected.destination.split('/');
  const providers = configuration.providers;
  const provider = providers?.[0];
  const pricing = provider?.models?.[0]?.pricing_identity;
  const routes = fallback ? [profile, alternate] : [profile];
  assert.ok(configuration.llm?.max_retries === (retryConfigured ? contextMediaRetryPolicy.transportConfigMaxRetries : 0)
    && configuration.llm?.model === expected.destination && providers?.length === routes.length,
  'The sealed media proof does not match the owned priced transport configuration');
  function exactProvider(view, route) {
    const [provider, model] = route.destination.model.split('/');
    const row = view?.models?.[0];
    const pricing = row?.pricing_identity;
    return view?.id === provider && view.enabled === true && view.protocol === 'chat'
      && view.base_url === route.destination.endpoint && view.models.length === 1 && row?.id === model
      && row.supports_vision === true && row.max_output_tokens === expected.outputLimit
      && `${pricing?.provider_id}/${pricing?.model_id}` === expected.pricingModel;
  }
  assert.ok(routes.every((route, index) => exactProvider(providers[index], route)),
    'The sealed media proof escaped the exact priced provider set');
  if (retryConfigured) {
    assert.ok(!imageBound && configuration.resilience?.retries_enabled === contextMediaRetryPolicy.retriesEnabled
      && configuration.resilience?.retry_max_attempts === contextMediaRetryPolicy.retryMaxAttempts,
    'A configured retry row needs the exact no-bound turn policy');
  }
  const fallbacks = routes.slice(1).map(route => {
    const [provider, model] = route.destination.model.split('/');
    return { provider, model };
  });
  async function readFailoverRoutes(currentSignal) {
    const read = async path => {
      const response = await fetch(new URL(path, runtime.base), {
        signal: currentSignal, cache: 'no-store', redirect: 'error', credentials: 'omit',
        headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId },
      });
      if (response.status !== 200) {
        await response.body?.cancel();
        assert.fail('The restart did not expose the exact owned providers and health');
      }
      return response.json();
    };
    const [inventory, health] = await Promise.all([read('/api/uar/providers/enabled'), read('/api/uar/providers/health')]);
    assert.equal(inventory.providers?.length, routes.length, 'The failover fixture exposed an unexpected destination');
    return routes.map((route, index) => {
      const [provider, model] = route.destination.model.split('/');
      const found = inventory.providers.find(row => row.id === provider);
      const verification = found?.model_verifications?.[model]?.configuration_digest;
      const state = health.providers[provider] ?? null;
      assert.ok(exactProvider(found, route) && found.credential_configured === false && found.models[0].enabled === true
        && sha256.test(verification) && verification === (index === 0 ? expected.primaryVerificationSha256 : fallback.providerVerificationSha256)
        && (state === null || (state.healthy === true && state.consecutive_errors === 0 && state.cooldown_remaining_secs === null)),
      'The sealed failover route is not currently verified, enabled and available');
      return { destination: route.destination.model, verification, health: state, endpointFingerprint: digest(found.base_url),
        connectionFingerprint: route.destination.connection_fingerprint };
    });
  }
  const readAgent = async currentSignal => {
    const response = await fetch(new URL(`/api/agents/${agentId}`, runtime.base), {
      signal: currentSignal, cache: 'no-store', redirect: 'error', credentials: 'omit',
      headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId },
    });
    if (response.status !== 200) {
      await response.body?.cancel();
      assert.fail('The owned runtime could not read the exact media agent');
    }
    const agent = await response.json();
    assert.deepEqual([agent.id, agent.extensions?.['uar.catalog']?.revision, agent.policy?.provider],
      [agentId, agentRevision, { default: { provider: providerId, model: wireModel }, fallbacks }],
      'The media agent changed its owner, revision or root route');
    const budgets = agent.extensions?.budgets;
    assert.deepEqual([budgets?.max_tokens_per_turn, budgets?.max_tokens_per_session ?? null],
      [expected.runTokenLimit, expected.sessionTokenLimit], 'The owned media agent changed its finite limits');
    const contextStrategy = agent.extensions?.['uar.run_policy']?.context_strategy;
    if (expected.contextStrategy !== undefined) {
      assert.deepEqual(contextStrategy, expected.contextStrategy, 'The owned media agent lost its exact roster strategy');
    }
    if (expected.checkpointTool) {
      const policy = agent.extensions?.['uar.run_policy'];
      assert.deepEqual([agent.policy?.tools?.allow, policy?.tools, policy?.mcp_servers, policy?.tool_approval],
        [[expected.checkpointTool], { mode: 'selected', ids: [expected.checkpointTool] }, { mode: 'selected', ids: ['b4media'] }, 'auto'],
        'The native checkpoint agent changed its single owned tool scope');
    }
    return { runTokenLimit: budgets.max_tokens_per_turn, sessionTokenLimit: budgets.max_tokens_per_session ?? null,
      ...(expected.contextStrategy !== undefined && { contextStrategy }),
      ...(expected.checkpointTool && { checkpointTool: expected.checkpointTool }) };
  };
  await readAgent(signal);
  const pid = await runtime.restartUar(undefined, { UAR_ROUTING_POLICY_MANIFEST: proof.path, UAR_ROUTING_POLICY_SHA256: proof.sha256 });
  assert.ok(pid === runtime.uarPid && pid !== predecessorPid && runtime.uarAlive()
    && runtime.lastUarRestart?.predecessorPid === predecessorPid
    && runtime.lastUarRestart?.replacementPid === pid && runtime.lastUarRestart?.shutdownMarker,
  'The owned media runtime did not acknowledge the exact proof restart');
  async function readOwnedBinding(currentSignal) {
    assert.ok(runtime.uarPid === pid && runtime.uarAlive(), 'The startup binding belongs to a retired UAR process');
    const [caps, config, policy, retry, failoverRoutes] = await Promise.all([
      readAgent(currentSignal), readGraphRecord(runtime.configPath, currentSignal), readGraphRecord(proof.path, currentSignal),
      retryConfigured && readContextMediaRetry({ runtime, workspaceId, agentId, signal: currentSignal }),
      fallback && readFailoverRoutes(currentSignal),
    ]);
    assert.ok(config && digest(config) === configurationSha256 && policy && digest(policy) === proof.sha256,
      'The owned media startup bytes changed between qualification and dispatch');
    return {
      ...caps, agentId, agentRevision, destination: profile.destination.model, wireModel: profile.wire_model,
      pricingModel: `${pricing.provider_id}/${pricing.model_id}`, connectionFingerprint: profile.destination.connection_fingerprint,
      endpointFingerprint: digest(profile.destination.endpoint), profileId: profile.profile_id, profileRevision: profile.profile_revision,
      modelRevision: profile.model_revision, endpointKind: profile.endpoint_kind, settingsRevision: profile.settings_revision,
      wireContractId: profile.template.wire_contract_id, outputLimit: profile.output_tokens,
      countingRevision: profile.counting_revision,
      ...(retryConfigured ? { retry } : { transportMaxRetries: configuration.llm.max_retries }),
      ...(fallback && { failoverRoutes }),
      ...(expected.graphGrant && { graphGrant: expected.graphGrant }),
      policyManifestSha256: proof.sha256, pairedManifestSha256, runtimeConfigSha256: configurationSha256,
    };
  }
  return { readOwnedBinding, restart: runtime.lastUarRestart };
}
