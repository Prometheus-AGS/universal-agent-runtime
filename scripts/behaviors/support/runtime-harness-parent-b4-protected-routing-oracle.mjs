import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { createCl100kWireCounter } from './runtime-harness-parent-b4-context-count.mjs';

const sha = value => createHash('sha256').update(value).digest('hex');
const digest = /^[a-f0-9]{64}$/;
const id = /^[A-Za-z0-9_-]{1,128}$/;
const venues = ['macos', 'linux'];
const limits = { A: { context: 8192, output: 1024 }, B: { context: 32768, output: 2048 } };
const fixed = 100;
const margin = 100;

function checkNativeArm(record, corpus, count, readWire) {
  const fitting = corpus.scenarioId === 'R-05';
  const { owner, store, inventory, journals } = record;
  assert.ok(typeof owner.runId === 'string' && id.test(owner.runId)
    && typeof owner.sessionId === 'string' && id.test(owner.sessionId) && digest.test(owner.principalSha256));
  assert.deepEqual([owner.sourceRunId, owner.liveRunId, owner.gapReason, owner.retainedTerminal],
    [owner.runId, owner.runId, null, 'agui.done']);
  assert.deepEqual(inventory.preferred, inventory.A.qualifiedModel);
  assert.deepEqual(inventory.allowed, [inventory.A.qualifiedModel, inventory.B.qualifiedModel]);
  assert.notEqual(inventory.A.qualifiedModel, inventory.B.qualifiedModel);
  const policy = inventory.effectivePolicy;
  assert.deepEqual([policy.selection, policy.preferred, policy.allowed, policy.fallbackOrder],
    ['implicit', inventory.preferred, inventory.allowed, [inventory.B.qualifiedModel]]);
  assert.ok(policy.tenantConstraints && typeof policy.tenantConstraints === 'object');
  for (const letter of ['A', 'B']) {
    const route = inventory[letter];
    assert.deepEqual([route.healthy, route.verified, route.context, route.output, route.fixed, route.margin],
      [true, true, limits[letter].context, limits[letter].output, fixed, margin]);
    assert.ok(digest.test(route.connectionFingerprint) && digest.test(route.verificationSha256)
      && typeof route.wireModel === 'string' && route.qualifiedModel.endsWith(`/${route.wireModel}`));
    assert.ok(['id', 'revision', 'endpointKind', 'modelRevision', 'settingsRevision', 'templateRevision', 'wireContractId']
      .every(key => typeof route.profile[key] === 'string' && route.profile[key].length > 0));
    assert.deepEqual([route.profile.hostInputCeiling, route.profile.independentInputCeiling, route.profile.reasoningReserve], [null, null, 0]);
    assert.ok(Array.isArray(route.profile.allowedRequestFields) && route.profile.allowedRequestFields.includes('max_completion_tokens')
      && !route.profile.allowedRequestFields.includes('max_tokens'));
    const observation = journals[letter];
    assert.ok(Number.isSafeInteger(observation.before) && observation.before > 0
      && observation.after === observation.before + observation.requests.length
      && observation.closedAt === observation.after);
    assert.deepEqual(observation.errors, [], 'Malformed provider requests cannot disappear from the journal');
  }

  const { before, after, historyGrant } = store;
  assert.equal(store.sessionId, owner.sessionId);
  assert.equal(before.recordCount, corpus.messages.length);
  assert.ok(before.messageIds.length === before.recordCount && before.messageIds.every(value => id.test(value))
    && new Set(before.messageIds).size === before.recordCount && [before.prefixSha256, before.recordsSha256, after.recordsSha256,
      before.expectedSealSha256, historyGrant.sha256].every(value => digest.test(value)));
  assert.deepEqual([after.prefixSha256, after.messageIds], [before.prefixSha256, before.messageIds]);
  assert.deepEqual([historyGrant.sessionId, historyGrant.principalSha256, historyGrant.eligibleOccurrences, historyGrant.agentRevision],
    [owner.sessionId, owner.principalSha256, [], owner.agentRevision]);
  assert.match(owner.agentRevision, /^sha256:[a-f0-9]{64}$/);
  assert.deepEqual([after.sealedPrefixSha256, after.sealedRecordCount, after.sealedAgentRevision, after.sealedGrantSha256],
    [before.expectedSealSha256, before.recordCount, owner.agentRevision, historyGrant.sha256]);
  assert.deepEqual(journals.A.requests, []);

  const tools = corpus.messages.filter(message => message.role === 'tool');
  // Count the frozen content and use the independently pinned, delimiter-bounded
  // ASCII suffix as the sufficient lower bound for any destination we cannot send to.
  const contentTokens = tools.reduce((total, { content }) => total + count(content), 0);
  assert.equal(contentTokens, fitting ? 9000 : 40000);
  const secondResult = tools[1].content;
  const suffix = secondResult.slice(secondResult.lastIndexOf('.') + 1);
  assert.match(suffix, /^(?: x)+$/);
  const lowerBound = suffix.length / 2;
  assert.equal(count(suffix), lowerBound);
  const exceeds = ({ context, output }) => lowerBound + margin + output > context;
  assert.ok(exceeds(limits.A));
  assert.equal(exceeds(limits.B), !fitting);

  const wireTokens = {};
  const expectedMessages = [...corpus.messages, { role: 'user', content: corpus.input }];
  for (const letter of ['A', 'B']) {
    const sent = fitting && letter === 'B';
    const captured = readWire(letter);
    const body = JSON.parse(captured);
    assert.deepEqual([body.model, body.max_completion_tokens, body.messages[0]?.role],
      [inventory[letter].wireModel, limits[letter].output, 'system']);
    assert.ok(body.stream === true && body.max_tokens === undefined
      && (body.tools === undefined || Array.isArray(body.tools) && body.tools.length === 0));
    assert.ok(Object.keys(body).every(key => inventory[letter].profile.allowedRequestFields.includes(key)));
    assert.deepEqual(body.messages.filter(row => row.role !== 'system'), expectedMessages);
    wireTokens[letter] = count(captured.toString('utf8'));
    const preview = record.envelopes[letter];
    assert.deepEqual([preview.source, preview.wireSha256, preview.wireBytes, preview.wireTokens, preview.connectionFingerprint],
      [sent ? 'provider-arrival' : 'owned-pre-send', sha(captured), captured.length, wireTokens[letter], inventory[letter].connectionFingerprint]);
    assert.equal(wireTokens[letter] + margin + limits[letter].output <= limits[letter].context, sent);
  }

  if (!fitting) {
    assert.deepEqual([owner.status, owner.liveTerminal, owner.errorCode, owner.submittedAttempts],
      ['error', 'agui.error', 'context_overflow', []]);
    assert.deepEqual([owner.retainedError.runId, owner.retainedError.code, owner.retainedError.message],
      [owner.runId, owner.errorCode, owner.errorMessage]);
    const capacity = /^context requires (\d+) tokens but the input allowance is (\d+)\b/.exec(owner.errorMessage);
    assert.ok(capacity && Number(capacity[1]) >= lowerBound && Number(capacity[1]) > Number(capacity[2]));
    assert.equal(Number(capacity[2]), limits.B.context - limits.B.output - margin - fixed);
    assert.deepEqual(journals.B.requests, []);
    assert.equal(after.recordCount, before.recordCount + 1);
    assert.equal(after.appended.length, 1);
    const [followUp] = after.appended;
    assert.ok(typeof followUp.messageId === 'string' && id.test(followUp.messageId) && !before.messageIds.includes(followUp.messageId));
    assert.deepEqual([followUp.role, followUp.runId, followUp.contentSha256], ['user', owner.runId, sha(JSON.stringify(corpus.input))]);
    return { contentTokens, wireTokens, storePrefixSha256: before.prefixSha256 };
  }

  assert.deepEqual([owner.status, owner.liveTerminal, owner.servedModelReceipt.runId, owner.servedModelReceipt.destination],
    ['done', 'agui.done', owner.runId, inventory.B.qualifiedModel]);
  assert.ok(digest.test(owner.answerSha256));
  assert.deepEqual([owner.streamAnswerSha256, owner.peerAnswerSha256], [owner.answerSha256, owner.answerSha256]);
  assert.equal(journals.B.requests.length, 1);
  assert.equal(owner.submittedAttempts.length, 1);
  const [request] = journals.B.requests;
  const [attempt] = owner.submittedAttempts;
  const raw = readWire('B');
  assert.deepEqual([owner.reduction.eligible_spans, owner.reduction.protected_groups_preserved], [0, true]);
  assert.ok(Number.isSafeInteger(owner.reduction.source_messages) && owner.reduction.source_messages >= expectedMessages.length);
  assert.equal(owner.reduction.final_messages, owner.reduction.source_messages);
  assert.ok(typeof attempt.attempt_id === 'string' && id.test(attempt.attempt_id));
  assert.ok(['primary', 'fallback'].includes(attempt.attempt_kind), 'The peer request must come from the root model path');
  assert.deepEqual([owner.retainedAttempt.runId, owner.retainedAttempt.attemptId, owner.retainedAttempt.manifest, request.wireSha256],
    [owner.runId, attempt.attempt_id, attempt, sha(raw)]);
  assert.deepEqual([attempt.destination_model, attempt.submission, attempt.outcome, attempt.connection_fingerprint],
    [inventory.B.qualifiedModel, 'submitted', 'completed', inventory.B.connectionFingerprint]);
  const profile = inventory.B.profile;
  assert.deepEqual([attempt.profile.id, attempt.profile.revision, attempt.profile.endpoint_kind, attempt.profile.model_revision,
    attempt.settings_revision, attempt.template.revision, attempt.template.wire_contract_id],
  [profile.id, profile.revision, profile.endpointKind, profile.modelRevision, profile.settingsRevision, profile.templateRevision, profile.wireContractId]);
  const wire = attempt.final_wire;
  assert.deepEqual([wire.representation, wire.count_quality, wire.counting_revision, wire.output_ceiling_enforced],
    ['final_provider_request', 'exact', 'exact-cl100k-json-v1', true]);
  assert.deepEqual([wire.serialized_sha256, wire.serialized_bytes, wire.counted_input_tokens, wire.reserved_output_tokens],
    [sha(raw), raw.length, wireTokens.B, limits.B.output]);
  return { contentTokens, wireTokens, wireSha256: wire.serialized_sha256, storePrefixSha256: before.prefixSha256 };
}

export function protectedRoutingObservations({ records, corpus, tokenizer, readWire }) {
  assert.ok(['R-05', 'R-06'].includes(corpus.scenarioId));
  assert.deepEqual(records.map(row => row.venue), venues);
  const count = createCl100kWireCounter(tokenizer);
  assert.equal(new Set(records.map(row => row.owner.principalSha256)).size, venues.length);
  assert.equal(new Set(records.map(row => row.owner.sessionId)).size, venues.length);
  return records.map(row => ({ venue: row.venue, ...checkNativeArm(row, corpus, count, letter => readWire(row, letter)) }));
}

export function checkProtectedRoutingPair(fitting, overflow) {
  assert.deepEqual([fitting.caseId, overflow.caseId], ['R-05', 'R-06']);
  const compare = entry => entry.venues.map(({ venue, owner, inventory, store }) => ({ venue, owner, store,
    settings: [inventory.effectivePolicy, ...['A', 'B'].map(letter => {
      const { qualifiedModel, wireModel, context, output, fixed, margin, profile } = inventory[letter];
      return [qualifiedModel, wireModel, context, output, fixed, margin, profile];
    })] }));
  const good = compare(fitting);
  const refused = compare(overflow);
  assert.deepEqual(good.map(row => row.venue), venues);
  assert.deepEqual(refused.map(row => row.venue), venues);
  for (const [index, fit] of good.entries()) {
    const overflow = refused[index];
    assert.deepEqual(fit.settings, overflow.settings);
    assert.notEqual(fit.owner.sessionId, overflow.owner.sessionId);
    assert.notEqual(fit.owner.principalSha256, overflow.owner.principalSha256);
    assert.notEqual(fit.store.before.recordsSha256, overflow.store.before.recordsSha256);
  }
}
