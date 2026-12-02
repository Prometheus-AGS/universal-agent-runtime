import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const scenarioId = 'GRAPH-06';
const id = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const digest = /^[a-f0-9]{64}$/;
const unsigned = /^(0|[1-9][0-9]*)$/;
const hash = value => createHash('sha256').update(value).digest('hex');
const terminalNames = new Set(['agui.done', 'agui.error', 'agui.cancelled']);

function fact(condition, code) {
  if (!condition) throw Object.assign(new Error(`${scenarioId} ${code}`), { code });
}

function ownerHistory(snapshot, runId, outcome) {
  fact(snapshot?.version === 1 && snapshot.runId === runId && snapshot.after === 0
    && snapshot.firstAvailableEventId === 1 && snapshot.gapReason === null && Array.isArray(snapshot.events)
    && snapshot.events.every((row, index) => Number.isSafeInteger(row.eventId) && row.eventId > (snapshot.events[index - 1]?.eventId ?? 0)),
  'resume_owner_history_changed');
  const terminals = snapshot.events.filter(row => terminalNames.has(row.eventName));
  fact(terminals.length === 1 && terminals[0].eventName === outcome && terminals[0] === snapshot.events.at(-1)
    && terminals[0].eventId === snapshot.cursor && terminals[0].data?.request_id === runId, 'resume_owner_terminal_changed');
  return snapshot.events;
}

function steps(events, runId) {
  return events.filter(row => row.eventName === 'agui.runtime.step' && row.data?.tool == null)
    .map(({ data }) => {
      fact(data.request_id === runId && data.graph?.run_id === runId, 'resume_graph_owner_changed');
      return [data.graph.node_id, data.graph.iteration, data.status];
    });
}

function usageObservations(events) {
  return events.flatMap(row => (row.data?.patch ?? []).filter(patch => patch.path === '/graph_usage').map(patch => patch.value));
}

export function checkOwnedGraphResume(capture) {
  const { source, before, reopened, resumed, after, beforePeer, afterPeer, answer, callId, toolName, checkpointId, limit,
    restart, providerReceipts, catalogRules, sourceRules, continuationRules, retainedSourceHistory,
    modelRequests, providerErrors } = capture;
  const { runId, childRunId } = source;
  fact([runId, childRunId, resumed.runId, checkpointId, callId].every(value => id.test(value ?? ''))
    && new Set([runId, childRunId, resumed.runId]).size === 3 && toolName === 'b4replay__replay_lookup'
    && digest.test(source.admissionSha256 ?? '') && typeof answer === 'string' && /^The owned effect completed [a-f0-9-]{36}\.$/.test(answer),
  'resume_scope_changed');
  fact(Number.isSafeInteger(restart?.predecessorPid) && restart.predecessorPid > 0
    && Number.isSafeInteger(restart.replacementPid) && restart.replacementPid > 0
    && restart.predecessorPid !== restart.replacementPid
    && isDeepStrictEqual(restart.predecessorExit, { code: 0, signal: null })
    && typeof restart.storeBefore?.device === 'string' && unsigned.test(restart.storeBefore.device)
    && typeof restart.storeBefore.inode === 'string' && unsigned.test(restart.storeBefore.inode)
    && isDeepStrictEqual(restart.storeBefore, restart.storeAfter)
    && restart.shutdownMarker === 'UAR_SHUTDOWN outcome=graceful_complete'
    && digest.test(restart.predecessorLogSha256), 'resume_predecessor_exclusion_unobserved');
  const { beforeEdit, afterEdit } = catalogRules ?? {};
  fact(/^sha256:[a-f0-9]{64}$/.test(beforeEdit?.revision ?? '')
    && /^sha256:[a-f0-9]{64}$/.test(afterEdit?.revision ?? '')
    && beforeEdit.revision !== afterEdit.revision
    && isDeepStrictEqual(beforeEdit.contextStrategy, { type: 'auto' })
    && isDeepStrictEqual(afterEdit.contextStrategy, { type: 'sliding_window', max_messages: 7 }),
  'resume_catalog_rule_change_unobserved');
  const originalRules = {
    agentId: 'orchestrator-agent',
    revision: beforeEdit.revision,
    contextStrategy: beforeEdit.contextStrategy,
  };
  fact(isDeepStrictEqual(sourceRules, { ...originalRules, runId }), 'resume_source_rule_unobserved');
  fact(isDeepStrictEqual(continuationRules, { ...originalRules, runId: resumed.runId }), 'resume_originating_rule_changed');
  fact(isDeepStrictEqual(JSON.parse(source.raw.owner), source.snapshot)
    && isDeepStrictEqual(JSON.parse(source.raw.child), source.childSnapshot), 'resume_source_bytes_changed');
  const originals = ownerHistory(source.snapshot, runId, 'agui.error');
  ownerHistory(source.childSnapshot, childRunId, 'agui.done');
  const beforeSteps = [['router', 1, 'started'], ['router', 1, 'finished'], ['selected-agent', 2, 'started'], ['selected-agent', 2, 'finished']];
  const originalAnswer = originals.filter(row => row.eventName === 'agui.message.delta').map(row => row.data?.delta?.text).join('');
  fact(isDeepStrictEqual(steps(originals, runId), beforeSteps) && originals.at(-1).data.code === 'budget_admission_failed'
    && !originalAnswer.includes(answer),
  'resume_original_delivery_already_started');
  const completedChild = originals.filter(row => row.eventName === 'agui.subagent.finished');
  fact(completedChild.length === 1 && completedChild[0].data.lifecycle.child_run_id === childRunId
    && completedChild[0].data.lifecycle.parent_run_id === runId && completedChild[0].data.lifecycle.terminal_outcome === 'completed',
  'resume_original_child_unsettled');
  const sourceUsage = usageObservations(originals);
  const usage = sourceUsage.at(-1);
  fact(limit === 144391 && source.terminalOrder === 3 && Array.isArray(providerReceipts) && providerReceipts.length === 3
    && new Set(providerReceipts.map(row => row.requestId)).size === 3
    && isDeepStrictEqual(providerReceipts.map(row => row.usage?.total_tokens), [3, 4, 144384])
    && usage?.run_id === runId && usage.inclusive?.total_tokens === limit,
  'resume_controlled_checkpoint_stop_unobserved');
  const retainedSource = ownerHistory(JSON.parse(retainedSourceHistory), runId, 'agui.error');
  fact(isDeepStrictEqual(usageObservations(retainedSource), sourceUsage), 'resume_source_usage_changed');
  fact(modelRequests === 3, 'resume_unexpected_model_request');
  fact(isDeepStrictEqual(providerErrors, []), 'resume_provider_observer_failed');

  const checkpointList = JSON.parse(before.checkpoints);
  const checkpoints = checkpointList.checkpoints?.filter(row => row.node_id === 'selected-agent' && row.iteration === 2);
  const checkpoint = checkpoints?.[0];
  const protection = checkpoint?.protection;
  fact(checkpointList.run_id === runId && checkpoints?.length === 1 && checkpoint.id === checkpointId
    && checkpoint.run_id === runId && checkpoint.node_id === 'selected-agent' && checkpoint.iteration === 2
    && checkpoint.state?._route === 'general-purpose'
    && isDeepStrictEqual(checkpoint.state._graph_trace, ['router', 'selected-agent'])
    && checkpoint.state['_agent_thread_id_selected-agent'] === completedChild[0].data.lifecycle.child_thread_id
    && checkpoint.state['_agent_output_selected-agent'] === answer && checkpoint.state._delivered_answer === undefined
    && Array.isArray(checkpoint.messages) && checkpoint.messages.length > 0 && protection?.completeness === 'complete'
    && digest.test(protection.authorization_sha256 ?? '') && hash(protection.raw_state_json) === protection.raw_state_sha256
    && hash(protection.raw_history_json) === protection.raw_history_sha256
    && isDeepStrictEqual(JSON.parse(protection.raw_state_json), checkpoint.state)
    && isDeepStrictEqual(JSON.parse(protection.raw_history_json), checkpoint.messages), 'resume_protected_cut_changed');
  fact(isDeepStrictEqual(JSON.parse(reopened.checkpoints), checkpointList), 'resume_checkpoint_changed_during_restart');
  const sourceOutcomes = JSON.parse(before.outcomes);
  fact(sourceOutcomes.run_id === childRunId && sourceOutcomes.receipts?.length === 1
    && sourceOutcomes.receipts[0].call_id === callId && sourceOutcomes.receipts[0].tool === toolName
    && sourceOutcomes.receipts[0].outcome === 'succeeded' && isDeepStrictEqual(sourceOutcomes.receipts[0].completeness, { status: 'complete' })
    && sourceOutcomes.receipts[0].legacy_uncertain === false
    && isDeepStrictEqual(JSON.parse(reopened.outcomes), sourceOutcomes)
    && isDeepStrictEqual(JSON.parse(after.outcomes), sourceOutcomes), 'resume_canonical_effect_changed');
  const finalCheckpoint = JSON.parse(after.checkpoints);
  fact(finalCheckpoint.run_id === runId && isDeepStrictEqual(finalCheckpoint.checkpoints?.filter(row => row.id === checkpointId), checkpoints),
    'resume_original_cut_changed');
  const effect = beforePeer?.effects?.[0];
  fact(beforePeer?.sealed === true && beforePeer.runId === runId && beforePeer.effects.length === 1
    && effect.issuingRunId === childRunId && effect.nativeCallId === hash(`${childRunId}\0${callId}`)
    && effect.nodeId === 'selected-agent' && effect.iteration === 2 && effect.request?.method === 'tools/call'
    && effect.response?.id === effect.request.id && effect.response?.result?.isError === false
    && isDeepStrictEqual(beforePeer, afterPeer), 'resume_peer_effect_repeated');
  const resumedOutcomes = JSON.parse(resumed.outcomes);
  fact(resumedOutcomes.run_id === resumed.runId && isDeepStrictEqual(resumedOutcomes.receipts, []), 'resume_new_tool_receipt');

  const admission = JSON.parse(resumed.admission);
  fact(admission.run_id === resumed.runId && admission.resumed_from_run_id === runId && admission.checkpoint_id === checkpointId
    && admission.checkpoint_node_id === 'selected-agent' && admission.checkpoint_iteration === 2
    && admission.restored_messages === checkpoint.messages.length, 'resume_continuation_admission_changed');
  const later = ownerHistory(JSON.parse(resumed.history), resumed.runId, 'agui.done');
  const answerDeltas = later.filter(row => row.eventName === 'agui.message.delta').map(row => row.data?.delta?.text);
  fact(isDeepStrictEqual(steps(later, resumed.runId), [['deliver-answer', 3, 'started'], ['deliver-answer', 3, 'finished']])
    && !later.some(row => row.eventName.startsWith('agui.subagent.') || row.data?.tool != null)
    && answerDeltas.every(value => typeof value === 'string') && answerDeltas.join('') === `[general-purpose]\n\n${answer}`,
  'resume_pending_node_unobserved');
  return { sourceRunId: runId, continuationRunId: resumed.runId, childRunId, checkpointId,
    predecessorExit: restart.predecessorExit, predecessorLogSha256: restart.predecessorLogSha256,
    checkpointSha256: protection.raw_state_sha256, retainedCallSha256: effect.nativeCallId,
    sourceRules, continuationRules, catalogRules };
}

function challenge(capture) {
  const repeated = structuredClone(capture);
  repeated.afterPeer.effects.push(structuredClone(repeated.afterPeer.effects[0]));
  const skipped = structuredClone(capture);
  const history = JSON.parse(skipped.resumed.history);
  history.events = history.events.filter(row => row.data?.graph?.node_id !== 'deliver-answer');
  skipped.resumed.history = JSON.stringify(history);
  const newerRule = structuredClone(capture);
  newerRule.continuationRules.contextStrategy = newerRule.catalogRules.afterEdit.contextStrategy;
  const falsifiers = [[repeated, 'resume_peer_effect_repeated'], [skipped, 'resume_pending_node_unobserved'],
    [newerRule, 'resume_originating_rule_changed']];
  return falsifiers.map(([variant, expected]) => {
    try { checkOwnedGraphResume(variant); } catch (error) {
      fact(error.code === expected, 'resume_control_rejected_for_wrong_reason');
      return expected;
    }
    throw new Error(`${scenarioId} control accepted ${expected}`);
  });
}

async function checkVenues(venues, fixture, control) {
  fact(isDeepStrictEqual(venues.map(row => row.venue), ['macos', 'linux']), 'resume_venues_changed');
  const { attemptId, candidateSourceSha256 } = fixture;
  const checked = [];
  for (const venue of venues) {
    const directory = graphObserverScope({ venue: venue.venue, attemptId, runId: venue.runId });
    const bytes = await readGraphRecord(join(directory, 'graph-resume.json'), AbortSignal.timeout(3_000));
    fact(bytes && hash(bytes) === venue.resumeSha256, 'resume_witness_bytes_changed');
    const evidence = JSON.parse(bytes.toString('utf8'));
    fact(evidence.schema === 'uar.b4.graph-resume/v1' && evidence.venue === venue.venue && evidence.attemptId === attemptId
      && evidence.candidateSourceSha256 === candidateSourceSha256 && evidence.capture.source.runId === venue.runId
      && evidence.capture.beforePeer.venue === venue.venue && evidence.capture.beforePeer.attemptId === attemptId,
    'resume_witness_scope_changed');
    checked.push({ ...venue, ...checkOwnedGraphResume(evidence.capture), ...(control && { rejections: challenge(evidence.capture) }) });
  }
  fact(new Set(checked.flatMap(row => [row.sourceRunId, row.continuationRunId, row.childRunId])).size === 6, 'resume_venue_run_reuse');
  return checked;
}

export async function collectGraphResumeCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId });
  return { venues: await checkVenues(venues, fixture, false) };
}

export async function challengeGraphResumePredecessor({ inputs, fixture }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId });
  return { caseAttemptId: record.cucumberAttemptId, venues: await checkVenues(record.evidence.venues, fixture, true) };
}
