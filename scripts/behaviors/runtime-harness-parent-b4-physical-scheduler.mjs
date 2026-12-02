import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { lstat, open } from 'node:fs/promises';
import { homedir } from 'node:os';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { focusedRoutingPhaseId, launchAgentArtifactReceiptPath, parentB4Inputs, phaseId }
  from './support/runtime-harness-parent-b4-admission.mjs';

const schedulerSource = 'scripts/behaviors/runtime-harness-parent-b4-physical-scheduler.mjs';
const admissionSource = 'scripts/behaviors/support/runtime-harness-parent-b4-admission.mjs';
const bindingsSource = 'scripts/behaviors/support/runtime-harness-parent-b4-bindings.mjs';
const graphBuildSource = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs';
const frontendBuildSource = 'scripts/behaviors/support/runtime-harness-parent-b4-frontend-build.mjs';
const launchAgentSource = 'scripts/behaviors/support/runtime-harness-parent-b4-launchagent.mjs';
const launchAgentTemplate = 'packaging/native/macos/com.prometheus.universal-agent-runtime.plist.in';
const coverageSource = 'scripts/behaviors/support/runtime-harness-parent-b4-coverage.mjs';
const strictEvalSource = 'scripts/behaviors/support/runtime-harness-parent-b4-strict-eval.mjs';
const receiptDirectory = `target/${phaseId}/b4-build/receipts`;
const nativeBuildVenues = new Map([
  ['linux/build-server-full', 'linux'],
  ['macos/macos-build-server-full', 'macos'],
  ['linux/build-external-identity-provider', 'linux'],
  ['macos/build-external-identity-provider', 'macos'],
  ['linux/build-postgres', 'linux'],
  ['macos/macos-build-postgres', 'macos'],
]);
const frontendVenues = new Map([
  ['linux/build-frontend-candidate', 'linux'],
  ['macos/build-frontend-candidate', 'macos'],
]);
const retainedFrontendConsumers = new Map([
  ['linux/build-native-desktop-shell', 'linux'],
  ['macos/macos-build-native-desktop-shell', 'macos'],
  ['macos/controller/b4-case-routing', 'macos'],
]);
const coverageStart = 'local/frontend-unit-coverage';
const strictEvalVenues = new Map([
  ['linux/eval-strict-missing-baseline', 'linux'],
  ['macos/eval-strict-missing-baseline', 'macos'],
]);
const digest = /^[a-f0-9]{64}$/;
const monotonicNs = /^\d{1,20}$/;
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const now = () => process.hrtime.bigint();
const ns = seconds => BigInt(seconds) * 1_000_000_000n;

function deadline(at, parentSignal) {
  const timerSignal = new AbortController();
  const signal = AbortSignal.any([parentSignal, timerSignal.signal]);
  let timer;
  function arm() {
    const remaining = at - now();
    if (remaining <= 0n) {
      timerSignal.abort(new Error('The adopted physical schedule deadline elapsed'));
      return;
    }
    // Node clamps larger delays to one millisecond. Re-arm long reservations.
    timer = setTimeout(arm, Math.min(Number((remaining + 999_999n) / 1_000_000n), 2_147_483_647));
  }
  arm();
  return { signal, close: () => clearTimeout(timer) };
}

function checkStartOrder(schedule, commands) {
  const positions = new Map();
  const priorDefinitions = new Set();
  let previousPosition = 0;
  const rows = schedule.starts.map(physical => {
    const command = commands[physical.positionOneBased - 1];
    assert.ok(physical.positionOneBased >= previousPosition && command?.id === physical.definition
      && !positions.has(physical.id) && command.cwd === '.' && sha(JSON.stringify(command.argv)) === physical.argvSha256,
    `Unexpected physical command ${physical.id}`);
    assert.ok((physical.dependsOn ?? []).every(id => positions.has(id))
      && (physical.dependsOnDefinitions ?? []).every(id => priorDefinitions.has(id)),
    `Out-of-order physical dependency for ${physical.id}`);
    assert.ok(['fixtureSetupSeconds', 'workSeconds', 'venueWorkSeconds', 'terminalSeconds'].every(key =>
      Number.isSafeInteger(physical[key]) && physical[key] >= 0), `Invalid physical deadline for ${physical.id}`);
    assert.equal(physical.totalSeconds, physical.fixtureSetupSeconds + physical.workSeconds
      + physical.venueWorkSeconds + physical.terminalSeconds, `Inconsistent physical deadline for ${physical.id}`);
    positions.set(physical.id, physical.positionOneBased);
    priorDefinitions.add(command.id);
    previousPosition = physical.positionOneBased;
    return { physical, command };
  });
  assert.equal(rows.length, schedule.budget.toolCalls, 'Physical schedule root count changed');
  assert.equal(priorDefinitions.size, commands.length, 'The physical schedule omits an adopted command');
  return rows;
}

function requireGuardedSources(rows, fixture, bindings, bindingKey, verifyInput) {
  const verifiedInputs = new Set();
  for (const { command, physical } of rows) {
    if (!physical.id.startsWith('macos/controller/')) continue;
    const registered = Object.entries(bindings).filter(([, binding]) => binding.commandId === command.id);
    const boundScenarios = [...new Set(registered.map(([key]) => key.split('/')[0]))];
    const missing = command.scenarioIds.filter(id => !boundScenarios.includes(id));
    assert.equal(missing.length, 0, `${command.id} lacks source bindings for ${missing.join(', ')}`);
    assert.deepEqual(boundScenarios, command.scenarioIds, `Guarded scenario order changed for ${command.id}`);
    const variants = fixture.commands[command.id]?.variants;
    assert.deepEqual(variants?.map(bindingKey), registered.map(([key]) => key),
      `Candidate fixture variants differ from guarded sources for ${command.id}`);
    for (const [index, [, binding]] of registered.entries()) {
      const variant = variants[index];
      assert.deepEqual([variant.uri, variant.expandedName], [binding.uri, binding.expandedName],
        `Candidate fixture source differs for ${command.id}`);
      // These inputs exist at freeze. Predecessor receipts are checked after
      // their scheduled producers run. Reusing this check must not open them.
      for (const [name, input] of Object.entries({ ...binding.pinnedInputs, ...binding.extraFrozenInputs })) {
        assert.deepEqual(variant.inputs?.[name], input, `Candidate frozen input ${name} differs for ${command.id}`);
        const pin = `${input.path}:${input.sha256}`;
        if (verifiedInputs.has(pin)) continue;
        verifyInput(input.path, input.sha256);
        verifiedInputs.add(pin);
      }
    }
  }
}

// The host calls this entry inside the admitted native process owner. It
// supplies the actual spawn/settle operation, cwd and shared receipt mount.
// On Linux the owner runs within the qualified broker lane; the Mac does not
// run Cargo on behalf of the Linux row or manufacture the native receipt.
export async function runParentB4NativeReceiptRoot({ root, nativeRoot, sourceRoot, physicalStart, invocationId, fixture, commands,
  inputPins, openedInputs, predecessorEvidence, runOwned, observeStrictPeer, workSignal, signal }) {
  signal.throwIfAborted();
  assert.equal(typeof runOwned, 'function', 'The native physical owner is unavailable');
  const venue = nativeBuildVenues.get(physicalStart);
  const frontendVenue = frontendVenues.get(physicalStart);
  const strictVenue = strictEvalVenues.get(physicalStart);
  const source = parentB4Inputs(sourceRoot);
  assert.equal(source.ownedPath(schedulerSource), fileURLToPath(import.meta.url), 'Native receipt worker changed source mounts');
  const adapterSources = strictVenue ? [strictEvalSource] : frontendVenue ? [frontendBuildSource]
    : venue ? [] : [bindingsSource, coverageSource, frontendBuildSource];
  for (const path of [schedulerSource, admissionSource, graphBuildSource, ...adapterSources]) {
    assert.match(inputPins?.[path] ?? '', digest, `Missing native worker source pin for ${path}`);
    source.readBound(path, inputPins[path]);
  }
  let invoked = false;
  function oneStart(request) {
    assert.ok(!invoked && request.physicalStart === physicalStart, 'Physical owner was asked to repeat or substitute a start');
    invoked = true;
    return runOwned(request);
  }
  if (venue) {
    assert.equal(nativeRoot, sourceRoot, 'The native build must use the candidate mount that supplied the pinned worker');
    const { runGraphBuildPredecessor, graphBuildObservationPath } = await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
    await runGraphBuildPredecessor({ root, nativeRoot, venue, fixture, commands, physicalStart, runOwned: oneStart, signal });
    const commandId = physicalStart.slice(venue.length + 1);
    return graphBuildObservationPath(venue, commandId);
  }
  if (frontendVenue) {
    assert.equal(nativeRoot, sourceRoot, 'The native Vite build must use the candidate mount that supplied the pinned worker');
    const { runFrontendBuildPredecessor } = await import('./support/runtime-harness-parent-b4-frontend-build.mjs');
    return runFrontendBuildPredecessor({ root, nativeRoot, venue: frontendVenue, fixture, commands, physicalStart, invocationId,
      runOwned: oneStart, signal });
  }
  if (strictVenue) {
    const { runStrictEvalPredecessor } = await import('./support/runtime-harness-parent-b4-strict-eval.mjs');
    return runStrictEvalPredecessor({ root, nativeRoot, venue: strictVenue, physicalStart, invocationId, fixture, commands, inputPins,
      predecessorEvidence, runOwned: oneStart, observeStrictPeer, workSignal, signal });
  }
  assert.ok(physicalStart === coverageStart && nativeRoot === root && typeof openedInputs === 'function',
    'The physical start has no native receipt adapter');
  const { runFrozenCoveragePredecessor } = await import('./support/runtime-harness-parent-b4-bindings.mjs');
  const { coverageOutputs } = await import('./support/runtime-harness-parent-b4-coverage.mjs');
  await runFrozenCoveragePredecessor({ root, fixture, commands, physicalStart, predecessorEvidence,
    readFrozenInput: openedInputs, readPredecessor: parentB4Inputs(root).readBound, runOwned: oneStart, signal });
  return coverageOutputs.frontendRun;
}

// The Linux broker calls this in the existing consumer's setup on the same
// native mount the command will use. It has no spawn or installation authority.
export async function verifyParentB4NativeFrontendInput({ root, nativeRoot, sourceRoot, venue, fixture, commands, physicalStart,
  invocationId, inputPins, evidence, signal }) {
  signal.throwIfAborted();
  assert.equal(retainedFrontendConsumers.get(physicalStart), venue, 'The frontend input belongs to a different physical consumer');
  assert.ok((venue === 'macos' ? process.platform === 'darwin' : process.platform === 'linux') && process.arch === 'x64',
    'The retained bundle must be verified in the consumer’s native venue');
  const source = parentB4Inputs(sourceRoot);
  assert.equal(source.ownedPath(schedulerSource), fileURLToPath(import.meta.url), 'The frontend input worker changed source mounts');
  assert.equal(nativeRoot, sourceRoot, 'The frontend input must be read from the consumer’s pinned native source mount');
  for (const path of [schedulerSource, admissionSource, frontendBuildSource]) {
    assert.match(inputPins?.[path] ?? '', digest, `Missing frontend input worker source pin for ${path}`);
    source.readBound(path, inputPins[path]);
  }
  const { readFrontendBuildReceipt, verifyRetainedFrontendBundle } = await import('./support/runtime-harness-parent-b4-frontend-build.mjs');
  const receipt = readFrontendBuildReceipt({ venue, fixture, commands, evidence, read: parentB4Inputs(root).readBound });
  const bundleSha256 = await verifyRetainedFrontendBundle({ nativeRoot, receipt, signal });
  return { physicalStart, invocationId, buildReceipt: { path: evidence.path, sha256: evidence.sha256 }, bundleSha256, nativeRoot };
}

async function writeOnce(path, value) {
  const file = await open(path, 'wx', 0o600);
  try {
    await file.writeFile(JSON.stringify(value) + '\n');
    await file.sync();
  } finally {
    await file.close();
  }
}

/** Entry for the KBD-authorized host. `host.execute` owns qualified Mac or
 * Linux setup, effects, metering and terminal cleanup for exactly one row.
 * It runs the frozen argv directly or calls the pinned receipt worker inside
 * that same native root, then returns a settled independent outcome. For
 * a desktop row the host also enforces the launch-relative work allowance.
 * The Linux broker runs the frontend input reader in the same consuming
 * container and mount and records observation and spawn on the controller clock. */
export async function runParentB4PhysicalSchedule({ root, host, signal, selectedPhase = phaseId }) {
  signal.throwIfAborted();
  assert.equal(process.platform, 'darwin', 'The parent B4 coordinator is native Mac');
  assert.equal(process.arch, 'x64', 'The parent B4 coordinator is Intel');
  assert.equal(typeof host?.execute, 'function', 'The qualified physical host is unavailable');
  const source = parentB4Inputs(root, selectedPhase);
  assert.equal(source.ownedPath(schedulerSource), fileURLToPath(import.meta.url), 'The physical scheduler changed roots');
  const { approved, schedule } = source.readPlan();
  const { fixture, freeze, candidateManifestSha256, verifyInput } = source.admit(approved);
  for (const path of [schedulerSource, bindingsSource, graphBuildSource, frontendBuildSource, launchAgentSource, coverageSource, strictEvalSource]) {
    verifyInput(path);
  }
  const { bindings, sourcePaths, stepPaths, bindingPaths, bindingKey } = await import(pathToFileURL(source.ownedPath(bindingsSource)).href);
  for (const path of [...sourcePaths, ...stepPaths, ...bindingPaths]) verifyInput(path);
  const rows = checkStartOrder(schedule, freeze.packet);
  requireGuardedSources(rows, fixture, bindings, bindingKey, verifyInput);
  const { graphBuildObservationPath, verifyRetainedGraphVenueBuilds } =
    await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
  if (fixture.importedMacBuilds) {
    await verifyRetainedGraphVenueBuilds({ root, venue: 'macos', fixture, commands: freeze.packet, signal });
  }
  const { frontendBuildReceiptPath, readFrontendBuildReceipt } = await import('./support/runtime-harness-parent-b4-frontend-build.mjs');
  const { renderOwnedLaunchAgent, verifyOwnedLaunchAgentArtifacts } = await import('./support/runtime-harness-parent-b4-launchagent.mjs');
  const { coverageOutputs } = await import('./support/runtime-harness-parent-b4-coverage.mjs');
  const { strictEvalObservationPath } = await import('./support/runtime-harness-parent-b4-strict-eval.mjs');
  assert.match(fixture.packetStartedMonotonicNs, monotonicNs);
  const started = BigInt(fixture.packetStartedMonotonicNs);
  assert.ok(started <= now(), 'The native packet clock has not started');
  const packetTerminal = started + ns(schedule.budget.serialCeilingSeconds - schedule.packetFinalization.totalSeconds);
  const directory = source.ownedPath(receiptDirectory);
  const stat = await lstat(directory);
  assert.ok(stat.isDirectory() && stat.uid === process.getuid() && (stat.mode & 0o077) === 0,
    'The physical receipt directory is not private and owned');
  const lineage = { attemptId: fixture.attemptId, contractDigest: fixture.contractDigest,
    candidateSourceSha256: fixture.candidateSourceSha256 };
  assert.ok(now() < packetTerminal, 'The physical schedule has no remaining wall time');
  await writeOnce(source.insideRoot(`${receiptDirectory}/physical-schedule.started.json`),
    { kind: 'uar.b4-physical-schedule-start/v1', lineage, starts: rows.length, packetStartedMonotonicNs: String(started) });

  const settled = [];
  for (const { physical, command } of rows) {
    signal.throwIfAborted();
    const physicalDependencies = new Set(physical.dependsOn);
    if (physical.id === schedule.nativeVenue.root) {
      for (const id of schedule.nativeVenue.existingBuilds) physicalDependencies.add(id);
    }
    const definitionDependencies = new Set(physical.dependsOnDefinitions);
    const predecessors = settled.filter((row, earlier) => physicalDependencies.has(row.physicalStart)
      || definitionDependencies.has(rows[earlier].command.id));
    assert.ok([...physicalDependencies].every(id => predecessors.some(row => row.physicalStart === id)),
      `No earlier settled predecessor for ${physical.id}`);
    const start = now();
    const workLimit = start + ns(physical.totalSeconds - physical.terminalSeconds);
    const terminalLimit = start + ns(physical.totalSeconds);
    assert.ok(terminalLimit <= packetTerminal && workLimit < terminalLimit, `No work and cleanup reservation for ${physical.id}`);
    const setupLimit = start + ns(physical.fixtureSetupSeconds);
    const setup = deadline(setupLimit, signal);
    const work = deadline(workLimit, signal);
    // Interrupting work must leave the host its reserved terminal window.
    const terminal = deadline(terminalLimit, new AbortController().signal);
    const venue = nativeBuildVenues.get(physical.id);
    const frontendVenue = frontendVenues.get(physical.id);
    const frontendInputVenue = retainedFrontendConsumers.get(physical.id);
    const strictVenue = strictEvalVenues.get(physical.id);
    const invocationId = randomUUID();
    const needsPredecessor = strictVenue || physical.id === coverageStart;
    const predecessorEvidence = needsPredecessor ? predecessors.find(row => row.physicalStart === physical.dependsOn[0])?.evidence : undefined;
    const path = venue ? graphBuildObservationPath(venue, command.id)
      : frontendVenue ? frontendBuildReceiptPath(frontendVenue) : strictVenue ? strictEvalObservationPath(strictVenue)
        : physical.id === coverageStart ? coverageOutputs.frontendRun : null;
    const workerSha256 = freeze.inputSha256[schedulerSource];
    const receiptWorker = (venue ?? frontendVenue ?? strictVenue) === 'linux' ? Object.freeze({ module: schedulerSource, sha256: workerSha256,
      exportName: 'runParentB4NativeReceiptRoot', path, physicalStart: physical.id, invocationId,
      fixture: Object.freeze({ attempt: fixture.attempt, ...lineage }),
      commands: structuredClone(freeze.packet.filter(({ id }) => ['build-server-full', 'build-external-identity-provider', command.id].includes(id))),
      inputPins: Object.freeze({ ...freeze.inputSha256 }), predecessorEvidence }) : null;
    let localReceipt;
    let launchAgentReadback;
    const localAbort = new AbortController();
    const runLocalReceipt = path && !receiptWorker ? ({ nativeRoot, runOwned, observeStrictPeer }) => {
      assert.ok(!localReceipt, 'The physical host attempted to repeat the local receipt root');
      setup.signal.throwIfAborted();
      localReceipt = runParentB4NativeReceiptRoot({ root, nativeRoot, sourceRoot: root, physicalStart: physical.id, invocationId,
        fixture, commands: freeze.packet, inputPins: freeze.inputSha256, openedInputs: verifyInput, predecessorEvidence,
        observeStrictPeer, runOwned: request => {
          setup.signal.throwIfAborted();
          work.signal.throwIfAborted();
          assert.ok(now() <= setupLimit, 'Native receipt setup exceeded its reserved time');
          return runOwned({ ...request, signal: AbortSignal.any([work.signal, localAbort.signal]) });
        }, workSignal: AbortSignal.any([work.signal, localAbort.signal]),
        signal: AbortSignal.any([signal, terminal.signal, localAbort.signal]) });
      // The host should await this same promise. Retain it to verify that it did.
      localReceipt.catch(() => {});
      return localReceipt;
    } : null;
    try {
      let frontendInput;
      let expectedFrontendInput;
      let frontendInputWorker;
      let frontendInputObserved;
      let launchAgentInstallation;
      let verifyLaunchAgentArtifacts;
      if (frontendInputVenue) {
        const build = predecessors.find(row => row.physicalStart === `${frontendInputVenue}/build-frontend-candidate`)?.evidence;
        const receipt = readFrontendBuildReceipt({ venue: frontendInputVenue, fixture, commands: freeze.packet, evidence: build,
          read: source.readBound });
        expectedFrontendInput = { physicalStart: physical.id, invocationId, buildReceipt: build, bundleSha256: receipt.bundle.sha256 };
        if (frontendInputVenue === 'linux') {
          frontendInputWorker = { module: schedulerSource, sha256: workerSha256, exportName: 'verifyParentB4NativeFrontendInput',
            physicalStart: physical.id, invocationId, venue: frontendInputVenue, fixture: { ...lineage },
            commands: structuredClone(freeze.packet.filter(({ id }) => id === 'build-frontend-candidate')),
            inputPins: { ...freeze.inputSha256 }, evidence: { ...build } };
        } else {
          frontendInput = await verifyParentB4NativeFrontendInput({ root, nativeRoot: root, sourceRoot: root,
            venue: frontendInputVenue, fixture, commands: freeze.packet, physicalStart: physical.id,
            invocationId, inputPins: freeze.inputSha256, evidence: build, signal: setup.signal });
          assert.deepEqual(frontendInput, { ...expectedFrontendInput, nativeRoot: root },
            'The Mac consumer lost its exact frontend build input');
          frontendInputObserved = now();
        }
        if (physical.id === schedule.nativeVenue.root) {
          const installation = renderOwnedLaunchAgent({ templateBytes: verifyInput(launchAgentTemplate),
            operatorHome: homedir(), uid: process.getuid(), candidateManifestSha256 });
          const serverStart = 'macos/macos-build-server-full';
          const server = predecessors.find(row => row.physicalStart === serverStart)?.evidence;
          assert.equal(server?.path, graphBuildObservationPath('macos', 'macos-build-server-full'), 'The LaunchAgent omitted its native server build');
          const buildReceipt = source.readJson(server.path, server.sha256);
          assert.deepEqual([buildReceipt.kind, buildReceipt.lineage, buildReceipt.observation?.physicalStart],
            ['uar.b4-native-build-observation/v1', { venue: 'macos', ...lineage }, serverStart],
            'The LaunchAgent server build belongs to another candidate');
          const reservation = physical.reservations.find(row => row.id === 'launch-agent/installed-static-and-provenance-readback');
          assert.equal(reservation?.totalSeconds, 30, 'The LaunchAgent artifact readback changed its adopted allowance');
          launchAgentInstallation = { ...structuredClone(installation), plist: Buffer.from(installation.plist) };
          verifyLaunchAgentArtifacts = ({ observeOwnedListener, signal: stageSignal }) => {
            assert.ok(!launchAgentReadback, 'The native host attempted to repeat the LaunchAgent artifact readback');
            work.signal.throwIfAborted();
            const started = now();
            const artifactSignal = AbortSignal.any([work.signal, localAbort.signal, stageSignal]);
            launchAgentReadback = (async () => {
              const artifacts = await verifyOwnedLaunchAgentArtifacts({ installation, frontendReceipt: receipt,
                binarySha256: buildReceipt.observation.artifactSha256, observeOwnedListener, signal: artifactSignal });
              artifactSignal.throwIfAborted();
              const observed = now();
              assert.ok(observed <= started + ns(reservation.totalSeconds), 'The LaunchAgent artifact readback exceeded its work allowance');
              await writeOnce(source.insideRoot(launchAgentArtifactReceiptPath), {
                kind: 'uar.b4-launchagent-artifact-readback/v1', lineage, physicalStart: physical.id, invocationId,
                candidateManifestSha256, serverBuild: server, frontendBuild: build, artifacts,
                observedMonotonicNs: String(observed),
              });
              return { path: launchAgentArtifactReceiptPath, sha256: sha(source.readBound(launchAgentArtifactReceiptPath)) };
            })();
            launchAgentReadback.catch(() => {});
            return launchAgentReadback;
          };
        }
        setup.signal.throwIfAborted();
        assert.ok(now() <= setupLimit, 'Frontend input preparation exceeded the adopted setup window');
      }
      const result = await host.execute({ physical: structuredClone(physical), command: structuredClone(command),
        invocationId, lineage: { ...lineage }, predecessors: structuredClone(predecessors), receiptWorker, runLocalReceipt,
        frontendInput: structuredClone(frontendInput), frontendInputWorker, launchAgentInstallation, verifyLaunchAgentArtifacts,
        setupSignal: setup.signal, workSignal: work.signal, terminalSignal: terminal.signal });
      const hostReturned = now();
      terminal.signal.throwIfAborted();
      signal.throwIfAborted();
      assert.ok(hostReturned <= terminalLimit, `Physical root returned after the terminal limit: ${physical.id}`);
      assert.ok(result?.physicalStart === physical.id && result.argvSha256 === physical.argvSha256
        && result.processTreeSettled === true && result.stdioClosed === true
        && result.disposition === 'RECONCILED' && digest.test(result.evidence?.sha256),
      `Physical start is unresolved: ${physical.id}`);
      assert.ok(typeof result.workSettledMonotonicNs === 'string' && monotonicNs.test(result.workSettledMonotonicNs)
        && BigInt(result.workSettledMonotonicNs) >= start && BigInt(result.workSettledMonotonicNs) <= workLimit
        && BigInt(result.workSettledMonotonicNs) <= hostReturned,
      `The host did not observe work settle in the admitted window: ${physical.id}`);
      if (frontendInputWorker) {
        assert.equal(result.frontendInputWorkerSha256, workerSha256, 'The broker bypassed the native frontend input reader');
        const { nativeRoot, ...readback } = result.frontendInput ?? {};
        assert.ok(typeof nativeRoot === 'string' && nativeRoot.startsWith('/'), 'The Linux frontend input has no native root');
        assert.deepEqual(readback, expectedFrontendInput, 'The Linux consumer lost its exact frontend build input');
        assert.match(result.frontendInputObservedMonotonicNs, monotonicNs, 'The broker omitted its frontend input observation time');
        frontendInput = { ...readback, nativeRoot };
        frontendInputObserved = BigInt(result.frontendInputObservedMonotonicNs);
      }
      const desktopConsumer = frontendInput && physical.id !== schedule.nativeVenue.root;
      if (desktopConsumer) {
        assert.equal(result.nativeCwd, frontendInput.nativeRoot, 'The desktop shell started in a different frontend mount');
        assert.match(result.startedMonotonicNs, monotonicNs, 'The host omitted the desktop shell start time');
        const commandStarted = BigInt(result.startedMonotonicNs);
        const commandSettled = BigInt(result.workSettledMonotonicNs);
        assert.ok(frontendInputObserved >= start && frontendInputObserved <= commandStarted && commandStarted <= setupLimit,
          'The desktop shell started outside the frontend verification window');
        assert.ok(commandStarted <= commandSettled && commandSettled <= commandStarted + ns(physical.workSeconds),
          'The desktop shell exceeded its adopted work window');
      }
      if (path) {
        assert.ok(receiptWorker ? result.receiptWorkerSha256 === workerSha256 : await localReceipt === path,
          'The physical host bypassed the scheduled native receipt producer');
        terminal.signal.throwIfAborted();
        assert.equal(result.evidence.path, path, 'The native host did not return the scheduled receipt');
        if (frontendVenue) {
          readFrontendBuildReceipt({ venue: frontendVenue, fixture, commands: freeze.packet, evidence: result.evidence,
            read: source.readBound, invocationId });
        } else {
          const record = source.readJson(path, result.evidence.sha256);
          if (venue) assert.equal(record.kind, 'uar.b4-native-build-observation/v1', 'Unexpected native build receipt schema');
          if (strictVenue) assert.ok(record.kind === 'uar.b4-strict-eval-observation/v1' && record.rawExit === 2
            && record.invocationId === invocationId, 'Unexpected strict eval receipt schema or exit');
          if (physical.id === coverageStart) assert.deepEqual(record.frontendBuild, predecessorEvidence,
            'The coverage receipt omitted the scheduled frontend build evidence');
          const nativeVenue = venue ?? strictVenue;
          assert.deepEqual(nativeVenue ? record.lineage : [record.attemptId, record.contractDigest, record.candidateSourceSha256],
            nativeVenue ? { venue: nativeVenue, ...lineage } : Object.values(lineage), 'The receipt producer returned different candidate lineage');
          assert.equal(venue ? record.observation?.physicalStart : record.physicalStart, physical.id,
            'The native receipt belongs to a different physical row');
        }
      } else if (physical.id.startsWith('macos/controller/')) {
        const guardedPath = `${receiptDirectory}/${command.id}.guard.json`;
        assert.equal(result.evidence.path, guardedPath, 'The guarded root omitted its own launcher receipt');
        const guard = source.readJson(guardedPath, result.evidence.sha256);
        assert.deepEqual([guard.kind, guard.commandId, guard.physicalStart, guard.attempt, guard.contractDigest,
          guard.candidateSourceSha256, guard.disposition, guard.cucumberStarts, guard.child?.exitCode, guard.child?.signal,
          guard.child?.settledMonotonicNs],
        ['uar.b4-guarded-command/v1', command.id, physical.id, fixture.attempt, lineage.contractDigest,
          lineage.candidateSourceSha256, 'RECONCILED_CHILD', 1, 0, null, result.workSettledMonotonicNs],
        'The guarded root was not reconciled by the launcher');
        if (selectedPhase === focusedRoutingPhaseId) assert.deepEqual(guard.focusedAdmission, {
          phaseId: selectedPhase, physicalStarts: rows.map(row => row.physical.id), contextMediaAbsent: true,
        }, 'The focused guard did not prove the selected prerequisites');
        if (launchAgentInstallation) {
          const launchAgentArtifacts = await launchAgentReadback;
          assert.ok(launchAgentArtifacts, 'The native host omitted the LaunchAgent artifact readback');
          assert.deepEqual(result.launchAgentArtifacts, launchAgentArtifacts, 'The native host returned a different LaunchAgent artifact readback');
          assert.deepEqual(guard.launchAgentArtifacts, launchAgentArtifacts, 'The guarded routing case used a different LaunchAgent artifact readback');
        }
        if (command.id === 'b4-control-profiles') {
          const profile03 = guard.observations?.findIndex(({ binding }) => binding === 'PROFILE-03/control/coverage-falsifiers');
          assert.ok(Number.isInteger(profile03) && profile03 >= 0, 'The profile guard omitted the PROFILE-03 control');
          const inputs = guard.resolvedVariantInputs?.[profile03];
          const coverage = settled.find(row => row.physicalStart === coverageStart)?.evidence;
          const build = settled.find(row => row.physicalStart === 'macos/build-frontend-candidate')?.evidence;
          assert.ok(coverage && build, 'PROFILE-03 is missing its settled physical predecessors');
          assert.deepEqual([inputs?.frontendRun, inputs?.frontendBuild], [coverage, build],
            'PROFILE-03 did not consume the scheduler-settled coverage and build receipts');
        }
      } else {
        source.readBound(result.evidence.path, result.evidence.sha256);
      }
      const evidence = { path: result.evidence.path, sha256: result.evidence.sha256 };
      let frontendInputEvidence;
      if (frontendInput) {
        const launchAgentArtifacts = await launchAgentReadback;
        const inputPath = `${receiptDirectory}/frontend-input-${invocationId}.json`;
        const inputRecord = { kind: 'uar.b4-retained-frontend-input/v1', lineage, ...frontendInput, consumerReceipt: evidence,
          status: desktopConsumer ? 'VERIFIED_BEFORE_DESKTOP_START' : 'LAUNCHAGENT_ARTIFACTS_VERIFIED',
          ...(launchAgentArtifacts && { launchAgentArtifacts }),
          observedMonotonicNs: String(frontendInputObserved), ...(desktopConsumer && { startedMonotonicNs: result.startedMonotonicNs }) };
        await writeOnce(source.insideRoot(inputPath), inputRecord);
        frontendInputEvidence = { path: inputPath, sha256: sha(source.readBound(inputPath)) };
      }
      assert.ok(now() <= terminalLimit, `Physical evidence was read after the terminal limit: ${physical.id}`);
      settled.push({ physicalStart: physical.id, evidence, ...(frontendInputEvidence && { frontendInputEvidence }) });
    } finally {
      localAbort.abort();
      await localReceipt?.catch(() => {});
      await launchAgentReadback?.catch(() => {});
      setup.close();
      work.close();
      terminal.close();
    }
  }
  return settled;
}
