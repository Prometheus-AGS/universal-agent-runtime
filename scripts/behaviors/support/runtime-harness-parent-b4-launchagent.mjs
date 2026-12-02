import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { constants } from 'node:fs';
import { open, realpath } from 'node:fs/promises';
import { posix as path } from 'node:path';
import { verifyFrontendBundleDirectory } from './runtime-harness-parent-b4-frontend-build.mjs';

const templateSha256 = 'ea9c9ae341032f786832090f6f4e1e0b6d9baf08ab04e68de2ef06f6d68d3ea6';
const phaseId = 'runtime-harness-gap-closure';
const label = 'com.prometheus.universal-agent-runtime';
const httpPort = 1906;
const grpcPort = 50051;
const digest = bytes => createHash('sha256').update(bytes).digest('hex');

function xml(value) {
  return value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;').replaceAll("'", '&apos;');
}

function validHome(value) {
  return typeof value === 'string' && value !== '/' && path.isAbsolute(value)
    && path.normalize(value) === value && !value.endsWith('/') && !/[\u0000-\u001f\u007f]/.test(value);
}

// Render the pinned shipped template. The host supervisor owns validation,
// backup, file staging, registration and rollback as separate scheduled effects.
export function renderOwnedLaunchAgent({ templateBytes, operatorHome, uid, candidateManifestSha256 }) {
  if (!(templateBytes instanceof Uint8Array) || digest(templateBytes) !== templateSha256) {
    throw new Error('LaunchAgent template is outside the adopted native binding');
  }
  if (!validHome(operatorHome) || !Number.isSafeInteger(uid) || uid <= 0 || typeof candidateManifestSha256 !== 'string'
      || !/^[a-f0-9]{64}$/.test(candidateManifestSha256)) {
    throw new Error('LaunchAgent requires the concrete user and candidate manifest');
  }
  const venue = path.join(operatorHome, '.uar', 'kbd-test-venues', phaseId, candidateManifestSha256);
  const logs = path.join(venue, 'logs');
  const privateHome = path.join(venue, 'home');
  const staticDirectory = path.join(venue, 'static');
  const programArguments = [path.join(venue, 'bin', 'universal-agent-runtime'), '--config', path.join(venue, 'config.yaml'),
    '--env-file', path.join(venue, 'service.env'), '--port', String(httpPort)];
  const plist = Buffer.from(Buffer.from(templateBytes).toString('utf8')
    .replaceAll('__UAR_HOME__', () => xml(venue))
    .replaceAll('__LOG_DIR__', () => xml(logs))
    .replace('  <key>EnvironmentVariables</key>\n  <dict>\n', () =>
      `  <key>EnvironmentVariables</key>\n  <dict>\n    <key>HOME</key>\n    <string>${xml(privateHome)}</string>\n`
      + `    <key>UAR_STATIC_DIR</key>\n    <string>${xml(staticDirectory)}</string>\n`));
  return {
    label,
    domain: `gui/${uid}`,
    service: `gui/${uid}/${label}`,
    uid,
    registrationPath: path.join(operatorHome, 'Library', 'LaunchAgents', `${label}.plist`),
    venue,
    privateHome,
    staticDirectory,
    logs,
    programArguments,
    baseUrl: `http://127.0.0.1:${httpPort}`,
    ports: { http: httpPort, grpc: grpcPort },
    templateSha256,
    plistSha256: digest(plist),
    plist,
  };
}

async function readExecutable(executable, uid, signal) {
  assert.equal(await realpath(executable), executable, 'The installed executable left the isolated LaunchAgent venue');
  const file = await open(executable, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = await file.stat({ bigint: true });
    assert.ok(stat.isFile() && stat.uid === BigInt(uid) && (stat.mode & 0o122n) === 0o100n && stat.size > 0n,
      'The installed executable is not an owned regular executable');
    const hash = createHash('sha256');
    for await (const bytes of file.createReadStream({ autoClose: false, signal })) hash.update(bytes);
    const after = await file.stat({ bigint: true });
    assert.deepEqual([after.dev, after.ino, after.size, after.mtimeNs, after.ctimeNs],
      [stat.dev, stat.ino, stat.size, stat.mtimeNs, stat.ctimeNs], 'The installed executable changed during its readback');
    return { path: executable, device: String(stat.dev), inode: String(stat.ino), sha256: hash.digest('hex') };
  } finally {
    await file.close();
  }
}

async function verifyServedAsset(baseUrl, asset, signal) {
  const url = new URL(asset.path === 'index.html' ? '/' : `/${asset.path.split('/').map(encodeURIComponent).join('/')}`, baseUrl);
  const response = await fetch(url, { method: 'GET', signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { 'Accept-Encoding': 'identity' } });
  const encoding = response.headers.get('content-encoding');
  if (response.status !== 200 || (encoding !== null && encoding !== 'identity') || !response.body) {
    await response.body?.cancel();
    assert.fail(`The owned local service did not serve the exact static response for ${asset.path}`);
  }
  const hash = createHash('sha256');
  let size = 0;
  for await (const bytes of response.body) {
    size += bytes.length;
    assert.ok(size <= asset.size, `The served static response grew beyond the admitted size for ${asset.path}`);
    hash.update(bytes);
  }
  assert.deepEqual([size, hash.digest('hex')], [asset.size, asset.sha256], `The local service served different bytes for ${asset.path}`);
}

async function observeBeforeDeadline(observeOwnedListener, signal) {
  signal.throwIfAborted();
  let cancel;
  const aborted = new Promise((_, reject) => {
    cancel = () => reject(signal.reason);
    signal.addEventListener('abort', cancel, { once: true });
  });
  try {
    return await Promise.race([aborted, Promise.resolve().then(() => observeOwnedListener(signal))]);
  } finally {
    signal.removeEventListener('abort', cancel);
  }
}

// The trusted venue host calls this once after successful readiness. It must
// obtain the loaded executable identity from the actual job and match the
// owned listener PID. This reader has no bootstrap or rollback authority.
export async function verifyOwnedLaunchAgentArtifacts({ installation, frontendReceipt, binarySha256, observeOwnedListener, signal }) {
  assert.equal(process.platform, 'darwin', 'The LaunchAgent artifact readback is native Mac');
  assert.equal(process.arch, 'x64', 'The LaunchAgent artifact readback is Intel');
  assert.ok(installation.uid === process.getuid() && installation.baseUrl === `http://127.0.0.1:${httpPort}`
    && installation.service === `gui/${installation.uid}/${label}` && typeof observeOwnedListener === 'function',
  'The LaunchAgent artifact readback requires the exact owned loopback service');
  const executable = path.join(installation.venue, 'bin', 'universal-agent-runtime');
  assert.equal(installation.programArguments[0], executable, 'The LaunchAgent executable path changed');
  assert.equal(installation.staticDirectory, path.join(installation.venue, 'static'), 'The LaunchAgent static directory changed');
  const failed = new AbortController();
  const observationSignal = AbortSignal.any([signal, failed.signal, AbortSignal.timeout(30_000)]);
  const installed = await readExecutable(executable, installation.uid, observationSignal);
  assert.match(binarySha256, /^[a-f0-9]{64}$/);
  assert.equal(installed.sha256, binarySha256, 'The installed executable differs from the clean native build');
  async function observe() {
    const listener = await observeBeforeDeadline(observeOwnedListener, observationSignal);
    assert.ok(Number.isSafeInteger(listener?.pid) && listener.pid > 1 && listener.pid === listener.httpListenerPid
      && listener.service === installation.service && listener.uid === installation.uid && listener.baseUrl === installation.baseUrl
      && listener.workingDirectory === installation.venue && listener.healthy === true && listener.ready === true,
    'The owned LaunchAgent listener or readiness changed during static readback');
    assert.deepEqual(listener.programArguments, installation.programArguments, 'The running job has different arguments');
    assert.deepEqual(listener.loadedExecutable, { path: installed.path, device: installed.device, inode: installed.inode },
      'The loopback listener is not running the installed executable');
    return listener.pid;
  }
  const pid = await observe();
  const installedBundleSha256 = await verifyFrontendBundleDirectory({ directory: installation.staticDirectory,
    receipt: frontendReceipt, signal: observationSignal });
  const files = frontendReceipt.bundle.files;
  const results = await Promise.allSettled(Array.from({ length: Math.min(4, files.length) }, async (_, offset) => {
    try {
      for (let index = offset; index < files.length; index += 4) await verifyServedAsset(installation.baseUrl, files[index], observationSignal);
    } catch (error) {
      failed.abort(error);
      throw error;
    }
  }));
  const rejected = results.find(row => row.status === 'rejected');
  if (rejected) throw failed.signal.reason;
  assert.equal(await observe(), pid, 'The LaunchAgent restarted during static readback');
  observationSignal.throwIfAborted();
  return { pid, binarySha256, installedBundleSha256, servedBundleSha256: frontendReceipt.bundle.sha256, servedFiles: files.length };
}
