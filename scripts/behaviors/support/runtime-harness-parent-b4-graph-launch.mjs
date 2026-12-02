import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, mkdir, realpath, rm } from 'node:fs/promises';
import { homedir } from 'node:os';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { awaitGraphReplayVenueReady, graphResumeRuntimeLabel } from './runtime-harness-parent-b4-graph-supervisor.mjs';

const execute = promisify(execFile);
const worker = 'scripts/behaviors/runtime-harness-parent-b4-graph-worker.mjs';
const launchPath = '/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin';
const graphRoot = 'target/runtime-harness-gap-closure/b4-build/graph-observer';
const ownedMountRoot = 'target/runtime-harness-gap-closure/b4-build/graph-runtime';
const containerId = /^[a-f0-9]{64}$/;

export function promptAuditRuntimeLabel(venue, workspaceId) {
  assert.ok(['macos', 'linux'].includes(venue) && /^[a-f0-9-]{36}$/.test(workspaceId));
  return `b4-prompt-audit-${venue}-${workspaceId}`;
}

async function promptWorkspaceStat(path) {
  try {
    return await lstat(path);
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
    return null;
  }
}

async function retireOwnedWorkspace(path) {
  const info = await promptWorkspaceStat(path);
  if (info) {
    assert.ok(info.isDirectory() && info.uid === process.getuid() && await realpath(path) === path,
      'Native runtime directory changed owners');
    await rm(path, { recursive: true });
  }
  assert.equal(await promptWorkspaceStat(path), null, 'Native runtime directory is still present');
}
const linuxRosterPaths = {
  corpus: '/b4-context-corpus.json',
  variants: '/b4-context-variants.jsonl',
  envelope: '/b4-context-envelope.json',
  schedule: '/b4-context-physical-schedule.json',
};

async function stageLinuxSurreal({ docker, daemon, expectedDaemon, image, directory, signal }) {
  assert.ok(/^sha256:[a-f0-9]{64}$/.test(image.imageId) && image.platform === 'linux/amd64', 'Invalid admitted fixture database image');
  const [observed] = JSON.parse(await docker(['image', 'inspect', image.namedDigestReference]));
  assert.deepEqual([observed.Id, observed.Os, observed.Architecture], [image.imageId, 'linux', 'amd64'],
    'The admitted Surreal image changed');
  const entrypoint = observed.Config.Entrypoint;
  assert.ok(Array.isArray(entrypoint) && entrypoint.length === 1 && /^(?:\/[A-Za-z0-9_-]+)*\/surreal$/.test(entrypoint[0]),
    'The admitted Surreal image lacks its exact executable entrypoint');
  const name = `uar-b4-surreal-staging-${randomUUID()}`;
  const label = `uar.kbd.fixture=${name}`;
  const file = resolve(directory, 'surreal');
  let id;
  async function inventory(teardown = false) {
    assert.equal(await daemon(teardown), expectedDaemon, 'Surreal staging changed Docker daemon');
    const found = await docker(['container', 'ls', '-aq', '--no-trunc', '--filter', `label=${label}`], 15_000, teardown);
    assert.ok(!found || containerId.test(found), 'Surreal staging container identity is ambiguous');
    return found;
  }
  try {
    signal.throwIfAborted();
    id = await docker(['create', '--name', name, '--label', label, '--pull', 'never', '--platform', 'linux/amd64',
      '--network', 'none', '--read-only', '--entrypoint', entrypoint[0], image.imageId], 60_000);
    assert.ok(containerId.test(id) && id === await inventory(), 'Surreal staging lost its exact container identity');
    const [container] = JSON.parse(await docker(['container', 'inspect', id]));
    assert.ok(container.Image === image.imageId && container.State.Status === 'created', 'Surreal staging container was started or changed');
    signal.throwIfAborted();
    await docker(['container', 'cp', `${id}:${entrypoint[0]}`, file], 90_000);
  } finally {
    const owned = await inventory(true);
    if (!containerId.test(id ?? '') && !owned) throw new Error(`Surreal staging create remains unresolved for ${name}`);
    if (owned) {
      if (id) assert.equal(owned, id, 'Surreal staging cleanup changed container');
      await docker(['container', 'rm', owned], 15_000, true);
      assert.equal(await inventory(true), '', 'Surreal staging container is still present');
    }
  }
  const metadata = await lstat(file);
  assert.ok(metadata.isFile() && metadata.uid === process.getuid() && (metadata.mode & 0o100) !== 0
    && file === await realpath(file), 'The staged Surreal binary is not an owned executable');
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(file, { signal })) hash.update(chunk);
  return { path: file, sha256: hash.digest('hex'), imageId: image.imageId };
}

async function privateDirectory(path, exclusive = false) {
  await mkdir(path, { mode: 0o700, recursive: !exclusive });
  const info = await lstat(path);
  assert.ok(info.isDirectory() && info.uid === process.getuid() && (info.mode & 0o077) === 0
    && await realpath(path) === path, 'Graph worker directory must be private and owned');
  return path;
}

function directChild(binary, args, { cwd, env, detached }, request) {
  const child = spawn(binary, args, { cwd, env, detached, shell: false, stdio: ['pipe', 'inherit', 'inherit'] });
  let result;
  let closed = false;
  const settled = new Promise(resolveResult => {
    child.once('error', error => { result = { error: error.code ?? 'spawn-error' }; });
    child.once('close', (code, signal) => {
      result ??= { code, signal };
      closed = true;
      resolveResult(result);
    });
  });
  child.stdin.on('error', error => { result ??= { error: error.code ?? 'input-error' }; });
  child.stdin.end(`${JSON.stringify(request)}\n`);
  return { child, settled, result: () => result, closed: () => closed };
}

function groupExists(pid) {
  if (!pid) return false;
  try { process.kill(-pid, 0); return true; } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
}

async function waitUntil(predicate, milliseconds) {
  const end = performance.now() + milliseconds;
  while (!predicate() && performance.now() < end) await delay(50);
  return predicate();
}

async function stopMacWorker(owner, accept, terminalLeft, requireClean = accept) {
  const { child } = owner;
  const isSettled = () => owner.closed() && !groupExists(child.pid);
  if (accept) await waitUntil(isSettled, Math.min(terminalLeft(), 5_000));
  const forced = !isSettled();
  if (forced && !owner.closed() && terminalLeft() > 0) child.kill('SIGTERM');
  if (forced && !await waitUntil(isSettled, Math.min(terminalLeft() - 10_000, 100_000))
    && terminalLeft() > 0 && groupExists(child.pid)) process.kill(-child.pid, 'SIGKILL');
  assert.ok(await waitUntil(isSettled, Math.min(terminalLeft(), 10_000)), 'Mac graph worker process group is unresolved');
  const result = await owner.settled;
  if (requireClean) assert.deepEqual([forced, result.code, result.signal], [false, 0, null], 'Mac graph worker did not exit cleanly');
  return { venue: 'macos', result, forced };
}

async function reconcileMacStores({ linuxWorker, expectedDaemon, invocationId, remoteRequestPaths, macResult }) {
  async function inventory() {
    assert.equal(await linuxWorker.daemon(true), expectedDaemon, 'Mac graph store settlement changed daemon');
    const found = await linuxWorker.docker(['container', 'ls', '-aq', '--no-trunc',
      '--filter', `label=uar.kbd.graph-invocation=${invocationId}`], 15_000, true);
    const ids = found ? found.split('\n') : [];
    assert.ok(ids.length <= 2 && ids.every(id => containerId.test(id)), 'Mac graph store ownership is ambiguous');
    return ids;
  }
  const remaining = await inventory();
  for (const id of remaining) await linuxWorker.docker(['container', 'rm', '--force', id], 30_000, true);
  assert.deepEqual(await inventory(), [], 'Mac graph store absence is unresolved');
  const requestExists = await Promise.all(remoteRequestPaths.map(path => lstat(path).then(() => true, error => {
    if (error.code === 'ENOENT') return false;
    throw error;
  })));
  const mayHaveLaunched = requestExists.some(Boolean);
  assert.ok(!mayHaveLaunched || (!macResult.forced && macResult.result.code === 0 && remaining.length === 0),
    'Mac graph store may still have an in-flight daemon action after worker interruption');
  return { ...macResult, storeContainersAbsent: true };
}

async function startLinuxWorker({ root, qualification, databaseImage, layout, request, signal, workLeft, terminalLeft }) {
  const env = { PATH: launchPath, HOME: homedir() };
  assert.ok(/^[a-f0-9-]{36}$/.test(qualification.daemonId) && /^sha256:[a-f0-9]{64}$/.test(qualification.imageId),
    'Graph Linux worker requires the qualified local daemon and image');
  const docker = async (args, limit = 15_000, teardown = false) => {
    if (!teardown) signal.throwIfAborted();
    const timeout = Math.min(limit, teardown ? terminalLeft() : workLeft());
    assert.ok(timeout > 0, 'Graph Docker deadline exhausted before operation');
    return (await execute('docker', ['--context', 'orbstack', ...args], {
      cwd: root, env, timeout, maxBuffer: 128 * 1024,
    })).stdout.trim();
  };
  const daemon = (teardown = false) => docker(['info', '--format', '{{.ID}}'], 15_000, teardown);
  assert.equal(await daemon(), qualification.daemonId, 'Graph fixture uses a different local Docker daemon');
  const dockerHost = await docker(['context', 'inspect', 'orbstack', '--format', '{{.Endpoints.docker.Host}}']);
  assert.ok(/^unix:\/\/\/[^\s]+$/.test(dockerHost), 'Graph fixture requires the qualified local daemon socket');
  const image = await docker(['image', 'inspect', '--format', '{{.Id}} {{.Os}} {{.Architecture}}', qualification.imageId]);
  assert.equal(image, `${qualification.imageId} linux amd64`, 'Graph fixture uses a different local toolchain image');
  const surreal = databaseImage && await stageLinuxSurreal({ docker, daemon, expectedDaemon: qualification.daemonId,
    image: databaseImage, directory: layout.database, signal });
  signal.throwIfAborted();
  const name = `uar-b4-graph-${randomUUID()}`;
  const label = `uar.kbd.fixture=${name}`;
  const rosterMounts = request.mediaInputs ? Object.entries(linuxRosterPaths)
    .map(([input, path]) => [request.mediaInputs.rosterHandoff.inputs[input].path, path, true]) : [];
  const layoutMounts = [
    [resolve(root, 'scripts/behaviors'), '/checkout/scripts/behaviors', true],
    [resolve(root, 'scripts/acceptance/fixtures'), '/checkout/scripts/acceptance/fixtures', true],
    [resolve(root, 'src/uar/runtime/matching/models'), '/checkout/src/uar/runtime/matching/models', true],
    [layout.observer, `/checkout/${graphRoot}/linux`, false],
    [layout.runtime, '/checkout/target/dedicated-runtime', false],
    [layout.candidate, '/b4-uar', true],
    [layout.identity, '/b4-identity', true],
    ...(request.mediaInputs ? [[request.mediaInputs.peerScript.path, '/b4-controlled-peer.py', true]] : []),
    ...rosterMounts,
    ...(surreal ? [[surreal.path, '/b4-surreal', true]] : []),
  ];
  const mounts = layoutMounts.flatMap(([from, to, readonly]) => {
    assert.ok(!from.includes(','), 'Graph worker mount cannot be represented safely');
    return ['--mount', `type=bind,src=${from},dst=${to}${readonly ? ',readonly' : ''}`];
  });
  async function ownedContainers(teardown = false) {
    assert.equal(await daemon(teardown), qualification.daemonId, 'Graph container settlement changed daemon');
    const inventory = await docker(['container', 'ls', '-aq', '--no-trunc', '--filter', `label=${label}`], 15_000, teardown);
    const ids = inventory ? inventory.split('\n') : [];
    assert.ok(ids.length <= 1 && ids.every(id => containerId.test(id)), 'Graph container ownership is ambiguous');
    return ids;
  }
  let id;
  let owner;
  try {
    id = await docker(['create', '--interactive', '--name', name, '--label', label,
      '--init', '--pull', 'never', '--platform', 'linux/amd64', '--network', 'none', '--read-only',
      '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges', '--tmpfs', '/tmp:rw,nosuid,nodev',
      '--user', `${process.getuid()}:${process.getgid()}`, '--env', 'HOME=/tmp', '--workdir', '/checkout',
      ...mounts, '--entrypoint', '/usr/local/bin/node', qualification.imageId, worker], 60_000);
    assert.ok(containerId.test(id), 'Docker did not return the graph fixture container ID');
    assert.deepEqual(await ownedContainers(), [id], 'Graph container is not the one this invocation created');
    const [observed] = JSON.parse(await docker(['container', 'inspect', id]));
    assert.deepEqual([observed.Id, observed.Image, observed.Config.User, observed.HostConfig.NetworkMode,
      observed.HostConfig.ReadonlyRootfs], [id, qualification.imageId, `${process.getuid()}:${process.getgid()}`, 'none', true],
    'Graph Linux container did not retain its isolation or controller UID');
    assert.deepEqual(observed.Mounts.filter(({ Type }) => Type === 'bind').map(({ Source, Destination, RW }) => [Source, Destination, !RW])
      .sort((first, second) => first[1].localeCompare(second[1])),
    [...layoutMounts].sort((first, second) => first[1].localeCompare(second[1])), 'Graph Linux bind mounts changed after creation');
    signal.throwIfAborted();
    owner = directChild('docker', ['--context', 'orbstack', 'start', '--attach', '--interactive', id],
      { cwd: root, env, detached: false }, { ...request, candidateFile: '/b4-uar', identityFile: '/b4-identity',
        ...(request.mediaInputs && { mediaInputs: { ...request.mediaInputs,
          peerScript: { ...request.mediaInputs.peerScript, path: '/b4-controlled-peer.py' },
          image: { ...request.mediaInputs.image, path: '/checkout/scripts/behaviors/fixtures/capability-dispatch/synthetic.png' },
          rosterHandoff: { ...request.mediaInputs.rosterHandoff, inputs: Object.fromEntries(Object.entries(linuxRosterPaths)
            .map(([input, path]) => [input, { ...request.mediaInputs.rosterHandoff.inputs[input], path }])) } } }),
        ...(surreal && { surrealArtifact: { ...surreal, path: '/b4-surreal' } }) });
  } catch (error) {
    const ids = await ownedContainers(true);
    if (ids.length) {
      if (containerId.test(id ?? '')) assert.deepEqual(ids, [id], 'Graph setup lost the exact container identity');
      await docker(['container', 'rm', '--force', ids[0]], 15_000, true);
      assert.deepEqual(await ownedContainers(true), [], 'Graph setup container removal is unresolved');
    }
    if (!containerId.test(id ?? '') && !ids.length) {
      throw new Error(`Graph Docker create remains unresolved for ${name}`, { cause: error });
    }
    throw error;
  }
  const stop = async accept => {
    if (accept) await waitUntil(owner.closed, Math.min(terminalLeft(), 5_000));
    assert.deepEqual(await ownedContainers(true), [id], 'Graph cleanup lost the exact container identity');
    if (!accept && ['PROMPT-01', 'GRAPH-06'].includes(request.entryScenario) && !owner.closed() && terminalLeft() > 15_000) {
      // Give this invocation's worker time to retire its embedded store before containment.
      try {
        await docker(['container', 'kill', '--signal', 'TERM', id], Math.min(10_000, terminalLeft() - 15_000), true);
      } catch (error) {
        // A concurrent exit can race the signal. Exact containment is still required below.
        assert.deepEqual(await ownedContainers(true), [id], 'Native worker could not identify its stopping container', { cause: error });
      }
      await waitUntil(owner.closed, Math.max(0, Math.min(30_000, terminalLeft() - 15_000)));
    }
    const clean = owner.closed() && owner.result()?.code === 0 && owner.result()?.signal === null;
    await docker(['container', 'rm', ...(clean ? [] : ['--force']), id], 15_000, true);
    assert.deepEqual(await ownedContainers(true), [], 'Graph container is still present after removal');
    if (!await waitUntil(owner.closed, Math.min(terminalLeft(), 10_000))) {
      owner.child.kill('SIGTERM');
      if (!await waitUntil(owner.closed, Math.min(terminalLeft(), 5_000))) owner.child.kill('SIGKILL');
      assert.ok(await waitUntil(owner.closed, Math.min(terminalLeft(), 5_000)), 'Linux graph supervisor attachment did not settle');
    }
    assert.deepEqual(await ownedContainers(true), [], 'Graph container absence changed after attachment settlement');
    const result = await owner.settled;
    const ownedStore = request.entryScenario === 'GRAPH-06' ? resolve(layout.runtime, graphResumeRuntimeLabel('linux', request.workspaceId))
      : request.entryScenario === 'PROMPT-01' && resolve(layout.runtime, promptAuditRuntimeLabel('linux', request.workspaceId));
    if (ownedStore) await retireOwnedWorkspace(ownedStore);
    if (accept && request.entryScenario !== 'GRAPH-06') assert.ok(clean, 'Linux graph worker did not exit cleanly');
    return { venue: 'linux', result, containerId: id, containerAbsent: true,
      ...(request.entryScenario === 'GRAPH-06' && { forced: !clean }), ...(ownedStore && { runtimeDirectoryAbsent: true }) };
  };
  return { stop, settled: owner.settled, surreal, dockerHost, docker, daemon };
}

export async function startGraphReplayWorkers({ root, ownedPath, fixture, builds, qualification, linuxQualification,
  databaseImage, leaseMs, terminalMs, signal, entryScenario, contextMedia, contextTerminal }) {
  signal.throwIfAborted();
  const knownGroup = ['CTX-HIST-01', 'PROMPT-01', 'GRAPH-06'].includes(entryScenario);
  assert.ok(entryScenario === undefined ? databaseImage : knownGroup && Boolean(databaseImage) === Boolean(contextTerminal),
    'Native worker group does not match its database fixture');
  assert.ok(!contextMedia || entryScenario === 'CTX-HIST-01', 'The media inputs need the existing context worker start');
  assert.ok(!contextTerminal || (contextMedia && Object.keys(contextTerminal).length > 0 && Object.entries(contextTerminal)
    .every(([id, windows]) => ['CTX-HIST-03', 'CTX-HIST-04'].includes(id) && windows.macos === 1_800_000 && windows.linux === 1_800_000)),
    'The terminal inputs need the existing context start and both physical reservations');
  const started = performance.now();
  const workLeft = () => Math.floor(leaseMs - (performance.now() - started));
  const terminalLeft = () => Math.floor(terminalMs - (performance.now() - started));
  const startedEpochMs = Date.now();
  const deadlineEpochMs = startedEpochMs + leaseMs;
  const directory = { 'CTX-HIST-01': `${ownedMountRoot}-context`, 'PROMPT-01': `${ownedMountRoot}-prompt-audit`,
    'GRAPH-06': `${ownedMountRoot}-resume-${randomUUID()}` }[entryScenario] ?? ownedMountRoot;
  const rootRuntime = await privateDirectory(resolve(root, directory), entryScenario === 'GRAPH-06');
  const linuxRuntime = await privateDirectory(resolve(rootRuntime, 'linux'), true);
  const database = databaseImage && await privateDirectory(resolve(rootRuntime, 'linux-database'), true);
  const linuxObserver = await privateDirectory(resolve(root, graphRoot, 'linux'));
  const macHome = await privateDirectory(resolve(rootRuntime, 'mac-home'), true);
  const makeRequest = ({ venue, candidateArtifact, identityArtifact }) => ({
    selection: { venue, attemptId: fixture.attemptId, contractDigest: fixture.contractDigest,
      candidateSourceSha256: fixture.candidateSourceSha256,
      candidateArtifactSha256: candidateArtifact.sha256, identityArtifactSha256: identityArtifact.sha256 },
    candidateFile: ownedPath(candidateArtifact.path), identityFile: ownedPath(identityArtifact.path),
    workspaceId: randomUUID(), deadlineEpochMs, node: qualification.verifiedLaunchers[venue], entryScenario,
    ...(contextTerminal && { contextTerminalWindows: Object.fromEntries(Object.entries(contextTerminal).map(([id, windows]) => [id, windows[venue]])) }),
    ...(contextMedia && { startedEpochMs, countDeadlineEpochMs: startedEpochMs + contextMedia.countWindowMs,
      mediaDeadlineEpochMs: startedEpochMs + contextMedia.workWindowMs,
      terminalDeadlineEpochMs: startedEpochMs + terminalMs, mediaInputs: {
      interpreter: contextMedia.interpreters[venue],
      peerScript: { ...contextMedia.peerScript, path: ownedPath(contextMedia.peerScript.path) },
      image: { ...contextMedia.image, path: ownedPath(contextMedia.image.path) },
      limits: contextMedia.limits,
      ...contextMedia.pairWindows[venue],
      rosterHandoff: {
        placementSha256: contextMedia.rosterHandoff.placementSha256,
        inputs: Object.fromEntries(Object.entries(contextMedia.rosterHandoff.inputs).map(([input, pin]) =>
          [input, { ...pin, path: ownedPath(pin.path) }])),
        groups: contextMedia.rosterPlacement.groups.filter(group => group.venue === venue),
      },
    } }),
  });
  const [macBuild, linuxBuild] = builds;
  const mac = makeRequest(macBuild);
  const linux = makeRequest(linuxBuild);
  const macStore = entryScenario === 'GRAPH-06' ? resolve(root, 'target/dedicated-runtime', graphResumeRuntimeLabel('macos', mac.workspaceId))
    : entryScenario === 'PROMPT-01' && resolve(root, 'target/dedicated-runtime', promptAuditRuntimeLabel('macos', mac.workspaceId));
  if (macStore) assert.equal(await promptWorkspaceStat(macStore), null, 'The native runtime workspace already exists');
  const cleanups = [];
  async function stop(accept) {
    const results = await Promise.allSettled(cleanups.map(cleanup => cleanup(accept)));
    const errors = results.filter(row => row.status === 'rejected').map(row => row.reason);
    if (errors.length) {
      const failure = new AggregateError(errors, 'Graph venue settlement did not reconcile');
      if (entryScenario === 'GRAPH-06') failure.graphWorkerSettlement = results.map((row, index) =>
        row.status === 'fulfilled' ? row.value : { venue: ['linux', 'macos'][index], status: 'unresolved',
          reason: String(row.reason?.message ?? 'cleanup failed').slice(0, 512) });
      if (entryScenario === 'PROMPT-01') {
        failure.promptAuditVenues = results.map((row, index) => {
          if (row.status === 'fulfilled') return row.value;
          const venues = [linux, mac];
          const { selection, workspaceId } = venues[index];
          return { venue: selection.venue, runtimeDirectory: promptAuditRuntimeLabel(selection.venue, workspaceId),
            status: 'unresolved', reason: String(row.reason?.message ?? 'cleanup failed').slice(0, 512) };
        });
      }
      throw failure;
    }
    return results.map(row => row.value);
  }
  try {
    const linuxWorker = await startLinuxWorker({ root, qualification: linuxQualification, databaseImage, request: linux,
      signal, workLeft, terminalLeft, layout: {
      observer: linuxObserver, runtime: linuxRuntime, candidate: linux.candidateFile, identity: linux.identityFile, database,
    } });
    cleanups.push(linuxWorker.stop);
    signal.throwIfAborted();
    const invocationId = randomUUID();
    const owner = directChild('/usr/local/bin/node', [worker], { cwd: root,
      env: { PATH: launchPath, HOME: macHome }, detached: true }, { ...mac,
      ...(databaseImage && { graphDocker: { host: linuxWorker.dockerHost, daemonId: linuxQualification.daemonId, invocationId } }) });
    cleanups.push(async accept => {
      const macResult = await stopMacWorker(owner, accept, terminalLeft, accept && entryScenario !== 'GRAPH-06');
      if (macStore) {
        await retireOwnedWorkspace(macStore);
        return { ...macResult, runtimeDirectoryAbsent: true };
      }
      if (!databaseImage) return macResult;
      return reconcileMacStores({ linuxWorker, expectedDaemon: linuxQualification.daemonId, invocationId, macResult,
        remoteRequestPaths: (contextTerminal ? ['terminal-output-case', 'terminal-in-policy-case'] : ['accounting-case', 'cancel-case']).map(channel =>
          resolve(root, graphRoot, 'macos', fixture.attemptId, channel, 'request.json')) });
    });
    const readinessAbort = new AbortController();
    const readinessSignal = AbortSignal.any([signal, readinessAbort.signal, AbortSignal.timeout(Math.max(1, Math.min(200_000, workLeft())))]);
    function earlyExit(venue, settled) {
      return settled.then(() => { throw new Error(`${venue} graph worker exited before releasing a case`); });
    }
    try {
      await Promise.race([
        Promise.all([mac, linux].map(({ selection }) =>
          awaitGraphReplayVenueReady({ ...selection, scenarioId: entryScenario ?? 'GRAPH-01' }, readinessSignal))),
        earlyExit('Mac', owner.settled), earlyExit('Linux', linuxWorker.settled),
      ]);
    } finally {
      readinessAbort.abort();
    }
    const settled = Promise.all([owner.settled, linuxWorker.settled]);
    return { stop, settled, linuxSurreal: linuxWorker.surreal };
  } catch (error) {
    const venues = await stop(false);
    if (entryScenario === 'PROMPT-01') error.promptAuditVenues = venues;
    if (entryScenario === 'GRAPH-06') error.graphWorkerSettlement = venues;
    throw error;
  }
}
