// Host fixture: a dedicated UAR on its own database server, for scenarios the
// shared owned runtime cannot exercise (a remote SurrealDB, PostgreSQL 18).
//
// This is external infrastructure, not test logic. It generates every database
// password and the identity signing secret per run and passes them only through
// child-process environments. None is written to disk, logged, returned to the
// steps, or placed on a command line.
import { execFileSync, spawn } from 'node:child_process';
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { mkdir, open, readFile, stat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

// Pinned in versions.toml (`surrealdb_image`).
const SURREAL_IMAGE = 'surrealdb/surrealdb:v4.0.0@sha256:c35893410644e65fa90aa1bef446ac9cb0a0c2733b9d405ce3eb56754b85c330';
// flint-forge PostgreSQL 18 data-plane image (Know-Me-Tools/flint-forge images/postgres18).
const POSTGRES_IMAGE = 'tribehealth/flint-forge-pg:18@sha256:55c12cbf613346315a48a5c465e804c1ca61ccd1be283db4683ca7c690a9069c';
const UAR_DATABASE_INIT = resolve('scripts/acceptance/fixtures/flint-forge-uar-db.sh');
const TARGETS = {
  surreal: process.env.UAR_SURREAL_TARGET ?? 'target/uar-team-concurrency-repair/debug',
  postgres: process.env.UAR_POSTGRES_TARGET ?? 'target/deps-postgres/debug',
};
const PROXY_BINARY = resolve(process.env.UAR_PROXY_TARGET ?? 'target/uar-team-concurrency-repair/debug', 'uar-jwt-proxy');
// Keyless deterministic LLM (src/bin/stub-llm.rs), wired the way tests/bdd/playwright.config.ts does.
const STUB_LLM_BINARY = resolve(process.env.UAR_STUB_LLM_TARGET ?? 'target/deps-postgres/debug', 'stub-llm');
const STUB_LLM_FIXTURES = resolve('scripts/acceptance/fixtures/dedicated-runtime-stub-llm.json');
export const STUB_LLM_MODEL = 'openai/gpt-5.4-mini';
export const STUB_LLM_PROMPT = 'Postgres session probe: reply with SESSION-OK.';
const STARTUP_DEADLINE_MS = 180_000;
const DATABASE_DEADLINE_MS = 120_000;
const STOP_DEADLINE_MS = 45_000;
const GRACEFUL_UAR_SHUTDOWN = 'UAR_SHUTDOWN outcome=graceful_complete';

function freePort() {
  return new Promise((resolvePort, reject) => {
    const server = createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolvePort(port));
    });
  });
}

function alive(pid) {
  try { process.kill(pid, 0); return true; }
  catch (error) { if (error.code === 'ESRCH') return false; throw error; }
}

function docker(args) {
  return execFileSync('docker', args, { encoding: 'utf8', timeout: 120_000, stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

async function launch(binary, args, cwd, env, logPath, owner) {
  const log = await open(logPath, 'wx', 0o600);
  try {
    const child = spawn(binary, args, { cwd, env, detached: !owner, stdio: ['ignore', log.fd, log.fd] });
    if (owner) {
      owner.child = child;
      owner.exit = null;
      owner.closed = new Promise(done => {
        child.once('close', (code, signal) => {
          owner.exit = { code, signal };
          done(owner.exit);
        });
      });
    }
    await new Promise((resolveSpawn, reject) => { child.once('spawn', resolveSpawn); child.once('error', reject); });
    if (!owner) child.unref();
    return child.pid;
  } finally { await log.close(); }
}

async function closeEmbeddedProcess(owner, kind, logPath, onSignalled) {
  if (!owner.child) return true;
  const requested = !owner.exit && owner.child.exitCode === null && owner.child.signalCode === null && owner.child.kill('SIGTERM');
  if (requested) onSignalled?.(owner.child.pid);
  const result = owner.exit ?? await Promise.race([owner.closed, delay(STOP_DEADLINE_MS, null, { ref: false })]);
  if (!requested || !result) return false;
  if (kind === 'proxy') return result.code === null && result.signal === 'SIGTERM';
  if (result.code !== 0 || result.signal !== null) return false;
  if (kind === 'surreal') return true;
  const log = await readFile(logPath, 'utf8');
  return log.split('\n').includes(GRACEFUL_UAR_SHUTDOWN);
}

// `exited` is checked outside the probe so a dead process fails at once.
async function waitFor(label, check, deadlineMs, exited = () => false, signal) {
  const deadline = Date.now() + deadlineMs;
  while (Date.now() < deadline) {
    signal?.throwIfAborted();
    if (exited()) throw new Error(`${label}: process exited before it was ready`);
    if (await check().catch(() => false)) return;
    await delay(500, undefined, { signal });
  }
  throw new Error(`${label} deadline exceeded`);
}

async function terminate(pid) {
  if (!pid || !alive(pid)) return true;
  process.kill(pid, 'SIGTERM');
  const deadline = Date.now() + STOP_DEADLINE_MS;
  while (alive(pid) && Date.now() < deadline) await delay(250);
  return !alive(pid);
}

function containerRunning(container) {
  try { return docker(['inspect', '-f', '{{.State.Running}}', container]) === 'true'; } catch { return false; }
}

// Plain objects merge recursively; arrays and scalars replace.
function merge(base, overrides) {
  const out = { ...base };
  for (const [key, value] of Object.entries(overrides ?? {})) {
    const plain = value && typeof value === 'object' && !Array.isArray(value);
    out[key] = plain && base[key] && typeof base[key] === 'object' ? merge(base[key], value) : value;
  }
  return out;
}

function qualifiedDockerCommand(binding, args, env = {}, input) {
  const inherited = { PATH: process.env.PATH, HOME: process.env.HOME, ...env };
  function run(command, stdin) {
    return execFileSync('docker', ['--host', binding.host, ...command], {
      env: inherited, timeout: 120_000, stdio: [stdin === undefined ? 'ignore' : 'pipe', 'pipe', 'pipe'],
      encoding: 'utf8', input: stdin,
    }).trim();
  }
  if (run(['info', '--format', '{{.ID}}']) !== binding.daemonId) throw new Error('The store fixture changed its qualified daemon');
  return run(args, input);
}

async function startSurreal(handle, secrets, port, attestDurability, graphDocker, signal) {
  const data = resolve(handle.root, 'surreal-data');
  await mkdir(data, { recursive: true, mode: 0o777 });
  const fixtureEnv = { SURREAL_USER: 'root', SURREAL_PASS: secrets.database };
  const args = ['run', '-d', '--name', handle.container, '-p', `127.0.0.1:${port}:8000`,
    ...(graphDocker ? ['--pull', 'never', '--platform', 'linux/amd64', '--label', `uar.kbd.graph-store=${handle.id}`,
      '--label', `uar.kbd.graph-invocation=${graphDocker.invocationId}`] : []),
    '-v', `${data}:/data`, '-e', 'SURREAL_USER', '-e', 'SURREAL_PASS', SURREAL_IMAGE,
    'start', '--bind', '0.0.0.0:8000', 'surrealkv:/data/uar.db'];
  if (graphDocker) {
    signal.throwIfAborted();
    handle.graphContainerAttempted = true;
    handle.graphContainerId = qualifiedDockerCommand(graphDocker, args, fixtureEnv);
    if (!/^[a-f0-9]{64}$/.test(handle.graphContainerId)) throw new Error('Graph store launch omitted its exact container ID');
  } else {
    execFileSync('docker', args, { env: { PATH: process.env.PATH, HOME: process.env.HOME, ...fixtureEnv },
      timeout: 300_000, stdio: ['ignore', 'pipe', 'pipe'] });
  }
  handle.containerCreated = true;
  await waitFor('SurrealDB readiness', async () => (await fetch(`http://127.0.0.1:${port}/ready`, { signal })).ok,
    60_000, () => false, signal);
  const env = {
    UAR_PERSISTENCE__SURREAL_USER: 'root',
    UAR_PERSISTENCE__SURREAL_PASS: secrets.database,
  };
  if (attestDurability) {
    const store = await stat(resolve(data, 'uar.db'));
    if (!store.isDirectory()) throw new Error('Owned SurrealKV store directory is missing');
    env.UAR_REMOTE_SURREAL_DURABILITY_ATTESTED = '1';
  }
  return {
    persistence: { provider: 'surreal', database_url: `http://127.0.0.1:${port}` },
    env,
  };
}

function retireGraphStore(handle, binding) {
  const find = () => qualifiedDockerCommand(binding, ['container', 'ls', '-aq', '--no-trunc',
    '--filter', `label=uar.kbd.graph-store=${handle.id}`, '--filter', `label=uar.kbd.graph-invocation=${binding.invocationId}`]);
  const current = find();
  if (!/^[a-f0-9]{64}$/.test(current) || (handle.graphContainerId && current !== handle.graphContainerId)) {
    throw new Error('Owned graph store container identity remains unresolved');
  }
  qualifiedDockerCommand(binding, ['container', 'stop', '--time', '45', current]);
  const result = qualifiedDockerCommand(binding, ['container', 'inspect', '--format', '{{.State.Status}} {{.State.ExitCode}}', current]);
  qualifiedDockerCommand(binding, ['container', 'rm', current]);
  if (find()) throw new Error('Owned graph store container is still present');
  if (result !== 'exited 0') throw new Error('Owned graph store did not report a clean exit');
}

async function startGraphSurrealProcess(handle, secrets, port, binary, owner, signal) {
  const store = resolve(handle.root, 'surreal-data', 'uar.db');
  await mkdir(resolve(store, '..'), { mode: 0o700 });
  signal.throwIfAborted();
  await launch(binary, ['start', '--bind', `127.0.0.1:${port}`, `surrealkv:${store}`], handle.root,
    { HOME: process.env.HOME, PATH: process.env.PATH, SURREAL_USER: 'root', SURREAL_PASS: secrets.database },
    resolve(handle.root, 'surreal.log'), owner);
  await waitFor('Graph local SurrealDB readiness', async () => (await fetch(`http://127.0.0.1:${port}/ready`, { signal })).ok,
    60_000, () => !!owner.exit, signal);
  if (!(await stat(store)).isDirectory()) throw new Error('Graph remote Surreal process did not open its owned SurrealKV store');
  return { persistence: { provider: 'surreal', database_url: `http://127.0.0.1:${port}` }, env: {
    UAR_PERSISTENCE__SURREAL_USER: 'root', UAR_PERSISTENCE__SURREAL_PASS: secrets.database,
    UAR_REMOTE_SURREAL_DURABILITY_ATTESTED: '1',
  } };
}

// Keep fixture connection authority inside the host. Only the scoped
// readers below can issue a statement using this port.
function ownedSurrealWitness(databasePort, password) {
  const origin = new URL(`http://127.0.0.1:${databasePort}/sql`);
  const authorization = `Basic ${Buffer.from(`root:${password}`).toString('base64')}`;
  return async (statement, maxBytes, signal) => {
    const result = await fetch(origin, {
      signal: AbortSignal.any([signal, AbortSignal.timeout(5_000)]), method: 'POST', redirect: 'error', credentials: 'omit',
      headers: { Accept: 'application/json', 'Content-Type': 'text/plain', Authorization: authorization,
        'Surreal-NS': 'uar', 'Surreal-DB': 'uar' },
      body: statement,
    });
    if (result.status !== 200 || !result.body) {
      await result.body?.cancel();
      throw new Error('The owned store refused its read-only witness');
    }
    const chunks = [];
    let size = 0;
    for await (const chunk of result.body) {
      size += chunk.length;
      if (size > maxBytes) throw new Error('The owned store witness exceeds its byte bound');
      chunks.push(chunk);
    }
    const statements = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    const [readback] = statements;
    if (statements.length !== 1 || readback?.status !== 'OK' || readback.result?.length !== 1) {
      throw new Error('The owned store lacks exactly one committed witness');
    }
    return JSON.parse(readback.result[0]);
  };
}

function graphDelegationReader(read) {
  return async ({ runId, childThreadId, signal }) => {
    if (![runId, childThreadId].every(value => typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(value))) {
      throw new Error('Graph accounting read requires exact run and child identities');
    }
    const link = await read('SELECT VALUE data FROM accounting_delegations LIMIT 2;', 64 * 1024, signal);
    if (link.source?.run_id !== runId || link.source.attempt !== 1 || !/^[a-f0-9]{64}$/.test(link.contract_digest ?? '')
      || !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(link.source.call_id ?? '')) {
      throw new Error('Owned graph accounting store returned a different call');
    }
    return { contract_digest: link.contract_digest,
      source: { run_id: runId, call_id: link.source.call_id, attempt: link.source.attempt } };
  };
}

function terminalReceiptReader(read) {
  return async ({ ownerId, principalKey, runId, callId, signal }) => {
    if (![ownerId, runId, callId].every(value => typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9_.:@-]{0,191}$/.test(value))) {
      throw new Error('Terminal read requires exact owner, run and call identities');
    }
    const row = await read(`SELECT VALUE data FROM canonical_tool_receipts WHERE owner_id = ${JSON.stringify(ownerId)}
      AND run_id = ${JSON.stringify(runId)} AND call_id = ${JSON.stringify(callId)} LIMIT 2;`, 256 * 1024, signal);
    if (typeof principalKey !== 'string' || !principalKey.startsWith('v1:k:') || row.principal_key !== principalKey
      || row.owner_id !== ownerId || row.run_id !== runId || row.call_id !== callId || row.tool !== 'terminal_exec') {
      throw new Error('The owned store returned a different terminal receipt');
    }
    return row;
  };
}

// The flint-forge image creates its extensions in POSTGRES_DB and pins pg_cron
// to `flint`, so the server keeps `flint` and UAR gets its own `uar` database.
async function startPostgres(handle, secrets, port, protectedRouting, signal) {
  const args = ['run', '-d', '--name', handle.container, '-p', `127.0.0.1:${port}:5432`,
    '-e', 'POSTGRES_PASSWORD', '-e', 'POSTGRES_DB=flint', '-e', 'UAR_DB_PASSWORD',
    '-v', `${UAR_DATABASE_INIT}:/docker-entrypoint-initdb.d/50-uar-database.sh:ro`];
  const env = { POSTGRES_PASSWORD: secrets.superuser, UAR_DB_PASSWORD: secrets.database };
  if (protectedRouting) {
    const run = (command, stdin) => qualifiedDockerCommand(protectedRouting.docker, command, {}, stdin);
    const filter = `label=uar.kbd.routing-store=${handle.id}`;
    const find = () => run(['container', 'ls', '-aq', '--no-trunc', '--filter', filter]);
    let containerId;
    const owned = () => {
      const found = find();
      if (!/^[a-f0-9]{64}$/.test(found) || (containerId && containerId !== found)) {
        throw new Error('The isolated PostgreSQL container identity is unresolved');
      }
      return found;
    };
    signal.throwIfAborted();
    if (find()) throw new Error('The protected routing fixture already owns a store');
    handle.retireProtectedStore = () => {
      const current = owned();
      run(['container', 'stop', '--time', '45', current]);
      const status = run(['container', 'inspect', '--format', '{{.State.Status}} {{.State.ExitCode}}', current]);
      run(['container', 'rm', current]);
      if (status !== 'exited 0' || find()) throw new Error('Protected routing store did not retire cleanly');
    };
    containerId = qualifiedDockerCommand(protectedRouting.docker,
      [...args, '--pull', 'never', '--platform', 'linux/amd64', '--label', `uar.kbd.routing-store=${handle.id}`, POSTGRES_IMAGE], env);
    if (owned() !== containerId) throw new Error('The protected store did not return its exact container ID');
    await waitFor('Owned PostgreSQL readiness', async () =>
      run(['exec', owned(), 'pg_isready', '-h', '127.0.0.1', '-d', 'uar']).includes('accepting connections'),
    DATABASE_DEADLINE_MS, () => false, signal);
    handle.materializeProtectedSession = protectedRouting.bind(handle.base, statement => {
      signal.throwIfAborted();
      return run(['exec', '-i', '-u', 'postgres', owned(), 'psql', '-XAtq', '-v', 'ON_ERROR_STOP=1', '-d', 'uar'], statement);
    });
  } else {
    execFileSync('docker', [...args, POSTGRES_IMAGE], { env: { PATH: process.env.PATH, HOME: process.env.HOME, ...env },
      timeout: 300_000, stdio: ['ignore', 'pipe', 'pipe'] });
    handle.containerCreated = true;
    // The init phase runs a socket-only server; TCP readiness means init finished.
    await waitFor(`PostgreSQL readiness (docker logs ${handle.container})`,
      async () => docker(['exec', handle.container, 'pg_isready', '-h', '127.0.0.1', '-d', 'uar']).includes('accepting connections'),
      DATABASE_DEADLINE_MS, () => !containerRunning(handle.container));
  }
  return {
    persistence: { provider: 'postgres' },
    env: { UAR_PERSISTENCE__DATABASE_URL: `postgres://uar:${encodeURIComponent(secrets.database)}@127.0.0.1:${port}/uar` },
  };
}

/**
 * Start a database server, a dedicated UAR, and its identity proxy.
 * `holder.handle` is set before anything starts, so a caller can always call
 * `stop()`. The handle carries non-secret values only.
 *
 * options.backend: 'surreal' | 'postgres'
 * options.label: names the run directory under target/
 * options.config: overrides merged into the generated UAR config; may be a
 *   (possibly async) function of `{ stubBaseUrl }` when it must name the stub
 * options.env: extra non-secret UAR environment; same function form as config
 * options.stubFixtures: fixture file for the stub LLM (default: the shared one)
 * options.env: extra non-secret environment for UAR
 * options.stubLlm: start the keyless stub LLM and point UAR's default model at it
 * options.uarBinary: exact candidate binary for an artifact-bound scenario
 * options.attestSurrealDurability: attest the dedicated, verified file-backed SurrealKV mount
 * options.embeddedSurreal: use SurrealKV inside the owned UAR process with no container
 * options.captureGraphAccounting: expose the invocation-owned remote Surreal delegation read
 * options.captureTerminalReceipt: expose an owner, run and call scoped terminal read
 * options.protectedRoutingSeed: one B4-authorized R-05/R-06 PostgreSQL seed on its native venue
 * options.ownedEmbedding: loopback OpenAI-compatible stub configuration for the owned runtime
 * options.readinessSignal: returns the current owned startup or restart action signal
 * options.ownedGraphPeer: bind one synthetic A2A peer to this isolated host
 * options.ownedRoutingTenant: isolated identity and config-source policy for owned routing peers
 * options.nativeSurrealBinary: pinned Linux fixture DB executable in the same namespace
 * options.toolPolicy: Cedar source for the dedicated runtime's private policies directory
 * options.yamlConfig: use a watched .yaml path (JSON is valid YAML)
 */
export async function startDedicatedRuntime(record, holder, options) {
  const { backend, label = backend, config: overrides = {}, env: extraEnv = {}, stubLlm = false,
    stubFixtures = STUB_LLM_FIXTURES, attestSurrealDurability = false, toolPolicy, embeddedSurreal = false, privateHome = false,
    captureGraphAccounting = false, captureTerminalReceipt = false, ownedGraphPeer, nativeSurrealBinary, graphDocker, signal } = options;
  if (!(backend in TARGETS)) throw new Error(`Unsupported backend ${backend}`);
  const { ownedEmbedding } = options;
  if (ownedEmbedding) {
    const url = new URL(ownedEmbedding.base_url);
    if (!privateHome || ownedEmbedding.backend !== 'openai' || url.protocol !== 'http:' || url.hostname !== '127.0.0.1'
      || !url.port || url.pathname !== '/v1' || url.username || url.password || url.search || url.hash
      || 'api_key' in ownedEmbedding || 'api_key_env' in ownedEmbedding) {
      throw new Error('The owned embedding stub requires its isolated loopback endpoint');
    }
  }
  let protectedRouting;
  if (options.protectedRoutingSeed) {
    if (backend !== 'postgres' || !privateHome || !signal || stubLlm || options.uarBinary || options.identityProxyBinary) {
      throw new Error('Protected routing requires its admitted native PostgreSQL build and private host');
    }
    const { openProtectedRoutingSeed } = await import('../../behaviors/support/runtime-harness-parent-b4-protected-routing-seed.mjs');
    protectedRouting = await openProtectedRoutingSeed({ ...options.protectedRoutingSeed, databaseImage: POSTGRES_IMAGE, signal });
  }
  if (embeddedSurreal && (backend !== 'surreal' || attestSurrealDurability)) {
    throw new Error('Embedded SurrealKV requires the Surreal backend without remote durability attestation');
  }
  if (captureGraphAccounting && (backend !== 'surreal' || embeddedSurreal || !attestSurrealDurability)) {
    throw new Error('Graph accounting capture requires the owned remote durable Surreal store');
  }
  if (captureTerminalReceipt && (backend !== 'surreal' || embeddedSurreal || !attestSurrealDurability
    || !signal || Boolean(nativeSurrealBinary) === Boolean(graphDocker))) {
    throw new Error('Terminal receipt capture requires one owned durable Surreal venue');
  }
  const ownedStoreCapture = captureGraphAccounting || captureTerminalReceipt;
  if (nativeSurrealBinary && (!ownedStoreCapture || !signal)) {
    throw new Error('A native Surreal process requires an owned store observer');
  }
  if (graphDocker && (!ownedStoreCapture || !signal || !/^unix:\/\/\/[^\s?#]+$/.test(graphDocker.host)
    || !/^[a-f0-9-]{36}$/.test(graphDocker.daemonId) || !/^[a-f0-9-]{36}$/.test(graphDocker.invocationId))) {
    throw new Error('Graph Docker fixture lacks an exact qualified local socket');
  }
  if (ownedGraphPeer) {
    const endpoint = new URL(ownedGraphPeer.endpoint);
    if (!captureGraphAccounting || endpoint.protocol !== 'http:' || endpoint.hostname !== '127.0.0.1'
      || endpoint.username || endpoint.password || endpoint.search || endpoint.hash
      || endpoint.pathname !== `/a2a/v1/agents/${ownedGraphPeer.agentId}`) {
      throw new Error('Trusted graph fixture peer must be on the owned loopback endpoint');
    }
  }
  const id = protectedRouting?.storeId ?? randomUUID();
  const root = resolve(`target/dedicated-runtime/${label}/${id}`);
  await mkdir(root, { recursive: true, mode: embeddedSurreal ? 0o700 : undefined });
  const home = privateHome ? resolve(root, 'home') : process.env.HOME;
  if (privateHome) await mkdir(home, { mode: 0o700 });
  const databasePort = embeddedSurreal ? null : await freePort();
  const [uarPort, grpcPort, proxyPort] = [await freePort(), await freePort(), await freePort()];
  const secrets = {
    database: randomBytes(24).toString('base64url'),
    superuser: randomBytes(24).toString('base64url'),
    jwt: randomBytes(48).toString('base64url'),
  };
  const handle = { id, root, backend, container: `uar-bdd-${backend}-${id.slice(0, 8)}`, uarPid: null, proxyPid: null, stubPid: null,
    base: new URL(`http://127.0.0.1:${proxyPort}`), runtime: new URL(`http://127.0.0.1:${uarPort}`),
    uarLogs: [], proxyLog: resolve(root, 'proxy.log'), containerCreated: false, launches: 0 };
  holder.handle = handle;
  const processOwners = { proxy: {}, uar: {}, surreal: {} };
  const joinRuntimeChildren = embeddedSurreal || ownedGraphPeer || captureTerminalReceipt || protectedRouting;
  handle.stop = async ({ onUarShutdown, observeProcessExit } = {}) => {
    const errors = [];
    const processes = [['proxy', handle.proxyPid], ['uar', handle.uarPid], ['stub-llm', handle.stubPid]];
    const stop = async ([name, pid]) => {
      try {
        const settled = joinRuntimeChildren && name !== 'stub-llm'
          ? await closeEmbeddedProcess(processOwners[name], name, handle.uarLogs.at(-1), name === 'uar' ? onUarShutdown : undefined)
          : await terminate(pid);
        if (!settled) errors.push(`${name} did not acknowledge its required terminal outcome`);
        if (pid && observeProcessExit) observeProcessExit({ name, pid, settled, result: processOwners[name]?.exit ?? null });
      } catch (error) {
        errors.push(`${name} settlement: ${error.message}`);
      }
    };
    if (observeProcessExit) {
      await Promise.all(processes.map(stop));
    } else {
      for (const process of processes) await stop(process);
    }
    if (handle.retireProtectedStore) {
      try { handle.retireProtectedStore(); } catch (error) { errors.push(error.message); }
    } else if (handle.graphContainerAttempted) {
      try { retireGraphStore(handle, graphDocker); } catch (error) { errors.push(error.message); }
    } else if (handle.containerCreated) {
      try { docker(['rm', '-f', handle.container]); } catch (error) { errors.push(`container removal: ${error.message}`); }
    }
    if (nativeSurrealBinary && !await closeEmbeddedProcess(processOwners.surreal, 'surreal')) {
      errors.push('Owned Surreal process did not settle');
    }
    return errors;
  };
  const separateContainer = !embeddedSurreal && !nativeSurrealBinary;
  Object.assign(record, { fixture_root: root, backend, container: separateContainer ? handle.container : null,
    database_image: separateContainer ? (backend === 'postgres' ? POSTGRES_IMAGE : SURREAL_IMAGE) : null,
    runtime_url: handle.runtime.href, base_url: handle.base.href,
    credentials_generated_by_fixture: true, credentials_seen_by_steps: false });

  const database = embeddedSurreal
    ? { persistence: { provider: 'surreal', database_url: `surrealkv://${resolve(root, 'uar.db')}` }, env: {} }
    : nativeSurrealBinary
      ? await startGraphSurrealProcess(handle, secrets, databasePort, nativeSurrealBinary, processOwners.surreal, signal)
      : backend === 'postgres'
      ? await startPostgres(handle, secrets, databasePort, protectedRouting, signal)
      : await startSurreal(handle, secrets, databasePort, attestSurrealDurability, graphDocker, signal);
  if (!embeddedSurreal) record.database_url_host = `127.0.0.1:${databasePort}`;
  if (ownedStoreCapture) {
    const read = ownedSurrealWitness(databasePort, secrets.database);
    if (captureGraphAccounting) handle.readGraphDelegation = graphDelegationReader(read);
    if (captureTerminalReceipt) handle.readTerminalReceipt = terminalReceiptReader(read);
  }

  // The stub key is a fixed placeholder the stub ignores, not a credential.
  const llmEnv = {};
  if (stubLlm) {
    const stubPort = await freePort();
    handle.stubPid = await launch(STUB_LLM_BINARY, [stubFixtures], root,
      { HOME: home, PATH: process.env.PATH, STUB_LLM_PORT: String(stubPort) }, resolve(root, 'stub-llm.log'));
    await waitFor('stub LLM', async () => (await fetch(`http://127.0.0.1:${stubPort}/v1/models`)).ok,
      30_000, () => !alive(handle.stubPid));
    Object.assign(llmEnv, { UAR_LLM__BASE_URL: `http://127.0.0.1:${stubPort}/v1`,
      UAR_LLM__API_KEY: 'test-stub-key', UAR_LLM__MODEL: STUB_LLM_MODEL });
    record.stub_llm = { model: STUB_LLM_MODEL, fixtures: stubFixtures, base_url: llmEnv.UAR_LLM__BASE_URL };
  }
  const stubContext = { stubBaseUrl: llmEnv.UAR_LLM__BASE_URL };
  const resolvedOverrides = typeof overrides === 'function' ? await overrides(stubContext) : overrides;
  const resolvedEnv = typeof extraEnv === 'function' ? await extraEnv(stubContext) : extraEnv;

  const configPath = resolve(root, options.yamlConfig ? 'config.yaml' : 'config.json');
  handle.configPath = configPath;
  if (backend === 'postgres' && !protectedRouting) {
    // Read the isolated fixture's store through its local administration socket.
    handle.readDefaultProviderRows = () => JSON.parse(docker([
      'exec', '-u', 'postgres', handle.container, 'psql', '-XAt', '-d', 'uar',
      '-c', "SELECT COALESCE(jsonb_agg(to_jsonb(s)), '[]') FROM settings s WHERE key = 'llm.default_provider'",
    ]));
  }
  let currentConfig = merge({
    server: { host: '127.0.0.1', port: uarPort, grpc_port: grpcPort, log_format: 'json', cors_allowed_origins: [],
      ingest_directory: resolve(root, 'ingest') },
    // Same as the shared owned runtime: tests never send an admin key.
    security: { jwt_required: false, settings_mutation_auth_required: false },
    persistence: { ...database.persistence, vector_dimension: 384, external_cache_enabled: false },
    memory: { enabled: false },
  }, resolvedOverrides);
  const { ownedRoutingTenant } = options;
  if (ownedRoutingTenant) {
    const { issuer, tenantId, installationId, allowedProviderId } = ownedRoutingTenant;
    const providers = currentConfig.providers;
    if (!privateHome || !embeddedSurreal || stubLlm || !Array.isArray(providers) || providers.length !== 2
      || providers.filter(provider => provider.id === allowedProviderId).length !== 1
      || !issuer || !tenantId || !installationId || currentConfig.security.provider_credentials) {
      throw new Error('Tenant routing needs two owned providers and an isolated issuer, store and policy');
    }
    for (const provider of providers) {
      const url = new URL(provider.base_url);
      if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || !url.port || url.pathname !== '/v1'
        || url.username || url.password || url.search || url.hash || provider.api_key != null) {
        throw new Error('Tenant routing requires owned loopback providers');
      }
    }
    // These peers ignore authorization. A nonsecret placeholder activates the real Config source path.
    currentConfig.providers = providers.map(provider => ({ ...provider, api_key: 'owned-routing-placeholder' }));
    const grant = { issuer, tenant_id: tenantId, provider_id: allowedProviderId, source: 'config' };
    const policy = { mode: 'shared', installation_id: installationId, shared_fallbacks: [grant], principal_mapping_file: null };
    currentConfig.security = { ...currentConfig.security, jwt_issuer: issuer, provider_credentials: policy };
    // Match the host's typed policy and its empty principal mapping before logging the revision.
    handle.routingTenantPolicy = { grant, revision: createHash('sha256').update(JSON.stringify([policy, []])).digest('hex') };
  }
  if (ownedEmbedding) {
    currentConfig.llm = { ...currentConfig.llm, embedding: { ...ownedEmbedding, api_key_env: 'UAR_BDD_EMBEDDING_PLACEHOLDER' } };
  }
  if (ownedGraphPeer) {
    // A nonsecret transport marker only for the dedicated synthetic loopback peer.
    currentConfig.server = { ...currentConfig.server, orchestrator_a2a_peer: ownedGraphPeer.endpoint,
      mcp_shared_transports_enabled: false };
    currentConfig.a2a = { instance_id: `fixture-${id}`, trusted_peers: [{ endpoint: ownedGraphPeer.endpoint,
      instance_id: ownedGraphPeer.targetInstanceId, agent_id: ownedGraphPeer.agentId, bearer_token: 'owned-loopback-fixture' }] };
  }
  let uarEnv = { HOME: home, PATH: process.env.PATH,
    UAR_MODELS_DIR: resolve('src/uar/runtime/matching/models'), ...llmEnv, ...resolvedEnv, ...database.env,
    // The owned loopback stub ignores the backend's required placeholder.
    ...(ownedEmbedding && { UAR_BDD_EMBEDDING_PLACEHOLDER: 'owned-loopback-placeholder' }),
    UAR_SECURITY__JWT_SECRET: secrets.jwt };

  if (toolPolicy !== undefined) {
    const policyDir = resolve(root, 'policies');
    await mkdir(policyDir, { mode: 0o700 });
    await writeFile(resolve(policyDir, 'fixture-tools.cedar'), toolPolicy, { flag: 'wx', mode: 0o600 });
  }

  const readinessSignal = () => options.readinessSignal?.() ?? signal;
  const startUar = async () => {
    const readiness = readinessSignal();
    readiness?.throwIfAborted();
    await writeFile(configPath, JSON.stringify(currentConfig, null, 2) + '\n', { mode: 0o600 });
    handle.launches += 1;
    const log = resolve(root, `uar-${handle.launches}.log`);
    handle.uarLogs.push(log);
    handle.uarBinary = protectedRouting?.uarBinary ?? options.uarBinary ?? resolve(TARGETS[backend], 'universal-agent-runtime');
    readiness?.throwIfAborted();
    handle.uarPid = await launch(handle.uarBinary, ['--config', configPath], root, uarEnv, log,
      joinRuntimeChildren ? processOwners.uar : undefined);
    await waitFor(`UAR readiness (log ${log})`,
      async () => (await fetch(new URL('/readyz', handle.runtime), { signal: readiness })).status === 200,
      STARTUP_DEADLINE_MS, () => !alive(handle.uarPid), readiness);
  };
  await startUar();
  const proxyReadiness = readinessSignal();
  proxyReadiness?.throwIfAborted();
  handle.proxyBinary = protectedRouting?.identityProxyBinary ?? options.identityProxyBinary ?? PROXY_BINARY;
  const proxySubject = `bdd-dedicated-${backend}${protectedRouting ? `-${id}` : ''}`;
  if (captureTerminalReceipt) handle.ownerSubject = proxySubject;
  handle.proxyPid = await launch(handle.proxyBinary,
    ['--config', configPath, '--upstream', handle.runtime.href, '--listen', handle.base.host], root,
    { HOME: home, PATH: process.env.PATH, UAR_SECURITY__JWT_SECRET: secrets.jwt,
      PROXY_JWT_SUB: proxySubject, ...(ownedRoutingTenant && { PROXY_JWT_TENANT_ID: ownedRoutingTenant.tenantId }) }, handle.proxyLog,
  joinRuntimeChildren ? processOwners.proxy : undefined);
  await waitFor(`identity proxy (log ${handle.proxyLog})`, async () => (await fetch(new URL('/healthz', handle.base), { signal: proxyReadiness })).ok,
    60_000, () => !alive(handle.proxyPid), proxyReadiness);
  Object.assign(record, { uar_pid: handle.uarPid, proxy_pid: handle.proxyPid });

  if (separateContainer && !protectedRouting) handle.restartDatabase = () => docker(['restart', '--time', '10', handle.container]);
  /**
   * Stop UAR gracefully and start it again on the same store, optionally with new
   * config and environment. An environment value of null removes that variable.
   */
  handle.restartUar = async (configOverrides, envOverrides) => {
    const predecessorPid = handle.uarPid;
    const predecessorLog = handle.uarLogs.at(-1);
    const embeddedStore = embeddedSurreal ? resolve(root, 'uar.db') : null;
    const before = embeddedStore && await stat(embeddedStore, { bigint: true });
    const stopped = embeddedSurreal || protectedRouting
      ? await closeEmbeddedProcess(processOwners.uar, 'uar', predecessorLog)
      : await terminate(handle.uarPid);
    if (!stopped) throw new Error('UAR did not stop gracefully; never force-kill');
    const predecessorExit = embeddedStore && processOwners.uar.exit;
    if (configOverrides) currentConfig = merge(currentConfig, configOverrides);
    if (envOverrides) {
      uarEnv = Object.fromEntries(Object.entries({ ...uarEnv, ...envOverrides }).filter(([, value]) => value !== null));
    }
    await startUar();
    if (embeddedStore) {
      const after = await stat(embeddedStore, { bigint: true });
      if (before.dev !== after.dev || before.ino !== after.ino || predecessorPid === handle.uarPid) {
        throw new Error('The owned restart did not retain its exact store and replace its process');
      }
      const log = await readFile(predecessorLog);
      handle.lastUarRestart = { predecessorPid, replacementPid: handle.uarPid, predecessorExit,
        storeBefore: { device: String(before.dev), inode: String(before.ino) },
        storeAfter: { device: String(after.dev), inode: String(after.ino) },
        predecessorLogSha256: createHash('sha256').update(log).digest('hex'),
        shutdownMarker: log.toString('utf8').split('\n').find(line => line === GRACEFUL_UAR_SHUTDOWN) };
    }
    return handle.uarPid;
  };
  handle.uarAlive = () => alive(handle.uarPid);
  /** Every JSON log entry from every UAR launch, oldest first. */
  handle.logEntries = async () => {
    const lines = (await Promise.all(handle.uarLogs.map(path => readFile(path, 'utf8')))).join('\n').split('\n');
    return lines.flatMap(line => {
      try { return [JSON.parse(line)]; } catch { return []; }
    });
  };
  handle.logMessages = async () => (await handle.logEntries()).map(entry => entry.fields?.message).filter(Boolean);
  return handle;
}
