import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { runOwnedGraphReplayVenue, serveOwnedGraphAccounting, serveOwnedGraphCancellation, serveOwnedGraphDenial, serveOwnedGraphResume, serveOwnedGraphTrace } from './support/runtime-harness-parent-b4-graph-native-case.mjs';

const shutdown = new AbortController();
const stop = () => shutdown.abort(new Error('Graph fixture host requested settlement'));
process.once('SIGINT', stop);
process.once('SIGTERM', stop);

try {
  const chunks = [];
  let length = 0;
  let complete = false;
  for await (const chunk of process.stdin) {
    length += chunk.length;
    assert.ok(length <= 16 * 1024, 'Graph fixture launch input is too large');
    chunks.push(chunk);
    const newline = chunk.indexOf(10);
    if (newline !== -1) {
      assert.equal(newline, chunk.length - 1, 'Graph fixture launch input contains several frames');
      complete = true;
      break;
    }
  }
  assert.ok(complete, 'Graph fixture launch input is incomplete');
  const { selection, candidateFile, identityFile, workspaceId, startedEpochMs, deadlineEpochMs, countDeadlineEpochMs,
    mediaDeadlineEpochMs, terminalDeadlineEpochMs, node, surrealArtifact, graphDocker, entryScenario, mediaInputs, contextTerminalWindows } =
    JSON.parse(Buffer.concat(chunks).toString('utf8'));
  const receivedEpochMs = Date.now();
  const receivedMonotonicMs = performance.now();
  const remainingMs = deadline => Math.floor(deadline - receivedEpochMs - (performance.now() - receivedMonotonicMs));
  const initialLeaseMs = deadlineEpochMs - receivedEpochMs;
  assert.ok(Number.isSafeInteger(initialLeaseMs) && initialLeaseMs > 0
    && (mediaInputs ? entryScenario === 'CTX-HIST-01' : initialLeaseMs <= 25_000_000),
    'Graph fixture lacks the current root deadline');
  const qualificationSignal = AbortSignal.any([shutdown.signal, AbortSignal.timeout(Math.min(200_000, initialLeaseMs))]);
  const nodeSha256 = createHash('sha256').update(await readFile(process.execPath, { signal: qualificationSignal })).digest('hex');
  assert.deepEqual([process.arch, process.version, nodeSha256], ['x64', node?.nodeVersion, node?.nodeSha256],
    'Graph fixture worker does not use the qualified native Node');
  let roster;
  if (mediaInputs) {
    const { readNativeContextMediaRoster } = await import('./support/runtime-harness-parent-b4-context-media-roster.mjs');
    roster = await readNativeContextMediaRoster({
      venue: selection.venue, handoff: mediaInputs.rosterHandoff, image: mediaInputs.image, signal: qualificationSignal,
    });
    const { windows } = roster;
    const pair = windows.pair[selection.venue];
    assert.deepEqual([mediaInputs.setupWindowMs, mediaInputs.workWindowMs, mediaInputs.settlementWindowMs],
      [pair.setupWindowMs, pair.workWindowMs, pair.settlementWindowMs], 'The context media pair changed its local windows');
    assert.ok([startedEpochMs, countDeadlineEpochMs, mediaDeadlineEpochMs, deadlineEpochMs, terminalDeadlineEpochMs].every(Number.isSafeInteger)
      && startedEpochMs <= receivedEpochMs && startedEpochMs < countDeadlineEpochMs
      && countDeadlineEpochMs <= mediaDeadlineEpochMs && mediaDeadlineEpochMs <= deadlineEpochMs && deadlineEpochMs < terminalDeadlineEpochMs
      && countDeadlineEpochMs - startedEpochMs <= windows.countMs
      && mediaDeadlineEpochMs - startedEpochMs <= windows.workMs
      && terminalDeadlineEpochMs - deadlineEpochMs <= windows.recoveryMs,
    'The context media worker deadlines exceed the frozen serial allocation');
    if (contextTerminalWindows === undefined) assert.equal(mediaDeadlineEpochMs, deadlineEpochMs, 'An unrelated window extended the media worker');
    else {
      const slots = Object.entries(contextTerminalWindows);
      assert.ok(slots.length > 0 && slots.every(([id, ms]) => ['CTX-HIST-03', 'CTX-HIST-04'].includes(id) && ms === 1_800_000)
        && deadlineEpochMs - mediaDeadlineEpochMs <= 2 * slots.reduce((total, [, ms]) => total + ms, 0)
        && (selection.venue === 'linux' ? surrealArtifact && !graphDocker : graphDocker && !surrealArtifact),
      'The terminal output worker is outside its scheduled handoff and store ownership');
    }
  } else {
    assert.equal(contextTerminalWindows, undefined, 'Terminal output requires the scheduled parent context worker');
  }
  qualificationSignal.throwIfAborted();
  const leaseMs = remainingMs(deadlineEpochMs);
  assert.ok(leaseMs > 0, 'The graph worker qualification exhausted its work window');
  const signal = AbortSignal.any([shutdown.signal, AbortSignal.timeout(leaseMs)]);
  const owned = { selection, candidatePath: resolve(candidateFile), identityPath: resolve(identityFile), workspaceId, signal };
  if (entryScenario === 'GRAPH-06') {
    assert.ok(!mediaInputs && !surrealArtifact && !graphDocker, 'Graph resume requires only the owned embedded store');
    await serveOwnedGraphResume(owned);
  } else if (entryScenario === 'PROMPT-01') {
    assert.ok(!mediaInputs && !surrealArtifact && !graphDocker, 'Prompt audit requires only the owned embedded store');
    const { serveOwnedPromptAudit } = await import('./support/runtime-harness-parent-b4-prompt-audit.mjs');
    await serveOwnedPromptAudit(owned);
  } else if (entryScenario === 'CTX-HIST-01') {
    const { serveOwnedContextCount } = await import('./support/runtime-harness-parent-b4-context-native.mjs');
    const countMs = remainingMs(countDeadlineEpochMs);
    assert.ok(!mediaInputs || countMs > 0,
      'The context-count worker is outside its original lease');
    await serveOwnedContextCount(mediaInputs
      ? { ...owned, signal: AbortSignal.any([signal, AbortSignal.timeout(countMs)]) } : owned);
    if (mediaInputs) {
      const mediaMs = remainingMs(mediaDeadlineEpochMs);
      const terminalMs = remainingMs(terminalDeadlineEpochMs);
      assert.ok(mediaMs > 0 && terminalMs > 0, 'The context media worker lacks its exact terminal deadline');
      const terminalSignal = AbortSignal.timeout(terminalMs);
      const mediaOwned = { ...owned, signal: AbortSignal.any([signal, AbortSignal.timeout(mediaMs)]) };
      const { serveOwnedContextMedia, serveOwnedContextMediaRoster } =
        await import('./support/runtime-harness-parent-b4-context-media-native.mjs');
      await serveOwnedContextMedia({ ...mediaOwned, roster, mediaInputs, terminalSignal, remainingMs });
      await serveOwnedContextMediaRoster({ ...mediaOwned, roster, mediaInputs, terminalSignal, remainingMs });
      if (contextTerminalWindows) {
        const { captureOwnedContextTerminal } = await import('./support/runtime-harness-parent-b4-context-terminal-native.mjs');
        const { publishContextTerminalWitness, serveGraphReplayVenue } = await import('./support/runtime-harness-parent-b4-graph-supervisor.mjs');
        for (const [scenarioId, windowMs] of Object.entries(contextTerminalWindows)) {
          const scoped = { ...selection, scenarioId };
          await serveGraphReplayVenue(scoped, async currentSignal => {
            const capture = await captureOwnedContextTerminal({ ...owned, selection: scoped,
              surrealArtifact, graphDocker, signal: currentSignal });
            return publishContextTerminalWitness({ selection: scoped, capture }, currentSignal);
          }, signal, { windowMs, remainingMs });
        }
      }
    }
  } else {
    assert.ok(entryScenario === undefined && !mediaInputs, 'Unexpected native worker scenario group');
    await serveOwnedGraphTrace(owned);
    await runOwnedGraphReplayVenue(owned);
    await serveOwnedGraphDenial(owned);
    await serveOwnedGraphAccounting({ ...owned, surrealArtifact, graphDocker });
    await serveOwnedGraphCancellation({ ...owned, surrealArtifact, graphDocker });
    await serveOwnedGraphResume(owned);
  }
} catch (error) {
  console.error(`B4 native graph worker failed: ${error.message}`);
  process.exitCode = 1;
} finally {
  process.off('SIGINT', stop);
  process.off('SIGTERM', stop);
}
