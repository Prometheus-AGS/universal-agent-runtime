import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parentB4Schedule } from './runtime-harness-parent-b4-admission.mjs';
import { challengeContextTerminalReceipt, checkContextTerminalReceipt, contextTerminalScenarios } from './runtime-harness-parent-b4-context-terminal.mjs';
import { readGraphVenueBuilds } from './runtime-harness-parent-b4-graph-builds.mjs';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';
import { requestGraphReplayVenue } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const digest = value => createHash('sha256').update(value).digest('hex');
const sha256 = /^[a-f0-9]{64}$/;
const venues = ['macos', 'linux'];
const actionMs = 450_000;
export const contextTerminalTimeoutMs = Object.freeze({ case: actionMs * 8, control: actionMs * 6 });

function readPinned(path, expected) {
  const bytes = readFileSync(path);
  if (expected !== undefined) assert.equal(digest(bytes), expected, 'The terminal evidence changed after freeze');
  return bytes;
}

export function contextTerminalWindows(physical, mode, scenarioId) {
  const commandId = `b4-${mode}-context`;
  assert.ok(contextTerminalScenarios.includes(scenarioId) && ['case', 'control'].includes(mode) && physical.id === `macos/controller/${commandId}`
    && physical.definition === commandId && physical.selectorIds.includes(scenarioId), 'The terminal case is outside its adopted physical start');
  const actions = mode === 'case' ? 4 : 3;
  return Object.fromEntries(venues.map(venue => {
    const rows = physical.reservations.filter(row => row.id === `${venue}/${scenarioId}/unshared-predicate-actions`);
    assert.ok(rows.length === 1 && rows[0].stage === 'work' && rows[0].secondsPerReservation * 1_000 === actionMs
      && rows[0].count === actions && rows[0].totalSeconds * 1_000 === actions * actionMs,
    'The terminal case lost its adopted per-venue actions');
    return [venue, actions * actionMs];
  }));
}

function readWindows(mode, scenarioId) {
  const { starts } = JSON.parse(readPinned(parentB4Schedule.path, parentB4Schedule.sha256));
  const matches = starts.filter(start => start.id === `macos/controller/b4-${mode}-context`);
  assert.equal(matches.length, 1, 'The terminal case has no unique physical root');
  return contextTerminalWindows(matches[0], mode, scenarioId);
}

function boundedAction(started, totalMs, stageMs) {
  const begin = process.hrtime.bigint();
  const clock = ns => ns + BigInt(stageMs) * 1_000_000n;
  const root = started + BigInt(totalMs) * 1_000_000n;
  const limit = clock(begin) < root ? clock(begin) : root;
  assert.ok(begin < limit, 'The terminal evidence exhausted its frozen deadline');
  const remaining = Number((limit - begin + 999_999n) / 1_000_000n);
  const signal = AbortSignal.timeout(remaining);
  return { signal, deadline: { monotonicNs: limit, epochMs: Date.now() + remaining }, finish() {
    signal.throwIfAborted();
    assert.ok(process.hrtime.bigint() < limit, 'The terminal evidence exceeded its frozen deadline');
  } };
}

function selectionsFor({ inputs, fixture, commands, scenarioId }) {
  const builds = readGraphVenueBuilds({ inputs, fixture, commands, read: readPinned });
  const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
  assert.deepEqual(builds.map(row => row.venue), venues, 'The terminal case changed its physical venues');
  return builds.map(({ venue, candidateArtifact, identityArtifact }) => ({ venue, attemptId, contractDigest,
    candidateSourceSha256, scenarioId, candidateArtifactSha256: candidateArtifact.sha256, identityArtifactSha256: identityArtifact.sha256 }));
}

async function readWitness(selection, pointer, signal) {
  assert.ok(pointer.venue === selection.venue && sha256.test(pointer.captureSha256), 'The terminal pointer changed venue or digest');
  const directory = graphObserverScope({ venue: pointer.venue, attemptId: selection.attemptId, runId: pointer.runId });
  const bytes = await readGraphRecord(join(directory, 'context-terminal.json'), signal);
  assert.ok(bytes && digest(bytes) === pointer.captureSha256, 'The private terminal witness changed after native settlement');
  const sealed = JSON.parse(bytes);
  assert.deepEqual(sealed.selection, selection, 'The terminal witness belongs to another candidate or contract');
  const { capture } = sealed;
  assert.ok(capture.scenarioId === selection.scenarioId && capture.runId === pointer.runId && capture.joined === true && [capture.eventsSha256, capture.runtimeConfigSha256,
    capture.providerFirstWireSha256, capture.agent?.agentReadbackSha256].every(value => sha256.test(value))
    && capture.databaseArtifactSha256 === pointer.databaseArtifactSha256 &&
    (pointer.venue === 'linux' ? sha256.test(pointer.databaseArtifactSha256) : pointer.databaseArtifactSha256 === undefined),
  'The terminal witness lost its native release, readbacks or owned settlement');
  return capture;
}

export async function collectContextTerminalCase({ inputs, fixture, commands, scenarioId, started = process.hrtime.bigint() }) {
  const windows = readWindows('case', scenarioId);
  const observed = [];
  for (const selection of selectionsFor({ inputs, fixture, commands, scenarioId })) {
    const stage = boundedAction(started, contextTerminalTimeoutMs.case, windows[selection.venue]);
    const pointer = await requestGraphReplayVenue(selection, stage.signal, stage.deadline);
    const capture = await readWitness(selection, pointer, stage.signal);
    assert.ok(!observed.some(row => row.runId === capture.runId || row.sessionId === capture.sessionId), 'A terminal case reused an owner run or session');
    observed.push({ ...pointer, sessionId: capture.sessionId, result: checkContextTerminalReceipt(capture) });
    stage.finish();
  }
  return { venues: observed };
}

export async function challengeContextTerminalPredecessor({ inputs, fixture, commands, scenarioId, started = process.hrtime.bigint() }) {
  const windows = readWindows('control', scenarioId);
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId, commandId: 'b4-case-context', includeResolvedInputs: true });
  const selections = selectionsFor({ inputs: record.resolvedInputs, fixture, commands, scenarioId });
  assert.deepEqual(record.evidence.venues.map(row => row.venue), venues, 'The terminal control needs both reconciled native receipts');
  const observed = [];
  for (const [index, selection] of selections.entries()) {
    const pointer = record.evidence.venues[index];
    const stageMs = windows[selection.venue] / 3;
    const readback = boundedAction(started, contextTerminalTimeoutMs.control, stageMs);
    const capture = await readWitness(selection, pointer, readback.signal);
    readback.finish();
    const compare = boundedAction(started, contextTerminalTimeoutMs.control, stageMs);
    assert.deepEqual(checkContextTerminalReceipt(capture), pointer.result, 'The copied terminal evidence differs from the guarded case');
    compare.finish();
    const falsify = boundedAction(started, contextTerminalTimeoutMs.control, stageMs);
    observed.push({ venue: pointer.venue, ...challengeContextTerminalReceipt(capture) });
    falsify.finish();
  }
  return { caseAttemptId: record.cucumberAttemptId, venues: observed };
}
