import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { constants, createReadStream } from 'node:fs';
import { copyFile, link, lstat, open, readFile, realpath, unlink } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { fixturePath, parentB4Inputs } from './runtime-harness-parent-b4-admission.mjs';
import { focusedGraphB4Inputs, graphFocusProjectKey } from './runtime-harness-graph06-admission.mjs';

const buildRoot = 'target/runtime-harness-gap-closure/b4-build';
const venues = ['macos', 'linux'];
const digest = /^[a-f0-9]{64}$/;
const identityBuildId = 'build-external-identity-provider';
const verifiedCaseFixtures = new WeakSet();
const relative = value => typeof value === 'string' && value.split('/').every(part => /^[A-Za-z0-9_-][A-Za-z0-9_.-]*$/.test(part));
const expectedBuilds = venue => [
  [venue === 'macos' ? 'macos-build-server-full' : 'build-server-full', 'server-full/debug/universal-agent-runtime'],
  [identityBuildId, 'identity/debug/uar-jwt-proxy'],
];
const postgresBuild = venue => [venue === 'macos' ? 'macos-build-postgres' : 'build-postgres', 'postgres/debug/universal-agent-runtime'];
const nativeArgv = {
  'linux/build-server-full': 'f53cf5ea0be6ce7a833cc78753f456aadaa51570e2d0ad996c82c257632b0122',
  'macos/macos-build-server-full': '47bf56a90e96d9661f7f16029aa37d3932152dfc89a54d04c3434c38e403217f',
  'linux/build-external-identity-provider': '0fe72415bf06938cc9a925a2891affef869c7ef7be90e3632d783ccede3df7e4',
  'macos/build-external-identity-provider': '0fe72415bf06938cc9a925a2891affef869c7ef7be90e3632d783ccede3df7e4',
  'linux/build-postgres': 'b525fa16b69fe29e4d30bffbf53b2fe05db4979d87ac60d6ee783dc9a5e93825',
  'macos/macos-build-postgres': 'aee191ef37b7a7e2cc7c86c741bcc0cf0368337f466f0ca13dd808861584782c',
};

export const graphBuildInputs = Object.fromEntries(venues.map(venue => [venue, {
  path: `${buildRoot}/receipts/graph-builds-${venue}.json`, predecessor: `${venue}/build-external-identity-provider`,
}]));

export function readGraphVenueBuilds({ inputs, fixture, commands, read, venue: selectedVenue }) {
  assert.ok(selectedVenue === undefined || venues.includes(selectedVenue), 'Unexpected build receipt venue');
  return (selectedVenue === undefined ? venues : [selectedVenue]).map(venue => {
    const input = inputs[venue];
    const planned = graphBuildInputs[venue];
    assert.equal(input?.path, planned.path, `Unexpected ${venue} graph build predecessor path`);
    const bytes = read(planned.path, input.sha256);
    const sha256 = createHash('sha256').update(bytes).digest('hex');
    const receipt = JSON.parse(bytes);
    const imported = venue === 'macos' ? fixture.importedMacBuilds : undefined;
    const { attemptId, contractDigest, candidateSourceSha256 } = imported ?? fixture;
    if (imported) assert.equal(sha256, imported.aggregateSha256, 'Imported Mac build aggregate changed');
    assert.deepEqual([receipt.kind, receipt.venue, receipt.attemptId, receipt.contractDigest, receipt.candidateSourceSha256],
      ['uar.b4-graph-venue-builds/v1', venue, attemptId, contractDigest, candidateSourceSha256],
      `Unexpected ${venue} graph build lineage`);
    assert.ok(Array.isArray(receipt.builds) && receipt.builds.length === 2, `Missing ${venue} graph build receipts`);
    const [candidateArtifact, identityArtifact] = expectedBuilds(venue).map(([id, file], index) => {
      const actual = receipt.builds[index];
      const command = (imported?.commands ?? commands).find(row => row.id === id);
      assert.ok(command, `Missing adopted graph build ${id}`);
      assert.deepEqual([actual.physicalStart, actual.argv, actual.cwd, actual.exitCode, actual.warnings],
        [`${venue}/${id}`, command.argv, command.cwd, 0, 0], `Unsettled or mismatched ${venue} graph build ${id}`);
      assert.ok(relative(actual.log?.path) && actual.log.path.startsWith(`${buildRoot}/`) && digest.test(actual.log.sha256),
        'Graph build predecessor omitted its raw transcript');
      const transcript = read(actual.log.path, actual.log.sha256);
      checkTranscript(transcript);
      const artifact = actual.artifact;
      assert.ok(relative(artifact?.path) && artifact.path.startsWith(`${buildRoot}/`) && artifact.path.endsWith(`/${file}`)
        && typeof artifact.sha256 === 'string' && digest.test(artifact.sha256), `Unexpected ${venue} graph build artifact`);
      return artifact;
    });
    return { venue, path: planned.path, sha256, candidateArtifact, identityArtifact };
  });
}

function checkTranscript(bytes) {
  assert.ok(bytes.length > 0 && bytes.length <= 32 * 1024 * 1024, 'Graph build transcript exceeds the retention limit');
  const lines = bytes.toString('utf8').replace(/\x1b\[[0-9;]*m/g, '').split(/[\r\n]+/);
  assert.ok(lines.some(line => /^\s*Finished /.test(line)) && !lines.some(line => /^\s*(warning|error)(?:\[|:)/.test(line)),
    'Graph build transcript does not show clean Cargo completion');
}

async function stagedFile(root, path) {
  assert.ok(relative(path) && path.startsWith(`${buildRoot}/`), 'Graph build evidence escaped its staged root');
  const absolute = resolve(root, path);
  const stat = await lstat(absolute);
  assert.ok(stat.isFile() && stat.uid === process.getuid() && stat.size > 0 && await realpath(absolute) === absolute,
    'Graph build evidence is not a nonempty owned staged file');
  return { absolute, stat };
}

async function checkNativeExecutable(path, venue) {
  const handle = await open(path, 'r');
  try {
    const header = Buffer.alloc(64);
    const { bytesRead } = await handle.read(header);
    assert.equal(bytesRead, header.length, 'Graph build artifact header is truncated');
    if (venue === 'macos') {
      assert.ok(header.readUInt32LE(0) === 0xfeedfacf && header.readUInt32LE(4) === 0x01000007
        && header.readUInt32LE(12) === 2, 'Graph build artifact is not an Intel macOS executable');
    } else {
      assert.ok(header.subarray(0, 6).equals(Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1]))
        && [2, 3].includes(header.readUInt16LE(16)) && header.readUInt16LE(18) === 62,
      'Graph build artifact is not a Linux amd64 executable');
    }
  } finally {
    await handle.close();
  }
}

function buildLineage(fixture, venue) {
  const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
  const admittedAttempt = attemptId === 'attempt-001' || (venue === 'macos' && fixture.attempt === 2 && attemptId === 'b5-attempt-001');
  assert.ok(venues.includes(venue) && admittedAttempt && digest.test(contractDigest) && digest.test(candidateSourceSha256),
    'Graph build handoff requires the frozen candidate lineage');
  return { venue, attemptId, contractDigest, candidateSourceSha256 };
}

export const graphBuildObservationPath = (venue, buildId) => `${buildRoot}/receipts/graph-build-${venue}-${buildId}.json`;

async function fileDigest(path, signal) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path, { signal })) hash.update(chunk);
  return hash.digest('hex');
}

async function retainRecord(root, path, value) {
  const file = resolve(root, path);
  const directory = await lstat(dirname(file));
  assert.ok(directory.isDirectory() && directory.uid === process.getuid() && (directory.mode & 0o077) === 0
    && await realpath(dirname(file)) === dirname(file), 'Graph build receipt directory is not private and owned');
  const scratch = `${file}.${randomUUID()}.part`;
  const handle = await open(scratch, 'wx', 0o600);
  try {
    try {
      await handle.writeFile(JSON.stringify(value) + '\n');
      await handle.sync();
    } finally {
      await handle.close();
    }
    await link(scratch, file);
  } finally {
    await unlink(scratch);
  }
}

async function compareOrRetainAggregate(root, path, value, signal) {
  let saved;
  try {
    saved = await stagedFile(root, path);
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
    await retainRecord(root, path, value);
    return;
  }
  await compareAggregate(saved, value, signal);
}

async function readAggregate(saved, signal) {
  assert.ok(saved.stat.size <= 32 * 1024 && (saved.stat.mode & 0o077) === 0, 'Graph build aggregate is not a bounded private record');
  return JSON.parse(await readFile(saved.absolute, { signal }));
}

async function compareAggregate(saved, value, signal) {
  assert.deepEqual(await readAggregate(saved, signal), value,
    'Graph build aggregate differs from the native settlement records');
}

// The physical supervisor supplies a spawn/settle operation authorized for the
// currently scheduled root. This function owns the argv, actual cwd, output
// capture, and record publication around that single physical command.
export async function runGraphBuildPredecessor({ root, nativeRoot, venue, fixture, commands, physicalStart, runOwned, signal }) {
  buildLineage(fixture, venue);
  assert.equal(process.platform, venue === 'macos' ? 'darwin' : 'linux', 'Graph build is on the wrong native host');
  assert.equal(process.arch, 'x64', 'Graph build is on the wrong architecture');
  const pin = Object.hasOwn(nativeArgv, physicalStart) && nativeArgv[physicalStart];
  const row = [...expectedBuilds(venue), postgresBuild(venue)].find(([id]) => physicalStart === `${venue}/${id}`);
  const command = row && commands.find(({ id }) => id === row[0]);
  assert.ok(pin && command?.kind === 'build' && command.cwd === '.' && typeof runOwned === 'function'
    && createHash('sha256').update(JSON.stringify(command.argv)).digest('hex') === pin,
  'Graph build is outside the exact admitted physical schedule');
  const [, artifactFile] = row;
  const cwd = await realpath(nativeRoot);
  assert.equal(cwd, nativeRoot, 'Graph build source mount changed');
  const expectedOutput = resolve(cwd, buildRoot, artifactFile);
  const artifactPath = row[0] === postgresBuild(venue)[0]
    ? `${buildRoot}/receipts/postgres-runtime-${venue}` : `${buildRoot}/${venue}/${artifactFile}`;
  const logPath = `${buildRoot}/receipts/graph-build-${venue}-${row[0]}.log`;
  for (const path of [expectedOutput, resolve(root, artifactPath)]) {
    try {
      await lstat(path);
      throw new Error('A graph build output was already present before its physical start');
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }
  const outputDir = await lstat(dirname(resolve(root, artifactPath)));
  assert.ok(outputDir.isDirectory() && outputDir.uid === process.getuid() && (outputDir.mode & 0o022) === 0
    && await realpath(dirname(resolve(root, artifactPath))) === dirname(resolve(root, artifactPath)), 'Graph build staging mount changed');
  const logDirectory = dirname(resolve(root, logPath));
  const logDirectoryStat = await lstat(logDirectory);
  assert.ok(logDirectoryStat.isDirectory() && logDirectoryStat.uid === process.getuid() && (logDirectoryStat.mode & 0o077) === 0
    && await realpath(logDirectory) === logDirectory, 'Graph build transcript directory is not private and owned');
  const log = await open(resolve(root, logPath), 'wx', 0o600);
  let completion;
  try {
    signal.throwIfAborted();
    completion = await runOwned({ physicalStart, argv: Object.freeze([...command.argv]), cwd, stdout: log.fd, stderr: log.fd, signal });
    await log.sync();
  } finally {
    await log.close();
  }
  signal.throwIfAborted();
  assert.ok(completion?.physicalStart === physicalStart && completion.cwd === cwd && completion.processTreeSettled === true
    && completion.stdioClosed === true && completion.child?.exitCode === 0 && completion.child.signalCode === null,
  'The physical supervisor did not observe a clean owned build close');
  const { absolute: output } = await stagedFile(cwd, `${buildRoot}/${artifactFile}`);
  await checkNativeExecutable(output, venue);
  const originalSha256 = await fileDigest(output, signal);
  const stagedOutput = resolve(root, artifactPath);
  await copyFile(output, stagedOutput, constants.COPYFILE_EXCL);
  assert.equal(await fileDigest(stagedOutput, signal), originalSha256, 'Graph build staging changed the native executable bytes');
  return retainGraphBuildSettlement({ root, venue, fixture, commands, child: completion.child, row,
    physicalStart, logPath, artifactPath, expectedArtifactSha256: originalSha256, signal });
}

async function retainGraphBuildSettlement({ root, venue, fixture, commands, child, row, physicalStart, logPath, artifactPath, expectedArtifactSha256, signal }) {
  const lineage = buildLineage(fixture, venue);
  assert.equal(process.platform, venue === 'macos' ? 'darwin' : 'linux', 'Graph build receipt is on the wrong native host');
  assert.equal(process.arch, 'x64', 'Graph build receipt is on the wrong architecture');
  const [id, artifactFile] = row;
  const [serverBuild, identityBuild] = expectedBuilds(venue);
  const closesGraphPair = id === identityBuild[0];
  const command = commands.find(row => row.id === id);
  assert.ok(command?.kind === 'build' && child?.pid > 0 && child.exitCode === 0 && child.signalCode === null,
    'Graph build process did not exit cleanly');
  assert.deepEqual(child.spawnargs, command.argv, 'Actual graph build argv differs from the frozen command');
  const { absolute: log, stat } = await stagedFile(root, logPath);
  assert.ok(stat.size <= 32 * 1024 * 1024, 'Graph build transcript exceeds the retention limit');
  const transcript = await readFile(log, { signal });
  checkTranscript(transcript);
  const { absolute: executable, stat: output } = await stagedFile(root, artifactPath);
  const expectedPath = id === postgresBuild(venue)[0]
    ? `${buildRoot}/receipts/postgres-runtime-${venue}` : `${buildRoot}/${venue}/${artifactFile}`;
  assert.ok((output.mode & 0o100) !== 0 && artifactPath === expectedPath, 'Native build output path changed');
  await checkNativeExecutable(executable, venue);
  const artifactSha256 = await fileDigest(executable, signal);
  assert.equal(artifactSha256, expectedArtifactSha256, 'Graph build staging changed before settlement was retained');
  const observation = { physicalStart, argv: [...child.spawnargs], cwd: command.cwd, exitCode: child.exitCode,
    signal: child.signalCode, childSettled: true, logPath, artifactPath,
    logSha256: createHash('sha256').update(transcript).digest('hex'), artifactSha256 };
  if (closesGraphPair) {
    await readSettlement(root, venue, serverBuild[0], lineage, signal);
  }
  signal.throwIfAborted();
  await retainRecord(root, graphBuildObservationPath(venue, id), { kind: 'uar.b4-native-build-observation/v1', lineage, observation });
  if (closesGraphPair) await publishGraphVenueBuildsFromSettlements({ root, venue, fixture, commands, signal });
}

async function readSettlement(root, venue, id, lineage, signal, expectedSha256) {
  const { absolute, stat } = await stagedFile(root, graphBuildObservationPath(venue, id));
  assert.ok(stat.size <= 16 * 1024 && (stat.mode & 0o077) === 0, 'Native graph build observation is not a bounded private record');
  const bytes = await readFile(absolute, { signal });
  if (expectedSha256 !== undefined) assert.equal(createHash('sha256').update(bytes).digest('hex'), expectedSha256,
    'The retained identity build observation changed');
  const result = JSON.parse(bytes);
  assert.equal(result.kind, 'uar.b4-native-build-observation/v1', 'Graph build observation has the wrong producer schema');
  assert.deepEqual(result.lineage, lineage, 'Graph build predecessor belongs to another candidate');
  return result.observation;
}

export async function publishGraphVenueBuildsFromSettlements(options) {
  const { root, venue, fixture, signal } = options;
  const project = process.env[graphFocusProjectKey];
  const selection = process.env.UAR_B4_SELECTION_ID;
  if (project !== undefined && selection === 'b4-case-graph') {
    assert.equal(options.retainedIdentity, undefined, 'The focused case may only read its build prerequisite');
    if (!verifiedCaseFixtures.has(fixture)) {
      // The usual launcher API also publishes legacy aggregates. This ordered focused
      // case may only read the current canonical gate's verified prerequisite.
      const inputs = focusedGraphB4Inputs(parentB4Inputs(root), root, project, selection, fixturePath);
      assert.deepEqual(fixture, inputs.admit().fixture, 'The focused case did not use its admitted fixture bytes');
      verifiedCaseFixtures.add(fixture);
    }
    await verifyRetainedGraphVenueBuilds({ ...options, allowRetainedIdentity: true });
    return;
  }
  const value = await graphVenueBuildsFromSettlements(options);
  await compareOrRetainAggregate(root, graphBuildInputs[venue].path, value, signal);
}

export async function verifyRetainedGraphVenueBuilds(options) {
  const { root, venue, signal, allowRetainedIdentity = false } = options;
  const saved = await stagedFile(root, graphBuildInputs[venue].path);
  const imported = venue === 'macos' ? options.fixture.importedMacBuilds : undefined;
  if (imported) assert.equal(await fileDigest(saved.absolute, signal), imported.aggregateSha256,
    'Imported Mac build aggregate changed');
  const actual = await readAggregate(saved, signal);
  const retainedIdentity = allowRetainedIdentity && !imported ? actual.builds?.[1]?.retained : undefined;
  const value = await graphVenueBuildsFromSettlements(imported
    ? { ...options, fixture: imported, commands: imported.commands } : { ...options, retainedIdentity });
  assert.deepEqual(actual, value, 'Graph build aggregate differs from the native settlement records');
}

export function verifyRetainedGraphIdentity(options) {
  return graphBuildFromSettlement(options, expectedBuilds(options.venue)[1]);
}

async function graphVenueBuildsFromSettlements(options) {
  const { fixture, venue, signal } = options;
  const lineage = buildLineage(fixture, venue);
  const builds = [];
  for (const row of expectedBuilds(venue)) builds.push(await graphBuildFromSettlement(options, row));
  signal.throwIfAborted();
  return { kind: 'uar.b4-graph-venue-builds/v1', ...lineage, builds };
}

async function graphBuildFromSettlement({ root, venue, fixture, commands, signal, retainedIdentity }, [id, artifactFile]) {
  signal.throwIfAborted();
  const lineage = buildLineage(fixture, venue);
  const retained = id === identityBuildId ? retainedIdentity : undefined;
  if (retained !== undefined) {
    assert.deepEqual(Object.keys(retained).sort(), ['candidateSourceSha256', 'gateId', 'receiptSha256', 'stdoutSha256'],
      'The retained identity observation is missing its original lineage');
    assert.ok(Object.values(retained).every(value => typeof value === 'string' && digest.test(value))
      && retained.candidateSourceSha256 !== lineage.candidateSourceSha256,
    'The retained identity observation did not come from a distinct candidate');
    lineage.candidateSourceSha256 = retained.candidateSourceSha256;
  }
  const observed = await readSettlement(root, venue, id, lineage, signal, retained?.receiptSha256);
  const command = commands.find(item => item.id === id);
  assert.ok(command, 'Graph build is outside the adopted packet');
  assert.deepEqual([observed.physicalStart, observed.argv, observed.cwd, observed.exitCode, observed.signal, observed.childSettled],
    [`${venue}/${id}`, command.argv, command.cwd, 0, null, true], 'Graph build process did not settle cleanly');
  const { absolute: rawLog, stat: logStat } = await stagedFile(root, observed.logPath);
  assert.ok(logStat.size <= 32 * 1024 * 1024, 'Graph build transcript exceeds the retention limit');
  const chunks = [];
  let size = 0;
  for await (const chunk of createReadStream(rawLog, { signal })) {
    size += chunk.length;
    assert.ok(size <= logStat.size, 'Graph build transcript grew during reconciliation');
    chunks.push(chunk);
  }
  assert.equal(size, logStat.size, 'Graph build transcript was truncated');
  const transcript = Buffer.concat(chunks);
  checkTranscript(transcript);
  const log = { path: observed.logPath, sha256: createHash('sha256').update(transcript).digest('hex') };
  assert.equal(log.sha256, observed.logSha256, 'The graph build transcript changed after native settlement');
  const { absolute: output, stat: artifactStat } = await stagedFile(root, observed.artifactPath);
  assert.ok((artifactStat.mode & 0o100) !== 0 && observed.artifactPath.endsWith(`/${artifactFile}`),
    'Graph build did not produce its expected executable');
  await checkNativeExecutable(output, venue);
  const artifact = { path: observed.artifactPath, sha256: await fileDigest(output, signal) };
  assert.equal(artifact.sha256, observed.artifactSha256, 'The graph build artifact changed after native settlement');
  return { physicalStart: observed.physicalStart, argv: observed.argv, cwd: observed.cwd,
    exitCode: 0, warnings: 0, log, artifact, ...(retained && { retained }) };
}
