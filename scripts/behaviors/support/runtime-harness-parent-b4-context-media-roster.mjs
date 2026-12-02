import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile, realpath } from 'node:fs/promises';
import { isAbsolute } from 'node:path';
import { parentB4Schedule } from './runtime-harness-parent-b4-admission.mjs';
import { contextMediaImage } from './runtime-harness-parent-b4-context-media.mjs';

const phase = '.kbd-orchestrator/phases/runtime-harness-gap-closure';
const entries = ['initial', 'iteration', 'retry', 'failover', 'graph', 'resume'];
const nativeGroupPlacement = [
  ['failover', 'macos'], ['graph', 'macos'], ['initial', 'macos'],
  ['iteration', 'linux'], ['resume', 'linux'], ['retry', 'linux'],
];
const strategies = [
  ['SlidingWindow', 'sliding-window', { type: 'sliding_window', max_messages: 1 }],
  ['KeepFirstLast', 'keep-first-last', { type: 'truncate_middle', keep_first: 1, keep_last: 1 }],
  ['progressive summarization', 'progressive-summarization', { type: 'summarize', threshold: 2, summary_max_tokens: 64, model: null }],
];
const family = 'unknown_media_count';
const legacyMediaReference = 'media:sha256:fixture-media-17';
const text = new TextDecoder('utf-8', { fatal: true });
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const verifiedRosters = new WeakMap();
export const contextCountWindowMs = 2_710_000;

export const contextMediaRosterInputs = Object.freeze({
  corpus: Object.freeze({ path: `${phase}/evidence/execute/harness-model-profiles-routing/1.2/context-corpus-manifest.json`,
    sha256: '566297bffde023cb205198f901792677c40ae7f48c1fb1d479dbca4a0e682f6d' }),
  variants: Object.freeze({ path: `${phase}/b4-context-variant-bindings.draft.jsonl`,
    sha256: '4ffbb8361b8e9f4b4caf5e66ba8cfbffcb1b934f6410cf38236538ffe7ae9148' }),
  envelope: Object.freeze({ path: `${phase}/b4-context-corpus-execution-envelope.draft.json`,
    sha256: '4e01ba5e4d50e3842f00f97d16597f4a4692fb6c0bc7f06197b437d4aaca00ee' }),
  image: contextMediaImage,
});

function sortedKeys(_key, value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, value[key]]));
}

const canonicalSha = value => sha(JSON.stringify(value, sortedKeys));

/** Project original input identities for the fixture freeze. A symbolic corpus
 * reference has no historical bytes. The fixture uses the separately pinned
 * PNG to materialize that reference and must keep that image byte-for-byte. */
export function readContextMediaRoster({ corpus, variants, envelope, image }) {
  for (const [name, input] of Object.entries({ corpus, variants, envelope, image })) {
    assert.ok(input instanceof Uint8Array && sha(input) === contextMediaRosterInputs[name].sha256,
      `Context media fixture input changed: ${name}`);
  }
  const source = JSON.parse(text.decode(corpus)).failureCases;
  const assignment = text.decode(variants).trimEnd().split('\n').map(line => JSON.parse(line))
    .filter(row => row.primaryScenarioId === 'CTX-HIST-02');
  const expectedOrder = strategies.flatMap(([strategy, slug]) => entries.map(entry => [strategy, entry, `FAIL-${family}-${slug}-${entry}`]));
  assert.deepEqual(assignment.map(row => [row.strategy, row.entryPoint, row.caseId]), expectedOrder,
    'The original CTX-HIST-02 corpus order changed');

  const policies = new Map(strategies.map(([name, , policy]) => [name, policy]));
  const rows = assignment.map(row => {
    assert.deepEqual([row.sourceArray, row.sourceFamily, row.primaryEvidenceOwner, row.primaryScenarioCommand,
      row.expectedOutcome, row.sourceExpectedDispatch],
    ['failureCases', family, 'harness-model-profiles-routing-3-1', 'b4-case-context', 'unsupported_count', false],
    'Unexpected CTX-HIST-02 assignment');
    const original = source[row.sourceIndexZeroBased];
    assert.ok(original && original.id === row.caseId && original.failure === family && original.inputSha256 === row.inputSha256
      && canonicalSha(original.input) === row.inputSha256 && canonicalSha(original.expected) === row.expectedSha256,
    'Context media assignment no longer matches the immutable corpus row');
    const { strategy, entryPoint, records, count } = original.input;
    assert.deepEqual([strategy, entryPoint], [row.strategy, row.entryPoint], 'Context media entry or strategy changed');
    assert.deepEqual(records, [{ id: 'media-record-1', kind: 'media', protection: 'protected', reference: legacyMediaReference }],
      'The original symbolic media record changed');
    assert.deepEqual(count, { quality: 'approximate', revision: 'unknown-media-v1' }, 'The original count quality changed');
    assert.deepEqual(original.expected, { dispatch: false, outcome: 'unsupported_count', preservedRecordIds: ['media-record-1'] },
      'The original refusal and preservation expectations changed');
    return { caseId: row.caseId, inputSha256: row.inputSha256, expectedSha256: row.expectedSha256,
      sourceIndexZeroBased: row.sourceIndexZeroBased, strategy, entryPoint, contextStrategy: { ...policies.get(strategy) } };
  });

  const schedule = JSON.parse(text.decode(envelope));
  const scheduledGroups = schedule.workGroups.filter(group => group.sourceFamily === family);
  assert.deepEqual(scheduledGroups.map(group => group.runtimeEntry).sort(), [...entries].sort(), 'Missing context media schedule group');
  const groups = scheduledGroups.map(group => {
    const assigned = rows.filter(row => row.entryPoint === group.runtimeEntry);
    const identities = assigned.map(({ caseId, inputSha256, expectedSha256, sourceIndexZeroBased }) => ({
      caseId, inputSha256, expectedSha256, sourceIndexZeroBased,
    }));
    assert.deepEqual([group.sourceArray, group.storageMode, group.strategy, group.inputCount, group.orderedInputIdentitySha256],
      ['failureCases', null, null, identities.length, canonicalSha(identities)], 'Context media schedule group lost its exact inputs');
    const { caseWorkAndReceiptSeconds, durableOrFailurePreparationReserveSeconds, nestedTransitionReserveSeconds, subtotalSeconds } = group;
    const { baseSecondsPerInput, preparationReserveSeconds, nestedTransitionReserveSeconds: scheduledTransition } = schedule.clockModel;
    const transition = ['graph', 'iteration', 'retry'].includes(group.runtimeEntry) ? scheduledTransition : 0;
    assert.deepEqual([caseWorkAndReceiptSeconds, durableOrFailurePreparationReserveSeconds, nestedTransitionReserveSeconds],
      [baseSecondsPerInput, preparationReserveSeconds, transition], 'Context media per-input clocks differ from their scheduled entry');
    assert.ok([baseSecondsPerInput, preparationReserveSeconds, scheduledTransition].every(seconds => Number.isSafeInteger(seconds) && seconds > 0)
      && subtotalSeconds === identities.length * (baseSecondsPerInput + preparationReserveSeconds + transition),
    'Context media group cannot share or duplicate an input reservation');
    return { entryPoint: group.runtimeEntry, caseIds: assigned.map(row => row.caseId),
      orderedInputIdentitySha256: group.orderedInputIdentitySha256,
      caseWorkAndReceiptSeconds, durableOrFailurePreparationReserveSeconds, nestedTransitionReserveSeconds, subtotalSeconds };
  });

  const corpusCapacity = schedule.workGroups.reduce((total, group) => ({
    groups: total.groups + 1, rows: total.rows + group.inputCount, seconds: total.seconds + group.subtotalSeconds,
  }), { groups: 0, rows: 0, seconds: 0 });
  return { rows, groups, corpusCapacity,
    mediaFixture: { sourceReference: legacyMediaReference, mime: 'image/png', ...contextMediaRosterInputs.image } };
}

/** Match one native placement per original work group to the adopted root. */
export function projectContextMediaRosterPlacement(inputs, physical) {
  return placeContextMediaRoster(readContextMediaRoster(inputs), physical);
}

function placeContextMediaRoster({ rows, groups, corpusCapacity }, physical) {
  assert.deepEqual([physical.id, physical.definition], ['macos/controller/b4-case-context', 'b4-case-context'],
    'Context media roster is outside its adopted physical start');
  function reservation(id, stage, count, source) {
    const matches = physical.reservations.filter(row => row.id === id);
    assert.equal(matches.length, 1, `Expected one physical reservation for ${id}`);
    const [row] = matches;
    assert.ok(row.stage === stage && row.count === count && row.source === source
      && Number.isSafeInteger(row.secondsPerReservation) && row.secondsPerReservation > 0
      && row.totalSeconds === row.secondsPerReservation * count, `Context media reservation changed at ${id}`);
    return row.secondsPerReservation;
  }
  const corpusSource = 'b4-context-corpus-execution-envelope.draft.json';
  const groupSource = 'b4-durable-store-transport.draft.json#allocationInputs';
  assert.equal(reservation('frozen-protected-context-corpus', 'work', 1, corpusSource), corpusCapacity.seconds,
    'Context media cannot charge its original rows to another work reservation');
  const groupSetup = reservation('frozen-group-fixture-leases/bounded-acquisition', 'fixtureSetup', corpusCapacity.groups, groupSource);
  const groupTerminal = reservation('frozen-group-fixture-leases/bounded-settlement', 'terminal', corpusCapacity.groups, groupSource);
  const rowSetup = reservation('corpus-owned-case-state/acquire', 'fixtureSetup', corpusCapacity.rows, corpusSource);
  const rowTerminal = reservation('corpus-owned-case-state/retire', 'terminal', corpusCapacity.rows, corpusSource);
  assert.deepEqual(groups.map(group => group.entryPoint), nativeGroupPlacement.map(([entry]) => entry),
    'Native context media placement changed the frozen group order');

  const placed = groups.map(({ entryPoint, caseIds, orderedInputIdentitySha256, subtotalSeconds,
    caseWorkAndReceiptSeconds, durableOrFailurePreparationReserveSeconds, nestedTransitionReserveSeconds }, index) => ({
    entryPoint, venue: nativeGroupPlacement[index][1], caseIds, orderedInputIdentitySha256,
    groupSetupSeconds: groupSetup, groupTerminalSeconds: groupTerminal,
    rowSetupSeconds: rowSetup, rowTerminalSeconds: rowTerminal,
    rowWorkSeconds: caseWorkAndReceiptSeconds, rowPreparationSeconds: durableOrFailurePreparationReserveSeconds,
    rowTransitionSeconds: nestedTransitionReserveSeconds, subtotalSeconds,
  }));
  const placedIds = placed.flatMap(group => group.caseIds);
  assert.deepEqual([...placedIds].sort(), rows.map(row => row.caseId).sort(),
    'Native context media placement lost or duplicated an original row');
  return { kind: 'uar.b4-context-media-roster-placement/v1', physicalStart: physical.id, groups: placed };
}

export function contextMediaGroupSeconds(group) {
  return group.subtotalSeconds + group.groupSetupSeconds + group.groupTerminalSeconds
    + group.caseIds.length * (group.rowSetupSeconds + group.rowTerminalSeconds);
}

export function contextMediaWorkerWindows(placement, physical) {
  function reservedMs(id, stage) {
    const rows = physical.reservations.filter(row => row.id === id && row.stage === stage);
    assert.ok(rows.length === 1 && Number.isSafeInteger(rows[0].totalSeconds) && rows[0].totalSeconds > 0,
      `Missing context media worker reservation: ${id}`);
    return rows[0].totalSeconds * 1_000;
  }
  assert.equal(placement.physicalStart, physical.id, 'The context media worker window changed physical roots');
  const pair = Object.fromEntries(['macos', 'linux'].map(venue => [venue, {
    setupWindowMs: reservedMs(`${venue}/shared-scoped-peer-readiness`, 'fixtureSetup'),
    workWindowMs: reservedMs(`${venue}/CTX-HIST-02/unshared-predicate-actions`, 'work'),
    settlementWindowMs: reservedMs(`${venue}/shared-owned-resource-settlement`, 'terminal'),
  }]));
  // Both workers wait on one serial controller. Each group's local clock
  // still caps its own fixture, evidence and settlement separately.
  const pairWindowMs = Object.values(pair).reduce((total, venue) =>
    total + venue.setupWindowMs + venue.workWindowMs + venue.settlementWindowMs, 0);
  const groupWindowMs = placement.groups.reduce((total, group) => total + contextMediaGroupSeconds(group) * 1_000, 0);
  return {
    countMs: contextCountWindowMs, workMs: contextCountWindowMs + pairWindowMs + groupWindowMs, pair,
    recoveryMs: reservedMs('parent-child-settlement-and-final-retention', 'terminal'),
  };
}

/** Reconcile the worker's exact groups with the same frozen inputs used by the controller. */
export async function readNativeContextMediaRoster({ venue, handoff, image, signal }) {
  const pins = { ...contextMediaRosterInputs, schedule: parentB4Schedule };
  const inputs = { ...handoff.inputs, image };
  assert.deepEqual(Object.keys(inputs).sort(), Object.keys(pins).sort(), 'Native context media roster lost a pinned input');
  const reads = await Promise.all(Object.entries(pins).map(async ([name, pin]) => {
    const actual = inputs[name];
    assert.ok(actual?.sha256 === pin.sha256 && isAbsolute(actual.path) && await realpath(actual.path) === actual.path,
      `Native context media roster input changed: ${name}`);
    const bytes = await readFile(actual.path, { signal });
    assert.equal(sha(bytes), pin.sha256, `Native context media roster bytes changed: ${name}`);
    return [name, bytes];
  }));
  const { schedule, ...sourceInputs } = Object.fromEntries(reads);
  const starts = JSON.parse(text.decode(schedule)).starts.filter(row => row.id === 'macos/controller/b4-case-context');
  assert.equal(starts.length, 1, 'Native context media roster lost its scheduled controller');
  const original = readContextMediaRoster(sourceInputs);
  const placement = placeContextMediaRoster(original, starts[0]);
  const placementSha256 = sha(JSON.stringify(placement));
  assert.equal(handoff.placementSha256, placementSha256, 'Native context media roster differs from the frozen placement');
  const groups = placement.groups.filter(group => group.venue === venue);
  assert.ok(groups.length > 0, 'Native context media worker has no assigned groups');
  assert.deepEqual(handoff.groups, groups, 'Native context media worker received another venue or group order');
  const roster = Object.freeze({ placementSha256, windows: contextMediaWorkerWindows(placement, starts[0]) });
  verifiedRosters.set(roster, { venue, groups, rows: new Map(original.rows.map(row => [row.caseId, row])) });
  return roster;
}

function requireVerifiedRoster(roster, selection) {
  const verified = verifiedRosters.get(roster);
  assert.ok(verified && verified.venue === selection.venue && roster.placementSha256 === selection.rosterPlacementSha256,
    'Native context media request is outside the worker-verified placement');
  return verified;
}

export function resolveNativeContextMediaRow({ roster, selection, caseId }) {
  const verified = requireVerifiedRoster(roster, selection);
  const group = verified.groups.find(entry => entry.caseIds.includes(caseId));
  assert.ok(group, 'Native context media row is not assigned to this worker');
  return structuredClone({ row: verified.rows.get(caseId), group });
}

export function nativeContextMediaGroups({ roster, selection }) {
  return structuredClone(requireVerifiedRoster(roster, selection).groups);
}
