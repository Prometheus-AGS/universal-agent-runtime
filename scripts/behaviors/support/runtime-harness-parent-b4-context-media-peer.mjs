import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, mkdtemp, readFile, realpath } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';

const sha256 = /^[a-f0-9]{64}$/;
const label = /^[A-Za-z0-9_-]{1,64}$/;
const hash = bytes => createHash('sha256').update(bytes).digest('hex');

async function pinInterpreter(file, signal) {
  assert.ok(typeof file?.path === 'string' && isAbsolute(file.path) && sha256.test(file.sha256)
    && await realpath(file.path) === file.path, 'Owned media peer input is outside the exact native file binding');
  const inode = async () => {
    const info = await lstat(file.path, { bigint: true });
    assert.ok(info.isFile() && (info.mode & 0o111n) !== 0n, 'Owned media peer interpreter is not a native executable');
    return [info.dev, info.ino, info.size, info.mtimeNs, info.ctimeNs];
  };
  const identity = await inode();
  const digest = createHash('sha256');
  for await (const chunk of createReadStream(file.path, { signal })) digest.update(chunk);
  assert.equal(digest.digest('hex'), file.sha256, 'Owned media peer bytes changed');
  assert.deepEqual(await inode(), identity, 'Owned media peer interpreter changed during hashing');
  return identity;
}

async function readPinnedPeerSource(file, signal) {
  assert.ok(typeof file?.path === 'string' && isAbsolute(file.path) && sha256.test(file.sha256)
    && await realpath(file.path) === file.path, 'Owned media peer source is outside the exact native file binding');
  const info = await lstat(file.path);
  assert.ok(info.isFile() && info.size > 0 && info.size <= 64 * 1024, 'Owned media peer source has an unexpected size');
  const bytes = await readFile(file.path, { signal });
  assert.ok(bytes.length === info.size && hash(bytes) === file.sha256, 'Owned media peer source bytes changed');
  return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
}

async function readPeerJson(url, signal, body) {
  const response = await fetch(url, { signal, cache: 'no-store', redirect: 'error', credentials: 'omit',
    ...(body === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
  });
  if (response.status !== 200 || !response.headers.get('content-type')?.startsWith('application/json') || !response.body) {
    await response.body?.cancel();
    assert.fail('Owned media peer did not provide the expected readback');
  }
  const chunks = [];
  let bytes = 0;
  for await (const chunk of response.body) {
    bytes += chunk.length;
    assert.ok(bytes <= 1024 * 1024, 'Owned media peer readback exceeded the fixture bound');
    chunks.push(chunk);
  }
  return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks)));
}

/** Start the admitted peer only in the owned native worker. The coordinator
 * keeps a separate terminal signal and owns the enclosing process/container. */
export async function startOwnedContextMediaPeer({ venue, id, interpreter, script, parentDirectory, setupSignal, terminalSignal, beginSettlement }) {
  setupSignal.throwIfAborted();
  assert.ok((venue === 'macos' && process.platform === 'darwin' || venue === 'linux' && process.platform === 'linux')
    && process.arch === 'x64' && typeof id === 'string' && label.test(id)
    && terminalSignal instanceof AbortSignal && terminalSignal !== setupSignal, 'Owned media peer venue or lifetime changed');
  terminalSignal.throwIfAborted();
  assert.ok(isAbsolute(parentDirectory) && await realpath(parentDirectory) === parentDirectory,
    'Owned media peer needs a canonical scratch parent');
  const parent = await lstat(parentDirectory);
  assert.ok(parent.isDirectory() && parent.uid === process.getuid() && (parent.mode & 0o077) === 0,
    'Owned media peer scratch parent is not private');
  const [interpreterIdentity, source] = await Promise.all([
    pinInterpreter(interpreter, setupSignal), readPinnedPeerSource(script, setupSignal),
  ]);
  const directory = await mkdtemp(join(parentDirectory, 'media-peer-'));
  const portPath = join(directory, 'port');
  const journalPath = join(directory, 'peer.jsonl');
  setupSignal.throwIfAborted();
  terminalSignal.throwIfAborted();
  const child = spawn(interpreter.path, ['-I', '-B', '-c', source, '--bind-host', '127.0.0.1',
    '--port', '0', '--port-file', portPath, '--receipt-file', journalPath, '--dimensions', '1'], {
    cwd: directory, env: {}, stdio: 'ignore', shell: false,
  });
  let spawnError;
  let result;
  child.once('error', error => { spawnError = error.code ?? 'spawn-error'; });
  child.once('close', (code, signal) => { result = spawnError ? { error: spawnError } : { code, signal }; });
  let stopPromise;
  function stop() {
    beginSettlement?.();
    stopPromise ??= (async () => {
      if (!result && !spawnError && child.exitCode === null && child.signalCode === null) {
        assert.equal(child.kill('SIGTERM'), true, 'Failed to signal the owned context media peer');
      }
      while (!result) await wait(50, undefined, { signal: terminalSignal });
      const journal = await readGraphRecord(journalPath, terminalSignal);
      assert.deepEqual(result, { code: 0, signal: null }, 'The owned media peer did not exit cleanly');
      assert.ok(journal, 'The owned media peer omitted its stopped receipt');
      const last = JSON.parse(journal.toString('utf8').trimEnd().split('\n').at(-1));
      assert.ok(last.event === 'stopped' && last.status?.stopping === true, 'The owned media peer did not join its request handlers');
      const { counts, observation_count: cursor } = last.status;
      assert.ok(Number.isSafeInteger(counts?.chat_arrivals) && counts.chat_arrivals >= 0
        && Number.isSafeInteger(cursor) && cursor >= 0, 'The stopped media peer did not retain its final arrival counters');
      return { ...result, journalPath, journalSha256: hash(journal), counts: { arrivals: counts.chat_arrivals, cursor } };
    })();
    return stopPromise;
  }
  try {
    let portBytes;
    for (;;) {
      setupSignal.throwIfAborted();
      assert.ok(!result && !spawnError, 'Owned media peer exited during readiness');
      portBytes = await readGraphRecord(portPath, setupSignal);
      if (portBytes) break;
      await wait(50, undefined, { signal: setupSignal });
    }
    const portText = portBytes.toString('ascii');
    const port = Number(portText.trimEnd());
    assert.ok(/^[1-9][0-9]{0,4}\n$/.test(portText) && port <= 65535, 'Owned media peer did not publish its actual loopback port');
    const url = `http://127.0.0.1:${port}`;
    const status = await readPeerJson(`${url}/__uar_fixture/status`, setupSignal);
    assert.ok(status.kind === 'uar.controlled-peer-status/v1' && status.counts?.chat_arrivals === 0
      && status.observation_count === 0 && status.stopping === false, 'Owned media peer did not start from an empty journal');
    const journal = await readGraphRecord(journalPath, setupSignal);
    assert.ok(journal && Number.isSafeInteger(child.pid), 'Owned media peer omitted its start identity');
    const start = JSON.parse(journal.toString('utf8').split('\n')[0]);
    assert.deepEqual([start.sequence, start.event, start.host, start.port], [1, 'started', '127.0.0.1', port],
      'Owned media peer readiness is outside the started process');
    assert.deepEqual(await pinInterpreter(interpreter, setupSignal), interpreterIdentity,
      'Owned media peer interpreter changed during launch');
    const generation = hash(JSON.stringify([venue, id, child.pid, interpreter.sha256, script.sha256, hash(journal)]));
    function liveGeneration() {
      assert.ok(!result && !spawnError && child.exitCode === null && child.signalCode === null,
        'Owned media peer generation is no longer live');
      return generation;
    }
    return { id, url, wireBaseUrl: `${url}/v1`, liveGeneration, stop,
      async configureBoundedImage({ caseId, wireModel, outputLimit, checkpointMarker }, signal) {
        liveGeneration();
        assert.ok(label.test(caseId) && label.test(wireModel) && Number.isSafeInteger(outputLimit)
          && outputLimit > 0 && outputLimit <= 65536, 'Invalid bounded image case binding');
        if (checkpointMarker !== undefined) {
          assert.ok(/^media-source-(sliding-window|keep-first-last|progressive-summarization)$/.test(caseId)
            && typeof checkpointMarker === 'string' && label.test(checkpointMarker), 'Invalid bounded image checkpoint tool binding');
        }
        const reply = await readPeerJson(`${url}/__uar_fixture/control`, signal, { action: 'configure_chat', case: caseId,
          mode: 'bounded_image', wire_model: wireModel, output_limit: outputLimit,
          ...(checkpointMarker !== undefined && { tool: 'b4media__lookup', arguments: { marker: checkpointMarker } }) });
        assert.deepEqual(reply, { configured: caseId, mode: 'bounded_image' }, 'The peer did not arm the exact image meter');
      },
    };
  } catch (error) {
    try { await stop(); } catch (cleanup) {
      throw new AggregateError([error, cleanup], 'Owned media peer readiness and cleanup both failed');
    }
    throw error;
  }
}
