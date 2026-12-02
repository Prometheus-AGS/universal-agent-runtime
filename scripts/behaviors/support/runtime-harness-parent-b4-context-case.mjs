import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { challengeContextTokenCount, checkContextTokenCount } from './runtime-harness-parent-b4-context-count.mjs';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const scenarioId = 'CTX-HIST-01';

async function checkCaptures({ venues, fixture, inputs, challenge }) {
  assert.deepEqual(venues.map(row => row.venue), ['macos', 'linux'], 'Context count native venues changed order or identity');
  const tokenizer = Object.fromEntries(['cl100k_base', 'o200k_base'].map(name => {
    const bytes = readFileSync(inputs[name].path);
    assert.equal(sha(bytes), inputs[name].sha256, 'Frozen context tokenizer bytes changed');
    return [name, bytes];
  }));
  const observed = [];
  for (const venue of venues) {
    const { attemptId, contractDigest, candidateSourceSha256 } = fixture;
    const directory = graphObserverScope({ venue: venue.venue, attemptId, runId: venue.runId });
    const bytes = await readGraphRecord(join(directory, 'context-token-count.json'), AbortSignal.timeout(3_000));
    assert.ok(bytes && sha(bytes) === venue.captureSha256, 'Context count capture changed after the native receipt');
    const capture = JSON.parse(bytes);
    const { frozen, mapped } = capture;
    assert.deepEqual([frozen.scenarioId, frozen.venue, frozen.attemptId, frozen.contractDigest, frozen.candidateSourceSha256,
      frozen.candidateArtifactSha256, frozen.identityArtifactSha256, mapped.runId],
    [scenarioId, venue.venue, attemptId, contractDigest, candidateSourceSha256,
      venue.candidateArtifactSha256, venue.identityArtifactSha256, venue.runId], 'Context count capture lineage changed');
    observed.push({ ...venue, ...(challenge ? challengeContextTokenCount : checkContextTokenCount)({ ...capture, tokenizer }) });
  }
  const ids = observed.flatMap(row => [row.mapped.runId, row.unknown.runId]);
  assert.equal(new Set(ids).size, 4, 'Context count reused a run between arms or venues');
  return observed;
}

export async function collectContextCountCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId });
  return { venues: await checkCaptures({ venues, fixture, inputs, challenge: false }) };
}

export async function challengeContextCountPredecessor({ inputs, fixture }) {
  const caseRecord = readGraphCasePredecessor({ fixture, inputs, scenarioId, commandId: 'b4-case-context' });
  const venues = await checkCaptures({ venues: caseRecord.evidence.venues, fixture, inputs, challenge: true });
  return { caseAttemptId: caseRecord.cucumberAttemptId, venues };
}
