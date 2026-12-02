import assert from 'node:assert/strict';

export const routingCleanupMediaType = 'application/vnd.uar.b4-routing-cleanup+json';

function indexUnique(entries, key) {
  const index = new Map(entries.map((entry) => [entry[key], entry]));
  assert.equal(index.size, entries.length, `Duplicate Messages identity ${key}`);
  assert.ok(!index.has(undefined), `Missing Messages identity ${key}`);
  return index;
}

function scenarioLocations(documents) {
  const locations = new Map();
  function visit(children) {
    for (const child of children) {
      if (child.rule) visit(child.rule.children);
      if (!child.scenario) continue;
      const { id, location, examples } = child.scenario;
      locations.set(id, location);
      for (const example of examples) {
        for (const row of example.tableBody) locations.set(row.id, row.location);
      }
    }
  }
  for (const document of documents) visit(document.feature.children);
  return locations;
}

export function reconcileReports(legacy, messages, variants, expected, mediaType,
  { includeEvidence = false, routingCleanup = false } = {}) {
  function entries(kind) {
    return messages.flatMap((message) => message[kind] ? [message[kind]] : []);
  }

  const runStart = entries('testRunStarted');
  const runEnd = entries('testRunFinished');
  assert.equal(runStart.length, 1, 'Messages must retain one run start');
  assert.equal(runEnd.length, 1, 'Messages must retain one run finish');
  assert.equal(runEnd[0].success, true, 'The Cucumber run did not complete successfully');
  const envelopeOrder = new Map(messages.map((message, index) => [Object.values(message)[0], index]));
  const locations = scenarioLocations(entries('gherkinDocument'));
  const pickles = indexUnique(entries('pickle'), 'id');
  const testCases = indexUnique(entries('testCase'), 'id');
  const starts = indexUnique(entries('testCaseStarted'), 'id');
  const finishes = indexUnique(entries('testCaseFinished'), 'testCaseStartedId');
  const stepStarts = entries('testStepStarted');
  const stepFinishes = entries('testStepFinished');
  const attachments = entries('attachment').filter((attachment) => attachment.mediaType === mediaType);
  const cleanups = routingCleanup ? entries('attachment').filter(row => row.mediaType === routingCleanupMediaType) : [];
  assert.equal(testCases.size, variants.length, 'Messages case definitions must match the frozen plan');
  assert.equal(starts.size, variants.length, 'Messages starts must match the frozen plan');
  assert.equal(finishes.size, variants.length, 'Messages finishes must match the frozen plan');
  assert.equal(attachments.length, variants.length, 'Each variant needs exactly one bound product observation');
  if (routingCleanup) assert.equal(cleanups.length, variants.length, 'Each routing case needs exactly one cleanup receipt');

  const legacyRows = legacy.flatMap(({ uri, elements }) => elements.map((row) => ({ ...row, uri })));
  const rowKeys = legacyRows.map(({ uri, line, name }) => JSON.stringify([uri, line, name]));
  assert.equal(legacyRows.length, variants.length, 'Legacy JSON rows must match the frozen plan');
  assert.equal(new Set(rowKeys).size, legacyRows.length, 'Legacy JSON repeats a case');

  let executedSteps = 0;
  const attempts = [...starts.values()];
  let previousFinish = envelopeOrder.get(runStart[0]);
  const observations = variants.map((variant, index) => {
    const start = attempts[index];
    assert.equal(start.attempt, 0, 'An automatic retry entered the packet');
    const finish = finishes.get(start.id);
    assert.equal(finish?.willBeRetried, false, 'Messages lack a single terminal case attempt');
    assert.ok(previousFinish < envelopeOrder.get(start) && envelopeOrder.get(start) < envelopeOrder.get(finish),
      'Messages show an overlapping or out-of-order case');
    previousFinish = envelopeOrder.get(finish);
    const testCase = testCases.get(start.testCaseId);
    const pickle = pickles.get(testCase.pickleId);
    const location = locations.get(pickle.astNodeIds.at(-1));
    assert.deepEqual([pickle.uri, location?.line, location?.column, pickle.name],
      [variant.uri, variant.line, variant.column, variant.expandedName], 'Messages changed the frozen order or coordinates');
    const tags = pickle.tags.map(({ name }) => name);
    assert.ok(tags.includes(`@${variant.scenarioId}`) && tags.includes(`@b4-${variant.mode}`),
      'Messages changed the scenario or case/control identity');

    const caseStepStarts = indexUnique(stepStarts.filter((entry) => entry.testCaseStartedId === start.id), 'testStepId');
    const caseStepFinishes = indexUnique(stepFinishes.filter((entry) => entry.testCaseStartedId === start.id), 'testStepId');
    const caseStepIds = testCase.testSteps.map(({ id }) => id);
    assert.ok(caseStepIds.length > 0, 'A selected case needs executed steps');
    assert.deepEqual([...caseStepStarts.keys()], caseStepIds, 'Messages do not retain every ordered step start');
    assert.deepEqual([...caseStepFinishes.keys()], caseStepIds, 'Messages do not retain every ordered step finish');
    assert.ok([...caseStepFinishes.values()].every(({ testStepResult }) => testStepResult.status === 'PASSED'),
      'A selected step or hook did not pass');
    executedSteps += caseStepIds.length;

    const legacyRow = legacyRows[rowKeys.indexOf(JSON.stringify([variant.uri, variant.line, variant.expandedName]))];
    assert.ok(legacyRow?.type === 'scenario' && legacyRow.steps.length === caseStepIds.length,
      'Legacy JSON is missing a selected case or step');
    assert.ok(legacyRow.steps.every(({ result }) => result.status === 'passed'), 'Legacy JSON retains an unfinished step');

    const observed = attachments.filter((attachment) => attachment.testCaseStartedId === start.id);
    assert.equal(observed.length, 1, 'Messages duplicate or omit bound observation evidence');
    const attachment = observed[0];
    assert.ok(testCase.testSteps.some(({ id, pickleStepId }) => id === attachment.testStepId && pickleStepId),
      'The evidence did not come from the selected oracle step');
    assert.equal(attachment.contentEncoding, 'IDENTITY', 'Unexpected oracle observation encoding');
    if (routingCleanup) {
      const [cleanup] = cleanups.filter(row => row.testCaseStartedId === start.id);
      const cleanupStep = caseStepIds.indexOf(cleanup?.testStepId);
      const oracleStep = testCase.testSteps.findLastIndex(step => step.pickleStepId);
      assert.equal(attachment.testStepId, caseStepIds[oracleStep], 'Routing evidence did not come from the final assertion step');
      assert.ok(cleanupStep > oracleStep && testCase.testSteps[cleanupStep].hookId,
        'Routing cleanup did not come from a passing After hook');
      for (const record of [attachment, cleanup]) {
        assert.equal(record.contentEncoding, 'IDENTITY');
        const matching = legacyRow.steps.flatMap((step, index) => (step.embeddings ?? [])
          .filter(row => row.mime_type === record.mediaType).map(row => ({ row, index })));
        assert.equal(matching.length, 1, 'Legacy JSON omitted or duplicated a routing receipt');
        assert.equal(matching[0].index, caseStepIds.indexOf(record.testStepId), 'Routing receipt changed steps across reports');
        assert.equal(Buffer.from(matching[0].row.data, 'base64').toString('utf8'), record.body,
          'Routing receipt differs between legacy JSON and Messages');
      }
    }
    const record = JSON.parse(attachment.body);
    const binding = `${variant.scenarioId}/${variant.mode}/${variant.variantId}`;
    assert.deepEqual({
      commandId: record.commandId,
      attempt: record.attempt,
      contractDigest: record.contractDigest,
      candidateSourceSha256: record.candidateSourceSha256,
      binding: record.binding,
      inputSha256: record.inputSha256,
    }, {
      ...expected,
      binding,
      inputSha256: Object.fromEntries(Object.entries(variant.inputs).map(([name, input]) => [name, input.sha256])),
    }, 'Observation provenance differs from the selected case');
    assert.ok(record.observations && typeof record.observations === 'object' && Object.keys(record.observations).length > 0,
      'The oracle attachment lacks observations');
    return { binding, cucumberAttemptId: start.id, ...(includeEvidence && { evidence: record.observations }) };
  });

  assert.equal(stepStarts.length, executedSteps, 'Messages include steps from another recorded attempt');
  assert.equal(stepFinishes.length, executedSteps, 'Messages include finishes from another recorded attempt');
  assert.ok(previousFinish < envelopeOrder.get(runEnd[0]), 'Messages finished the run before the last case');
  return observations;
}
