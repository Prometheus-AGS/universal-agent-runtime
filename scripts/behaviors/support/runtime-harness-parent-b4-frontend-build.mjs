import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { constants, createReadStream } from 'node:fs';
import { link, lstat, open, readdir, realpath, unlink } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';

const buildRoot = 'target/runtime-harness-gap-closure/b4-build';
const bundleRoot = `${buildRoot}/frontend`;
const buildId = 'build-frontend-candidate';
const argvSha256 = '4a870da15bcbe8dfd0a580c168ef2b748488836d5497e95ed4933d650997e697';
const digest = /^[a-f0-9]{64}$/;
const sha = value => createHash('sha256').update(value).digest('hex');
const transcriptPath = (venue, stream) => `${buildRoot}/receipts/frontend-build-${venue}.${stream}`;
export const frontendBuildReceiptPath = venue => `${buildRoot}/receipts/frontend-build-${venue}.json`;
const assetPath = path => typeof path === 'string' && path.split('/').every(part => /^[A-Za-z0-9_][A-Za-z0-9_.-]*$/.test(part));

function exactCommand(commands) {
  const command = commands.find(({ id }) => id === buildId);
  assert.ok(command?.kind === 'build' && command.cwd === '.' && sha(JSON.stringify(command.argv)) === argvSha256,
    'The frontend build changed its adopted command');
  return command;
}

function requireCleanTranscripts(stdout, stderr) {
  const lines = stdout.toString('utf8').replace(/\x1b\[[0-9;]*m/g, '').split(/[\r\n]+/);
  // Vite's logger sends warn/error to stderr, including unlabelled Rolldown diagnostics.
  assert.equal(stderr.length, 0, 'The adopted Vite build emitted diagnostics on stderr');
  assert.ok(lines.some(line => /\bbuilt in \S+/.test(line)) && !lines.some(line =>
    /^\s*(?:\(\!\)|\[(?:warn(?:ing)?|error|plugin_timings)\]|(?:warn(?:ing)?|error)(?:\b|\[))|(?:^|\s)(?:warn(?:ing)?|error):/i.test(line)),
  'The adopted Vite build transcript does not show a warning-free completion');
}

export function readFrontendBuildReceipt({ venue, fixture, commands, evidence, read, invocationId }) {
  const path = frontendBuildReceiptPath(venue);
  assert.ok(['macos', 'linux'].includes(venue) && evidence?.path === path && digest.test(evidence.sha256),
    'Missing the scheduled native frontend build receipt');
  const receipt = JSON.parse(read(path, evidence.sha256));
  const command = exactCommand(commands);
  assert.deepEqual([receipt.kind, receipt.physicalStart, receipt.lineage, receipt.argv, receipt.cwd, receipt.rawExit, receipt.signal],
    ['uar.b4-native-frontend-build/v1', `${venue}/${buildId}`,
      { venue, attemptId: fixture.attemptId, contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256 },
      command.argv, command.cwd, 0, null], 'The frontend build receipt belongs to another command or candidate');
  assert.ok(typeof receipt.invocationId === 'string' && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(receipt.invocationId)
    && (invocationId === undefined || invocationId === receipt.invocationId), 'The frontend build receipt belongs to another invocation');
  const streams = ['stdout', 'stderr'].map(stream => {
    const transcript = receipt.transcripts?.[stream];
    assert.ok(transcript?.path === transcriptPath(venue, stream) && digest.test(transcript.sha256),
      'The frontend build receipt omitted its raw transcript');
    return read(transcript.path, transcript.sha256);
  });
  requireCleanTranscripts(...streams);
  assert.ok(receipt.bundle?.root === bundleRoot && Array.isArray(receipt.bundle.files)
    && receipt.bundle.files.some(file => file.path === 'index.html' && file.size > 0)
    && receipt.bundle.files.every((file, index, files) => assetPath(file.path) && Number.isSafeInteger(file.size) && file.size >= 0
      && digest.test(file.sha256) && (index === 0 || files[index - 1].path < file.path))
    && receipt.bundle.sha256 === sha(JSON.stringify(receipt.bundle.files)), 'The frontend build receipt omitted its bundle inventory');
  return receipt;
}

async function readBundle(root, signal) {
  const files = [];
  async function visit(directory, prefix = '') {
    for (const name of await readdir(directory)) {
      signal.throwIfAborted();
      const path = `${prefix}${name}`;
      const absolute = resolve(directory, name);
      const info = await lstat(absolute);
      assert.ok(assetPath(path) && info.uid === process.getuid() && (info.mode & 0o022) === 0,
        'Unowned or unexpected frontend bundle path');
      if (info.isDirectory()) {
        await visit(absolute, `${path}/`);
      } else {
        assert.ok(info.isFile(), 'Unexpected file kind in the frontend bundle');
        const hash = createHash('sha256');
        let size = 0;
        for await (const bytes of createReadStream(absolute, { flags: constants.O_RDONLY | constants.O_NOFOLLOW, signal })) {
          size += bytes.length;
          hash.update(bytes);
        }
        assert.equal(size, info.size, 'Frontend bundle changed during retention');
        files.push({ path, size, sha256: hash.digest('hex') });
      }
    }
  }
  const info = await lstat(root);
  assert.ok(info.isDirectory() && info.uid === process.getuid() && (info.mode & 0o022) === 0 && await realpath(root) === root,
    'Frontend build output escaped its owned root');
  await visit(root);
  files.sort((first, second) => Buffer.compare(Buffer.from(first.path), Buffer.from(second.path)));
  assert.ok(files.some(file => file.path === 'index.html' && file.size > 0), 'Frontend build omitted its entry document');
  return { root: bundleRoot, files, sha256: sha(JSON.stringify(files)) };
}

export async function verifyFrontendBundleDirectory({ directory, receipt, signal }) {
  signal.throwIfAborted();
  const current = await readBundle(directory, signal);
  assert.deepEqual(current, receipt.bundle, 'The frontend bundle no longer matches the scheduled build');
  return current.sha256;
}

export function verifyRetainedFrontendBundle({ nativeRoot, receipt, signal }) {
  return verifyFrontendBundleDirectory({ directory: resolve(nativeRoot, bundleRoot), receipt, signal });
}

async function readTranscript(path, signal) {
  const reader = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const info = await reader.stat();
    assert.ok(info.isFile() && info.uid === process.getuid() && (info.mode & 0o077) === 0
      && info.size <= 32 * 1024 * 1024, 'Unexpected frontend transcript file');
    const bytes = await reader.readFile({ signal });
    assert.equal(bytes.length, info.size, 'Frontend transcript changed after settlement');
    return bytes;
  } finally {
    await reader.close();
  }
}

export async function runFrontendBuildPredecessor({ root, nativeRoot, venue, fixture, commands, physicalStart, invocationId, runOwned, signal }) {
  assert.ok((venue === 'macos' ? process.platform === 'darwin' : venue === 'linux' && process.platform === 'linux')
    && process.arch === 'x64' && physicalStart === `${venue}/${buildId}`, 'Frontend build is outside the exact native row');
  const command = exactCommand(commands);
  const cwd = await realpath(nativeRoot);
  assert.equal(cwd, nativeRoot, 'Frontend build source mount changed');
  const output = resolve(cwd, bundleRoot);
  assert.equal(await realpath(dirname(output)), dirname(output), 'Frontend build output parent changed');
  await lstat(output).then(() => { throw new Error('Frontend build output already exists'); }, error => {
    if (error.code !== 'ENOENT') throw error;
  });

  const transcripts = Object.fromEntries(['stdout', 'stderr'].map(stream => [stream, transcriptPath(venue, stream)]));
  const directory = dirname(resolve(root, transcripts.stdout));
  const info = await lstat(directory);
  assert.ok(info.isDirectory() && info.uid === process.getuid() && (info.mode & 0o077) === 0 && await realpath(directory) === directory,
    'Frontend receipt directory is not private and owned');
  const stdout = await open(resolve(root, transcripts.stdout), 'wx', 0o600);
  let settled;
  try {
    const stderr = await open(resolve(root, transcripts.stderr), 'wx', 0o600);
    try {
      signal.throwIfAborted();
      settled = await runOwned({ physicalStart, cwd, argv: Object.freeze([...command.argv]), stdout: stdout.fd, stderr: stderr.fd, signal });
      await Promise.all([stdout.sync(), stderr.sync()]);
    } finally {
      await stderr.close();
    }
  } finally {
    await stdout.close();
  }
  assert.deepEqual([settled?.physicalStart, settled?.cwd, settled?.processTreeSettled, settled?.stdioClosed,
    settled?.child?.spawnargs, settled?.child?.exitCode, settled?.child?.signalCode],
  [physicalStart, cwd, true, true, command.argv, 0, null], 'Frontend build did not settle cleanly');
  const out = await readTranscript(resolve(root, transcripts.stdout), signal);
  const err = await readTranscript(resolve(root, transcripts.stderr), signal);
  requireCleanTranscripts(out, err);
  const bundle = await readBundle(output, signal);
  const receipt = { kind: 'uar.b4-native-frontend-build/v1', physicalStart, invocationId,
    lineage: { venue, attemptId: fixture.attemptId, contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256 },
    argv: command.argv, cwd: command.cwd, rawExit: 0, signal: null,
    transcripts: { stdout: { path: transcripts.stdout, sha256: sha(out) }, stderr: { path: transcripts.stderr, sha256: sha(err) } }, bundle };
  const path = frontendBuildReceiptPath(venue);
  const scratch = `${resolve(root, path)}.${randomUUID()}.part`;
  const file = await open(scratch, 'wx', 0o600);
  try {
    try {
      await file.writeFile(JSON.stringify(receipt) + '\n');
      await file.sync();
    } finally {
      await file.close();
    }
    signal.throwIfAborted();
    await link(scratch, resolve(root, path));
  } finally {
    await unlink(scratch);
  }
  return path;
}
