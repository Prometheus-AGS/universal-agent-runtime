import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, realpathSync } from 'node:fs';
import { resolve } from 'node:path';
import { Then } from '../../../node_modules/@cucumber/cucumber/lib/wrapper.mjs';
import { bindingKey, bindings, evidenceInputs, evidenceMediaType } from '../support/runtime-harness-parent-b4-bindings.mjs';
import { verifyProfile03Control } from '../support/runtime-harness-parent-b4-coverage.mjs';
import { verifyProfile04 } from '../support/runtime-harness-parent-b4-historical-routing.mjs';
import { verifyProfile06 } from '../support/runtime-harness-parent-b4-spec-profile.mjs';
import { challengeGraphReplayPredecessor, collectGraphReplayVenues } from '../support/runtime-harness-parent-b4-graph-replay.mjs';
import { challengeGraphCancellationPredecessor, collectGraphCancellationCase } from '../support/runtime-harness-parent-b4-graph-cancel-case.mjs';
import { challengeGraphTracePredecessor, collectGraphTraceCase } from '../support/runtime-harness-parent-b4-graph-trace.mjs';
import { challengeGraphDenialPredecessor, collectGraphDenialCase } from '../support/runtime-harness-parent-b4-graph-denial.mjs';
import { challengeGraphAccountingPredecessor, collectGraphAccountingCase } from '../support/runtime-harness-parent-b4-graph-accounting.mjs';
import { challengeGraphResumePredecessor, collectGraphResumeCase } from '../support/runtime-harness-parent-b4-graph-resume.mjs';
import { challengeContextCountPredecessor, collectContextCountCase } from '../support/runtime-harness-parent-b4-context-case.mjs';
import { challengeContextMediaPredecessor, collectNativeContextMediaReceipts,
  contextMediaStepTimeoutMs } from '../support/runtime-harness-parent-b4-context-media-case.mjs';
import { challengeContextTerminalPredecessor, collectContextTerminalCase,
  contextTerminalTimeoutMs } from '../support/runtime-harness-parent-b4-context-terminal-case.mjs';

import { focusedGraphB4Inputs, graphFocusProjectKey } from '../support/runtime-harness-graph06-admission.mjs';
import { fixturePath, parentB4Inputs } from '../support/runtime-harness-parent-b4-admission.mjs';

function graphFocusOracle(key, commandId, project) {
  assert.match(key, /^GRAPH-06\//);
  const root = realpathSync(process.cwd());
  const selection = focusedGraphB4Inputs(parentB4Inputs(root), root, project, commandId, fixturePath, 'cucumber').admit();
  return { ...selection, readInput: selection.verifyInput };
}

const verifiers = {
  'CTX-HIST-01/case/native-counts': collectContextCountCase,
  'CTX-HIST-01/control/counting-falsifiers': challengeContextCountPredecessor,
  'GRAPH-01/case/native-trace': collectGraphTraceCase,
  'GRAPH-01/control/trace-falsifiers': challengeGraphTracePredecessor,
  'GRAPH-02/case/native-replay': collectGraphReplayVenues,
  'GRAPH-02/control/replay-falsifiers': challengeGraphReplayPredecessor,
  'GRAPH-03/case/native-denial': collectGraphDenialCase,
  'GRAPH-03/control/denial-falsifiers': challengeGraphDenialPredecessor,
  'GRAPH-04/case/native-accounting': collectGraphAccountingCase,
  'GRAPH-04/control/accounting-falsifiers': challengeGraphAccountingPredecessor,
  'GRAPH-05/case/native-cancellation': collectGraphCancellationCase,
  'GRAPH-05/control/cancellation-falsifiers': challengeGraphCancellationPredecessor,
  'GRAPH-06/case/native-resume': collectGraphResumeCase,
  'GRAPH-06/control/resume-falsifiers': challengeGraphResumePredecessor,
  'PROFILE-06/case/spec-readback': verifyProfile06,
  'PROFILE-03/control/coverage-falsifiers': verifyProfile03Control,
  'PROFILE-04/case/disposition-and-current-evidence': verifyProfile04,
  'PROFILE-04/control/disposition-falsifiers': verifyProfile04,
  'PROFILE-06/control/spec-falsifiers': verifyProfile06,
};

function readDigest(path, digest) {
  const bytes = readFileSync(path);
  if (digest !== undefined) assert.equal(createHash('sha256').update(bytes).digest('hex'), digest, 'Oracle input bytes changed');
  return bytes;
}

async function verifyFrozenEvidence(key, verify) {
  const commandId = process.env.UAR_B4_SELECTION_ID;
  const binding = Object.hasOwn(bindings, key) ? bindings[key] : null;
  assert.ok(binding && binding.commandId === commandId, 'The oracle is outside the admitted command');
  assert.equal(typeof verify, 'function', 'The admitted scenario needs its qualified evidence step');
  const graphProject = process.env[graphFocusProjectKey];
  const focused = graphProject === undefined ? undefined : graphFocusOracle(key, commandId, graphProject);
  const fixture = focused?.fixture ?? JSON.parse(readFileSync(process.env.UAR_B4_FIXTURE_SET));
  const variants = fixture.commands[commandId].variants.filter((variant) => bindingKey(variant) === key);
  assert.equal(variants.length, 1, 'The oracle needs exactly one frozen source binding');
  const [variant] = variants;
  const freeze = focused?.freeze ?? JSON.parse(readFileSync('.kbd-orchestrator/phases/runtime-harness-gap-closure/b4-candidate-freeze.json'));
  const inputs = evidenceInputs(variant, fixture, freeze.packet, focused?.readInput ?? readDigest, readDigest);
  const verifierInputs = binding.predecessor && !['b4-case-context', 'b4-case-graph', 'graph-venue-builds'].includes(binding.predecessor)
    ? Object.fromEntries(Object.entries(inputs).map(([name, input]) => [name, { ...input, path: resolve(input.path) }]))
    : inputs;
  const observations = await verify({
    inputs: verifierInputs,
    mode: variant.mode,
    fixture,
    commands: freeze.packet,
  });
  assert.ok(observations && typeof observations === 'object' && Object.keys(observations).length > 0,
    'The oracle needs observed evidence');
  await this.attach(JSON.stringify({
    commandId,
    attempt: fixture.attempt,
    contractDigest: fixture.contractDigest,
    candidateSourceSha256: fixture.candidateSourceSha256,
    binding: key,
    inputSha256: Object.fromEntries(Object.entries(inputs).map(([name, input]) => [name, input.sha256])),
    observations,
  }), evidenceMediaType);
}

async function verifyStandardEvidence(key) {
  return verifyFrozenEvidence.call(this, key, verifiers[key]);
}

Then('the frozen profile evidence satisfies {string}', verifyStandardEvidence);
Then('the frozen graph evidence satisfies {string}', { timeout: 2_710_000 }, verifyStandardEvidence);
Then('the frozen context evidence satisfies {string}', { timeout: 2_710_000 }, verifyStandardEvidence);
Then('the frozen context media case evidence satisfies {string}', { timeout: contextMediaStepTimeoutMs.case }, async function (key) {
  const started = process.hrtime.bigint();
  assert.equal(key, 'CTX-HIST-02/case/native-media-roster', 'The media case step requires its exact frozen binding');
  return verifyFrozenEvidence.call(this, key, inputs => collectNativeContextMediaReceipts({ ...inputs, started }));
});
Then('the frozen context media control evidence satisfies {string}', { timeout: contextMediaStepTimeoutMs.control }, async function (key) {
  const started = process.hrtime.bigint();
  assert.equal(key, 'CTX-HIST-02/control/media-falsifiers', 'The media control step requires its exact frozen binding');
  return verifyFrozenEvidence.call(this, key, inputs => challengeContextMediaPredecessor({ ...inputs, started }));
});
Then('the frozen terminal case evidence satisfies {string}', { timeout: contextTerminalTimeoutMs.case }, async function (key) {
  const started = process.hrtime.bigint();
  assert.match(key, /^CTX-HIST-0[34]\/case\/native-terminal$/, 'The terminal case step requires its exact frozen binding');
  const [scenarioId] = key.split('/');
  return verifyFrozenEvidence.call(this, key, inputs => collectContextTerminalCase({ ...inputs, scenarioId, started }));
});
Then('the frozen terminal control evidence satisfies {string}', { timeout: contextTerminalTimeoutMs.control }, async function (key) {
  const started = process.hrtime.bigint();
  assert.match(key, /^CTX-HIST-0[34]\/control\/terminal-falsifiers$/, 'The terminal control step requires its exact frozen binding');
  const [scenarioId] = key.split('/');
  return verifyFrozenEvidence.call(this, key, inputs => challengeContextTerminalPredecessor({ ...inputs, scenarioId, started }));
});
