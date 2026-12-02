import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, open, readdir } from 'node:fs/promises';
import { parentB4Inputs, phaseId } from './runtime-harness-parent-b4-admission.mjs';
import { graphBuildObservationPath } from './runtime-harness-parent-b4-graph-builds.mjs';

const id = 'eval-strict-missing-baseline';
const buildDirectory = `target/${phaseId}/b4-build`;
const candidatePath = `${buildDirectory}/server-full/debug/universal-agent-runtime`;
const resultsPath = `${buildDirectory}/eval-empty-baseline`;
const configPath = `.kbd-orchestrator/phases/${phaseId}/b4-eval-control-config.draft.yaml`;
const suitePath = 'evals/starter.yaml';
const configSha256 = '163f282d90aabc88584b492119ef9d81f3a69cdeaf09da313dc892d97fe757bd';
const suiteSha256 = '0d9c918827b489ff27d2ff6db7c6dedff9e20a7deb267928c0d3331c94bccf85';
const argvSha256 = 'bc34fcab7da658776f389eb4e851f1366a8f9144330d03a3c11a4d766bf8e802';
const expectedDiagnostic = "eval: --require-baseline set but no baseline for 'starter'; seed it with 'eval run evals/starter.yaml --update-baseline'";
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = /^[a-f0-9]{64}$/;

export const strictEvalObservationPath = venue => `${buildDirectory}/receipts/${venue}-${id}.json`;

async function emptyIdentity(source, relative) {
  const path = source.ownedPath(relative);
  const info = await lstat(path, { bigint: true });
  assert.ok(info.isDirectory() && info.uid === BigInt(process.getuid()) && (info.mode & 0o077n) === 0n,
    'Strict eval results directory is not private and owned');
  assert.deepEqual(await readdir(path), [], 'Strict eval results directory is not empty');
  return { device: String(info.dev), inode: String(info.ino) };
}

function readPeerSnapshot(staging, snapshot, stage, physicalStart, invocationId) {
  assert.match(snapshot?.sha256 ?? '', digest, 'Strict eval peer observer omitted its evidence');
  const observed = staging.readJson(snapshot.path, snapshot.sha256);
  const { listenerId, accepted, requests, endpoint, healthy, sameNamespace, acceptQueueDrained } = observed;
  assert.ok(observed.stage === stage && observed.physicalStart === physicalStart && observed.invocationId === invocationId
    && typeof listenerId === 'string' && /^[A-Za-z0-9-]{8,128}$/.test(listenerId)
    && [accepted, requests].every(value => Number.isSafeInteger(value) && value >= 0)
    && endpoint === 'http://127.0.0.1:4601/v1' && healthy === true && sameNamespace === true && acceptQueueDrained === true,
  'Strict eval peer readiness or accepted-connection cursor was not observed');
  return { invocationId, listenerId, accepted, requests, snapshot };
}

/** The native host owns the continuous peer observer and its queue-drain
 * barrier. The snapshots bracket the exact CLI through clean process close. */
export async function runStrictEvalPredecessor({ root, nativeRoot, venue, physicalStart, invocationId, fixture, commands, inputPins,
  predecessorEvidence, runOwned, observeStrictPeer, workSignal, signal }) {
  signal.throwIfAborted();
  assert.ok(physicalStart === `${venue}/${id}` && process.arch === 'x64'
    && process.platform === (venue === 'linux' ? 'linux' : 'darwin') && typeof observeStrictPeer === 'function',
  'Strict eval is outside the native observer lane');
  assert.match(invocationId ?? '', /^[a-f0-9-]{36}$/, 'Strict eval lacks the current scheduler invocation identity');
  workSignal.throwIfAborted();
  const command = commands.find(row => row.id === id);
  assert.ok(command?.kind === 'negativeControl' && command.cwd === '.' && sha(JSON.stringify(command.argv)) === argvSha256,
    'Strict eval differs from the adopted command');
  const native = parentB4Inputs(nativeRoot);
  const staging = parentB4Inputs(root);
  for (const [path, expected] of [[configPath, configSha256], [suitePath, suiteSha256]]) {
    assert.equal(inputPins[path], expected, 'Strict eval input differs from the frozen plan');
    native.readBound(path, expected);
  }
  const predecessor = venue === 'linux' ? 'build-server-full' : 'macos-build-server-full';
  const buildReceipt = graphBuildObservationPath(venue, predecessor);
  assert.ok(predecessorEvidence?.path === buildReceipt && digest.test(predecessorEvidence.sha256 ?? ''),
    'Strict eval lacks its scheduler-reconciled build receipt');
  const build = staging.readJson(buildReceipt, predecessorEvidence.sha256);
  const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
  const lineage = { venue, attemptId, contractDigest, candidateSourceSha256 };
  assert.equal(build.kind, 'uar.b4-native-build-observation/v1', 'Strict eval requires the retained native build');
  assert.deepEqual(build.lineage, lineage, 'Strict eval candidate build changed');
  assert.equal(build.observation.physicalStart, `${venue}/${predecessor}`, 'Strict eval selected a different native build');
  const hash = createHash('sha256');
  for await (const bytes of createReadStream(native.ownedPath(candidatePath), { signal })) hash.update(bytes);
  const candidateArtifactSha256 = hash.digest('hex');
  assert.equal(candidateArtifactSha256, build.observation.artifactSha256, 'Strict eval native candidate bytes differ');

  const beforeDirectory = await emptyIdentity(native, resultsPath);
  const path = strictEvalObservationPath(venue);
  const rawPaths = [`${path}.stdout`, `${path}.stderr`];
  const logs = [];
  let before;
  let after;
  let afterDirectory;
  let settled;
  try {
    for (const raw of rawPaths) logs.push(await open(staging.insideRoot(raw), 'wx', 0o600));
    before = readPeerSnapshot(staging, await observeStrictPeer('before-spawn', workSignal), 'before-spawn', physicalStart, invocationId);
    settled = await runOwned({ physicalStart, argv: Object.freeze([...command.argv]), cwd: nativeRoot,
      stdout: logs[0].fd, stderr: logs[1].fd, signal: workSignal });
    assert.ok(settled?.physicalStart === physicalStart && settled.cwd === nativeRoot && settled.processTreeSettled === true
      && settled.stdioClosed === true && settled.child?.pid > 0 && settled.child.exitCode === 2 && settled.child.signalCode === null,
    'Strict eval did not produce an owned exit 2');
    assert.deepEqual(settled.child.spawnargs, command.argv, 'Strict eval spawned different argv');
    after = readPeerSnapshot(staging, await observeStrictPeer('after-exit', workSignal), 'after-exit', physicalStart, invocationId);
    afterDirectory = await emptyIdentity(native, resultsPath);
    workSignal.throwIfAborted();
    for (const log of logs) await log.sync();
  } finally {
    await Promise.all(logs.map(log => log.close()));
  }
  assert.deepEqual([after.invocationId, after.listenerId, after.accepted, after.requests],
    [before.invocationId, before.listenerId, before.accepted, before.requests],
    'Strict eval contacted the provider or switched listeners');
  assert.deepEqual(afterDirectory, beforeDirectory, 'Strict eval replaced its results directory');
  const transcripts = rawPaths.map(file => {
    const bytes = staging.readBound(file);
    assert.ok(bytes.length <= 2 * 1024 * 1024, 'Strict eval transcript exceeded its retention limit');
    return { bytes, path: file, sha256: sha(bytes) };
  });
  assert.ok(transcripts[1].bytes.toString('utf8').split(/\r?\n/).includes(expectedDiagnostic)
    && !/^Eval 'starter'|^Baseline updated for suite/m.test(transcripts[0].bytes.toString('utf8')),
  'Strict eval did not produce the exact missing-baseline refusal');
  for (const { snapshot } of [before, after]) staging.readBound(snapshot.path, snapshot.sha256);
  signal.throwIfAborted();
  const receipt = { kind: 'uar.b4-strict-eval-observation/v1', lineage, physicalStart, invocationId, argvSha256,
    candidateArtifactSha256, predecessorEvidence,
    configSha256, suiteSha256, rawExit: 2, before, after, beforeDirectory, afterDirectory,
    transcripts: transcripts.map(({ path, sha256 }) => ({ path, sha256 })) };
  const out = await open(staging.insideRoot(path), 'wx', 0o600);
  try {
    await out.writeFile(JSON.stringify(receipt) + '\n');
    await out.sync();
  } finally {
    await out.close();
  }
  return path;
}
