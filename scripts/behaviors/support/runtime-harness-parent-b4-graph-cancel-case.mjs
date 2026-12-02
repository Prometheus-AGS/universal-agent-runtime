import { checkGraphCancellationVenues } from './runtime-harness-parent-b4-graph-cancel.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const scenarioId = 'GRAPH-05';

export async function collectGraphCancellationCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId });
  await checkGraphCancellationVenues(venues, fixture, 'case');
  return { venues };
}

export async function challengeGraphCancellationPredecessor({ fixture, inputs }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId });
  const venues = await checkGraphCancellationVenues(record.evidence.venues, fixture, 'control');
  return { caseAttemptId: record.cucumberAttemptId, venues };
}
