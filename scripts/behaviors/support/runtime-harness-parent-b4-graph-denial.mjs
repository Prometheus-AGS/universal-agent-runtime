import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { graphObserverScope, readGraphRecord } from './runtime-harness-parent-b4-graph-journals.mjs';
import { collectNativeGraphVenues, readGraphCasePredecessor } from './runtime-harness-parent-b4-graph-replay.mjs';

const scenarioId = 'GRAPH-03';
const arms = ['linear-owner', 'graph-owner', 'graph-policy'];
const digest = /^[a-f0-9]{64}$/;
const id = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const hash = value => createHash('sha256').update(value).digest('hex');

export function graphDenialPolicySource(arm, toolName) {
  return `permit (principal == Agent::"orchestrator-agent", action == Action::"execute_tool", resource == Tool::"spawn_agent");
    ${arm === 'graph-policy' ? 'forbid' : 'permit'} (principal == Agent::"general-purpose", action == Action::"execute_tool",
      resource == Tool::${JSON.stringify(toolName)});`;
}

function fact(condition, code) {
  if (!condition) throw Object.assign(new Error(`${scenarioId} ${code}`), { code });
}

function checkDenial(capture) {
  const { arm, runId, decisions, proposals, effects, observations } = capture;
  const graph = arm !== 'linear-owner';
  const policy = arm === 'graph-policy';
  fact(arms.includes(arm) && id.test(runId ?? '') && digest.test(capture.admissionSha256 ?? '')
    && digest.test(capture.policySha256 ?? ''), 'denial_scope_changed');
  fact(Array.isArray(proposals) && proposals.length === 2 && proposals[0].id !== proposals[1].id
    && proposals.every(call => id.test(call.id) && call.name === 'b4replay__replay_lookup'
      && /^denial-[a-f0-9-]{36}$/.test(call.args?.marker ?? '') && isDeepStrictEqual(call.args, proposals[0].args)),
  'denial_proposal_missing');
  const { name: toolName } = proposals[0];
  fact(capture.policySha256 === hash(graphDenialPolicySource(arm, toolName))
    && isDeepStrictEqual(capture.denialReasons, [policy ? 'governance_policy' : 'owner', 'deny_final']), 'denial_authority_changed');
  const history = JSON.parse(observations.history);
  const approvals = JSON.parse(observations.approvals);
  const admissions = JSON.parse(observations.admissions);
  fact([history, approvals, admissions].every(row => row.version === 1 && row.runId === runId)
    && approvals.durable === true && Array.isArray(approvals.records) && Array.isArray(admissions.records)
    && history.after === 0 && history.gapReason === null && history.firstAvailableEventId === 1
    && Array.isArray(history.events) && history.events.every((row, index) => row.eventId > (history.events[index - 1]?.eventId ?? 0)),
  'denial_owner_scope_changed');
  const terminals = history.events.filter(row => ['agui.done', 'agui.error', 'agui.cancelled'].includes(row.eventName));
  fact(terminals.length === 1 && terminals[0].eventName === 'agui.done' && terminals[0].data?.request_id === runId
    && terminals[0] === history.events.at(-1) && terminals[0].eventId === history.cursor, 'denial_terminal_changed');

  const started = history.events.filter(row => row.eventName === 'agui.subagent.started');
  const finished = history.events.filter(row => row.eventName === 'agui.subagent.finished');
  const child = started[0]?.data?.lifecycle;
  if (graph) {
    fact(started.length === 1 && finished.length === 1 && id.test(child?.child_run_id ?? '')
      && id.test(child.child_thread_id) && child.parent_run_id === runId && child.graph?.run_id === runId
      && child.graph.node_id === 'selected-agent' && child.graph.iteration === 2
      && finished[0].data.lifecycle?.child_run_id === child.child_run_id && finished[0].data.lifecycle.terminal_outcome === 'completed',
    'denial_child_scope_changed');
  } else {
    fact(started.length === 0 && finished.length === 0, 'denial_unexpected_child');
  }
  fact(!history.events.some(row => row.eventName === 'agui.subagent.error'), 'denial_unexpected_child');
  const issuer = graph ? child.child_run_id : runId;
  const settled = proposals.map(({ id: callId, args }) => {
    if (graph) {
      const callHash = hash(`${issuer}\0${callId}`);
      const steps = history.events.filter(row => row.eventName === 'agui.runtime.step' && row.data.tool?.call_id === callHash);
      fact(steps.every(({ data }) => data.request_id === runId && isDeepStrictEqual(data.graph, child.graph)
        && data.tool.run_id === issuer && data.tool.child_thread_id === child.child_thread_id
        && (data.status === 'tool_denied' || data.tool.name === toolName)), 'denial_graph_identity_changed');
      const required = steps.filter(row => row.data.status === 'tool_requested');
      const failed = steps.filter(row => row.data.status === 'tool_unsuccessful');
      fact(required.length === 1 && failed.length === 1 && required[0].eventId > started[0].eventId
        && required[0].eventId < failed[0].eventId && failed[0].eventId < finished[0].eventId
        && steps.every(row => ['tool_requested', 'tool_denied', 'tool_unsuccessful'].includes(row.data.status)),
      'denial_graph_outcome_changed');
      return { requested: required[0].eventId, failed: failed[0].eventId,
        policyDenied: steps.some(row => row.data.status === 'tool_denied') };
    }
    const matches = history.events.filter(row => row.data?.request_id === runId && row.data.id === callId && row.data.name === toolName);
    const requested = matches.filter(row => row.eventName === 'agui.tool_call.complete');
    const failed = matches.filter(row => row.eventName === 'agui.tool_result');
    fact(requested.length === 1 && isDeepStrictEqual(JSON.parse(requested[0].data.arguments_json), args)
      && failed.length === 1 && failed[0].data.success === false && requested[0].eventId < failed[0].eventId,
    'denial_linear_outcome_changed');
    return { requested: requested[0].eventId, failed: failed[0].eventId };
  });
  fact(settled[0].failed < settled[1].requested && (!policy || settled[0].policyDenied), 'denial_follow_on_unobserved');

  fact(Array.isArray(decisions) && isDeepStrictEqual(decisions.map(({ name }) => name),
    [...(graph ? ['spawn_agent'] : []), ...(policy ? [] : [toolName])]), 'denial_approval_renewed');
  const denied = decisions.find(row => row.name === toolName);
  const approvalRows = approvals.records.filter(row => row.toolName === toolName);
  if (policy) {
    fact(approvalRows.length === 0, 'denial_policy_requested_approval');
  } else {
    const [record] = approvalRows;
    fact(approvalRows.length === 1 && denied?.rootRunId === runId && denied.toolCallId === proposals[0].id
      && denied.approved === false && digest.test(denied.pendingSha256) && digest.test(denied.decisionSha256)
      && record.rootRunId === runId && record.state === 'denied' && record.decision?.approved === false
      && record.challengeId === denied.approvalId && record.admissionId === denied.admissionId
      && record.toolCallId === denied.toolCallId && record.resolvable === false,
    'denial_durable_decision_changed');
    const events = history.events.filter(row => row.eventName === 'agui.tool_call.approval_required' && row.data.name === toolName);
    fact(events.length === 1 && events[0].data.id === denied.toolCallId && events[0].data.approval_id === denied.approvalId
      && events[0].data.admission_id === denied.admissionId && settled[0].requested < events[0].eventId
      && events[0].eventId < settled[0].failed, 'denial_pending_proposal_changed');
  }

  const toolRows = admissions.records.filter(row => row.tool_name === toolName);
  const deniedRows = toolRows.filter(row => row.state === 'denied');
  fact(deniedRows.length === 1 && (policy || deniedRows[0].admission_id === denied.admissionId)
    && toolRows.every(row => row.root_run_id === runId && row.run_id === issuer
      && row.admission_id === deniedRows[0].admission_id && row.invocation_id === deniedRows[0].invocation_id
      && ['awaiting_approval', 'denied'].includes(row.state)), 'denial_host_dispatch_changed');
  if (graph) {
    fact(observations.resume === null, 'denial_resume_scope_changed');
  } else {
    const { resume } = observations;
    const record = approvalRows[0];
    fact(resume?.checkpointId === record.continuation?.checkpointId && id.test(resume.checkpointId), 'denial_resume_not_exercised');
    const checkpointList = JSON.parse(resume.checkpoints);
    const checkpoint = checkpointList.checkpoints?.find(row => row.id === resume.checkpointId);
    const marker = checkpoint?.state?._pending_approval;
    const refusal = JSON.parse(resume.rejection);
    fact(checkpointList.run_id === runId && checkpointList.execution_restorable === true
      && checkpoint?.run_id === runId && checkpoint.node_id === 'pending_tool_approval'
      && marker?.challenge_id === record.challengeId && marker.binding_digest === record.continuation.bindingDigest
      && marker.call_index === record.continuation.callIndex && marker.call?.id === record.toolCallId
      && resume.status === 409 && refusal.code === 'checkpoint_resume_invalid' && !Object.hasOwn(refusal, 'run_id')
      && isDeepStrictEqual(JSON.parse(resume.afterHistory), history)
      && isDeepStrictEqual(JSON.parse(resume.afterApprovals), approvals)
      && isDeepStrictEqual(JSON.parse(resume.afterAdmissions), admissions), 'denial_resume_dispatch_changed');
  }
  fact(effects?.runId === runId && effects.sealed === true && Array.isArray(effects.effects) && effects.effects.length === 0,
    'denial_peer_effect_observed');
  return { arm, runId, proposalCount: proposals.length, effectCount: effects.effects.length, terminalEventId: history.cursor };
}

function challenge(capture) {
  const missing = structuredClone(capture);
  missing.proposals.shift();
  const claimed = structuredClone(capture);
  const admissions = JSON.parse(claimed.observations.admissions);
  admissions.records.find(row => row.tool_name === capture.proposals[0].name && row.state === 'denied').state = 'claim_intent';
  claimed.observations.admissions = JSON.stringify(admissions);
  const dispatched = structuredClone(capture);
  dispatched.effects.effects.push({ effectId: 'copied-falsifier-effect' });
  const mutations = [[missing, 'denial_proposal_missing'], [claimed, 'denial_host_dispatch_changed'],
    [dispatched, 'denial_peer_effect_observed']];
  if (capture.arm === 'linear-owner') {
    const resumed = structuredClone(capture);
    resumed.observations.resume.rejection = JSON.stringify({ code: 'checkpoint_resume_invalid', run_id: 'copied-hidden-continuation' });
    mutations.push([resumed, 'denial_resume_dispatch_changed']);
  }
  return mutations.map(([variant, expected]) => {
    try { checkDenial(variant); } catch (error) {
      fact(error.code === expected, 'denial_control_rejected_for_wrong_reason');
      return expected;
    }
    fact(false, 'denial_control_was_accepted');
  });
}

async function checkVenues(venues, fixture, control) {
  fact(isDeepStrictEqual(venues.map(row => row.venue), ['macos', 'linux']), 'denial_venue_scope_changed');
  const observedRunIds = new Set();
  const checked = [];
  for (const venue of venues) {
    fact(isDeepStrictEqual(venue.arms?.map(row => row.arm), arms), 'denial_arms_changed');
    const settled = [];
    for (const arm of venue.arms) {
      fact(!observedRunIds.has(arm.runId), 'denial_run_reused');
      observedRunIds.add(arm.runId);
      const { attemptId, candidateSourceSha256 } = fixture;
      const directory = graphObserverScope({ venue: venue.venue, attemptId, runId: arm.runId });
      const bytes = await readGraphRecord(join(directory, 'graph-denial.json'), AbortSignal.timeout(3_000));
      fact(bytes && hash(bytes) === arm.denialSha256, 'denial_witness_bytes_changed');
      const evidence = JSON.parse(bytes.toString('utf8'));
      fact(evidence.schema === 'uar.b4.graph-denial/v1' && evidence.venue === venue.venue && evidence.attemptId === attemptId
        && evidence.candidateSourceSha256 === candidateSourceSha256 && evidence.capture?.runId === arm.runId
        && evidence.capture.arm === arm.arm && evidence.capture.effects?.venue === venue.venue
        && evidence.capture.effects.attemptId === attemptId, 'denial_witness_scope_changed');
      const summary = checkDenial(evidence.capture);
      settled.push({ ...arm, ...summary, ...(control && { rejections: challenge(evidence.capture) }) });
    }
    checked.push({ ...venue, arms: settled });
  }
  return checked;
}

export async function collectGraphDenialCase({ inputs, fixture, commands }) {
  const venues = await collectNativeGraphVenues({ inputs, fixture, commands, scenarioId });
  return { venues: await checkVenues(venues, fixture, false) };
}

export async function challengeGraphDenialPredecessor({ fixture, inputs }) {
  const record = readGraphCasePredecessor({ fixture, inputs, scenarioId });
  return { caseAttemptId: record.cucumberAttemptId, venues: await checkVenues(record.evidence.venues, fixture, true) };
}
