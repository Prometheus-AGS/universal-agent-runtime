import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { evidenceMediaType, historicalRoutingCommands } from './runtime-harness-parent-b4-bindings.mjs';
import { reconcileReports } from './runtime-harness-parent-b4-reports.mjs';

const authority = 'runtime-harness-historical-routing-failure-disposition';
const digestPattern = /^[a-f0-9]{64}$/;

function fact(condition, code) {
  if (!condition) throw Object.assign(new Error(`PROFILE-04 ${code}`), { code });
}

function checkedBytes(input) {
  fact(input && typeof input.path === 'string' && typeof input.sha256 === 'string', 'historical_routing_input_missing');
  const bytes = readFileSync(input.path);
  fact(createHash('sha256').update(bytes).digest('hex') === input.sha256, 'historical_routing_input_changed');
  return bytes;
}

function historicalUnknown(slots) {
  fact(Array.isArray(slots) && slots.length === 2 && slots.every((entry, index) => entry.slot === index + 1
    && entry.originalTestIdentity === null && entry.originalCommand === null && entry.originalEnvironment === null
    && entry.verdict === 'UNKNOWN' && !Object.hasOwn(entry, 'individualResultSource')), 'historical_original_must_remain_unknown');
}

function verifyActualRoots(roots, links) {
  fact(roots.length === historicalRoutingCommands.length && roots.every((root, index) =>
    root.commandId === historicalRoutingCommands[index] && root.settled === true
    && root.verdict === 'RECONCILED_CHILD' && digestPattern.test(root.guardSha256)
    && Array.isArray(root.observations) && root.observations.length > 0), 'historical_current_root_unproven');
  const byCommand = new Map(roots.map(root => [root.commandId, root]));
  const matches = (id, command, mode) => byCommand.get(command).observations.filter(observation =>
    observation.binding.split('/').slice(0, 2).join('/') === `${id}/${mode}`);
  return links.flatMap(({ scenarioId, scenario, negativeControl }) => {
    const cases = matches(scenarioId, scenario, 'case');
    const controls = matches(scenarioId, negativeControl, 'control');
    fact(cases.length > 0 && controls.length > 0, 'historical_current_case_or_control_missing');
    return [{ scenarioId, caseAttempts: cases.map(row => row.cucumberAttemptId), controlAttempts: controls.map(row => row.cucumberAttemptId) }];
  });
}

function evidenceFor({ commandId, inputs, fixture }) {
  const guardInput = inputs[`${commandId}.guard`];
  const guard = JSON.parse(checkedBytes(guardInput));
  const expected = { commandId, attempt: fixture.attempt, contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256 };
  fact(guard.kind === 'uar.b4-guarded-command/v1' && guard.commandId === expected.commandId
    && guard.attempt === expected.attempt && guard.contractDigest === expected.contractDigest
    && guard.candidateSourceSha256 === expected.candidateSourceSha256
    && guard.physicalStart === `macos/controller/${commandId}` && guard.disposition === 'RECONCILED_CHILD'
    && guard.cucumberStarts === 1 && guard.child?.childSettled === true && guard.child.exitCode === 0
    && guard.child.stopped === null && guard.child.signal === null, 'historical_current_root_unproven');
  const legacy = JSON.parse(checkedBytes(inputs[`${commandId}.json`]));
  const messages = checkedBytes(inputs[`${commandId}.messages`]).toString('utf8').trimEnd().split('\n').map(line => JSON.parse(line));
  const variants = fixture.commands[commandId]?.variants;
  fact(Array.isArray(variants) && variants.length > 0 && guard.resolvedVariantInputs?.length === variants.length,
    'historical_current_plan_missing');
  const resolved = variants.map((variant, index) => {
    const admitted = Object.entries(variant.inputs);
    const observed = guard.resolvedVariantInputs[index];
    fact(observed && Object.keys(observed).length === admitted.length && admitted.every(([name, planned]) => {
      const actual = observed[name];
      return actual?.path === planned.path && digestPattern.test(actual.sha256)
        && (planned.sha256 === actual.sha256 || (planned.sha256 === undefined && typeof planned.predecessor === 'string'));
    }), 'historical_current_observation_mismatch');
    return { ...variant, inputs: observed };
  });
  const observations = reconcileReports(legacy, messages, resolved, expected, evidenceMediaType);
  fact(Array.isArray(guard.observations) && guard.observations.length === observations.length
    && guard.observations.every((row, index) => row.binding === observations[index].binding
    && row.cucumberAttemptId === observations[index].cucumberAttemptId), 'historical_current_observation_mismatch');
  return { commandId, settled: true, verdict: guard.disposition, guardSha256: guardInput.sha256, observations };
}

function failAs(id, code, evaluate) {
  try {
    evaluate();
  } catch (error) {
    fact(error?.code === code, 'historical_falsifier_wrong_rejection');
    return { id, rejected: code };
  }
  throw new Error(`PROFILE-04 control accepted ${id}`);
}

export function verifyProfile04({ inputs, mode, fixture, commands }) {
  const history = JSON.parse(checkedBytes(inputs.historicalBinding));
  const event = JSON.parse(checkedBytes(inputs.historicalDecision));
  const proposal = JSON.parse(checkedBytes(inputs.historicalProposal));
  const decision = event.kind?.payload?.decision;
  fact(history.historicalAuthority?.id === authority && history.historicalAuthority.revision === 1053
    && history.historicalAuthority.eventId === 'cfe144c9-e8b3-4493-bccb-10ca2e8f12c1'
    && event.eventId === history.historicalAuthority.eventId && event.revision === history.historicalAuthority.revision
    && event.integrityHash === history.historicalAuthority.integrityHash && event.kind.type === 'decision_recorded'
    && decision?.id === authority && decision.planRevision === history.planRevision
    && decision.summary.includes(inputs.historicalProposal.sha256), 'historical_routing_decision_missing');
  historicalUnknown(history.unknownOriginalSlots);
  const recordedLinks = history.routingCaseControlLinks;
  fact(recordedLinks.length === 26 && new Set(recordedLinks.map(link => link.scenarioId)).size === 26,
    'historical_current_link_scope_changed');
  // Keep the signed historical crosswalk intact. Its current evidence joins use
  // the same scenario IDs on the exact case and control roots in the adopted packet.
  const approvedRoot = (scenarioId, kind) => {
    const matches = commands.filter(command => command.kind === kind && command.scenarioIds?.includes(scenarioId));
    fact(matches.length === 1 && historicalRoutingCommands.includes(matches[0].id), 'historical_current_link_scope_changed');
    return matches[0].id;
  };
  const links = recordedLinks.map(({ scenarioId }) => ({
    scenarioId,
    scenario: approvedRoot(scenarioId, 'scenario'),
    negativeControl: approvedRoot(scenarioId, 'negativeControl'),
  }));
  const roots = historicalRoutingCommands.map(commandId => evidenceFor({ commandId, inputs, fixture }));
  const currentLinks = verifyActualRoots(roots, links);
  const result = {
    historicalAuthority: history.historicalAuthority,
    originalSlots: history.unknownOriginalSlots,
    diagnosticAssertions: proposal.diagnosticAssertions,
    originalReports: history.historicalClaims,
    laterAggregateReports: history.laterAggregateContext,
    currentLinks,
  };
  if (mode === 'case') return result;
  fact(mode === 'control', 'historical_routing_mode_invalid');
  const guessed = structuredClone(history.unknownOriginalSlots);
  guessed[0].originalTestIdentity = 'guessed-diagnostic-id';
  const aggregateAsIndividual = structuredClone(history.unknownOriginalSlots);
  aggregateAsIndividual[0].verdict = 'PASS';
  aggregateAsIndividual[0].individualResultSource = history.laterAggregateContext[0].source;
  const placeholder = structuredClone(roots);
  placeholder[0].verdict = 'PASS';
  const omitted = structuredClone(roots);
  const first = links[0];
  const previous = omitted.find(row => row.commandId === first.negativeControl);
  previous.observations = previous.observations.filter(row => !row.binding.startsWith(`${first.scenarioId}/control/`));
  return { ...result, controls: [
    failAs('guessed_original', 'historical_original_must_remain_unknown', () => historicalUnknown(guessed)),
    failAs('aggregate_as_original_pass', 'historical_original_must_remain_unknown', () => historicalUnknown(aggregateAsIndividual)),
    failAs('placeholder_current_pass', 'historical_current_root_unproven', () => verifyActualRoots(placeholder, links)),
    failAs('omitted_current_control', 'historical_current_case_or_control_missing', () => verifyActualRoots(omitted, links)),
  ] };
}
