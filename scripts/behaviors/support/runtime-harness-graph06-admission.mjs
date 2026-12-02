import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, relative, resolve } from 'node:path';

export const graphFocusProjectKey = 'UAR_B4_FOCUSED_GRAPH_PROJECT';
const phase = 'runtime-harness-gap-closure';
const change = 'harness-task-graph-lifecycle';
const task = 'harness-task-graph-lifecycle-3-1';
const scenario = 'GRAPH-06';
const pin = /^[a-f0-9]{64}$/;
const hash = value => createHash('sha256').update(value).digest('hex');
const source = 'scripts/behaviors/support/runtime-harness-graph06-admission.mjs';
const planPath = 'target/runtime-harness-gap-closure/b4-build/focused-graph-plan.json';

function readKbd(project, args) {
  return JSON.parse(execFileSync(resolve(homedir(), '.local/bin/prometheus'), ['kbd', '--path', project, ...args], {
    encoding: 'utf8', timeout: 30_000, maxBuffer: 16 * 1024 * 1024,
    env: { PATH: '/usr/bin:/bin', PROMETHEUS_KBD_CONTROL_PLANE: '0' },
  }));
}

function activeGraphStep(project, root, ref) {
  const state = readKbd(project, ['validation', 'inspect']);
  const { activePath } = state;
  assert.ok(state.validationFreeze && activePath.phaseId === phase && activePath.changeId === change
    && activePath.taskId === task, 'Canonical GRAPH-06 owner or validation freeze differs');
  const matches = Object.values(state.activeGates).flatMap(gate => {
    const scope = /^focused:([a-f0-9]{64}):([0-9]+)$/.exec(gate.scope);
    if (!scope || gate.phaseId !== phase || gate.worktree !== root) return [];
    const [, grantId, position] = scope;
    const record = state.focusedGrants[grantId];
    const grant = record?.manifest;
    const step = grant?.steps[Number(position)];
    if (step?.commandRef !== ref) return [];
    assert.ok(record.starts[position] === gate.id && grant.kind === 'kbd.focused-grant/v1'
      && grant.projectId === state.projectId && grant.runId === state.runId
      && grant.preparedRoot === root && grant.phaseId === phase && grant.planRevision === state.planRevision
      && grant.ownerChange === change && grant.ownerTask === task && grant.scenarioId === scenario
      && pin.test(grant.contractDigest), 'Focused graph gate lineage differs');
    return [{ grant, step, gate, grantId, record, state }];
  });
  assert.equal(matches.length, 1, 'Expected one active native GRAPH-06 gate');
  return matches[0];
}

function readFocusedInputs(base, root, project, ref, fixturePath, entry, kind) {
  assert.ok(isAbsolute(project) && realpathSync(project) === project && project !== root,
    'Expected distinct canonical KBD project and graph prepared root');
  const { grant, step, gate, grantId, record, state } = activeGraphStep(project, root, ref);
  assert.ok(step.cwd === '.' && step.executablePath === process.execPath && gate.executable === 'node',
    'Focused graph executable or working directory changed');
  const invocation = [relative(root, process.argv[1]), ...process.argv.slice(2)];
  if (entry === 'launcher') invocation.unshift(process.execPath);
  else assert.equal(entry, 'cucumber');
  const expected = entry === 'launcher' ? step.argv : step.argv.slice(step.argv.indexOf('--') + 1);
  assert.deepEqual(invocation, expected, 'Focused graph invocation differs from the admitted grant');
  assert.deepEqual(step.env, Object.fromEntries(Object.entries(process.env).filter(([key]) => key !== '__CF_USER_TEXT_ENCODING')),
    'Focused graph environment differs from the admitted grant');
  assert.equal(hash(readFileSync(process.execPath)), step.executableSha256, 'Focused Node bytes changed');

  const { binding } = readKbd(project, ['phase', 'disposition', '--id', phase, '--json']);
  assert.ok(binding?.contractDigest === grant.contractDigest && binding.planRevision === grant.planRevision
    && binding.scenarioDigests[scenario] === grant.scenarioDigest, 'Adopted GRAPH-06 binding changed');
  const path = resolve(project, '.kbd-orchestrator/phases', phase, 'adopted', grant.contractDigest + '.json');
  const bytes = readFileSync(path);
  assert.equal(hash(bytes), grant.contractDigest, 'Bound contract snapshot bytes changed');
  const snapshot = JSON.parse(bytes);
  const selected = snapshot.boundaryPacket.commands.find(row => row.id === ref);
  assert.equal(selected?.kind, kind);
  assert.deepEqual(selected.scenarioIds, [scenario]);
  assert.deepEqual(selected.argv, step.argv, 'Adopted focused argument bytes changed');

  function verifyInput(name, expected) {
    const digest = grant.inputDigests[name];
    assert.ok(pin.test(digest) && (expected === undefined || expected === digest), 'Missing or changed focused input pin for ' + name);
    return base.readBound(name, digest);
  }
  verifyInput(source);
  const fixture = JSON.parse(verifyInput(fixturePath));
  const plan = JSON.parse(verifyInput(planPath));
  assert.ok(plan.kind === 'uar.graph06-native-focus-plan/v1' && plan.contractDigest === grant.contractDigest
    && plan.attemptId === fixture.attemptId && fixture.contractDigest === grant.contractDigest
    && pin.test(fixture.candidateSourceSha256) && fixture.candidateSourceSha256 === plan.candidateSourceSha256
    && Number.isSafeInteger(fixture.attempt) && fixture.attempt > 0, 'Focused graph fixture or plan lineage differs');
  assert.deepEqual(Object.keys(fixture.commands).sort(), ['b4-case-graph', 'b4-control-graph']);
  assert.ok(!Object.hasOwn(fixture, 'contextMedia') && !Object.hasOwn(fixture, 'importedMacBuilds'),
    'The focused fixture includes an unadmitted dependency');
  assert.equal(fixture.attemptId, 'attempt-001', 'Graph builds need the first-use attempt lineage');

  const builds = ['build-server-full', 'macos-build-server-full', 'build-external-identity-provider'].map(id => {
    const build = snapshot.boundaryPacket.commands.find(row => row.id === id && row.kind === 'build');
    assert.ok(build, 'Missing original graph build definition ' + id);
    return build;
  });
  if (kind !== 'run') verifyBuildPredecessor({ base, project, grant, grantId, record, state, fixture, plan });
  return { selected, builds, fixture, plan, verifyInput, grant, snapshot };
}

export function focusedGraphBuildInputs(base, root, project, fixturePath) {
  return readFocusedInputs(base, root, project, 'b4-prepare-graph-resume', fixturePath, 'launcher', 'run');
}

export function focusedGraphB4Inputs(base, root, project, commandId, fixturePath, entry = 'launcher') {
  assert.match(commandId ?? '', /^b4-(case|control)-graph$/);
  const kind = commandId === 'b4-case-graph' ? 'scenario' : 'negativeControl';
  const { selected, builds, fixture, plan, verifyInput, grant, snapshot } =
    readFocusedInputs(base, root, project, commandId + '-resume', fixturePath, entry, kind);
  const command = { ...selected, id: commandId };
  const packetPlan = { ...plan, behaviorCommandPlan: {
    ...plan.behaviorCommandPlan, commands: [command],
    scenarioCommandRefs: { [scenario]: { scenarioCommandRef: 'b4-case-graph', negativeControlCommandRef: 'b4-control-graph' } },
  } };
  return {
    ...base,
    readPlan: () => ({
      approved: { ...snapshot, boundaryPacket: { ...snapshot.boundaryPacket, commands: [command] } },
      packetPlan, schedule: plan.schedule,
    }),
    admit: () => ({
      freeze: { packet: [...builds, command], workspaceProductDiffSha256: fixture.candidateSourceSha256 },
      event: { contractDigest: grant.contractDigest }, fixture, verifyInput,
    }),
  };
}

function verifyBuildPredecessor({ base, project, grant, grantId, record, state, fixture, plan }) {
  const firstGateId = record.starts['0'];
  const native = Object.values(state.latestGateReceipts).find(receipt => receipt.gateId === firstGateId);
  assert.ok(native?.scope === 'focused:' + grantId + ':0' && native.phaseId === phase
    && native.outcome === 'passed' && native.exitCode === 0, 'Focused build prerequisite has no canonical pass');
  const directory = resolve(project, '.kbd-orchestrator/phases', phase, 'evidence/items', scenario, 'focused-' + grantId);
  const attempt = JSON.parse(readFileSync(resolve(directory, 'attempt.json')));
  assert.ok(attempt.focusedGrantSha256 === grantId && attempt.contractDigest === grant.contractDigest
    && attempt.scenarioDigest === grant.scenarioDigest && attempt.phase === phase && attempt.scenarioId === scenario,
  'Focused attempt readback does not match the native gate');
  const observation = attempt.commands[0];
  const stdoutName = 'stdout-b4-prepare-graph-resume.txt';
  assert.ok(observation?.commandId === 'b4-prepare-graph-resume' && observation.gateId === firstGateId
    && observation.scope === native.scope && observation.outcome === 'passed' && observation.exitCode === 0
    && observation.stdout?.path === stdoutName, 'Focused build attempt did not bind its result');
  const stdout = readFileSync(resolve(directory, stdoutName));
  assert.equal(hash(stdout), observation.stdout.sha256, 'Focused build output bytes changed');
  const built = JSON.parse(stdout);
  assert.ok(built.kind === 'uar.graph06-build-prerequisite/v1' && built.attemptId === fixture.attemptId
    && built.contractDigest === fixture.contractDigest && built.candidateSourceSha256 === fixture.candidateSourceSha256,
  'Focused build output belongs to another fixture');
  assert.deepEqual(built.settled.map(row => row.physicalStart), plan.schedule.starts.slice(0, 4).map(row => row.id));
  for (const row of built.settled) {
    const [venue, command] = row.physicalStart.split('/');
    assert.equal(row.receiptPath, 'target/runtime-harness-gap-closure/b4-build/receipts/graph-build-' + venue + '-' + command + '.json');
    base.readBound(row.receiptPath, row.sha256);
    if (venue === 'linux') assert.ok(row.containment?.containerAbsent === true
      && pin.test(row.containment.containerId) && row.containment.daemonId === plan.build.linux.daemonId
      && row.containment.imageId === plan.build.linux.imageId, 'Linux build containment does not match its pinned venue');
  }
  const reports = 'target/runtime-harness-gap-closure/b4-build/receipts/';
  assert.deepEqual(Object.keys(built.aggregates).sort(), [reports + 'graph-builds-linux.json', reports + 'graph-builds-macos.json']);
  for (const [name, digest] of Object.entries(built.aggregates)) base.readBound(name, digest);
}
