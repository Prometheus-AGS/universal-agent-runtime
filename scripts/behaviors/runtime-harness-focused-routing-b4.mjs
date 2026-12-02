import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { accessSync, constants, lstatSync, readFileSync, realpathSync } from 'node:fs';
import { open } from 'node:fs/promises';
import { dirname, isAbsolute, join, sep } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

import { focusedRoutingPhaseId, parentB4Inputs, phaseId } from './support/runtime-harness-parent-b4-admission.mjs';
import { runParentB4PhysicalSchedule } from './runtime-harness-parent-b4-physical-scheduler.mjs';

const relativeEntry = 'scripts/behaviors/runtime-harness-focused-routing-b4.mjs';
const receipts = `target/${phaseId}/b4-build/receipts`;
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const privateEnvironmentPaths = ['CARGO_HOME', 'HOME', 'RUSTUP_HOME', 'TMPDIR'];

function verifyTool(pin, executable) {
  assert.ok(pin && isAbsolute(executable));
  assert.equal(pin.path, realpathSync(executable), 'Native tool path changed');
  accessSync(pin.path, constants.X_OK);
  assert.equal(sha(readFileSync(pin.path)), pin.sha256, `Native tool changed: ${pin.path}`);
}

function resolveTool(name, pathValue) {
  for (const directory of pathValue.split(':')) {
    assert.ok(isAbsolute(directory), 'Native PATH must contain only explicit absolute paths');
    const path = join(directory, name);
    try {
      accessSync(path, constants.X_OK);
      if (lstatSync(realpathSync(path)).isFile()) return path;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }
  throw new Error(`Frozen build environment cannot resolve ${name}`);
}

function frozenBuildEnvironment(root, fixture) {
  const { buildEnvironment, nativeTools } = fixture;
  assert.deepEqual(Object.keys(buildEnvironment).sort(), [...privateEnvironmentPaths, 'CARGO_NET_OFFLINE', 'PATH'].sort());
  assert.equal(buildEnvironment.CARGO_NET_OFFLINE, 'true');
  for (const key of privateEnvironmentPaths) {
    const path = buildEnvironment[key];
    assert.ok(typeof path === 'string' && path.startsWith(`${root}${sep}`) && realpathSync(path) === path,
      `Focused native ${key} is outside the owned stage`);
    const stat = lstatSync(path);
    assert.ok(stat.isDirectory() && stat.uid === process.getuid() && (stat.mode & 0o077) === 0,
      `Focused native ${key} is not private`);
  }
  for (const tool of ['env', 'cargo', 'rustc']) verifyTool(nativeTools[tool], resolveTool(tool, buildEnvironment.PATH));
  verifyTool(nativeTools.node, process.execPath);
  const runtime = process.execPath;
  assert.equal(runtime, '/usr/local/bin/node');
  return { ...buildEnvironment };
}

function frozenRoutingEnvironment(fixture) {
  const { nativeTools, buildEnvironment } = fixture;
  const path = buildEnvironment.PATH;
  verifyTool(nativeTools.env, resolveTool('env', path));
  assert.equal(process.execPath, '/usr/local/bin/node');
  verifyTool(nativeTools.node, process.execPath);
  return { PATH: path };
}

function groupExists(pid) {
  if (!pid) return false;
  try { process.kill(-pid, 0); return true; } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
}

async function runOwned({ physicalStart, argv, cwd, stdout, stderr, env, signal, terminalSignal }) {
  signal.throwIfAborted();
  terminalSignal.throwIfAborted();
  const child = spawn(argv[0], argv.slice(1), { cwd, env, detached: true, shell: false, stdio: ['ignore', stdout, stderr] });
  let closed = false;
  let spawnError;
  let closedAt;
  let shutdownStarted;
  let escalated = false;
  child.once('error', error => { spawnError = error; });
  child.once('close', () => { closed = true; closedAt = process.hrtime.bigint(); });
  function signalGroup(kind) {
    if (!child.pid) return;
    try { process.kill(-child.pid, kind); } catch (error) {
      if (error.code !== 'ESRCH') throw error;
    }
  }
  try {
    while (!closed || groupExists(child.pid)) {
      terminalSignal.throwIfAborted();
      if ((signal.aborted || closed) && shutdownStarted === undefined) {
        shutdownStarted = process.hrtime.bigint();
        signalGroup('SIGTERM');
      } else if (shutdownStarted !== undefined && !escalated && process.hrtime.bigint() - shutdownStarted > 5_000_000_000n) {
        escalated = true;
        signalGroup('SIGKILL');
      }
      await delay(50, undefined, { signal: terminalSignal });
    }
  } catch (error) {
    try { signalGroup('SIGKILL'); } finally { child.unref(); }
    throw error;
  }
  if (spawnError) throw spawnError;
  assert.equal(shutdownStarted, undefined, 'An owned command required forced cleanup or left children');
  signal.throwIfAborted();
  return { physicalStart, cwd, child, processTreeSettled: true, stdioClosed: true, workSettledMonotonicNs: String(closedAt) };
}

function assertCanonicalAuthorization(checkout, root, stagedSource, freeze, event, freezePath, candidateManifestSha256) {
  assert.ok(isAbsolute(checkout) && realpathSync(checkout) === checkout && checkout !== root,
    'Expected the original canonical checkout, separate from the private stage');
  assert.equal(freeze.canonicalCheckout, checkout);
  const canonicalSource = parentB4Inputs(checkout, focusedRoutingPhaseId);
  const phasePath = '.kbd-orchestrator/phases/uar-post-lifecycle-verification-readiness/children/uar-verification-simplification';
  const sha256 = sha(stagedSource.readBound(`${phasePath}/boundary-authorization.json`));
  canonicalSource.readBound(`${phasePath}/boundary-authorization.json`, sha256);
  if (event.boundary === 'B5') {
    canonicalSource.readBound(freezePath, candidateManifestSha256);
  }
  const tool = freeze.canonicalKbdExecutable;
  verifyTool(tool, tool.path);
  const invoke = args => JSON.parse(execFileSync(tool.path, ['kbd', '--path', checkout, ...args], {
    cwd: checkout, encoding: 'utf8', timeout: stagedSource.continuation ? 150_000 : 5_000, maxBuffer: 16 * 1024 * 1024,
  }));
  const state = invoke(['status', '--json']);
  assert.deepEqual([state.projectId, state.runId, state.planRevision, state.activePath?.phaseId, state.activePath?.taskId],
    [freeze.identity.projectId, freeze.identity.runId, freeze.identity.planRevision, focusedRoutingPhaseId, '3.1']);
  const disposition = invoke(['phase', 'disposition', '--id', focusedRoutingPhaseId, '--json']);
  assert.equal(disposition.disposition, 'OPEN');
  assert.equal(disposition.binding?.contractDigest, event.contractDigest);
}

async function main([checkout, root, ...extra]) {
  assert.ok(checkout && root && extra.length === 0, 'Supply the canonical checkout and its private focused candidate root');
  const source = parentB4Inputs(root, focusedRoutingPhaseId);
  assert.equal(fileURLToPath(import.meta.url), source.ownedPath(relativeEntry), 'Use the frozen host entry from the private stage');
  const { approved } = source.readPlan();
  const { freeze, freezePath, event, fixture, candidateManifestSha256, verifyInput } = source.admit(approved);
  verifyInput(relativeEntry);
  assertCanonicalAuthorization(checkout, root, source, freeze, event, freezePath, candidateManifestSha256);
  const env = source.continuation ? frozenRoutingEnvironment(fixture) : frozenBuildEnvironment(root, fixture);
  const owner = new AbortController();
  const interrupt = () => owner.abort(new Error('Focused B4 was interrupted'));
  process.once('SIGINT', interrupt);
  process.once('SIGTERM', interrupt);
  try {
    const settled = await runParentB4PhysicalSchedule({ root, selectedPhase: focusedRoutingPhaseId, signal: owner.signal,
      host: { async execute({ physical, command, runLocalReceipt, setupSignal, workSignal, terminalSignal }) {
        setupSignal.throwIfAborted();
        let completion;
        let path;
        if (command.kind === 'build') {
          path = await runLocalReceipt({ nativeRoot: root, runOwned: async request => {
            completion = await runOwned({ ...request, env, terminalSignal });
            return completion;
          } });
        } else {
          assert.ok(['scenario', 'negativeControl'].includes(command.kind) && !runLocalReceipt);
          path = `${receipts}/${command.id}.guard.json`;
          const logPath = source.insideRoot(`${receipts}/${command.id}.log`);
          assert.equal(realpathSync(dirname(logPath)), dirname(logPath));
          const log = await open(logPath, 'wx', 0o600);
          try {
            completion = await runOwned({ physicalStart: physical.id, argv: command.argv, cwd: root, env,
              stdout: log.fd, stderr: log.fd, signal: workSignal, terminalSignal });
            await log.sync();
          } finally { await log.close(); }
        }
        assert.ok(completion && completion.child.exitCode === 0 && completion.child.signalCode === null,
          `Focused command did not exit cleanly: ${physical.id}`);
        const bytes = source.readBound(path);
        const settledAt = command.kind === 'build' ? completion.workSettledMonotonicNs : JSON.parse(bytes).child.settledMonotonicNs;
        assert.ok(BigInt(settledAt) <= BigInt(completion.workSettledMonotonicNs), 'Guard child settled after the enclosing owned process');
        return { physicalStart: physical.id, argvSha256: sha(JSON.stringify(completion.child.spawnargs)),
          processTreeSettled: completion.processTreeSettled, stdioClosed: completion.stdioClosed, disposition: 'RECONCILED',
          workSettledMonotonicNs: settledAt, evidence: { path, sha256: sha(bytes) } };
      } },
    });
    const path = source.insideRoot(`${receipts}/physical-schedule.settled.json`);
    const output = await open(path, 'wx', 0o600);
    try {
      await output.writeFile(`${JSON.stringify({ attemptId: fixture.attemptId, contractDigest: event.contractDigest,
        candidateSourceSha256: fixture.candidateSourceSha256, candidateManifestSha256, settled })}\n`);
      await output.sync();
    } finally { await output.close(); }
    process.stdout.write(`${path}\n`);
  } finally {
    process.off('SIGINT', interrupt);
    process.off('SIGTERM', interrupt);
  }
}

await main(process.argv.slice(2));
