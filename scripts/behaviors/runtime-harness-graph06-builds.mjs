import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream, lstatSync, readFileSync, readlinkSync, realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { fixturePath, parentB4Inputs } from './support/runtime-harness-parent-b4-admission.mjs';
import { focusedGraphBuildInputs, graphFocusProjectKey } from './support/runtime-harness-graph06-admission.mjs';
import { graphBuildInputs, graphBuildObservationPath, publishGraphVenueBuildsFromSettlements, runGraphBuildPredecessor,
  verifyRetainedGraphIdentity, verifyRetainedGraphVenueBuilds } from './support/runtime-harness-parent-b4-graph-builds.mjs';

const entry = 'scripts/behaviors/runtime-harness-graph06-builds.mjs';
const planPath = 'target/runtime-harness-gap-closure/b4-build/focused-graph-plan.json';
const buildRoot = dirname(fixturePath);
const linuxReceiptMount = '/graph06-output';
const nativeSource = '/checkout';
const pin = /^[a-f0-9]{64}$/;
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const nativeStarts = [
  'linux/build-server-full',
  'macos/macos-build-server-full',
  'linux/build-external-identity-provider',
  'macos/build-external-identity-provider',
];
const productRepairOverlays = new Set([
  entry,
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-native-case.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-replay.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-supervisor.mjs',
]);

function groupExists(pid) {
  if (!pid) return false;
  try { process.kill(-pid, 0); return true; }
  catch (error) { if (error.code === 'ESRCH') return false; throw error; }
}

function observeMacBuildFamily(group, known) {
  const residents = new Map();
  const table = execFileSync('/bin/ps', ['-axo', 'pid=,ppid=,pgid=,lstart='], {
    encoding: 'utf8', maxBuffer: 2 * 1024 * 1024, timeout: 3000,
  });
  for (const line of table.trim().split('\n')) {
    const [pid, parent, groupId, ...start] = line.trim().split(/\s+/);
    residents.set(pid, { parent, groupId, start: start.join(' ') });
  }
  for (const [pid, row] of residents) {
    let current = pid;
    while (current !== '0' && residents.has(current)) {
      const process = residents.get(current);
      if (process.groupId === group || known.get(current) === process.start) {
        known.set(pid, row.start);
        break;
      }
      if (current === process.parent) break;
      current = process.parent;
    }
  }
  return [...known].filter(([pid, start]) => {
    const current = residents.get(pid);
    return current?.start === start && current.groupId !== group;
  });
}

async function runOwned(request, env, work, terminal) {
  work.throwIfAborted();
  terminal.throwIfAborted();
  const { argv, physicalStart, cwd, stdout, stderr } = request;
  const child = spawn(argv[0], argv.slice(1), { cwd, env, shell: false, detached: true,
    stdio: ['ignore', stdout, stderr] });
  let closed = false;
  let failure;
  let stopAt;
  let killed = false;
  let nextSample = 0;
  const knownFamily = new Map();
  child.once('error', error => { failure = error; });
  child.once('close', () => { closed = true; });
  const signalGroup = signal => {
    if (!child.pid) return;
    try { process.kill(-child.pid, signal); }
    catch (error) { if (error.code !== 'ESRCH') throw error; }
  };
  try {
    while (!closed || groupExists(child.pid)) {
      terminal.throwIfAborted();
      if (process.platform === 'darwin' && child.pid && Date.now() >= nextSample) {
        observeMacBuildFamily(String(child.pid), knownFamily);
        nextSample = Date.now() + 500;
      }
      if ((closed || work.aborted) && stopAt === undefined) {
        stopAt = Date.now();
        signalGroup('SIGTERM');
      } else if (stopAt !== undefined && !killed && Date.now() - stopAt > 5000) {
        killed = true;
        signalGroup('SIGKILL');
      }
      await delay(50, undefined, { signal: terminal });
    }
  } catch (error) {
    signalGroup('SIGKILL');
    child.unref();
    throw error;
  }
  if (failure) throw failure;
  if (process.platform === 'darwin') {
    const remaining = observeMacBuildFamily(String(child.pid), knownFamily);
    assert.ok(remaining.length === 0, 'Unresolved escaped native build descendants: ' + JSON.stringify(remaining));
  }
  work.throwIfAborted();
  assert.equal(stopAt, undefined, 'Native build required forced cleanup or left child processes');
  return { physicalStart, cwd, child, processTreeSettled: true, stdioClosed: true };
}

function windows(row, interrupted) {
  assert.ok(Number.isSafeInteger(row.totalSeconds) && Number.isSafeInteger(row.terminalSeconds)
    && row.terminalSeconds > 0 && row.totalSeconds > row.terminalSeconds, 'Invalid native build deadlines');
  return {
    work: AbortSignal.any([AbortSignal.timeout((row.totalSeconds - row.terminalSeconds) * 1000), interrupted]),
    terminal: AbortSignal.timeout(row.totalSeconds * 1000),
  };
}

function privateDirectory(root, path) {
  assert.ok(path.startsWith(root + '/') && realpathSync(path) === path, 'Build directory escaped the prepared root');
  const info = lstatSync(path);
  assert.ok(info.isDirectory() && info.uid === process.getuid() && (info.mode & 0o077) === 0,
    'Build directory is not private and owned');
  return path;
}

function buildRows(plan, commands) {
  assert.deepEqual(plan.schedule.starts.slice(0, 4).map(row => row.id), nativeStarts);
  assert.equal(plan.schedule.starts.length, 6, 'GRAPH-06 build preparation requires its six physical roots');
  return plan.schedule.starts.slice(0, 4).map((row, index) => {
    assert.equal(row.positionOneBased, index + 1, 'Native build order differs');
    const command = commands.find(item => item.id === row.definition);
    assert.ok(command && row.id.split('/')[1] === command.id && command.kind === 'build' && command.cwd === '.',
      'Native build definition does not match the retained contract');
    assert.equal(sha(JSON.stringify(command.argv)), row.argvSha256, 'Native build argv changed');
    return row;
  });
}

function readPinned(path, digest) {
  assert.ok(pin.test(digest ?? '') && realpathSync(path) === path && lstatSync(path).isFile(),
    'Expected a canonical pinned tool path');
  assert.equal(sha(readFileSync(path)), digest, 'Pinned native tool bytes changed');
}

function requireVacant(base, rows, build) {
  const outputs = Object.values(graphBuildInputs).map(entry => base.insideRoot(entry.path));
  for (const row of rows) {
    const venue = row.id.split('/')[0];
    const target = row.definition === 'build-external-identity-provider' ? 'identity' : 'server-full';
    const binary = target === 'identity' ? 'uar-jwt-proxy' : 'universal-agent-runtime';
    const out = venue === 'linux' ? build.linux.targets[target] : base.insideRoot(buildRoot + '/' + target);
    outputs.push(base.insideRoot(graphBuildObservationPath(venue, row.definition)),
      base.insideRoot(buildRoot + '/receipts/graph-build-' + venue + '-' + row.definition + '.log'),
      base.insideRoot(buildRoot + '/' + venue + '/' + target + '/debug/' + binary),
      resolve(out, 'debug', binary));
  }
  for (const path of outputs) {
    assert.ok(!lstatSync(path, { throwIfNoEntry: false }), 'Native build output already exists at ' + path);
  }
}

function macEnvironment(root, build) {
  const { nativeTools, buildEnvironment } = build.macos;
  for (const tool of ['node', 'cargo', 'rustc', 'env']) readPinned(nativeTools[tool].path, nativeTools[tool].sha256);
  readPinned(build.macos.ortLibrary.path, build.macos.ortLibrary.sha256);
  assert.equal(nativeTools.node.path, process.execPath);
  assert.equal(buildEnvironment.PATH.split(':')[0], dirname(nativeTools.cargo.path));
  assert.equal(dirname(nativeTools.rustc.path), dirname(nativeTools.cargo.path));
  assert.equal(buildEnvironment.CARGO_NET_OFFLINE, 'true');
  for (const key of ['CARGO_HOME', 'HOME', 'RUSTUP_HOME', 'TMPDIR']) privateDirectory(root, buildEnvironment[key]);
  return buildEnvironment;
}

function rowTarget(row) {
  return row.definition === 'build-server-full' ? 'server-full' : 'identity';
}

function linuxWorker(rowId) {
  assert.equal(process.platform, 'linux');
  assert.equal(process.arch, 'x64');
  assert.equal(realpathSync(process.cwd()), nativeSource);
  const plan = JSON.parse(readFileSync(resolve(nativeSource, planPath)));
  const fixture = JSON.parse(readFileSync(resolve(nativeSource, fixturePath)));
  const commands = plan.build.commands;
  const row = buildRows(plan, commands).find(item => item.id === rowId);
  assert.ok(row?.id.startsWith('linux/') && (plan.build.retainedIdentityPrerequisite === undefined
    || row.id === nativeStarts[0]), 'The Linux worker received an unselected build');
  const env = plan.build.linux.workerEnvironment;
  assert.equal(env.CARGO_NET_OFFLINE, 'true');
  assert.equal(env.CARGO_HOME, '/cargo-cache');
  const { work, terminal } = windows(row, interrupted.signal);
  return runGraphBuildPredecessor({ root: linuxReceiptMount, nativeRoot: nativeSource, venue: 'linux',
    fixture, commands, physicalStart: row.id, signal: terminal,
    runOwned: request => runOwned(request, env, work, terminal) });
}

async function pinnedLinuxDocker(root, { daemonId, imageId, dockerTool }, work) {
  const dockerPath = '/usr/local/bin/docker';
  assert.equal(realpathSync(dockerPath), dockerTool.path, 'Docker client path changed');
  readPinned(dockerTool.path, dockerTool.sha256);
  assert.match(daemonId, /^[a-f0-9-]{36}$/);
  assert.match(imageId, /^sha256:[a-f0-9]{64}$/);
  const env = { PATH: '/usr/local/bin:/usr/bin:/bin', HOME: homedir() };
  const execute = promisify(execFile);
  const docker = async (args, limit, signal = work) => (await execute(dockerPath, ['--context', 'orbstack', ...args], {
    cwd: root, env, timeout: limit, signal, encoding: 'utf8', maxBuffer: 128 * 1024,
  })).stdout.trim();
  const daemon = signal => docker(['info', '--format', '{{.ID}}'], 15_000, signal);
  assert.equal(await daemon(work), daemonId, 'Local build daemon changed');
  const endpoint = await docker(['context', 'inspect', 'orbstack', '--format', '{{.Endpoints.docker.Host}}'], 15_000);
  assert.match(endpoint, /^unix:\/\/\/[^\s]+$/, 'Build context must remain local');
  assert.equal(await docker(['image', 'inspect', '--format', '{{.Id}} {{.Os}} {{.Architecture}}', imageId], 15_000),
    imageId + ' linux amd64', 'Linux image does not match the frozen amd64 build image');
  return { docker, daemon };
}

async function runLinux(root, row, build, work, terminal) {
  const { daemonId, imageId, cargoHome, targets } = build.linux;
  const target = rowTarget(row);
  const targetDir = privateDirectory(root, targets[target]);
  const cacheDir = privateDirectory(root, cargoHome);
  assert.notEqual(targetDir, cacheDir);
  const { docker, daemon } = await pinnedLinuxDocker(root, build.linux, work);
  const name = 'uar-kbd-graph06-build-' + randomUUID();
  const label = 'uar.kbd.fixture=' + name;
  const idPattern = /^[a-f0-9]{64}$/;
  const mounted = [
    [root, nativeSource, false],
    [targetDir, resolve(nativeSource, buildRoot, target), true],
    [cacheDir, '/cargo-cache', true],
    [resolve(root, buildRoot, 'receipts'), resolve(linuxReceiptMount, buildRoot, 'receipts'), true],
    [resolve(root, buildRoot, 'linux'), resolve(linuxReceiptMount, buildRoot, 'linux'), true],
  ];
  const mounts = mounted.flatMap(([from, to, writable]) => {
    assert.ok(!from.includes(','), 'Native directory cannot be expressed as an exact bind mount');
    return ['--mount', 'type=bind,src=' + from + ',dst=' + to + (writable ? '' : ',readonly')];
  });
  const ids = async signal => {
    assert.equal(await daemon(signal), daemonId, 'Build daemon changed before settlement');
    const response = await docker(['container', 'ls', '-aq', '--no-trunc', '--filter', 'label=' + label], 15_000, signal);
    const found = response ? response.split('\n') : [];
    assert.ok(found.length <= 1 && found.every(id => idPattern.test(id)), 'Ambiguous Linux container ownership');
    return found;
  };
  const inspect = async (id, signal) => {
    const [object] = JSON.parse(await docker(['container', 'inspect', id], 15_000, signal));
    assert.equal(object.Id, id);
    assert.equal(object.Name, '/' + name);
    assert.equal(object.Config.Labels['uar.kbd.fixture'], name);
    return object;
  };

  let id;
  let createStarted = false;
  let buildError;
  let cleanupError;
  try {
    createStarted = true;
    id = await docker(['create', '--name', name, '--label', label,
      '--init', '--pull', 'never', '--platform', 'linux/amd64', '--network', 'none', '--read-only',
      '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges', '--tmpfs', '/tmp:rw,nosuid,nodev',
      '--user', process.getuid() + ':' + process.getgid(), '--workdir', nativeSource,
      ...mounts, '--entrypoint', '/usr/local/bin/node', imageId, entry, '--linux', row.id], 45_000);
    assert.match(id, idPattern);
    assert.deepEqual(await ids(work), [id]);
    const container = await inspect(id, work);
    assert.deepEqual([container.Image, container.HostConfig.NetworkMode, container.HostConfig.ReadonlyRootfs],
      [imageId, 'none', true]);
    assert.equal(container.Config.User, process.getuid() + ':' + process.getgid());
    assert.deepEqual(container.Mounts.filter(m => m.Type === 'bind').map(m => [m.Source, m.Destination, m.RW])
      .sort((a, b) => a[1].localeCompare(b[1])), mounted.toSorted((a, b) => a[1].localeCompare(b[1])),
    'Linux build mount identity differs');
    await docker(['start', '--attach', id], (row.totalSeconds - row.terminalSeconds) * 1000);
    const settled = await inspect(id, work);
    assert.equal(settled.State.Status, 'exited');
    assert.equal(settled.State.ExitCode, 0);
    assert.equal(settled.State.OOMKilled, false);
  } catch (error) {
    buildError = error;
  } finally {
    try {
      const owned = await ids(terminal);
      if (idPattern.test(id ?? '')) assert.deepEqual(owned, [id]);
      else if (createStarted && !owned.length) throw new Error('Create did not settle and could still allocate an owned container');
      for (const ownedId of owned) {
        const observed = await inspect(ownedId, terminal);
        const force = observed.State.Running ? ['--force'] : [];
        await docker(['container', 'rm', ...force, ownedId], 30_000, terminal);
      }
      assert.deepEqual(await ids(terminal), [], 'Native Linux build container remained after retirement');
    } catch (error) { cleanupError = error; }
  }
  if (cleanupError) throw new Error('Linux build container settlement is unresolved for ' + name, { cause: cleanupError });
  if (buildError) throw new Error('Linux build failed after settling ' + name, { cause: buildError });
  return { containerId: id, containerAbsent: true, daemonId, imageId, mountSha256: sha(JSON.stringify(mounted)) };
}

async function hashFile(path, signal) {
  const hash = createHash('sha256');
  for await (const bytes of createReadStream(path, { signal })) hash.update(bytes);
  return hash.digest('hex');
}

async function retainLinuxServer(root, base, linux, fixture, row, command, signal) {
  const { receiptSha256, containment } = linux.retainedServerFull;
  assert.equal(row.id, 'linux/build-server-full');
  assert.ok(pin.test(containment.containerId) && containment.containerAbsent === true
    && containment.daemonId === linux.daemonId && containment.imageId === linux.imageId,
  'Retained Linux container does not match the pinned build venue');
  const receiptPath = graphBuildObservationPath('linux', row.definition);
  const receiptStat = lstatSync(base.ownedPath(receiptPath));
  assert.ok(receiptStat.uid === process.getuid() && (receiptStat.mode & 0o077) === 0
    && receiptStat.size > 0 && receiptStat.size <= 16 * 1024, 'Retained build receipt is not a bounded private record');
  const { kind, lineage, observation } = base.readJson(receiptPath, receiptSha256);
  assert.equal(kind, 'uar.b4-native-build-observation/v1');
  assert.deepEqual(lineage, { venue: 'linux', attemptId: fixture.attemptId, contractDigest: fixture.contractDigest,
    candidateSourceSha256: fixture.candidateSourceSha256 }, 'Retained Linux build belongs to another candidate');
  assert.deepEqual([observation.physicalStart, observation.argv, observation.cwd, observation.exitCode,
    observation.signal, observation.childSettled], [row.id, command.argv, command.cwd, 0, null, true],
  'Retained Linux build did not settle cleanly with the original command');
  const logPath = `${buildRoot}/receipts/graph-build-linux-${row.definition}.log`;
  assert.equal(observation.logPath, logPath);
  const logStat = lstatSync(base.ownedPath(logPath));
  assert.ok(logStat.uid === process.getuid() && logStat.size > 0 && logStat.size <= 32 * 1024 * 1024,
    'Retained build transcript is not a bounded owned file');
  const transcript = base.readBound(logPath, observation.logSha256).toString('utf8');
  const lines = transcript.replace(/\x1b\[[0-9;]*m/g, '').split(/[\r\n]+/);
  assert.ok(lines.some(line => /^\s*Finished /.test(line)) && !lines.some(line => /^\s*(warning|error)(?:\[|:)/.test(line)),
    'Retained Linux build transcript does not show clean Cargo completion');
  const artifactPath = `${buildRoot}/linux/server-full/debug/universal-agent-runtime`;
  assert.equal(observation.artifactPath, artifactPath);
  const artifact = base.ownedPath(artifactPath);
  const artifactStat = lstatSync(artifact);
  assert.ok(artifactStat.isFile() && artifactStat.uid === process.getuid() && (artifactStat.mode & 0o100) !== 0,
    'Retained Linux build artifact is not an owned executable');
  assert.equal(await hashFile(artifact, signal), observation.artifactSha256, 'Retained Linux executable bytes changed');
  const { docker, daemon } = await pinnedLinuxDocker(root, linux, signal);
  assert.equal(await docker(['container', 'ls', '-aq', '--no-trunc', '--filter', 'id=' + containment.containerId], 15_000),
    '', 'Retained Linux build container is still present');
  assert.equal(await daemon(signal), linux.daemonId, 'Local build daemon changed during retained container verification');
  return { physicalStart: row.id, receiptPath, sha256: receiptSha256, containment, reused: true };
}

async function verifyPreparedBuildInputs(base, plan, verifyInput) {
  const { sourceFiles, offlineCaches, build } = plan;
  const sourceBytes = verifyInput(sourceFiles.path, sourceFiles.sha256);
  assert.equal(sha(sourceBytes), plan.candidateSourceSha256, 'Candidate source inventory does not identify this build');
  const sources = JSON.parse(sourceBytes);
  assert.equal(sources.kind, 'uar.graph06-source-file-inventory/v1');
  const cache = JSON.parse(verifyInput(offlineCaches.path, offlineCaches.sha256));
  assert.equal(cache.kind, 'uar.graph06-offline-cache-readback/v1');
  const verifiesOverlays = build.retainedIdentityPrerequisite !== undefined;
  if (verifiesOverlays) {
    for (const name of productRepairOverlays) {
      assert.ok(Object.hasOwn(sources.regular, name), 'The protected inventory lacks the signed overlay: ' + name);
      verifyInput(name);
    }
  }
  for (const [name, expected] of Object.entries(sources.regular)) {
    const path = base.ownedPath(name);
    const info = lstatSync(path);
    assert.ok(info.isFile() && (info.mode & 0o111) === expected.execBits, 'Source file identity changed: ' + name);
    // Signed fixture overlays do not change the repaired product source inventory.
    if (verifiesOverlays && productRepairOverlays.has(name)) continue;
    if (build.linux.retainedServerFull !== undefined && name === entry) verifyInput(name);
    else assert.equal(await hashFile(path, interrupted.signal), expected.sha256, 'Candidate file bytes changed: ' + name);
  }
  for (const [name, link] of Object.entries(sources.links)) {
    const path = base.insideRoot(name);
    assert.ok(lstatSync(path).isSymbolicLink() && readlinkSync(path) === link, 'Candidate link changed: ' + name);
  }
  for (const [venue, cacheDir] of [['macos', build.macos.buildEnvironment.CARGO_HOME], ['linux', build.linux.cargoHome]]) {
    const expected = cache.venues[venue];
    assert.equal(expected.path, cacheDir);
    for (const [name, digest] of Object.entries(expected.inputFileHashes)) {
      const path = base.ownedPath('.native/' + venue + '/cargo/' + name);
      assert.equal(await hashFile(path, interrupted.signal), digest, 'Staged Cargo input bytes changed: ' + name);
    }
  }
}

async function readRetainedPrerequisite(root, base, fixture, plan, builds, rows, signal) {
  const { gateId, stdoutSha256, result } = plan.build.retainedPrerequisite;
  assert.ok(pin.test(gateId ?? '') && pin.test(stdoutSha256 ?? ''),
    'Retained builds must name the previous settled gate and captured stdout');
  const { kind, attemptId, contractDigest, candidateSourceSha256, settled, aggregates } = result;
  assert.deepEqual([kind, attemptId, contractDigest, candidateSourceSha256],
    ['uar.graph06-build-prerequisite/v1', fixture.attemptId, fixture.contractDigest, fixture.candidateSourceSha256],
    'Retained build prerequisite belongs to another candidate');
  assert.deepEqual(settled.map(row => row.physicalStart), rows.map(row => row.id),
    'Retained build prerequisite must preserve the original physical order');
  for (const [index, row] of settled.entries()) {
    signal.throwIfAborted();
    const [venue] = rows[index].id.split('/');
    const expected = graphBuildObservationPath(venue, rows[index].definition);
    assert.ok(row.receiptPath === expected && pin.test(row.sha256 ?? ''), 'Retained build receipt identity changed');
    base.readBound(expected, row.sha256);
    if (venue === 'linux') assert.ok(row.containment?.containerAbsent === true
      && pin.test(row.containment.containerId) && row.containment.daemonId === plan.build.linux.daemonId
      && row.containment.imageId === plan.build.linux.imageId, 'Retained Linux build containment changed');
  }
  const venues = Object.entries(graphBuildInputs);
  assert.deepEqual(Object.keys(aggregates).sort(), venues.map(([, { path }]) => path).sort(),
    'Retained graph venue aggregate paths changed');
  for (const [venue, { path }] of venues) {
    assert.ok(pin.test(aggregates[path] ?? ''), 'Retained graph venue aggregate is unpinned');
    base.readBound(path, aggregates[path]);
    await verifyRetainedGraphVenueBuilds({ root, venue, fixture, commands: builds, signal, allowRetainedIdentity: true });
  }
  signal.throwIfAborted();
  return result;
}

async function retainGraphIdentities(root, fixture, plan, builds, signal) {
  const { gateId, stdoutSha256, result } = plan.build.retainedIdentityPrerequisite;
  const { kind, attemptId, contractDigest, candidateSourceSha256, settled, aggregates } = result;
  assert.ok([gateId, stdoutSha256, candidateSourceSha256].every(value => typeof value === 'string' && pin.test(value))
    && candidateSourceSha256 !== fixture.candidateSourceSha256, 'Retained identities must cite the previous build gate and source');
  assert.deepEqual([kind, attemptId, contractDigest],
    ['uar.graph06-build-prerequisite/v1', fixture.attemptId, fixture.contractDigest],
    'Retained identities belong to another fixture');
  assert.deepEqual(settled.map(row => row.physicalStart), nativeStarts,
    'The retained prerequisite must preserve the original physical order');
  assert.deepEqual(Object.keys(aggregates).sort(), Object.values(graphBuildInputs).map(input => input.path).sort(),
    'The preceding native build result did not bind both venue aggregates');
  assert.ok(Object.values(aggregates).every(value => typeof value === 'string' && pin.test(value)),
    'The preceding native build result did not pin both venue aggregates');
  const identities = settled.slice(2).map(row => {
    const [venue, id] = row.physicalStart.split('/');
    assert.equal(row.receiptPath, graphBuildObservationPath(venue, id), 'Retained identity receipt path changed');
    assert.equal(row.reused, row.retained === undefined ? undefined : true,
      'The previous identity result did not record how the artifact settled');
    const retained = row.retained ?? { candidateSourceSha256, gateId, receiptSha256: row.sha256, stdoutSha256 };
    assert.equal(retained.receiptSha256, row.sha256, 'The preceding identity result changed the original receipt');
    if (row.retained !== undefined) {
      assert.notEqual(retained.candidateSourceSha256, candidateSourceSha256,
        'A reused identity must retain its original build candidate');
      assert.notEqual(retained.gateId, gateId, 'A reused identity must retain its original build gate');
    }
    return { ...row, reused: true, retained };
  });
  for (const key of ['candidateSourceSha256', 'gateId', 'stdoutSha256']) {
    assert.equal(identities[0].retained[key], identities[1].retained[key], 'The original identity build anchors differ');
  }
  // Check the original artifacts only after the signed predecessor binds both venues to one original build.
  for (const row of identities) {
    const [venue] = row.physicalStart.split('/');
    await verifyRetainedGraphIdentity({ root, venue, fixture, commands: builds, signal, retainedIdentity: row.retained });
  }
  const { containment } = identities[0];
  const linux = plan.build.linux;
  assert.ok(containment?.containerAbsent === true && pin.test(containment.containerId)
    && containment.daemonId === linux.daemonId && containment.imageId === linux.imageId,
  'Retained Linux identity build belongs to another venue');
  const { docker } = await pinnedLinuxDocker(root, linux, signal);
  assert.equal(await docker(['container', 'ls', '-aq', '--no-trunc', '--filter', 'id=' + containment.containerId], 15_000),
    '', 'Retained Linux identity build container is still present');
  return identities;
}

async function runController() {
  assert.equal(process.platform, 'darwin');
  assert.equal(process.arch, 'x64');
  const root = realpathSync(process.cwd());
  assert.equal(fileURLToPath(import.meta.url), resolve(root, entry));
  const base = parentB4Inputs(root);
  const { builds, fixture, plan, verifyInput } = focusedGraphBuildInputs(base, root, process.env[graphFocusProjectKey], fixturePath);
  assert.deepEqual(plan.build.commands, builds);
  for (const file of [entry, 'scripts/behaviors/support/runtime-harness-parent-b4-admission.mjs',
    'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs', 'Cargo.lock', 'rust-toolchain.toml']) verifyInput(file);
  const rows = buildRows(plan, builds);
  if (plan.build.retainedPrerequisite !== undefined) {
    const result = await readRetainedPrerequisite(root, base, fixture, plan, builds, rows, interrupted.signal);
    console.log(JSON.stringify(result));
    return;
  }
  const retainsIdentities = plan.build.retainedIdentityPrerequisite !== undefined;
  const retainsLinux = plan.build.linux.retainedServerFull !== undefined;
  assert.ok(!retainsIdentities || !retainsLinux, 'Product repair requires two fresh server builds');
  verifyInput('.native/linux-ort/libonnxruntime.a', plan.build.linux.ortArchiveSha256);
  const pending = retainsIdentities ? rows.slice(0, 2) : retainsLinux ? rows.slice(1) : rows;
  requireVacant(base, pending, plan.build);
  const env = macEnvironment(root, plan.build);
  if (retainsLinux || retainsIdentities) assert.equal(env.RUSTC_WRAPPER, '', 'The Mac build must bypass sccache for this recovery');
  for (const path of [plan.build.linux.cargoHome, ...Object.values(plan.build.linux.targets),
    ...['receipts', 'linux/server-full/debug', 'linux/identity/debug', 'macos/server-full/debug', 'macos/identity/debug']
      .map(path => resolve(root, buildRoot, path))]) privateDirectory(root, path);
  await verifyPreparedBuildInputs(base, plan, verifyInput);
  const identityRows = retainsIdentities
    ? await retainGraphIdentities(root, fixture, plan, builds, interrupted.signal) : [];
  const settled = [];
  if (retainsLinux) {
    const row = rows[0];
    const command = builds.find(item => item.id === row.definition);
    const { work } = windows(row, interrupted.signal);
    settled.push(await retainLinuxServer(root, base, plan.build.linux, fixture, row, command, work));
  }
  for (const row of pending) {
    const { work, terminal } = windows(row, interrupted.signal);
    const venue = row.id.split('/')[0];
    const containment = venue === 'linux' ? await runLinux(root, row, plan.build, work, terminal) : undefined;
    if (venue === 'macos') await runGraphBuildPredecessor({ root, nativeRoot: root, venue, fixture, commands: builds,
      physicalStart: row.id, signal: terminal, runOwned: request => runOwned(request, env, work, terminal) });
    const receiptPath = graphBuildObservationPath(venue, row.definition);
    settled.push({ physicalStart: row.id, receiptPath, sha256: sha(base.readBound(receiptPath)), ...(containment && { containment }) });
  }
  await verifyPreparedBuildInputs(base, plan, verifyInput);
  for (const row of identityRows) {
    const [venue] = row.physicalStart.split('/');
    await publishGraphVenueBuildsFromSettlements({ root, venue, fixture, commands: builds,
      signal: interrupted.signal, retainedIdentity: row.retained });
    settled.push(row);
  }
  const aggregates = Object.fromEntries(Object.values(graphBuildInputs).map(({ path }) => [path, sha(base.readBound(path))]));
  console.log(JSON.stringify({ kind: 'uar.graph06-build-prerequisite/v1', attemptId: fixture.attemptId,
    contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256, settled, aggregates }));
}

const interrupted = new AbortController();
const markInterrupted = () => interrupted.abort(new Error('GRAPH-06 build was interrupted'));
process.once('SIGINT', markInterrupted);
process.once('SIGTERM', markInterrupted);
try {
  const args = process.argv.slice(2);
  if (args[0] === '--linux') {
    assert.equal(args.length, 2);
    await linuxWorker(args[1]);
  } else {
    assert.equal(args.length, 0);
    await runController();
  }
} catch (error) {
  console.error(error);
  process.exitCode = 1;
} finally {
  process.off('SIGINT', markInterrupted);
  process.off('SIGTERM', markInterrupted);
}
