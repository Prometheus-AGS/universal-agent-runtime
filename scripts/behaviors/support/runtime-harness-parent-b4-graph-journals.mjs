import assert from 'node:assert/strict';
import { constants } from 'node:fs';
import { lstat, open, realpath } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const idPattern = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const sha256 = /^[a-f0-9]{64}$/;
const maxBytes = 1024 * 1024;
const observerRoot = 'target/runtime-harness-gap-closure/b4-build/graph-observer';

export async function readGraphRecord(filePath, signal) {
  signal.throwIfAborted();
  let file;
  try {
    const metadata = await lstat(filePath);
    assert.equal(await realpath(filePath), filePath, 'Graph observer input changed its private path');
    assert.ok(metadata.isFile() && metadata.uid === process.getuid() && (metadata.mode & 0o077) === 0,
      'Graph observer input is not private and owned');
    file = await open(filePath, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
  try {
    const metadata = await file.stat();
    assert.ok(metadata.isFile() && metadata.uid === process.getuid() && (metadata.mode & 0o077) === 0
      && metadata.size > 0 && metadata.size <= maxBytes, 'Graph observer input has invalid identity or size');
    const bytes = Buffer.alloc(metadata.size + 1);
    let length = 0;
    while (length < bytes.length) {
      signal.throwIfAborted();
      const { bytesRead } = await file.read(bytes, length, bytes.length - length, length);
      if (bytesRead === 0) break;
      length += bytesRead;
    }
    assert.equal(length, metadata.size, 'Graph observer input changed during capture');
    return bytes.subarray(0, length);
  } finally {
    await file.close();
  }
}

// The invocation-owned supervisor publishes these records atomically and
// retains the original captures. A reader is never the journal producer.
export function graphObserverScope({ venue, attemptId, runId }) {
  assert.ok(['macos', 'linux'].includes(venue) && typeof attemptId === 'string' && idPattern.test(attemptId),
    'Expected the admitted graph observer venue and attempt');
  assert.ok(runId === undefined || (typeof runId === 'string' && idPattern.test(runId)),
    'Invalid graph observer run identity');
  return resolve(observerRoot, venue, attemptId, ...(runId === undefined ? [] : [runId]));
}

export function graphJournalReaders({ venue, attemptId }) {
  const root = graphObserverScope({ venue, attemptId });
  function scope(runId, actualAttempt) {
    assert.ok(typeof runId === 'string' && idPattern.test(runId) && actualAttempt === attemptId,
      'Graph observer request changed invocation identity');
    return join(root, runId);
  }
  return {
    async readLifecycle({ runId, attemptId: actualAttempt, signal }) {
      const bytes = await readGraphRecord(join(scope(runId, actualAttempt), 'cancellation.json'), signal);
      return bytes === null ? null : JSON.parse(bytes.toString('utf8'));
    },
    async readWitness({ runId, attemptId: actualAttempt, witnessSha256, signal }) {
      assert.ok(typeof witnessSha256 === 'string' && sha256.test(witnessSha256), 'Invalid graph witness identity');
      const directory = scope(runId, actualAttempt);
      for (;;) {
        const bytes = await readGraphRecord(join(directory, 'witnesses', `${witnessSha256}.json`), signal);
        if (bytes) return bytes;
        await delay(50, undefined, { signal });
      }
    },
    async readIndependent({ runId, attemptId: actualAttempt, stage, signal }) {
      assert.ok(['before_reconnect', 'after_reconnect'].includes(stage), 'Unexpected graph replay capture stage');
      const directory = scope(runId, actualAttempt);
      for (;;) {
        const bytes = await readGraphRecord(join(directory, `${stage}.json`), signal);
        if (bytes) return bytes;
        await delay(50, undefined, { signal });
      }
    },
  };
}
