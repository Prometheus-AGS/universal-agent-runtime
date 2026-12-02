import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { After, Given, When, Then } from '@cucumber/cucumber';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { compareParts, summarize } from '../support/capability-fixture.mjs';
import { startProviderPeer } from '../support/deferred-mcp-peers.mjs';
import { focusedRoutingPhaseId, parentB4Inputs } from '../support/runtime-harness-parent-b4-admission.mjs';
import { bindingKey, bindings, evidenceInputs, evidenceMediaType, routingContract } from '../support/runtime-harness-parent-b4-bindings.mjs';
import { createCl100kWireCounter } from '../support/runtime-harness-parent-b4-context-count.mjs';
import { graphBuildObservationPath, readGraphVenueBuilds } from '../support/runtime-harness-parent-b4-graph-builds.mjs';
import { readGraphRecord } from '../support/runtime-harness-parent-b4-graph-journals.mjs';
import { checkPromptAudit, promptAuditCanaries, promptAuditLeakedMarkers, requestPromptAudit }
  from '../support/runtime-harness-parent-b4-prompt-audit.mjs';
import { readGraphCasePredecessor } from '../support/runtime-harness-parent-b4-graph-replay.mjs';
import { checkProtectedRoutingPair, protectedRoutingObservations } from '../support/runtime-harness-parent-b4-protected-routing-oracle.mjs';
import { routingCleanupMediaType as cleanupType } from '../support/runtime-harness-parent-b4-reports.mjs';
import { assertCompletedRun, json, observeRegisteredRun, observeRun, registerPreferredAgent, request, routedRun }
  from '../support/runtime-harness-parent-b4-routing-owner.mjs';

const fixtures = 'tests/fixtures/collaboration';
const settledRouting = new Map();
const caseTimeout = { timeout: 425_000 };
const controlTimeout = { timeout: 30_000 };
const models = { A: ['routing-a', 'choice-a'], B: ['routing-b', 'choice-b'] };
const smallerFallback = ['routing-small', 'choice-small'];
const smallerContextTokens = 4096;
const smallerOutputTokens = 512;
const fittingOutputTokens = 1024;
const familyModel = 'kimi-family-fixture';
const familyThinking = { type: 'enabled', keep: 'all' };
const pricedCatalogModels = { A: 'gpt-4o-mini', B: 'gpt-4o' };
const pricedProbeUsage = { prompt_tokens: 100, completion_tokens: 20, total_tokens: 120 };
const manifestReplyUsage = { prompt_tokens: 44, completion_tokens: 12, total_tokens: 56 };
const requiredPromptInstruction = 'Preserve the owned prompt-profile marker in the approved host instructions.';
const fallbackPreparations = {
  A: { context: 8192, output: 1024, temperature: 0.25 },
  B: { context: 32768, output: 512, temperature: 0.75 },
};
const cooldown = { errorThreshold: 1, seconds: 120 };
const unregistered = { provider: 'routing-unregistered', model: 'choice-unregistered' };
const identity = (letter, routes = models) => routes[letter].join('/');
const sha = value => createHash('sha256').update(value).digest('hex');
const hash = value => `sha256:${sha(value)}`;
const canonical = value => JSON.stringify(value, (_, item) => item && typeof item === 'object' && !Array.isArray(item)
  ? Object.fromEntries(Object.keys(item).sort().map(key => [key, item[key]])) : item);
const reference = ({ id, version, contentDigest }) => ({ id, version, digest: contentDigest });

function finalize(document) {
  delete document.contentDigest;
  document.contentDigest = hash(canonical(document));
  return document;
}

async function verifiedModels(world) {
  const { data } = await json(world, '/v1/models');
  return Object.keys(world.routingModels).map(letter => {
    const entry = data.find(row => row.id === identity(letter, world.routingModels));
    assert.ok(entry?.uar?.available === true && entry.uar.verified_at, `${letter} has no current verification`);
    return entry.id;
  });
}

function admittedRouting(mode, group = 'routing-exact', caseId) {
  const selectedPhase = process.env.UAR_B4_PHASE_ID;
  if (selectedPhase === focusedRoutingPhaseId) assert.equal(group, 'routing-exact');
  const source = parentB4Inputs(process.cwd(), selectedPhase);
  const { approved } = source.readPlan();
  const { event, freeze, fixture, verifyInput } = source.admit(approved);
  const id = `b4-${mode}-${group}`;
  const command = freeze.packet.find(row => row.id === id);
  if (group === 'routing-exact') assert.deepEqual(command?.scenarioIds, ['R-01', 'R-02']);
  else assert.ok(command?.scenarioIds.includes(caseId), 'The behavior is outside the admitted routing root');
  assert.equal(process.env.UAR_B4_SELECTION_ID, id);
  return { source, freeze, fixture, verifyInput, id, mode,
    lineage: { contractDigest: event.contractDigest, candidateSourceSha256: freeze.workspaceProductDiffSha256 } };
}

function readVariant(scope, caseId, variantId = 'local-exact-choice') {
  const { source, fixture, freeze, verifyInput, id, mode } = scope;
  const key = `${caseId}/${mode}/${variantId}`;
  const variants = fixture.commands[id].variants.filter(variant => bindingKey(variant) === key);
  assert.equal(variants.length, 1);
  const inputs = evidenceInputs(variants[0], fixture, freeze.packet, verifyInput, source.readBound);
  return { key, inputs };
}

async function attachEvidence(world, scope, variant, observations) {
  await world.attach(JSON.stringify({ commandId: scope.id, attempt: scope.fixture.attempt, ...scope.lineage,
    binding: variant.key, inputSha256: Object.fromEntries(Object.entries(variant.inputs).map(([name, item]) => [name, item.sha256])),
    observations }), evidenceMediaType);
}

async function exactExecutable(source, artifact) {
  const file = source.ownedPath(artifact.path);
  const digest = createHash('sha256');
  for await (const chunk of createReadStream(file, { signal: AbortSignal.timeout(30_000) })) digest.update(chunk);
  assert.equal(digest.digest('hex'), artifact.sha256, 'The executable differs from the settled build receipt');
  return file;
}

async function startRoutingFixture(caseId, { mode = 'case', group = 'routing-exact', variantId, preferred = 'B', ownedRoutingTenant } = {}) {
  this.work = AbortSignal.timeout(410_000);
  this.routingScope = admittedRouting(mode, group, caseId);
  this.routingVariant = readVariant(this.routingScope, caseId, variantId);
  const { source, freeze, fixture, verifyInput, lineage } = this.routingScope;
  const templates = group === 'routing-exact' ? ['agent-definition', 'package-manifest', 'deployment-binding'] : [];
  if (group === 'routing-exact') {
    const { routingCases } = JSON.parse(verifyInput(routingContract.path, routingContract.sha256));
    const oracle = routingCases.find(row => row.id === caseId.replace('-', ''));
    const permitted = caseId === 'R-01';
    assert.deepEqual([oracle.requirements.explicit, oracle.requirements.allowed, oracle.expected],
      ['A', permitted ? ['A', 'B'] : ['B'], permitted ? 'A' : 'forbidden']);
    if (!permitted) assert.equal(oracle.requirements.substitution, false);
  }
  const fixturePaths = templates.map(name => `${fixtures}/${name}.json`);
  for (const path of [
    'scripts/acceptance/fixtures/dedicated-runtime.mjs', 'scripts/behaviors/support/deferred-mcp-peers.mjs',
    'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs',
    'scripts/behaviors/support/runtime-harness-parent-b4-stream-observer.mjs', ...fixturePaths,
  ]) verifyInput(path);
  const [build] = readGraphVenueBuilds({ inputs: this.routingVariant.inputs, fixture, commands: freeze.packet, read: source.readBound, venue: 'macos' });
  const [uarBinary, identityProxyBinary] = await Promise.all([build.candidateArtifact, build.identityArtifact]
    .map(artifact => exactExecutable(source, artifact)));
  this.sources = Object.fromEntries(templates.map((name, index) => [name, source.readJson(fixturePaths[index])]));
  this.lineage = lineage;
  this.buildSha256 = build.sha256;
  this.workspace = `routing-${randomUUID()}`;
  this.holder = {};
  this.peers = {};
  this.journals = { A: [], B: [] };
  this.answer = `selected-provider-A-${randomUUID()}`;
  this.fallbackAnswer = group === 'routing-exact' ? 'response-from-provider-B' : `selected-provider-B-${randomUUID()}`;
  this.input = `routing-exact-${randomUUID()}`;

  const usesImage = variantId === 'retained-image';
  const usesPricing = variantId === 'zero-cost';
  const testsFallbackFit = caseId === 'ROUTE-HIST-02';
  const testsAttemptManifest = caseId === 'MAN-02';
  const testsFallbackPreparation = caseId === 'PROMPT-02' || testsAttemptManifest;
  const testsFamilyProfile = caseId === 'PROMPT-04';
  const usesPromptProfile = testsFallbackPreparation || testsFamilyProfile || caseId === 'PROMPT-05';
  this.routingModels = testsFamilyProfile ? { A: [models.A[0], familyModel], B: [models.B[0], familyModel] }
    : testsFallbackFit ? { ...models, M: smallerFallback } : models;
  if (testsFallbackFit) this.journals.M = [];
  const providers = [];
  for (const [letter, [id, model]] of Object.entries(this.routingModels)) {
    const peer = await startProviderPeer((body, { rawBody }) => {
      const userMessages = body.messages.filter(message => message.role === 'user');
      const inputObserved = userMessages.some(message => containsText(message, this.input));
      const unavailable = letter === 'A' && this.failPrimary && inputObserved;
      const manifestRun = testsAttemptManifest && inputObserved && this.input === this.manifestRetryInput;
      const observation = { model: body.model, inputObserved };
      if (testsFallbackFit) Object.assign(observation, { protectedRecords: protectedToolRecords(body.messages),
        wireSha256: sha(rawBody), wireBytes: Buffer.byteLength(rawBody),
        outputLimit: body.max_completion_tokens ?? body.max_tokens,
        twoOutputLimits: body.max_completion_tokens != null && body.max_tokens != null,
        arrival: Object.values(this.journals).reduce((total, rows) => total + rows.length, 1),
        ...(this.countFitWire && { wireTokens: this.countFitWire(rawBody) }) });
      if (usesImage && this.seedInput) {
        observation.userParts = userMessages.map(message => summarize(message.content));
        observation.wireSha256 = sha(rawBody);
        observation.wireBytes = Buffer.byteLength(rawBody);
      }
      if (usesPromptProfile) Object.assign(observation, { wireSha256: sha(rawBody), wireBytes: Buffer.byteLength(rawBody),
        instructionObserved: body.messages.some(message => message.role === 'system' && containsText(message, requiredPromptInstruction)) });
      if (testsFallbackPreparation) {
        Object.assign(observation, { wireFields: Object.keys(body).sort(), temperature: body.temperature,
          outputLimit: body.max_completion_tokens, userParts: userMessages.map(message => summarize(message.content)),
          arrival: this.journals.A.length + this.journals.B.length + 1 });
        if (this.countPromptWire) observation.countedInputTokens = this.countPromptWire(rawBody);
      }
      if (testsFamilyProfile) {
        Object.assign(observation, { wireFields: Object.keys(body).sort(), thinking: body.thinking,
          userParts: userMessages.map(message => summarize(message.content)) });
      }
      if (unavailable) observation.httpStatus = 503;
      this.journals[letter].push(observation);
      if (unavailable) return { unavailable: true };
      if (manifestRun && letter === 'A') {
        return { text: '', cutBeforeSemantic: () => { observation.roleOnlyCut = true; } };
      }
      if (manifestRun) {
        return { text: this.fallbackAnswer, usage: manifestReplyUsage, receiptId: observation.arrival };
      }
      if (testsFallbackFit && letter === 'M') return { text: this.answer };
      return { text: letter === 'A' ? this.answer : this.fallbackAnswer,
        ...(usesPricing && { usage: pricedProbeUsage, receiptId: this.journals[letter].length - 1 }) };
    }, { modelId: model, strictRoutes: group === 'routing-exact' || usesPricing || Boolean(ownedRoutingTenant) || testsAttemptManifest || testsFallbackFit,
      onResponseWritten: (usesPricing || testsAttemptManifest) ? ({ receiptId, usage }) => {
        if (receiptId === undefined) return;
        const receipt = usesPricing ? this.journals[letter][receiptId] : this.journals[letter].find(row => row.arrival === receiptId);
        assert.ok(receipt && usage);
        receipt.reportedUsage = usage;
      } : undefined });
    this.peers[letter] = peer;
    providers.push({ id, base_url: peer.baseUrl, protocol: 'chat', enabled: true, default_model: model,
      models: [{ id: model, context_window: letter === 'M' ? smallerContextTokens : 32768,
        ...(letter === 'M' && { max_output_tokens: smallerOutputTokens }),
        ...(testsFallbackFit && letter === 'B' && { max_output_tokens: fittingOutputTokens }),
        ...(usesImage && { supports_vision: letter === 'B' }),
        ...(usesPricing && { pricing_identity: { provider_id: 'openai', model_id: pricedCatalogModels[letter] } }) }] });
  }
  const usesCooldown = variantId === 'preferred-cooldown';
  const disablesRetries = usesCooldown || testsFallbackFit || caseId === 'PROMPT-02' || Boolean(ownedRoutingTenant);
  const startRuntime = async tenantPolicy => {
    this.runtime = await startDedicatedRuntime({}, this.holder, {
      backend: 'surreal', embeddedSurreal: true, privateHome: true, label: `b4-${group}`,
      signal: usesPromptProfile ? this.work : AbortSignal.any([this.work, AbortSignal.timeout(115_000)]),
      uarBinary, identityProxyBinary, ownedRoutingTenant: tenantPolicy,
      config: { llm: { model: identity(preferred, this.routingModels), base_url: this.peers[preferred].baseUrl, protocol: 'chat',
        ...(disablesRetries && { max_retries: 0 }), ...(testsAttemptManifest && { max_retries: 1 }) }, providers,
      ...(usesPromptProfile && { harness: { mode: 'typed' } }),
      ...((usesCooldown || usesImage || testsFallbackPreparation || testsFallbackFit) && {
        failover: { enabled: true, ...(usesCooldown && { error_threshold: cooldown.errorThreshold, cooldown_secs: cooldown.seconds }),
          fallback_models: (testsFallbackFit ? ['M', 'B'] : ['B']).map(letter => ({
            model: identity(letter, this.routingModels), base_url: this.peers[letter].baseUrl,
          })) },
      }),
      ...(disablesRetries && { resilience: { retries_enabled: false } }),
      ...(testsAttemptManifest && { resilience: { retries_enabled: true, retry_max_attempts: 2, retryable_transport_errors: true } }) },
    });
    for (const [id, model] of Object.values(this.routingModels)) {
      const verified = await json(this, `/api/uar/providers/${id}/test`, { model, output_token_cap: 128 });
      assert.deepEqual([verified.ok, verified.provider_id, verified.model_id], [true, id, model]);
    }
    this.verified = await verifiedModels(this);
  };
  await startRuntime(ownedRoutingTenant);
  if (ownedRoutingTenant) this.startTenantRoutingArm = startRuntime;
}

function containsText({ content }, input) {
  return typeof content === 'string' ? content.includes(input)
    : Array.isArray(content) && content.some(part => part.type === 'text' && part.text?.includes(input));
}

function protectedToolRecords(messages, metadata) {
  return messages.flatMap((message, index) => {
    const id = metadata && { id: metadata[index]?.message_id };
    if (message.role === 'assistant' && message.tool_calls?.length) {
      return [{ role: 'assistant', callIds: message.tool_calls.map(call => call.id),
        callsSha256: sha(canonical(message.tool_calls)), contentSha256: sha(message.content ?? ''), ...id }];
    }
    if (message.role === 'tool') {
      const previous = messages[index - 1];
      const adjacent = previous?.role === 'tool' || (previous?.role === 'assistant' && Boolean(previous.tool_calls?.length));
      return [{ role: 'tool', callId: message.tool_call_id, contentSha256: sha(message.content), adjacent, ...id }];
    }
    return [];
  });
}

Given('a disposable UAR with verified models A and B for {string}', caseTimeout, async function (caseId) {
  await startRoutingFixture.call(this, caseId);
  const registered = await registerPreferredAgent(this, 'exact-choice-health');
  const probes = {};
  const measured = { input: this.input, answer: this.answer, fallbackAnswer: this.fallbackAnswer };
  for (const letter of ['A', 'B']) {
    const before = providerCursors(this);
    const answer = `exact-choice-probe-answer-${randomUUID()}`;
    this[letter === 'A' ? 'answer' : 'fallbackAnswer'] = answer;
    const result = await routedRun(this, identity(letter), randomUUID(), `exact-choice-probe-${randomUUID()}`);
    const run = await observeRegisteredRun(this, result, registered, 'done', answer);
    probes[letter] = { run, admittedRunId: result.body.run_id, target: result.body.effective_target,
      before, end: providerCursors(this), journals: journalAdvance(this, before) };
  }
  Object.assign(this, measured);
  this.healthProbes = probes;
});

function effectiveReceiptIdentity({ id, revision, contentDigest, policyRevision }) {
  return { id, revision, contentDigest, policyRevision };
}

async function bindAgent(world, permitA) {
  const base = '/api/v1/collaboration';
  const caps = await json(world, `${base}/capabilities`);
  const agent = world.sources['agent-definition'];
  agent.title = 'Explicit routing acceptance';
  agent.instructions = 'Answer the current user request without calling tools.';
  agent.skills = [];
  agent.sourceDescriptor.skills = [];
  agent.context = { mode: 'selected', artifacts: [], history: 'none', memoryScopes: [] };
  agent.modelRequirements.value.capabilities = ['text'];
  agent.models = [
    { role: 'primary', capabilities: ['text'], preferredAliases: ['local-default'] },
    { role: 'override', capabilities: ['text'], preferredAliases: ['explicit-choice'] },
  ];
  agent.sourceIdentity.digest = hash(canonical(agent.sourceDescriptor));
  finalize(agent);
  const manifest = world.sources['package-manifest'];
  const filename = 'agent-definition.json';
  const bytes = canonical(agent);
  manifest.entrypoints = [reference(agent)];
  manifest.files = [{ path: filename, kind: agent.kind, definition: reference(agent), byteDigest: hash(bytes) }];
  manifest.lock = [];
  finalize(manifest);
  const installed = await json(world, `${base}/packages:install`,
    { commandId: randomUUID(), manifest: canonical(manifest), files: { [filename]: bytes } }, 201);
  assert.equal(installed.preflight.activationSupported, true);

  const binding = world.sources['deployment-binding'];
  const modelBinding = (alias, [providerId, modelId]) => ({ ...binding.modelBindings[0], requestedAlias: alias, providerId, modelId });
  Object.assign(binding, {
    package: reference(manifest), ownerId: caps.bindingOwnerId, workspaceId: world.workspace,
    runtimeInstanceId: caps.instance.id, skillBindings: [], representationGrantRefs: [],
    modelBindings: [modelBinding('local-default', models.B), modelBinding('explicit-choice', permitA ? models.A : models.B)],
    storage: { ...binding.storage, backend: caps.catalogStorage.backend },
  });
  finalize(binding);
  const bound = await json(world, `${base}/deployment-bindings`, { commandId: randomUUID(), expectedRevision: 0, binding }, 201);
  assert.equal(bound.preflight.activationSupported, true);
  const receipt = await json(world, `${base}/deployment-bindings/${encodeURIComponent(binding.id)}/effective-receipt`);
  assert.equal(receipt.admitted, true);
  assert.equal(receipt.bindingRef.id, binding.id);
  const receiptIdentity = effectiveReceiptIdentity(receipt);
  assert.deepEqual(receiptIdentity, effectiveReceiptIdentity(bound.binding.effectiveBindingReceipt));
  assert.equal(receiptIdentity.policyRevision, binding.policyRevision);
  const primary = receipt.resolvedModels.find(row => row.role === 'primary');
  const defaultRoute = `${primary?.providerId}/${primary?.modelId}`;
  assert.equal(defaultRoute, identity('B'));
  const resolved = [...new Set(receipt.resolvedModels.map(row => `${row.providerId}/${row.modelId}`))].sort();
  assert.deepEqual(resolved, (permitA ? [identity('A'), identity('B')] : [identity('B')]).sort());
  world.binding = receipt.bindingRef;
  world.effectiveReceipt = receiptIdentity;
  world.allowed = resolved;
  world.defaultRoute = defaultRoute;
}

Given('the agent binding allows A and B', caseTimeout, async function () { await bindAgent(this, true); });
Given('the agent binding allows B only', caseTimeout, async function () { await bindAgent(this, false); });

When('I request model A explicitly for my run', caseTimeout, async function () {
  this.initialAvailability = await readExactChoiceAvailability(this);
  this.peerBefore = routingPeerArrivals(this);
  this.cursors = Object.fromEntries(Object.entries(this.journals).map(([letter, journal]) => [letter, journal.length]));
  const response = await request(this, '/api/uar/runs', { deployment_binding_id: this.binding.id, model: identity('A'), input: this.input });
  this.result = { status: response.status, body: await response.json() };
});

function routingPeerArrivals(world) {
  return Object.fromEntries(Object.entries(world.peers).map(([letter, peer]) => [letter, peer.arrivals()]));
}

async function readExactChoiceAvailability(world) {
  const [{ providers }, { providers: health }] = await Promise.all([
    json(world, '/api/uar/providers/enabled'), json(world, '/api/uar/providers/health'),
  ]);
  return Object.fromEntries(Object.entries(models).map(([letter, [provider, model]]) => {
    const entry = providers.find(row => row.id === provider);
    assert.ok(entry?.enabled && entry.models.some(row => row.id === model && row.enabled));
    const { configuration_digest, verified_at } = entry.model_verifications[model];
    assert.match(configuration_digest, /^[0-9a-f]{64}$/);
    assert.ok(Number.isFinite(Date.parse(verified_at)));
    return [letter, { configuration_digest, verified_at, health: health[provider] }];
  }));
}

async function recordEvidence(world, caseId, run) {
  const currentAvailability = await readExactChoiceAvailability(world);
  const journals = Object.fromEntries(Object.entries(world.journals).map(([letter, journal]) => [letter, journal.slice(world.cursors[letter])]));
  const evidence = { caseId, ...world.lineage, buildSha256: world.buildSha256, selected: identity('A'), verified: world.verified,
    allowed: world.allowed, binding: world.binding, effectiveReceipt: world.effectiveReceipt, defaultRoute: world.defaultRoute,
    oracleSha256: routingContract.sha256,
    cursors: world.cursors, journals, status: world.result.status, run,
    code: world.result.body.code, error: world.result.body.error, admittedRunId: world.result.body.run_id,
    target: world.result.body.effective_target, healthProbes: world.healthProbes,
    initialAvailability: world.initialAvailability, currentAvailability,
    peerBefore: world.peerBefore, peerAfter: routingPeerArrivals(world) };
  world.expectedPeerArrivals = evidence.peerAfter;
  world.observedCursors = Object.fromEntries(Object.entries(world.journals).map(([letter, journal]) => [letter, journal.length]));
  await attachEvidence(world, world.routingScope, world.routingVariant, evidence);
  for (const peer of Object.values(world.peers)) assert.deepEqual(peer.errors, []);
  return evidence;
}

function assertRoutingContext(evidence, allowed) {
  assert.equal(evidence.selected, identity('A'));
  assert.equal(evidence.oracleSha256, routingContract.sha256);
  assert.equal(evidence.defaultRoute, identity('B'));
  assert.deepEqual(evidence.verified, [identity('A'), identity('B')]);
  assert.deepEqual(evidence.allowed, allowed);
  assert.match(evidence.binding?.digest, /^sha256:[0-9a-f]{64}$/);
  const { id, revision, contentDigest, policyRevision } = evidence.effectiveReceipt;
  assert.deepEqual([id, revision], [`${evidence.binding.id}/effective`, evidence.binding.revision]);
  assert.match(contentDigest, /^sha256:[0-9a-f]{64}$/);
  assert.ok(typeof policyRevision === 'string' && policyRevision.length > 0);
  assert.deepEqual(evidence.initialAvailability, evidence.currentAvailability);
  assert.notEqual(evidence.healthProbes.A.run.id, evidence.healthProbes.B.run.id);
  assert.notEqual(evidence.healthProbes.A.run.answerSha256, evidence.healthProbes.B.run.answerSha256);
  assert.deepEqual(evidence.healthProbes.A.end, evidence.healthProbes.B.before);
  assert.deepEqual(evidence.healthProbes.B.end, evidence.cursors);
  for (const [letter, [provider, model]] of Object.entries(models)) {
    const { configuration_digest, verified_at, health } = evidence.currentAvailability[letter];
    assert.deepEqual([health?.healthy, health?.consecutive_errors, health?.cooldown_remaining_secs], [true, 0, null]);
    const { run, admittedRunId, target, journals } = evidence.healthProbes[letter];
    assertCompletedRun(run, admittedRunId);
    assert.notEqual(run.id, evidence.admittedRunId);
    assert.notEqual(run.answerSha256, evidence.run?.answerSha256);
    assert.deepEqual([target.provider_id, target.model_id, target.configuration_digest, target.verified_at],
      [provider, model, configuration_digest, verified_at]);
    assert.deepEqual(journals, { A: [], B: [], [letter]: [{ model, inputObserved: true }] });
  }
}

function assertSuccessfulChoice(evidence) {
  assertRoutingContext(evidence, [identity('A'), identity('B')]);
  assert.equal(evidence.status, 200);
  const { configuration_digest, verified_at } = evidence.currentAvailability.A;
  assert.deepEqual([evidence.target.provider_id, evidence.target.model_id, evidence.target.configuration_digest,
    evidence.target.verified_at, evidence.target.binding, evidence.target.agent_id],
  [...models.A, configuration_digest, verified_at, evidence.binding, evidence.run.agentId]);
  assert.deepEqual(evidence.run.effectiveModel, { provider_id: models.A[0], model_id: models.A[1] });
  assert.deepEqual(evidence.journals, { A: [{ model: models.A[1], inputObserved: true }], B: [] });
  assert.deepEqual(evidence.peerAfter, { A: evidence.peerBefore.A + 1, B: evidence.peerBefore.B });
  assertCompletedRun(evidence.run, evidence.admittedRunId);
}

function assertFailedRun(run, admittedRunId) {
  assert.deepEqual([run.id, run.source, run.liveSource, run.status, run.terminal, run.liveTerminal, run.gap],
    [admittedRunId, admittedRunId, admittedRunId, 'error', 'agui.done', 'agui.error', null]);
}

function assertRefusedChoice(evidence) {
  assertRoutingContext(evidence, [identity('B')]);
  assert.equal(evidence.status, 422);
  assert.equal(evidence.code, 'target_model_unavailable');
  assert.match(evidence.error, /^Model override is outside the admitted agent binding\b/);
  assert.equal(evidence.admittedRunId, undefined);
  assert.equal(evidence.target, undefined);
  assert.deepEqual(evidence.journals, { A: [], B: [] });
  assert.deepEqual(evidence.peerAfter, evidence.peerBefore);
}

Then('model A alone receives the request and supplies the completed answer', caseTimeout, async function () {
  if (this.result.status !== 200) assertSuccessfulChoice(await recordEvidence(this, 'R-01', null));
  const run = await observeRun(this, this.result, 'done', this.answer);
  const saved = await json(this, `/api/uar/runs/${run.id}`);
  assert.deepEqual([saved.run_id, saved.agent_id, saved.status], [run.id, run.agentId, 'done']);
  assertSuccessfulChoice(await recordEvidence(this, 'R-01', { ...run, effectiveModel: saved.effective_model }));
});

Then('UAR returns the binding refusal before either provider receives the request', caseTimeout, async function () {
  assert.deepEqual(await verifiedModels(this), this.verified, 'A provider lost current verification during policy refusal');
  assertRefusedChoice(await recordEvidence(this, 'R-02', null));
});

function assertExactChoiceCleanup(cleanup, evidence) {
  assert.equal(cleanup.clean, true);
  assert.equal(cleanup.runtimeDirectoryAbsent, true);
  assert.deepEqual(cleanup.peers, ['A', 'B'].map(letter => ({ letter, settled: true, arrivals: evidence.peerAfter[letter] })));
  const processes = [...cleanup.processes].sort((left, right) => left.name.localeCompare(right.name));
  assert.deepEqual(processes.map(({ name, settled, result }) => [name, settled, result]), [
    ['proxy', true, { code: null, signal: 'SIGTERM' }], ['uar', true, { code: 0, signal: null }],
  ]);
  assert.ok(processes.every(({ pid }) => Number.isSafeInteger(pid) && pid > 0));
  assert.notEqual(processes[0].pid, processes[1].pid);
}

function readCaseEvidence(caseId, scope = admittedRouting('control'), variant = readVariant(scope, caseId),
  expectedBinding = `${caseId}/case/local-exact-choice`) {
  const { source, lineage } = scope;
  const { path, sha256 } = variant.inputs.caseJson;
  const report = source.readJson(path, sha256);
  const { expandedName, commandId } = bindings[expectedBinding];
  const cases = report.flatMap(feature => feature.elements)
    .filter(row => row.name === expandedName && row.tags?.some(tag => tag.name === `@${caseId}`));
  assert.equal(cases.length, 1);
  assert.ok(cases[0].steps.every(row => row.result.status === 'passed'));
  const embeds = cases[0].steps.flatMap(step => step.embeddings ?? []);
  function observation(type) {
    const entries = embeds.filter(entry => entry.mime_type === type);
    assert.equal(entries.length, 1);
    return JSON.parse(Buffer.from(entries[0].data, 'base64').toString('utf8'));
  }
  const envelope = observation(evidenceMediaType);
  assert.deepEqual([envelope.binding, envelope.commandId, envelope.attempt], [expectedBinding, commandId, scope.fixture.attempt]);
  const evidence = envelope.observations;
  assert.deepEqual([evidence.caseId, evidence.contractDigest, evidence.candidateSourceSha256],
    [caseId, lineage.contractDigest, lineage.candidateSourceSha256]);
  const cleanup = observation(cleanupType);
  if (commandId === 'b4-case-routing-exact') assertExactChoiceCleanup(cleanup, evidence);
  else assert.deepEqual(cleanup, { clean: true });
  return { scope, variant, evidence, sha256 };
}

Then('the routing evidence rejects wrong-provider dispatch for R-01', controlTimeout, async function () {
  const { scope, variant, evidence, sha256 } = readCaseEvidence('R-01');
  assertSuccessfulChoice(evidence);
  assert.throws(() => assertSuccessfulChoice({ ...evidence, journals: { A: [], B: evidence.journals.A } }), assert.AssertionError);
  const wrongSavedModel = { provider_id: models.B[0], model_id: models.B[1] };
  assert.throws(() => assertSuccessfulChoice({ ...evidence, run: { ...evidence.run, effectiveModel: wrongSavedModel } }),
    assert.AssertionError);
  await attachEvidence(this, scope, variant, { caseId: 'R-01', caseReportSha256: sha256,
    rejectedWrongProvider: true, rejectedWrongSavedModel: true });
});

Then('the routing evidence rejects a generic refusal or any send for R-02', controlTimeout, async function () {
  const { scope, variant, evidence, sha256 } = readCaseEvidence('R-02');
  checkRefusalFalsifiers(assertRefusedChoice, evidence);
  assert.throws(() => assertRefusedChoice({ ...evidence, peerAfter: { ...evidence.peerAfter, A: evidence.peerAfter.A + 1 } }),
    assert.AssertionError);
  await attachEvidence(this, scope, variant, { caseId: 'R-02', caseReportSha256: sha256,
    rejectedGenericError: true, rejectedSend: true, rejectedUnjournaledArrival: true });
});

Then('both native hosts prove the saved conversation outcome for {string}', controlTimeout, async function (caseId) {
  assert.ok(['R-05', 'R-06'].includes(caseId));
  const scope = admittedRouting('case', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'protected-history');
  const { source, fixture, lineage } = scope;
  const corpus = source.readJson(variant.inputs.corpus.path, variant.inputs.corpus.sha256);
  const tokenizer = source.readBound(variant.inputs.cl100k_base.path, variant.inputs.cl100k_base.sha256);
  const receipts = 'target/runtime-harness-gap-closure/b4-build/receipts';
  const physicalStart = 'macos/controller/b4-case-routing';
  const signal = AbortSignal.timeout(20_000);
  const readPrivate = async path => {
    const bytes = await readGraphRecord(source.insideRoot(path), signal);
    assert.ok(bytes, `Missing owned protected routing evidence at ${path}`);
    return bytes;
  };
  const venues = await Promise.all(['macos', 'linux'].map(async venue => {
    const reservationId = `${venue}/${caseId}/unshared-predicate-actions`;
    const stem = `${receipts}/protected-routing-${venue}-${caseId}`;
    const receipt = await readPrivate(`${stem}.json`);
    const record = JSON.parse(receipt);
    assert.deepEqual([record.kind, record.venue, record.caseId, record.attemptId, record.physicalStart, record.reservationId,
      record.contractDigest, record.candidateSourceSha256, record.corpusSha256],
    ['uar.b4-protected-routing-native/v1', venue, caseId, fixture.attemptId, physicalStart, reservationId,
      lineage.contractDigest, lineage.candidateSourceSha256, variant.inputs.corpus.sha256]);
    assert.deepEqual(record.cleanup, { runtimeClosed: true, storeRetired: true, peersClosed: ['A', 'B'] });
    const claim = await readPrivate(`${receipts}/protected-routing-store-${venue}-${caseId}.started.json`);
    assert.equal(sha(claim), record.storeClaimSha256);
    const observedClaim = JSON.parse(claim);
    assert.deepEqual([observedClaim.physicalStart, observedClaim.reservationId, observedClaim.attemptId,
      observedClaim.contractDigest, observedClaim.candidateSourceSha256, observedClaim.input.sha256],
    [physicalStart, reservationId, fixture.attemptId, lineage.contractDigest, lineage.candidateSourceSha256, variant.inputs.corpus.sha256]);
    assert.equal(record.store.storeId, observedClaim.store.id);
    const grant = fixture.protectedRoutingStores.find(row => row.reservationId === reservationId);
    assert.deepEqual([observedClaim.store.docker, observedClaim.store.image], [grant.docker, grant.databaseImage]);
    const builds = await Promise.all([venue === 'macos' ? 'macos-build-postgres' : 'build-postgres', 'build-external-identity-provider']
      .map(async commandId => {
        const observed = JSON.parse(await readPrivate(graphBuildObservationPath(venue, commandId)));
        assert.deepEqual(observed.lineage, { venue, attemptId: fixture.attemptId, ...lineage });
        assert.deepEqual([observed.observation.physicalStart, observed.observation.exitCode, observed.observation.childSettled],
          [`${venue}/${commandId}`, 0, true]);
        return observed.observation.artifactSha256;
      }));
    assert.deepEqual([record.runtimeBinarySha256, record.identityBinarySha256], builds);
    assert.match(record.runtimeConfigSha256, /^[a-f0-9]{64}$/);
    const wires = {
      A: await readPrivate(`${stem}.prepared-a.json`),
      B: await readPrivate(`${stem}.${caseId === 'R-05' ? 'provider-b' : 'prepared-b'}.json`),
    };
    return { record, wires, receiptSha256: sha(receipt) };
  }));
  const records = venues.map(({ record }) => record);
  const verified = protectedRoutingObservations({ records, corpus, tokenizer,
    readWire: (record, letter) => venues.find(row => row.record === record).wires[letter] });
  await attachEvidence(this, scope, variant, { caseId, ...lineage, venues: records.map(({ venue, owner, inventory, store }, index) => ({
    venue, owner, inventory, store, receiptSha256: venues[index].receiptSha256, verification: verified[index],
  })) });
  await this.attach(JSON.stringify({ clean: true }), cleanupType);
});

Then('the guarded saved conversation outcomes prove the paired control for {string}', controlTimeout, async function (caseId) {
  assert.ok(['R-05', 'R-06'].includes(caseId));
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'protected-history');
  const read = scenarioId => readGraphCasePredecessor({ fixture: scope.fixture, inputs: variant.inputs,
    scenarioId, commandId: 'b4-case-routing' });
  const fitting = read('R-05');
  const overflow = read('R-06');
  assert.deepEqual([fitting.binding, overflow.binding], ['R-05/case/protected-history', 'R-06/case/protected-history']);
  checkProtectedRoutingPair(fitting.evidence, overflow.evidence);
  await attachEvidence(this, scope, variant, { caseId, ...scope.lineage, caseReportSha256: variant.inputs.caseMessages.sha256,
    counterpart: caseId === 'R-05' ? 'R-06' : 'R-05', profilesMatched: true });
});

Then('the owner can inspect a completed turn without seeing protected prompt text', { timeout: 1_800_000 }, async function () {
  const caseId = 'PROMPT-01';
  const scope = admittedRouting('case', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'redacted-turn-manifest');
  const builds = readGraphVenueBuilds({ inputs: variant.inputs, fixture: scope.fixture, commands: scope.freeze.packet,
    read: scope.source.readBound });
  const signal = AbortSignal.timeout(1_790_000);
  const venues = await requestPromptAudit({ scope, builds, signal });
  assert.deepEqual(venues.map(row => row.venue), ['macos', 'linux']);
  assert.notEqual(venues[0].run.id, venues[1].run.id);
  for (const observation of venues) checkPromptAudit(observation);
  await attachEvidence(this, scope, variant, { caseId, ...scope.lineage, venues });
});

Then('the guarded turn evidence rejects a missing policy or exposed prompt text', controlTimeout, async function () {
  const caseId = 'PROMPT-01';
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'redacted-turn-manifest');
  const { binding, evidence } = readGraphCasePredecessor({ fixture: scope.fixture, inputs: variant.inputs, scenarioId: caseId,
    commandId: 'b4-case-routing' });
  assert.equal(binding, 'PROMPT-01/case/redacted-turn-manifest');
  assert.deepEqual(evidence.venues.map(row => row.venue), ['macos', 'linux']);
  for (const observed of evidence.venues) {
    checkPromptAudit(observed);
    const missing = structuredClone(observed);
    missing.live = missing.live.filter(row => row.data.artifact_type !== 'effective_run_policy');
    missing.stored = missing.stored.filter(row => row.data.artifact_type !== 'effective_run_policy');
    assert.throws(() => checkPromptAudit(missing), assert.AssertionError);
    for (const markers of [[promptAuditCanaries.instruction, promptAuditCanaries.evidence], [promptAuditCanaries.tool]]) {
      const leaked = structuredClone(observed);
      for (const events of [leaked.live, leaked.stored]) {
        const artifact = events.find(row => row.data.artifact_type === 'turn_manifest');
        const parsed = JSON.parse(artifact.data.content);
        parsed.fragments[0].content = markers.join(' ');
        artifact.data.content = JSON.stringify(parsed);
        assert.deepEqual(promptAuditLeakedMarkers(events), markers);
      }
      assert.throws(() => checkPromptAudit(leaked), /Protected prompt text appeared in an owner artifact/);
    }
  }
  await attachEvidence(this, scope, variant, { caseId, ...scope.lineage, caseReportSha256: variant.inputs.caseMessages.sha256,
    rejectedMissingPolicy: true, rejectedProtectedMarkerCount: Object.keys(promptAuditCanaries).length });
});

function checkRefusalFalsifiers(check, evidence) {
  check(evidence);
  assert.throws(() => check({ ...evidence, error: 'Selected model is disabled or unverified' }), assert.AssertionError);
  assert.throws(() => check({ ...evidence, journals: { A: [{ model: models.A[1], inputObserved: true }], B: [] } }), assert.AssertionError);
}

function readSettledRouting(scope, variant, sourceBinding) {
  const settled = settledRouting.get(`${scope.id}/${sourceBinding}`);
  assert.ok(settled, 'The guarded command has no completed owned routing proof');
  assert.deepEqual(settled.lineage, scope.lineage);
  assert.equal(settled.attempt, scope.fixture.attempt);
  assert.equal(settled.observations.buildSha256, variant.inputs.macos.sha256);
  return { ...settled.observations, sourceBinding, sourceCleanupComplete: true };
}

function providerCursors(world) {
  return Object.fromEntries(Object.entries(world.journals).map(([letter, rows]) => [letter, rows.length]));
}

function journalAdvance(world, before) {
  return Object.fromEntries(Object.entries(world.journals).map(([letter, rows]) => [letter, rows.slice(before[letter])]));
}

async function setupRoute(world, letter, fail = false) {
  const before = providerCursors(world);
  world.failPrimary = fail;
  let result;
  let run;
  try {
    result = await routedRun(world, identity(letter));
    run = await observeRun(world, result, fail ? 'error' : 'done', fail ? '' : letter === 'A' ? world.answer : world.fallbackAnswer);
  } finally {
    world.failPrimary = false;
  }
  if (fail) assertFailedRun(run, result.body.run_id);
  else assertCompletedRun(run, result.body.run_id);
  assert.equal(run.agentId, world.agentId);
  const journal = journalAdvance(world, before);
  assert.deepEqual(journal, { A: [], B: [], [letter]: [{ model: models[letter][1], inputObserved: true,
    ...(fail && { httpStatus: 503 }) }] });
  world.setupRoutes.push({ destination: identity(letter), sessionId: result.sessionId, run, journal });
}

async function routingHealth(world) {
  const { providers } = await json(world, '/api/uar/providers/health');
  return { A: providers[models.A[0]], B: providers[models.B[0]] };
}

function assertHealth(health, cooled) {
  assert.equal(health.B?.healthy, true, 'B must have a successful same-process health observation');
  assert.equal(health.B.consecutive_errors, 0);
  assert.equal(health.A?.healthy, !cooled);
  assert.equal(health.A.consecutive_errors, cooled ? cooldown.errorThreshold : 0);
  if (cooled) assert.ok(health.A.cooldown_remaining_secs > 0 && health.A.cooldown_remaining_secs <= cooldown.seconds);
}

Given('a disposable runtime with a registered agent preferring A with fallback B for {string} in the {string} arm', caseTimeout, async function (caseId, mode) {
  assert.equal(caseId, 'ROUTE-HIST-01');
  assert.ok(['case', 'control'].includes(mode));
  await startRoutingFixture.call(this, caseId, { mode, group: 'routing', variantId: 'preferred-cooldown', preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'cooldown');
  this.cooldownPolicy = registered.policy.provider;
  this.setupRoutes = [];
  await setupRoute(this, 'A');
  await setupRoute(this, 'B');
  this.healthyBaseline = await routingHealth(this);
  assertHealth(this.healthyBaseline, false);
});

Given('a controlled failure puts A into host cooldown', caseTimeout, async function () {
  await setupRoute(this, 'A', true);
  assertHealth(await routingHealth(this), true);
});

When('I start a fresh implicit governed run', caseTimeout, async function () {
  this.healthBefore = await routingHealth(this);
  this.cursors = providerCursors(this);
  this.result = await routedRun(this);
  assert.ok(this.setupRoutes.every(route => route.run.id !== this.result.body.run_id
    && route.sessionId !== this.result.sessionId), 'The measured run reused a setup run or session');
});

Then('only model {string} serves the completed run while A is {string}', caseTimeout, async function (chosen, primaryState) {
  const cooled = this.routingScope.mode === 'case';
  assert.deepEqual([chosen, primaryState], cooled ? ['B', 'in cooldown'] : ['A', 'healthy']);
  const run = await observeRun(this, this.result, 'done', cooled ? this.fallbackAnswer : this.answer);
  const healthAfter = await routingHealth(this);
  const journals = journalAdvance(this, this.cursors);
  this.observedCursors = providerCursors(this);
  const observations = { caseId: 'ROUTE-HIST-01', ...this.lineage,
    buildSha256: this.buildSha256, verified: this.verified, agentId: this.agentId, providerPolicy: this.cooldownPolicy,
    healthyBaseline: this.healthyBaseline, setupRoutes: this.setupRoutes, healthBefore: this.healthBefore, healthAfter,
    sessionId: this.result.sessionId, run, cursors: this.cursors, journals };
  await attachEvidence(this, this.routingScope, this.routingVariant, observations);
  assertHealth(this.healthBefore, cooled);
  assertHealth(healthAfter, cooled);
  assertCompletedRun(run, this.result.body.run_id);
  assert.equal(run.agentId, this.agentId);
  assert.deepEqual(journals, { A: [], B: [], [chosen]: [{ model: models[chosen][1], inputObserved: true }] });
  this.settledRoutingObservation = observations;
});

Then('the settled cooldown routing evidence proves R-03 in the {string} arm', controlTimeout, async function (mode) {
  assert.ok(['case', 'control'].includes(mode));
  const scope = admittedRouting(mode, 'routing', 'R-03');
  const variant = readVariant(scope, 'R-03', 'preferred-cooldown');
  const observations = readSettledRouting(scope, variant, `ROUTE-HIST-01/${mode}/preferred-cooldown`);
  await attachEvidence(this, scope, variant, { ...observations, caseId: 'R-03' });
});

function rootAttempts(events, runId, project = attempt => attempt) {
  return events.flatMap(({ eventName, data }) => {
    if (eventName !== 'agui.artifact' || data?.artifact_type !== 'attempt_manifest') return [];
    assert.equal(data.request_id, runId);
    const attempt = JSON.parse(data.content);
    assert.match(attempt.attempt_id, /^[A-Za-z0-9_.-]+$/);
    assert.equal(data.metadata.attempt_id, attempt.attempt_id);
    return ['primary', 'retry', 'fallback'].includes(attempt.attempt_kind) ? [project(attempt, data)] : [];
  });
}

async function readOwnerAttempts(world, runId, project) {
  const history = await json(world, `/api/uar/runs/${runId}/events?after=0`);
  assert.equal(history.runId, runId);
  assert.equal(history.gapReason, null);
  return { attempts: rootAttempts(history.events, runId, project), retention: history.retention,
    terminal: history.events.at(-1)?.eventName, error: history.events.find(({ eventName }) => eventName === 'agui.error')?.data };
}

async function readPrimaryAttempt(world, runId) {
  const { attempts, error } = await readOwnerAttempts(world, runId);
  assert.equal(attempts.length, 1);
  assert.equal(attempts[0].attempt_kind, 'primary');
  return { attempt: attempts[0], error };
}

function assertFallbackFit({ run, attempts, journals, small, fitting, protectedRecords, saved, smallReadiness, policy, shortRun, probe }) {
  assertCompletedRun(run, run.id);
  assertCompletedRun(shortRun, shortRun.id);
  assert.deepEqual([probe.A.length, probe.M.length, probe.B.length, probe.M[0]?.inputObserved], [0, 1, 0, true]);
  for (const state of [smallReadiness.before, smallReadiness.after]) {
    assert.deepEqual([state?.healthy, state?.consecutive_errors, state?.cooldown_remaining_secs], [true, 0, null]);
  }
  assert.ok(small.protectedTextTokens > small.contextTokens);
  const smallRoute = smallerFallback.join('/');
  assert.deepEqual(policy.fallbacks.map(route => `${route.provider}/${route.model}`), [smallRoute, identity('B')]);
  assert.deepEqual(attempts.map(row => [row.destination_model, row.attempt_kind, row.outcome, row.submission]), [
    [identity('A'), 'primary', 'opening_failed', 'submitted'],
    [smallRoute, 'fallback', 'local_refusal', 'not_submitted'],
    [identity('B'), 'fallback', 'completed', 'submitted'],
  ]);
  assert.equal(attempts[0].failure_code, 'provider_overloaded');
  assert.ok(['context_overflow', 'protected_history_overflow'].includes(attempts[1].failure_code));
  assert.equal(attempts[1].final_wire, null);
  assert.deepEqual([journals.A.length, journals.M.length, journals.B.length], [1, 0, 1]);
  assert.equal(journals.A[0].httpStatus, 503);
  assert.ok(journals.A[0].arrival < journals.B[0].arrival);
  for (const [letter, attempt] of [['A', attempts[0]], ['B', attempts[2]]]) {
    const [wire] = journals[letter];
    assert.deepEqual([wire.model, wire.inputObserved, wire.protectedRecords], [models[letter][1], true, protectedRecords]);
    assert.deepEqual([attempt.final_wire.serialized_sha256, attempt.final_wire.serialized_bytes], [wire.wireSha256, wire.wireBytes]);
  }
  const [wire] = journals.B;
  const fit = attempts[2].context_fit;
  assert.deepEqual([fit.context_window, fit.reserved_output_tokens, wire.twoOutputLimits], [fitting.contextTokens, wire.outputLimit, false]);
  assert.ok(Number.isSafeInteger(wire.outputLimit) && wire.outputLimit > 0 && wire.outputLimit <= fitting.outputTokens);
  assert.ok(Number.isSafeInteger(wire.wireTokens) && wire.wireTokens > 0 && wire.wireTokens + wire.outputLimit <= fitting.contextTokens);
  assert.deepEqual([saved.before.records, saved.after.records], [protectedRecords, protectedRecords]);
  assert.equal(new Set(saved.before.ids).size, protectedRecords.length);
  assert.ok(saved.before.ids.every(id => typeof id === 'string' && id.length > 0));
  assert.deepEqual(saved.after.ids, saved.before.ids);
}

Then('failover skips the healthy model that cannot fit the saved tool results', caseTimeout, async function () {
  const caseId = 'ROUTE-HIST-02';
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId: 'protected-fallback-fit', preferred: 'A' });
  const { corpus, cl100k_base: tokenizer } = this.routingVariant.inputs;
  const { messages, input } = JSON.parse(this.routingScope.verifyInput(corpus.path, corpus.sha256));
  this.countFitWire = createCl100kWireCounter(this.routingScope.verifyInput(tokenizer.path, tokenizer.sha256));
  const protectedRecords = protectedToolRecords(messages);
  assert.deepEqual(protectedRecords.map(row => row.role), ['assistant', 'tool', 'tool']);
  assert.deepEqual(protectedRecords[0].callIds, protectedRecords.slice(1).map(row => row.callId));
  assert.ok(protectedRecords.slice(1).every(row => row.adjacent));
  const tail = messages.findLast(row => row.role === 'tool').content.match(/(?: x)+$/)?.[0];
  const protectedTextTokens = this.countFitWire(tail);
  assert.equal(protectedTextTokens, tail.length / 2);
  const registered = await registerPreferredAgent(this, 'fallback-fit', null, [], { fallbacks: ['M', 'B'] });
  const { providers } = await json(this, '/api/uar/providers/enabled');
  const limits = ([provider, modelId], context, output) => {
    const model = providers.find(row => row.id === provider)?.models.find(row => row.id === modelId);
    assert.deepEqual([model?.enabled, model?.context_window, model?.max_output_tokens], [true, context, output]);
    return { contextTokens: model.context_window, outputTokens: model.max_output_tokens };
  };
  const small = limits(smallerFallback, smallerContextTokens, smallerOutputTokens);
  const fitting = limits(models.B, 32768, fittingOutputTokens);
  const health = async () => (await json(this, '/api/uar/providers/health')).providers[smallerFallback[0]];

  const beforeProbe = providerCursors(this);
  const short = await routedRun(this, identity('M', this.routingModels));
  const shortRun = await observeRegisteredRun(this, short, registered, 'done', this.answer);
  assertCompletedRun(shortRun, short.body.run_id);
  const probe = journalAdvance(this, beforeProbe);
  assert.deepEqual([probe.A.length, probe.M.length, probe.B.length, probe.M[0]?.inputObserved], [0, 1, 0, true]);

  const sessionId = randomUUID();
  const seedInput = `routing-fallback-import-${randomUUID()}`;
  this.input = seedInput;
  const seeded = await request(this, '/api/uar/runs', { agent_id: registered.id, model: identity('A'), session_id: sessionId,
    input: seedInput, history: { session_id: sessionId, messages } });
  const seed = { status: seeded.status, body: await seeded.json(), sessionId };
  assert.deepEqual([seed.body.history, seed.body.seeded_messages], ['seeded', messages.length]);
  const seedRun = await observeRegisteredRun(this, seed, registered, 'done', this.answer);
  assertCompletedRun(seedRun, seed.body.run_id);
  const readSaved = async () => {
    const session = await json(this, `/api/uar/sessions/${sessionId}`);
    assert.equal(session.id, sessionId);
    const rows = protectedToolRecords(session.messages, session.message_metadata);
    return { records: rows.map(({ id, ...record }) => record), ids: rows.map(row => row.id) };
  };
  const beforeSaved = await readSaved();
  const beforeHealth = await health();

  const cursors = providerCursors(this);
  this.failPrimary = true;
  const result = await routedRun(this, undefined, sessionId, input);
  assert.equal(result.body.effective_target, undefined);
  const run = await observeRegisteredRun(this, result, registered, 'done', this.fallbackAnswer);
  assert.notEqual(run.id, seedRun.id);
  const { attempts } = await readOwnerAttempts(this, run.id);
  const afterSaved = await readSaved();
  const afterHealth = await health();
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  const evidence = { caseId, ...this.lineage, buildSha256: this.buildSha256, run, attempts, journals, shortRun, probe,
    corpusSha256: corpus.sha256, tokenizerSha256: tokenizer.sha256, policy: registered.policy.provider, protectedRecords,
    small: { ...small, protectedTextTokens }, fitting,
    saved: { before: beforeSaved, after: afterSaved }, smallReadiness: { before: beforeHealth, after: afterHealth } };
  assertFallbackFit(evidence);
  await attachEvidence(this, this.routingScope, this.routingVariant, evidence);
});

Then('the retained fallback-fit evidence rejects a wrong order, reason, send or missing record', controlTimeout, async function () {
  const caseId = 'ROUTE-HIST-02';
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'protected-fallback-fit');
  const { evidence, sha256 } = readCaseEvidence(caseId, scope, variant, 'ROUTE-HIST-02/case/protected-fallback-fit');
  assertFallbackFit(evidence);
  const mutations = {
    order: copy => { [copy.attempts[1], copy.attempts[2]] = [copy.attempts[2], copy.attempts[1]]; },
    reason: copy => { copy.attempts[1].failure_code = 'provider_overloaded'; },
    unexpectedSend: copy => { copy.journals.M.push(copy.journals.B[0]); },
    lostRecord: copy => { copy.journals.B[0].protectedRecords.pop(); },
    interruptedGroup: copy => { copy.journals.B[0].protectedRecords[1].adjacent = false; },
    alteredCallContent: copy => { copy.journals.B[0].protectedRecords[0].contentSha256 = sha('changed'); },
  };
  for (const change of Object.values(mutations)) {
    const copy = structuredClone(evidence);
    change(copy);
    assert.throws(() => assertFallbackFit(copy), assert.AssertionError);
  }
  await attachEvidence(this, scope, variant, { caseId, caseReportSha256: sha256, rejected: Object.keys(mutations) });
});

function exactPromptProfile(world, letter, connectionFingerprint, arm) {
  const [provider, model] = world.routingModels[letter];
  const endpoint = new URL(world.peers[letter].baseUrl);
  assert.ok(endpoint.protocol === 'http:' && endpoint.hostname === '127.0.0.1' && endpoint.port
    && endpoint.pathname === '/v1' && !endpoint.username && !endpoint.password && !endpoint.search && !endpoint.hash);
  const endpointKind = 'b4-owned-chat';
  const modelRevision = 'b4-prompt-model-v1';
  const fallback = arm === 'fallback-preparation' ? fallbackPreparations[letter] : undefined;
  const settings = arm === 'verified-family' ? { thinking: familyThinking }
    : fallback ? { temperature: fallback.temperature } : undefined;
  const variant = fallback ? `fallback-${letter.toLowerCase()}` : arm;
  return {
    destination: { model: identity(letter, world.routingModels), endpoint: endpoint.href, connection_fingerprint: connectionFingerprint },
    endpoint_kind: endpointKind, model_revision: modelRevision, wire_model: model,
    profile_id: 'b4-required-instructions', profile_revision: `b4-required-instructions-${variant}-v1`,
    settings_revision: fallback ? `b4-prompt-settings-${variant}-v1` : 'b4-prompt-settings-v1',
    allowed_request_fields: ['model', 'messages', 'stream', 'stream_options', 'max_completion_tokens', ...Object.keys(settings ?? {})],
    template: { id: 'b4-required-instructions-template', revision: `b4-prompt-template-${variant}-v1`, layout: 'plain',
      selector: { scope: 'exact', provider_id: provider, model_id: model, endpoint_kind: endpointKind, model_revision: modelRevision },
      required_slots: arm === 'missing-section' ? ['host_instructions', 'required_evidence'] : ['host_instructions'],
      supported_roles: arm === 'unsupported-role' ? ['user', 'assistant', 'tool'] : ['system', 'user', 'assistant', 'tool'],
      wire_contract_id: 'openai-compatible-chat-v1' },
    ...(settings && { exact_settings: settings }),
    context_tokens: fallback?.context ?? 8192, output_tokens: fallback?.output ?? 1024,
    additional_reasoning_tokens: 0, count_uncertainty_tokens: 0,
    output_ceiling: 'max_completion_tokens',
  };
}

async function installExactPromptProfiles(world, registered, profiles) {
  const agentRevision = registered.extensions['uar.catalog'].revision;
  const bytes = Buffer.from(JSON.stringify({ schema_version: 1, agents: [{ agent_id: registered.id,
    agent_revision: agentRevision, exact_preparations: profiles }] }));
  const path = join(world.runtime.root, 'required-prompt-profile.json');
  const policySha256 = sha(bytes);
  const read = path => readFile(path, { signal: world.work });
  const runtimeConfig = sha(await read(world.runtime.configPath));
  await writeFile(path, bytes, { flag: 'wx', mode: 0o400, signal: world.work });
  const predecessorPid = world.runtime.uarPid;
  const replacementPid = await world.runtime.restartUar(undefined, {
    UAR_ROUTING_POLICY_MANIFEST: path, UAR_ROUTING_POLICY_SHA256: policySha256,
  });
  const restart = world.runtime.lastUarRestart;
  assert.ok(replacementPid !== predecessorPid && replacementPid === world.runtime.uarPid && world.runtime.uarAlive());
  assert.deepEqual([restart.predecessorPid, restart.replacementPid], [predecessorPid, replacementPid]);
  assert.ok(restart.shutdownMarker);
  assert.deepEqual(restart.storeBefore, restart.storeAfter);
  assert.equal(sha(await read(path)), policySha256);
  assert.equal(sha(await read(world.runtime.configPath)), runtimeConfig);
  const observed = await json(world, `/api/agents/${registered.id}`);
  assert.deepEqual([observed.extensions['uar.catalog'].revision, observed.prompt, observed.policy.provider],
    [agentRevision, registered.prompt, registered.policy.provider]);
  assert.deepEqual(await verifiedModels(world), world.verified);
  return { policySha256, runtimeConfig, restart };
}

async function qualifyPromptDestination(world, registered, letter) {
  const setupCursors = providerCursors(world);
  const destination = identity(letter, world.routingModels);
  const probe = await routedRun(world, destination, randomUUID(), `prompt-profile-qualification-${randomUUID()}`);
  const probeRun = await observeRun(world, probe, 'done', letter === 'A' ? world.answer : world.fallbackAnswer);
  assertCompletedRun(probeRun, probe.body.run_id);
  assert.equal(probeRun.agentId, registered.id);
  const settled = journalAdvance(world, setupCursors);
  assert.equal(settled[letter].length, 1);
  assert.equal(settled[letter][0].model, world.routingModels[letter][1]);
  assert.equal(settled[letter][0].inputObserved, true);
  assert.equal(settled[letter][0].instructionObserved, true);
  assert.deepEqual(settled[letter === 'A' ? 'B' : 'A'], []);
  const { attempt } = await readPrimaryAttempt(world, probeRun.id);
  assert.deepEqual([attempt.destination_model, attempt.submission, attempt.outcome], [destination, 'submitted', 'completed']);
  assert.match(attempt.connection_fingerprint, /^[a-f0-9]{64}$/);
  return { runId: probeRun.id, sessionId: probe.sessionId, connectionFingerprint: attempt.connection_fingerprint };
}

function assertFallbackPreparation({ run, admittedRunId, qualifications, attempts, journals, inputParts }) {
  assertCompletedRun(run, admittedRunId);
  assert.deepEqual(attempts.map(row => [row.attempt_kind, row.outcome, row.submission]),
    [['primary', 'opening_failed', 'submitted'], ['fallback', 'completed', 'submitted']]);
  assert.equal(attempts[0].failure_code, 'provider_overloaded');
  assert.notEqual(attempts[0].attempt_id, attempts[1].attempt_id);
  assert.notEqual(qualifications.A.connectionFingerprint, qualifications.B.connectionFingerprint);
  assert.deepEqual(Object.values(journals).map(rows => rows.length), [1, 1]);
  assert.ok(journals.A[0].arrival < journals.B[0].arrival);
  assert.equal(journals.A[0].httpStatus, 503);
  assert.equal(journals.B[0].httpStatus, undefined);
  assert.notEqual(journals.A[0].wireSha256, journals.B[0].wireSha256);
  for (const [index, letter] of ['A', 'B'].entries()) {
    const observed = journals[letter][0];
    const { context, output, temperature } = fallbackPreparations[letter];
    const attempt = attempts[index];
    const variant = `fallback-${letter.toLowerCase()}`;
    assert.deepEqual([attempt.destination_model, attempt.connection_fingerprint, attempt.profile?.id,
      attempt.profile?.revision, attempt.template?.revision, attempt.settings_revision],
    [identity(letter), qualifications[letter].connectionFingerprint, 'b4-required-instructions',
      `b4-required-instructions-${variant}-v1`, `b4-prompt-template-${variant}-v1`, `b4-prompt-settings-${variant}-v1`]);
    assert.deepEqual([observed.model, observed.inputObserved, observed.instructionObserved, observed.temperature, observed.outputLimit],
      [models[letter][1], true, true, temperature, output]);
    assert.deepEqual(observed.userParts, [inputParts]);
    const allowedFields = ['model', 'messages', 'stream', 'stream_options', 'max_completion_tokens', 'temperature'];
    assert.ok(observed.wireFields.every(field => allowedFields.includes(field)));
    const wire = attempt.final_wire;
    assert.deepEqual([wire.serialized_sha256, wire.serialized_bytes, wire.count_quality, wire.counting_revision,
      wire.reserved_output_tokens, wire.output_ceiling_enforced, wire.fit_guarantee],
    [observed.wireSha256, observed.wireBytes, 'exact', 'exact-cl100k-json-v1', output, true, true]);
    assert.equal(wire.counted_input_tokens, observed.countedInputTokens);
    assert.ok(Number.isSafeInteger(observed.countedInputTokens) && observed.countedInputTokens > 0
      && observed.countedInputTokens + output <= context);
  }
}

Then('an opening failure causes the fallback to prepare the original request', caseTimeout, async function () {
  const caseId = 'PROMPT-02';
  const variantId = 'fallback-preparation';
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId, preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'fallback-profile', null, [requiredPromptInstruction]);
  assert.deepEqual(registered.prompt.instructions, [requiredPromptInstruction]);
  const qualifications = { A: await qualifyPromptDestination(this, registered, 'A'),
    B: await qualifyPromptDestination(this, registered, 'B') };
  const profiles = Object.entries(qualifications).map(([letter, probe]) =>
    exactPromptProfile(this, letter, probe.connectionFingerprint, variantId));
  const startup = await installExactPromptProfiles(this, registered, profiles);
  const { path, sha256 } = this.routingVariant.inputs.cl100k_base;
  this.countPromptWire = createCl100kWireCounter(this.routingScope.verifyInput(path, sha256));
  const cursors = providerCursors(this);
  const input = `prompt-profile-failover-${randomUUID()}`;
  this.failPrimary = true;
  let result;
  let run;
  try {
    result = await routedRun(this, undefined, randomUUID(), input);
    run = await observeRegisteredRun(this, result, registered, 'done', this.fallbackAnswer);
  } finally {
    this.failPrimary = false;
  }
  assert.ok(Object.values(qualifications).every(probe => probe.runId !== run.id && probe.sessionId !== result.sessionId));
  const { attempts } = await readOwnerAttempts(this, run.id);
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  const evidence = { caseId, ...this.lineage, buildSha256: this.buildSha256, ...startup,
    tokenizerSha256: sha256, providerPolicy: registered.policy.provider, qualifications, cursors, run, admittedRunId: result.body.run_id,
    attempts, journals, inputParts: summarize(input) };
  assertFallbackPreparation(evidence);
  await attachEvidence(this, this.routingScope, this.routingVariant, evidence);
});

Then('the guarded fallback evidence rejects borrowed preparation', controlTimeout, async function () {
  const caseId = 'PROMPT-02';
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'fallback-preparation');
  const { evidence, sha256 } = readCaseEvidence(caseId, scope, variant, 'PROMPT-02/case/fallback-preparation');
  assertFallbackPreparation(evidence);
  const mutations = {
    borrowedTemplate: (primary, fallback) => { fallback.template = primary.template; },
    borrowedSettings: (primary, fallback) => { fallback.settings_revision = primary.settings_revision; },
    borrowedBudget: (primary, fallback) => { fallback.final_wire.reserved_output_tokens = primary.final_wire.reserved_output_tokens; },
    unprovenCounting: (_primary, fallback) => { fallback.final_wire.counting_revision = 'approximate-cl100k-json-v1'; },
  };
  for (const change of Object.values(mutations)) {
    const copy = structuredClone(evidence);
    change(...copy.attempts);
    assert.throws(() => assertFallbackPreparation(copy), assert.AssertionError);
  }
  await attachEvidence(this, scope, variant, { caseId, ...scope.lineage, caseReportSha256: sha256,
    rejected: Object.keys(mutations) });
});

function assertManifestRetry({ run, admittedRunId, attempts, liveAttempts, archive, restart, profiles, journals, inputParts }) {
  assertCompletedRun(run, admittedRunId);
  assert.deepEqual(attempts, liveAttempts);
  assert.deepEqual([archive.attempts, archive.retention, archive.terminal, archive.error],
    [attempts, 'durable-archive', 'agui.done', undefined]);
  assert.notEqual(restart.predecessorPid, restart.replacementPid);
  assert.deepEqual(restart.storeBefore, restart.storeAfter);
  assert.ok(restart.shutdownMarker);
  assert.deepEqual(attempts.map(({ attempt_kind, destination_model, outcome, submission }) => [attempt_kind, destination_model, outcome, submission]), [
    ['primary', identity('A'), 'opening_failed', 'submitted'],
    ['retry', identity('A'), 'opening_failed', 'submitted'],
    ['fallback', identity('B'), 'completed', 'submitted'],
  ]);
  assert.equal(new Set(attempts.map(attempt => attempt.attempt_id)).size, 3);
  assert.equal(new Set(attempts.map(attempt => attempt.artifactId)).size, 3);
  assert.deepEqual([journals.A.length, journals.B.length], [2, 1]);
  const received = [...journals.A, ...journals.B];
  assert.ok(received[0].arrival < received[1].arrival && received[1].arrival < received[2].arrival);
  assert.ok(journals.A.every(row => row.roleOnlyCut === true && row.reportedUsage === undefined));
  assert.ok(attempts.slice(0, 2).every(attempt => ['provider_transport_failed', 'provider_stream_failed'].includes(attempt.failure_code)));
  assert.deepEqual(attempts.slice(0, 2).map(attempt => attempt.actual_usage), [{ status: 'unknown' }, { status: 'unknown' }]);
  const { status, input_tokens, output_tokens } = attempts[2].actual_usage;
  const { prompt_tokens, completion_tokens } = journals.B[0].reportedUsage;
  assert.deepEqual([status, input_tokens, output_tokens], ['reported', prompt_tokens, completion_tokens]);
  assert.deepEqual(journals.B[0].reportedUsage, manifestReplyUsage);
  for (const [index, attempt] of attempts.entries()) {
    const letter = index < 2 ? 'A' : 'B';
    const profile = profiles[letter];
    const wire = received[index];
    assert.match(profile.endpointSha256, /^[a-f0-9]{64}$/);
    assert.deepEqual([attempt.destination_model, attempt.connection_fingerprint, attempt.profile?.revision,
      attempt.template?.revision, attempt.settings_revision], [profile.destination.model, profile.destination.connection_fingerprint,
      profile.profile_revision, profile.template.revision, profile.settings_revision]);
    assert.deepEqual([wire.model, wire.inputObserved, wire.instructionObserved, wire.userParts, wire.temperature],
      [models[letter][1], true, true, [inputParts], profile.exact_settings.temperature]);
    assert.ok(wire.wireFields.every(field => profile.allowed_request_fields.includes(field)));
    assert.deepEqual([attempt.final_wire.serialized_sha256, attempt.final_wire.serialized_bytes,
      attempt.final_wire.counted_input_tokens, attempt.final_wire.count_quality, attempt.final_wire.counting_revision,
      attempt.final_wire.reserved_output_tokens, attempt.final_wire.output_ceiling_enforced, attempt.final_wire.fit_guarantee, wire.outputLimit],
    [wire.wireSha256, wire.wireBytes, wire.countedInputTokens, 'exact', 'exact-cl100k-json-v1',
      profile.output_tokens, true, true, profile.output_tokens]);
    assert.ok(Number.isSafeInteger(wire.countedInputTokens) && wire.countedInputTokens > 0
      && wire.countedInputTokens + profile.output_tokens <= profile.context_tokens);
  }
}

Then('the owner retains distinct receipts for both failed opens and the fallback', caseTimeout, async function () {
  const caseId = 'MAN-02';
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId: 'retry-manifests', preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'retry-manifests', null, [requiredPromptInstruction]);
  const profiles = {};
  for (const letter of ['A', 'B']) {
    const probe = await qualifyPromptDestination(this, registered, letter);
    profiles[letter] = exactPromptProfile(this, letter, probe.connectionFingerprint, 'fallback-preparation');
  }
  const startup = await installExactPromptProfiles(this, registered, Object.values(profiles));
  const { path, sha256 } = this.routingVariant.inputs.cl100k_base;
  this.countPromptWire = createCl100kWireCounter(this.routingScope.verifyInput(path, sha256));
  const cursors = providerCursors(this);
  const input = `routing-retry-manifests-${randomUUID()}`;
  this.manifestRetryInput = input;
  const result = await routedRun(this, undefined, randomUUID(), input);
  const live = [];
  const run = await observeRegisteredRun(this, result, registered, 'done', this.fallbackAnswer, event => {
    if (event.eventName === 'agui.artifact' && event.data.artifact_type === 'attempt_manifest') live.push(event);
  });
  const canaries = [input, requiredPromptInstruction, registered.prompt.system, ...Object.values(this.peers).map(peer => peer.baseUrl)];
  const project = (attempt, data) => {
    const raw = JSON.stringify(data);
    assert.ok(canaries.every(canary => !raw.includes(canary)), 'An owner attempt artifact exposed a prompt body or endpoint');
    assert.equal(data.artifact_id, `attempt-manifest-${run.id}-${attempt.attempt_id}`);
    return { ...attempt, artifactId: data.artifact_id };
  };
  const liveAttempts = rootAttempts(live, run.id, project);
  const { attempts } = await readOwnerAttempts(this, run.id, project);
  this.observedCursors = providerCursors(this);
  const journals = journalAdvance(this, cursors);
  await this.runtime.restartUar();
  const archive = await readOwnerAttempts(this, run.id, project);
  const safeProfiles = Object.fromEntries(Object.entries(profiles).map(([letter, profile]) => {
    const { endpoint, ...destination } = profile.destination;
    return [letter, { ...profile, destination, endpointSha256: sha(endpoint) }];
  }));
  const evidence = { caseId, ...this.lineage, buildSha256: this.buildSha256, startup,
    profiles: safeProfiles, run, admittedRunId: result.body.run_id, attempts, liveAttempts, archive,
    restart: this.runtime.lastUarRestart, journals, inputParts: summarize(input) };
  assertManifestRetry(evidence);
  await attachEvidence(this, this.routingScope, this.routingVariant, evidence);
});

Then('the retained retry evidence rejects missing attempts, shared identities and borrowed usage', controlTimeout, async function () {
  const caseId = 'MAN-02';
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'retry-manifests');
  const { evidence, sha256 } = readCaseEvidence(caseId, scope, variant, 'MAN-02/case/retry-manifests');
  assertManifestRetry(evidence);
  const mutations = {
    missingFailedOpen: attempts => { attempts.shift(); },
    sharedAttemptId: ([primary, retry]) => { retry.attempt_id = primary.attempt_id; },
    sharedArtifactId: ([primary, retry]) => { retry.artifactId = primary.artifactId; },
    borrowedUsage: ([primary, , fallback]) => { primary.actual_usage = fallback.actual_usage; },
  };
  for (const change of Object.values(mutations)) {
    const copy = structuredClone(evidence);
    for (const attempts of [copy.attempts, copy.liveAttempts, copy.archive.attempts]) change(attempts);
    assert.throws(() => assertManifestRetry(copy), assert.AssertionError);
  }
  await attachEvidence(this, scope, variant, { caseId, caseReportSha256: sha256, rejected: Object.keys(mutations) });
});

Then('the exact model profile governs the {string} arm', caseTimeout, async function (arm) {
  assert.ok(['lookalike', 'profiled'].includes(arm));
  const caseId = 'PROMPT-04';
  const profiled = arm === 'profiled';
  await startRoutingFixture.call(this, caseId, { mode: profiled ? 'control' : 'case', group: 'routing', variantId: arm, preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'family-profile', null, [requiredPromptInstruction]);
  assert.deepEqual(registered.prompt.instructions, [requiredPromptInstruction]);
  const connections = { A: await qualifyPromptDestination(this, registered, 'A'),
    B: await qualifyPromptDestination(this, registered, 'B') };
  assert.notEqual(connections.A.connectionFingerprint, connections.B.connectionFingerprint);
  const match = profiled ? 'A' : 'B';
  const profile = exactPromptProfile(this, match, connections[match].connectionFingerprint, 'verified-family');
  const startup = await installExactPromptProfiles(this, registered, [profile]);

  const target = identity('A', this.routingModels);
  const input = `prompt-family-choice-${randomUUID()}`;
  const cursors = providerCursors(this);
  const result = await routedRun(this, target, randomUUID(), input);
  const run = await observeRegisteredRun(this, result, registered, profiled ? 'done' : 'error', profiled ? this.answer : '');
  assert.ok(Object.values(connections).every(probe => probe.runId !== run.id && probe.sessionId !== result.sessionId));
  const { attempt, error } = await readPrimaryAttempt(this, run.id);
  assert.deepEqual([attempt.destination_model, attempt.connection_fingerprint], [target, connections.A.connectionFingerprint]);
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  assert.deepEqual(journals.B, []);
  if (profiled) {
    assertCompletedRun(run, result.body.run_id);
    assert.deepEqual([attempt.profile?.id, attempt.profile?.revision, attempt.template?.revision, attempt.settings_revision,
      attempt.outcome, attempt.submission], [profile.profile_id, profile.profile_revision, profile.template.revision,
      profile.settings_revision, 'completed', 'submitted']);
    assert.equal(journals.A.length, 1);
    const [wire] = journals.A;
    assert.deepEqual([wire.model, wire.inputObserved, wire.instructionObserved, wire.thinking, wire.userParts],
      [familyModel, true, true, familyThinking, [summarize(input)]]);
    assert.ok(wire.wireFields.every(field => profile.allowed_request_fields.includes(field)));
    assert.deepEqual([wire.wireSha256, wire.wireBytes], [attempt.final_wire.serialized_sha256, attempt.final_wire.serialized_bytes]);
  } else {
    assertFailedRun(run, result.body.run_id);
    assert.equal(run.errorCode, 'DESTINATION_PREPARATION_FAILED');
    assert.equal(error?.message, `No exact request preparation for \`${target}\``);
    assert.deepEqual([attempt.profile, attempt.outcome, attempt.submission, attempt.final_wire],
      [null, 'local_refusal', 'not_submitted', null]);
    assert.deepEqual(journals.A, []);
  }
  await attachEvidence(this, this.routingScope, this.routingVariant, { caseId, ...this.lineage, arm, buildSha256: this.buildSha256,
    target, ownerProfile: { destination: profile.destination.model, revision: profile.profile_revision, settings: profile.exact_settings },
    ...startup, connections, verified: this.verified, cursors, journals, run, attempt });
});

Then('the exact prompt profile settles the {string} arm', caseTimeout, async function (arm) {
  assert.ok(['missing-section', 'unsupported-role', 'valid'].includes(arm));
  const caseId = 'PROMPT-05';
  const valid = arm === 'valid';
  await startRoutingFixture.call(this, caseId, { mode: valid ? 'control' : 'case', group: 'routing', variantId: arm, preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'prompt-profile', null, [requiredPromptInstruction]);
  assert.deepEqual(registered.prompt.instructions, [requiredPromptInstruction]);
  const probe = await qualifyPromptDestination(this, registered, 'A');
  const profile = exactPromptProfile(this, 'A', probe.connectionFingerprint, arm);
  const { policySha256, runtimeConfig, restart } = await installExactPromptProfiles(this, registered, [profile]);

  const cursors = providerCursors(this);
  const result = await routedRun(this, identity('A'), randomUUID(), `prompt-profile-measurement-${randomUUID()}`);
  const run = await observeRegisteredRun(this, result, registered, valid ? 'done' : 'error', valid ? this.answer : '');
  assert.notEqual(run.id, probe.runId);
  assert.notEqual(result.sessionId, probe.sessionId);
  const { attempt, error } = await readPrimaryAttempt(this, run.id);
  assert.deepEqual([attempt.destination_model, attempt.connection_fingerprint, attempt.profile?.id,
    attempt.profile?.revision, attempt.template?.id, attempt.template?.revision],
    [identity('A'), probe.connectionFingerprint, profile.profile_id, profile.profile_revision,
      profile.template.id, profile.template.revision]);
  assert.ok(attempt.fragments.some(fragment => fragment.section === 'host_instructions' && fragment.role === 'system'
    && fragment.authority === 'host' && fragment.retention === 'session'));
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  if (valid) {
    assertCompletedRun(run, result.body.run_id);
    assert.deepEqual([attempt.outcome, attempt.submission], ['completed', 'submitted']);
    assert.deepEqual(journals, { B: [], A: [{ model: models.A[1], inputObserved: true, instructionObserved: true,
      wireSha256: attempt.final_wire.serialized_sha256, wireBytes: attempt.final_wire.serialized_bytes }] });
  } else {
    assertFailedRun(run, result.body.run_id);
    assert.equal(run.errorCode, 'DESTINATION_PREPARATION_FAILED');
    const reason = arm === 'missing-section' ? /missing required slot `required_evidence`/ : /cannot represent role `system`/;
    assert.match(error?.message, reason);
    assert.deepEqual([attempt.outcome, attempt.submission, attempt.final_wire], ['local_refusal', 'not_submitted', null]);
    assert.deepEqual(journals, { A: [], B: [] });
  }
  await attachEvidence(this, this.routingScope, this.routingVariant, { caseId, ...this.lineage, buildSha256: this.buildSha256,
    arm, profileRevision: profile.profile_revision, requiredSlots: profile.template.required_slots,
    supportedRoles: profile.template.supported_roles, policySha256, runtimeConfig, restart, qualificationRunId: probe.runId,
    run, attemptId: attempt.attempt_id, outcome: attempt.outcome, submission: attempt.submission, journals });
});

Then('the registered zero cost ceiling prevents both provider sends', caseTimeout, async function () {
  const caseId = 'R-07';
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId: 'zero-cost', preferred: 'A' });
  const contract = this.routingVariant.inputs.contract;
  const { routingCases } = this.routingScope.source.readJson(contract.path, contract.sha256);
  const frozen = routingCases.find(row => row.id === 'R07');
  assert.deepEqual([frozen.expected, frozen.requirements.max_cost_units], ['budget', 0]);
  const zeroCeiling = frozen.requirements.max_cost_units;
  const { path, sha256 } = this.routingVariant.inputs.catalog;
  const catalog = JSON.parse(this.routingScope.verifyInput(path, sha256));
  const catalogModels = catalog.find(provider => provider.id === 'openai').models;
  const inventory = await json(this, '/api/models');
  const prices = Object.fromEntries(Object.entries(models).map(([letter, [provider, model]]) => {
    const priceModelId = pricedCatalogModels[letter];
    const catalogModel = catalogModels.find(item => item.id === priceModelId);
    const { cost: price, limits } = catalogModel;
    assert.ok(price?.input > 0 && price.output > 0, 'The frozen model has no positive input and output price');
    assert.ok(limits.context_window > 0 && limits.max_output > 0);
    const { input, output } = price;
    const binding = inventory[provider]?.models[model];
    assert.equal(binding?.enabled, true);
    assert.deepEqual(binding.cost, { input, output });
    const quotedUsage = this.journals[letter].at(-1)?.reportedUsage;
    assert.deepEqual(quotedUsage, pricedProbeUsage);
    const priceUsd = (input * quotedUsage.prompt_tokens + output * quotedUsage.completion_tokens) / 1_000_000;
    assert.ok(priceUsd > 0);
    const reserveUsd = (Math.max(input, price.cache_read ?? input, price.cache_write ?? input) * limits.context_window
      + output * limits.max_output) / 1_000_000;
    return [letter, { priceModelId, input, output, quotedUsage, priceUsd, reserveUsd }];
  }));

  const positiveCeiling = 2 * Math.max(prices.A.reserveUsd, prices.B.reserveUsd);
  const comparable = await registerPreferredAgent(this, 'zero-cost', { max_cost_per_session_usd: positiveCeiling });
  const registered = await registerPreferredAgent(this, 'zero-cost', { max_cost_per_session_usd: zeroCeiling });
  assert.deepEqual([comparable.policy, comparable.prompt, comparable.extensions['uar.run_policy']],
    [registered.policy, registered.prompt, registered.extensions['uar.run_policy']]);
  const input = `routing-zero-cost-${randomUUID()}`;

  const positiveCursors = providerCursors(this);
  const positivePeerBefore = routingPeerArrivals(this);
  this.agentId = comparable.id;
  const positive = await routedRun(this, undefined, randomUUID(), input);
  const positiveRun = await observeRegisteredRun(this, positive, comparable, 'done', this.answer);
  assertCompletedRun(positiveRun, positive.body.run_id);
  const { attempt } = await readPrimaryAttempt(this, positiveRun.id);
  const [positiveScope, calls] = await Promise.all([
    json(this, `/api/uar/accounting/scopes/session/${positive.sessionId}`), json(this, `/api/uar/accounting/calls/${positiveRun.id}`),
  ]);
  assert.deepEqual([attempt.destination_model, attempt.outcome, attempt.submission], [identity('A'), 'completed', 'submitted']);
  assert.deepEqual([attempt.actual_usage.status, attempt.actual_usage.input_tokens, attempt.actual_usage.output_tokens],
    ['reported', prices.A.quotedUsage.prompt_tokens, prices.A.quotedUsage.completion_tokens]);
  assert.equal(calls.length, 1);
  const [call] = calls;
  assert.match(call.admission.identity.call_id, /^[0-9a-f-]{36}$/);
  assert.deepEqual([call.admission.identity.owner, call.admission.identity.run_id, call.admission.model,
    call.state, call.observed_tokens], [positiveScope.identity.owner, positiveRun.id,
    `openai/${prices.A.priceModelId}`, 'settled', prices.A.quotedUsage.total_tokens]);
  assert.ok(call.admission.scopes.some(({ identity: scope, generation }) => scope.scope_id === positive.sessionId
    && scope.scope === 'session' && scope.owner === positiveScope.identity.owner && generation === positiveScope.generation));
  assert.equal(positiveScope.limits.cost_usd, positiveCeiling);
  assert.ok(positiveScope.reconciled && call.admission.reserved_cost_usd > 0 && call.admission.reserved_cost_usd <= positiveCeiling);
  assert.ok(Math.abs(call.observed_cost_usd - prices.A.priceUsd) <= Number.EPSILON);
  assert.deepEqual([positiveScope.settled_cost_usd, positiveScope.settled_tokens, positiveScope.reserved_cost_usd,
    positiveScope.reserved_tokens, positiveScope.pending_calls, positiveScope.unknown_calls],
  [call.observed_cost_usd, call.observed_tokens, 0, 0, 0, 0]);
  const positiveJournals = journalAdvance(this, positiveCursors);
  assert.deepEqual(positiveJournals, { A: [{ model: models.A[1], inputObserved: true, reportedUsage: prices.A.quotedUsage }], B: [] });
  assert.deepEqual(routingPeerArrivals(this), { ...positivePeerBefore, A: positivePeerBefore.A + 1 });

  const availability = await readExactChoiceAvailability(this);
  assert.equal(availability.A.health?.healthy, true);
  assert.ok(availability.B.health === undefined || availability.B.health.healthy === true);
  const cursors = providerCursors(this);
  const peerBefore = routingPeerArrivals(this);
  this.agentId = registered.id;
  const result = await routedRun(this, undefined, randomUUID(), input);
  const run = await observeRegisteredRun(this, result, registered, 'error', '');
  const [scope, refusedCalls, refusal, afterAvailability] = await Promise.all([
    json(this, `/api/uar/accounting/scopes/session/${result.sessionId}`), json(this, `/api/uar/accounting/calls/${run.id}`),
    readOwnerAttempts(this, run.id), readExactChoiceAvailability(this),
  ]);
  assert.deepEqual(afterAvailability, availability);
  assert.deepEqual([scope.identity.scope, scope.identity.scope_id, scope.limits.cost_usd, scope.limits.tokens],
    ['session', result.sessionId, zeroCeiling, null]);
  assert.notEqual(result.sessionId, positive.sessionId);
  assert.equal(scope.identity.owner, positiveScope.identity.owner);
  assert.equal(scope.reconciled, true);
  assert.deepEqual([scope.settled_cost_usd, scope.reserved_cost_usd, scope.pending_calls, scope.unknown_calls,
    scope.settled_tokens, scope.reserved_tokens], [0, 0, 0, 0, 0, 0]);
  assert.deepEqual(refusedCalls, []);
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  this.expectedPeerArrivals = routingPeerArrivals(this);
  assertFailedRun(run, result.body.run_id);
  assert.equal(run.errorCode, 'budget_admission_failed');
  assert.deepEqual([refusal.error?.request_id, refusal.error?.message], [run.id, 'budget_admission_failed']);
  assert.ok(refusal.attempts.every(row => row.submission === 'not_submitted'));
  assert.deepEqual(journals, { A: [], B: [] });
  assert.deepEqual(this.expectedPeerArrivals, peerBefore);
  await attachEvidence(this, this.routingScope, this.routingVariant, { caseId, ...this.lineage, buildSha256: this.buildSha256,
    catalogSha256: sha256, inputSha256: sha(input), prices, budgets: registered.extensions.budgets, providerPolicy: registered.policy.provider,
    verified: this.verified, availability, cursors, journals, peerBefore, peerAfter: this.expectedPeerArrivals, run,
    refusalMessage: refusal.error.message,
    accounting: { sessionId: result.sessionId, generation: scope.generation, limits: scope.limits,
      settledCostUsd: scope.settled_cost_usd, reservedCostUsd: scope.reserved_cost_usd, calls: refusedCalls },
    admittedReference: { run: positiveRun, sessionId: positive.sessionId, ceiling: positiveCeiling, journals: positiveJournals,
      attemptId: attempt.attempt_id, callId: call.admission.identity.call_id, priceModel: call.admission.model, settledCostUsd: call.observed_cost_usd,
      reservedCostUsd: call.admission.reserved_cost_usd, observedTokens: call.observed_tokens } });
});

Then('the registered execution allowance governs the run in the {string} arm', caseTimeout, async function (mode) {
  assert.ok(['case', 'control'].includes(mode));
  const caseId = 'R-08';
  const zero = mode === 'case';
  const budgets = { timeout_seconds: zero ? 0 : 60 };
  await startRoutingFixture.call(this, caseId, { mode, group: 'routing', variantId: 'root-deadline', preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'root-deadline', budgets);
  const cursors = providerCursors(this);
  const result = await routedRun(this, undefined, randomUUID(), `routing-deadline-${randomUUID()}`);
  const run = await observeRegisteredRun(this, result, registered, zero ? 'error' : 'done', zero ? '' : this.answer);
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  await attachEvidence(this, this.routingScope, this.routingVariant, { caseId, ...this.lineage, buildSha256: this.buildSha256,
    budgets: registered.extensions.budgets, providerPolicy: registered.policy.provider,
    verified: this.verified, cursors, journals, run });
  if (zero) {
    assertFailedRun(run, result.body.run_id);
    assert.equal(run.errorCode, 'budget_root_deadline_exceeded');
    assert.deepEqual(journals, { A: [], B: [] });
  } else {
    assertCompletedRun(run, result.body.run_id);
    assert.deepEqual(journals, { A: [{ model: models.A[1], inputObserved: true }], B: [] });
  }
});

Then('the retained exact policy refusal proves the historical forbidden choice in the {string} arm', controlTimeout, async function (mode) {
  assert.ok(['case', 'control'].includes(mode));
  const caseId = 'ROUTE-HIST-04';
  const scope = admittedRouting(mode, 'routing', caseId);
  const variant = readVariant(scope, caseId, 'policy-refusal');
  const { evidence, sha256 } = readCaseEvidence('R-02', scope, variant);
  if (mode === 'control') checkRefusalFalsifiers(assertRefusedChoice, evidence);
  else assertRefusedChoice(evidence);
  await attachEvidence(this, scope, variant, { ...evidence, caseId, sourceBinding: 'R-02/case/local-exact-choice',
    caseReportSha256: sha256, ...(mode === 'control' && { rejectedGenericError: true, rejectedSend: true }) });
});

function assertUnregisteredModel(evidence) {
  assert.equal(evidence.selector, `${unregistered.provider}/${unregistered.model}`);
  assert.ok(!evidence.registeredProviderIds.includes(unregistered.provider), 'The missing provider is present');
  assert.deepEqual(evidence.verified, [identity('A'), identity('B')]);
  assert.equal(evidence.status, 422);
  assert.equal(evidence.code, 'target_model_unavailable');
  assert.equal(evidence.error, 'Provider is not configured');
  assert.equal(evidence.admittedRunId, undefined);
  assert.deepEqual(evidence.journals, { A: [], B: [] });
}

Then('an unregistered qualified model is refused without a provider send', caseTimeout, async function () {
  const caseId = 'ROUTE-HIST-04';
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId: 'unknown-choice' });
  const { providers } = await json(this, '/api/uar/providers');
  assert.ok(providers.every(row => row.id !== unregistered.provider), 'The test selector has a registered provider');
  for (const [provider, model] of Object.values(models)) {
    const entry = providers.find(row => row.id === provider);
    assert.equal(entry?.enabled, true);
    assert.ok(entry.models.some(row => row.id === model && row.enabled), 'An operational fixture model is absent from the registry');
  }
  const selector = `${unregistered.provider}/${unregistered.model}`;
  assert.ok(!this.verified.includes(selector));
  const agent = await json(this, '/api/agents/default-agent');
  assert.equal(agent.id, 'default-agent');
  const cursors = providerCursors(this);
  const response = await request(this, '/api/uar/runs', { agent_id: agent.id, session_id: randomUUID(), model: selector, input: this.input });
  const result = await response.json();
  assert.deepEqual(await verifiedModels(this), this.verified, 'A positive model lost verification in the comparison');
  const journals = journalAdvance(this, cursors);
  this.observedCursors = providerCursors(this);
  const evidence = { caseId, ...this.lineage,
    buildSha256: this.buildSha256, selector, registeredProviderIds: providers.map(row => row.id).sort(), verified: this.verified,
    agentId: agent.id, cursors, journals, status: response.status, code: result.code, error: result.error, admittedRunId: result.run_id };
  await attachEvidence(this, this.routingScope, this.routingVariant, evidence);
  assertUnregisteredModel(evidence);
  this.settledRoutingObservation = evidence;
});

Then('the retained missing-model refusal rejects changed reason or any provider send', controlTimeout, async function () {
  const caseId = 'ROUTE-HIST-04';
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'unknown-choice');
  const sourceBinding = 'ROUTE-HIST-04/case/unknown-choice';
  const { evidence, sha256 } = readCaseEvidence(caseId, scope, variant, sourceBinding);
  checkRefusalFalsifiers(assertUnregisteredModel, evidence);
  await attachEvidence(this, scope, variant, { ...evidence, sourceBinding, caseReportSha256: sha256,
    rejectedGenericError: true, rejectedSend: true });
});

Then('the settled missing-model evidence proves R-11', controlTimeout, async function () {
  const scope = admittedRouting('case', 'routing', 'R-11');
  const variant = readVariant(scope, 'R-11', 'unregistered-exact-choice');
  const observations = readSettledRouting(scope, variant, 'ROUTE-HIST-04/case/unknown-choice');
  await attachEvidence(this, scope, variant, { ...observations, caseId: 'R-11' });
});

Then('the earlier retained routing result proves a known qualified model can serve', controlTimeout, async function () {
  const scope = admittedRouting('control', 'routing', 'R-11');
  const variant = readVariant(scope, 'R-11', 'unregistered-exact-choice');
  const { evidence, sha256 } = readCaseEvidence('R-01', scope, variant);
  assertSuccessfulChoice(evidence);
  await attachEvidence(this, scope, variant, { caseId: 'R-11', controlScenarioId: 'R-01', caseReportSha256: sha256,
    explicitModel: evidence.selected, admittedRunId: evidence.admittedRunId, journals: evidence.journals });
});

async function readTenantModels(world, before) {
  const { providers } = await json(world, '/api/uar/providers/enabled');
  const health = await json(world, '/api/uar/providers/health');
  const probes = journalAdvance(world, before);
  return Object.fromEntries(Object.entries(models).map(([letter, [provider, model]]) => {
    const row = providers.find(entry => entry.id === provider);
    const verification = row?.model_verifications?.[model];
    const state = health.providers[provider] ?? null;
    assert.ok(row?.enabled && row.credential_configured && row.base_url === world.peers[letter].baseUrl);
    assert.ok(row.models.some(entry => entry.id === model && entry.enabled));
    assert.match(verification?.configuration_digest, /^[a-f0-9]{64}$/);
    assert.ok(Number.isFinite(Date.parse(verification.verified_at)));
    assert.ok(state === null || (state.healthy && state.consecutive_errors === 0 && state.cooldown_remaining_secs === null));
    assert.deepEqual(probes[letter], [{ model, inputObserved: false }]);
    return [letter, { verification, health: state, probeSucceeded: true }];
  }));
}

function readTenantContract(scope, variant) {
  const input = variant.inputs.contract;
  const { routingCases } = scope.source.readJson(input.path, input.sha256);
  const exact = routingCases.find(({ id }) => id === 'R13');
  const implicit = routingCases.find(({ id }) => id === 'R14');
  assert.equal(exact.expected, 'forbidden');
  assert.equal(exact.requirements.substitution, false);
  assert.equal(exact.requirements.tenant_id, implicit.requirements.tenant_id);
  assert.equal(implicit.expected, implicit.requirements.tenant_allowed[0]);
  assert.equal(exact.requirements.tenant_allowed.length, 1);
  assert.equal(implicit.requirements.tenant_allowed.length, 1);
  return { exact, implicit };
}

function assertTenantRouting({ exact, implicit, preferredControl, issuer }, contract) {
  for (const letter of ['A', 'B']) {
    const denied = exact.readiness[letter];
    const permitted = implicit.readiness[letter];
    assert.equal(denied.probeSucceeded && permitted.probeSucceeded, true);
    assert.ok([denied, permitted].every(({ health }) => health === null
      || (health.healthy && health.consecutive_errors === 0 && health.cooldown_remaining_secs === null)));
    assert.equal(denied.verification.configuration_digest, permitted.verification.configuration_digest);
  }
  assert.equal(exact.run.agentRevision, implicit.run.agentRevision);
  assert.notEqual(exact.run.id, implicit.run.id);
  for (const [arm, observed] of Object.entries({ exact, implicit })) {
    const { requirements } = contract[arm];
    assert.deepEqual(observed.policy.grant, { issuer, tenant_id: requirements.tenant_id,
      provider_id: models[requirements.tenant_allowed[0]][0], source: 'config' });
    assert.match(observed.policyRevision, /^[a-f0-9]{64}$/);
    assert.equal(observed.policyRevision, observed.policy.revision);
  }
  assert.notEqual(exact.policyRevision, implicit.policyRevision);
  assertFailedRun(exact.run, exact.run.id);
  const exactModel = identity(contract.exact.requirements.explicit);
  assert.deepEqual([exact.target, exact.denied, exact.category], [exactModel, exactModel, 'credential_source_denied']);
  assert.deepEqual(exact.journals, { A: [], B: [] });
  assertCompletedRun(implicit.run, implicit.run.id);
  const preferred = identity(contract.implicit.requirements.preferred);
  const selected = contract.implicit.expected;
  assertCompletedRun(preferredControl.run, preferredControl.run.id);
  assert.deepEqual([preferredControl.run.agentRevision, preferredControl.policyRevision, preferredControl.preferred,
    preferredControl.selected, preferredControl.source], [implicit.run.agentRevision, exact.policyRevision, preferred, preferred, 'Config']);
  assert.deepEqual(preferredControl.journals, { A: [{ model: models.A[1], inputObserved: true }], B: [] });
  assert.deepEqual([implicit.preferred, implicit.denied, implicit.category, implicit.selected, implicit.source],
    [preferred, preferred, 'credential_source_denied', identity(selected), 'Config']);
  assert.deepEqual(implicit.journals, { A: [], B: [], [selected]: [{ model: models[selected][1], inputObserved: true }] });
}

async function tenantRun(world, registered, readiness, { explicit, selected, denied, input }) {
  const cursors = providerCursors(world);
  const result = await routedRun(world, explicit ? identity(explicit) : undefined, undefined, input);
  const target = result.body.effective_target;
  if (explicit) {
    assert.deepEqual([target?.provider_id, target?.model_id, target?.configuration_digest, target?.verified_at],
      [...models[explicit], readiness[explicit].verification.configuration_digest, readiness[explicit].verification.verified_at]);
  } else assert.equal(target, undefined);
  const answers = { A: world.answer, B: world.fallbackAnswer };
  const run = await observeRegisteredRun(world, result, registered, explicit ? 'error' : 'done', explicit ? '' : answers[selected]);
  const rows = (await world.runtime.logEntries()).map(entry => entry.fields).filter(fields => fields?.run_id === run.id);
  const capture = rows.find(row => row.message === 'Captured assembly connection');
  const exclusion = denied && rows.find(row => row.message === 'Credential policy excluded an exact run destination'
    && row.destination === identity(denied));
  if (denied) assert.equal(exclusion?.agent_revision, run.agentRevision);
  const { attempts, error } = await readOwnerAttempts(world, run.id);
  const common = { run, readiness, policy: world.runtime.routingTenantPolicy,
    journals: journalAdvance(world, cursors), end: providerCursors(world),
    denied: exclusion?.destination, category: exclusion?.category, policyRevision: (capture ?? exclusion)?.policy_revision };
  if (explicit) {
    assert.ok(attempts.every(attempt => attempt.submission !== 'submitted'));
    const reference = error?.message?.match(/^The credential policy forbids the selected route; diagnostic reference ([a-f0-9-]{36})$/)?.[1];
    const refused = rows.find(row => row.message === 'Run model capture refused');
    assert.ok(reference);
    assert.deepEqual([refused?.diagnostic_reference, refused?.category, refused?.code],
      [reference, exclusion.category, run.errorCode]);
    return { ...common, target: target.id, diagnosticReference: reference };
  }
  assert.equal(capture?.agent_revision, run.agentRevision);
  if (denied) {
    assert.ok(rows.indexOf(exclusion) < rows.indexOf(capture));
    assert.equal(capture.policy_revision, exclusion.policy_revision);
  }
  assert.deepEqual(attempts.map(attempt => [attempt.destination_model, attempt.submission, attempt.outcome]),
    [[identity(selected), 'submitted', 'completed']]);
  return { ...common, preferred: capture.preferred_model, selected: capture.selected, source: capture.source };
}

Then('the two owned tenant policies govern exact choice and implicit routing', caseTimeout, async function () {
  const caseId = 'R-13';
  const tenant = { issuer: 'urn:uar:b4:tenant-routing', tenantId: 'tenant-a', installationId: randomUUID(), allowedProviderId: models.A[0] };
  await startRoutingFixture.call(this, caseId, { group: 'routing', variantId: 'tenant-source', preferred: 'A', ownedRoutingTenant: tenant });
  const contract = readTenantContract(this.routingScope, this.routingVariant);
  const registered = await registerPreferredAgent(this, 'tenant-source');
  const readiness = await readTenantModels(this, { A: 0, B: 0 });
  const exact = await tenantRun(this, registered, readiness, { explicit: 'B', denied: 'B' });
  assert.deepEqual(providerCursors(this), exact.end);
  const matchedInput = `routing-tenant-pair-${randomUUID()}`;
  const preferredControl = await tenantRun(this, registered, readiness, { selected: 'A', input: matchedInput });
  const first = this.runtime;
  assert.deepEqual(await first.stop(), []);
  await rm(first.root, { recursive: true, force: true });
  assert.deepEqual(providerCursors(this), preferredControl.end);
  this.holder = {};
  await this.startTenantRoutingArm({ ...tenant, allowedProviderId: models.B[0] });
  const counterpart = await registerPreferredAgent(this, 'tenant-source', null, [], { id: registered.id });
  const implicit = await tenantRun(this, counterpart, await readTenantModels(this, preferredControl.end),
    { selected: 'B', denied: 'A', input: matchedInput });
  this.observedCursors = implicit.end;
  const observations = { caseId, ...this.lineage, buildSha256: this.buildSha256, tenantId: tenant.tenantId,
    issuer: tenant.issuer, exact, implicit, preferredControl };
  assertTenantRouting(observations, contract);
  await attachEvidence(this, this.routingScope, this.routingVariant, observations);
  this.settledRoutingObservation = observations;
});

Then('the settled tenant-policy pair proves R-14', controlTimeout, async function () {
  const scope = admittedRouting('case', 'routing', 'R-14');
  const variant = readVariant(scope, 'R-14', 'tenant-source');
  const pair = readSettledRouting(scope, variant, 'R-13/case/tenant-source');
  assertTenantRouting(pair, readTenantContract(scope, variant));
  await attachEvidence(this, scope, variant, { ...pair, caseId: 'R-14' });
});

Then('the retained tenant-policy pair rejects a health exclusion or unexpected send for {string}', controlTimeout, async function (caseId) {
  assert.ok(['R-13', 'R-14'].includes(caseId));
  const scope = admittedRouting('control', 'routing', caseId);
  const variant = readVariant(scope, caseId, 'tenant-source');
  const { evidence, sha256 } = readCaseEvidence('R-13', scope, variant, 'R-13/case/tenant-source');
  const contract = readTenantContract(scope, variant);
  assertTenantRouting(evidence, contract);
  const challenge = structuredClone(evidence);
  if (caseId === 'R-13') {
    challenge.exact.category = 'provider_unavailable';
    assert.throws(() => assertTenantRouting(challenge, contract), assert.AssertionError);
    challenge.exact.category = evidence.exact.category;
    challenge.exact.journals.A = evidence.implicit.journals.B;
  } else {
    challenge.implicit.readiness.A.health = { healthy: false, consecutive_errors: 1, cooldown_remaining_secs: 120 };
    assert.throws(() => assertTenantRouting(challenge, contract), assert.AssertionError);
    challenge.implicit.readiness.A.health = evidence.implicit.readiness.A.health;
    challenge.implicit.journals.A = evidence.implicit.journals.B;
  }
  assert.throws(() => assertTenantRouting(challenge, contract), assert.AssertionError);
  await attachEvidence(this, scope, variant, { caseId, caseReportSha256: sha256, rejectedHealthExclusion: true, rejectedUnexpectedSend: true });
});

async function seedWarmSession(world, registered, sessionId, content) {
  const clientTurnId = randomUUID();
  const userMessageId = randomUUID();
  const response = await request(world, '/v1/chat/completions', {
    agent_id: registered.id, session_id: sessionId, model: identity('B'),
    client_turn_id: clientTurnId, user_message_id: userMessageId,
    messages: [{ role: 'user', content }], memory_enabled: false, stream: true, stream_mode: 'agui_spec',
  }, 'text/event-stream');
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('x-uar-session-id'), sessionId);
  const seedRunId = response.headers.get('x-uar-run-id');
  assert.match(seedRunId, /^[A-Za-z0-9_.-]+$/);
  await response.text();
  const turn = await json(world, `/api/uar/chat-turns/${clientTurnId}?session_id=${sessionId}`);
  assert.deepEqual([turn.run_id, turn.session_id, turn.client_turn_id, turn.user_message_id, turn.state],
    [seedRunId, sessionId, clientTurnId, userMessageId, 'complete']);
  const owned = await json(world, `/api/uar/runs/${seedRunId}`);
  const agentRevision = registered.extensions['uar.catalog']?.revision;
  assert.deepEqual([owned.run_id, owned.conversation_id, owned.agent_id, owned.agent_revision],
    [seedRunId, sessionId, registered.id, agentRevision]);
  return { seedRunId, clientTurnId, userMessageId, agentId: registered.id, agentRevision };
}

Then('a warm session routes its follow-up in the {string} arm', caseTimeout, async function (mode) {
  assert.ok(['case', 'control'].includes(mode));
  const hasImage = mode === 'case';
  await startRoutingFixture.call(this, 'R-04', { mode, group: 'admission', variantId: 'retained-image', preferred: 'A' });
  const registered = await registerPreferredAgent(this, 'retained-image');
  const providerPolicy = registered.policy.provider;
  const { providers } = await json(this, '/api/uar/providers');
  const vision = Object.fromEntries(Object.entries(models).map(([letter, [id, model]]) => {
    const entry = providers.find(provider => provider.id === id);
    assert.equal(entry?.enabled, true);
    return [letter, entry.models.find(candidate => candidate.id === model && candidate.enabled)?.supports_vision];
  }));
  assert.deepEqual(vision, { A: false, B: true });

  const sessionId = randomUUID();
  const beforeSeed = await request(this, `/api/uar/sessions/${sessionId}`);
  await beforeSeed.body?.cancel();
  assert.equal(beforeSeed.status, 404);
  const { path, sha256 } = this.routingVariant.inputs.image;
  const image = this.routingScope.verifyInput(path, sha256);
  this.seedInput = `routing-image-seed-${randomUUID()}`;
  this.input = this.seedInput;
  const seedContent = [{ type: 'text', text: this.seedInput }];
  if (hasImage) seedContent.push({ type: 'image_url', image_url: { url: `data:image/png;base64,${image.toString('base64')}`, detail: 'low' } });
  const seedParts = summarize(seedContent);
  const seedStart = providerCursors(this);
  const seed = await seedWarmSession(this, registered, sessionId, seedContent);
  const seedEnd = providerCursors(this);
  const seeded = journalAdvance(this, seedStart);
  assert.deepEqual(seeded.A, []);
  assert.equal(seeded.B.length, 1);
  assert.deepEqual([seeded.B[0].model, seeded.B[0].inputObserved], [models.B[1], true]);
  assert.equal(seeded.B[0].userParts.length, 1);
  compareParts(seeded.B[0].userParts[0], seedParts);

  const followUp = `routing-image-follow-up-${randomUUID()}`;
  const result = await routedRun(this, undefined, sessionId, followUp);
  const answer = hasImage ? this.fallbackAnswer : this.answer;
  const run = await observeRegisteredRun(this, result, registered, 'done', answer);
  assertCompletedRun(run, result.body.run_id);
  assert.notEqual(run.id, seed.seedRunId);
  const [chosen, excluded] = hasImage ? ['B', 'A'] : ['A', 'B'];
  const followUpJournal = journalAdvance(this, seedEnd);
  this.observedCursors = providerCursors(this);
  assert.deepEqual(followUpJournal[excluded], []);
  assert.equal(followUpJournal[chosen].length, 1);
  const { model, inputObserved, userParts, wireSha256, wireBytes } = followUpJournal[chosen][0];
  assert.deepEqual([model, inputObserved, userParts], [models[chosen][1], true, [seedParts, summarize(followUp)]]);
  const { attempt } = await readPrimaryAttempt(this, run.id);
  assert.deepEqual([attempt.destination_model, attempt.submission, attempt.outcome],
    [identity(chosen), 'submitted', 'completed']);
  assert.deepEqual([attempt.final_wire.serialized_sha256, attempt.final_wire.serialized_bytes], [wireSha256, wireBytes]);
  await attachEvidence(this, this.routingScope, this.routingVariant, { caseId: 'R-04', ...this.lineage,
    buildSha256: this.buildSha256, imageSha256: hasImage ? sha256 : null, sessionId, providerPolicy, vision,
    verified: this.verified, seed, seedStart, seedEnd, seeded, run, attempt, followUpJournal });
});

After({ timeout: 60_000 }, async function ({ result }) {
  if (!this.routingScope) return;
  const runtime = this.holder?.handle;
  const exactChoice = this.routingScope.id === 'b4-case-routing-exact';
  const processes = [];
  const runtimeStop = runtime?.stop(exactChoice ? { observeProcessExit: row => processes.push(row) } : undefined);
  if (exactChoice || ['R-07/case/zero-cost', 'R-13/case/tenant-source', 'MAN-02/case/retry-manifests', 'ROUTE-HIST-02/case/protected-fallback-fit']
    .includes(this.routingVariant?.key)) {
    await Promise.allSettled([runtimeStop]);
  }
  const peers = Object.entries(this.peers ?? {});
  const results = await Promise.allSettled([runtimeStop, ...peers.map(([, peer]) => peer.close())]);
  assert.ok(results.every(result => result.status === 'fulfilled' && !result.value?.length), 'Owned routing processes failed to settle');
  if (runtime) await rm(runtime.root, { recursive: true, force: true });
  for (const peer of Object.values(this.peers ?? {})) assert.deepEqual(peer.errors, []);
  if (this.observedCursors) {
    assert.deepEqual(Object.fromEntries(Object.entries(this.journals).map(([letter, journal]) => [letter, journal.length])),
      this.observedCursors, 'Provider journals advanced after the observation');
  }
  if (this.expectedPeerArrivals) assert.deepEqual(routingPeerArrivals(this), this.expectedPeerArrivals);
  if (this.holder) {
    const cleanup = { clean: true };
    if (exactChoice && runtime) {
      await assert.rejects(lstat(runtime.root), { code: 'ENOENT' });
      Object.assign(cleanup, { processes, runtimeDirectoryAbsent: true,
        peers: peers.map(([letter, peer], index) => ({ letter, arrivals: peer.arrivals(), settled: results[index + 1].status === 'fulfilled' })) });
      if (this.expectedPeerArrivals) assertExactChoiceCleanup(cleanup, { peerAfter: this.expectedPeerArrivals });
    }
    await this.attach(JSON.stringify(cleanup), cleanupType);
  }
  if (this.settledRoutingObservation && result?.status === 'PASSED') {
    const { id, lineage, fixture } = this.routingScope;
    const key = `${id}/${this.routingVariant.key}`;
    assert.equal(settledRouting.has(key), false, 'The guarded command already retained this routing proof');
    settledRouting.set(key, { lineage, attempt: fixture.attempt, observations: structuredClone(this.settledRoutingObservation) });
  }
});
