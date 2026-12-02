import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual } from 'node:util';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startProviderPeer } from './deferred-mcp-peers.mjs';
import { installContextAgent } from './runtime-harness-parent-b4-context-native.mjs';
import { checkContextTerminalReceipt, contextTerminalRecipe } from './runtime-harness-parent-b4-context-terminal.mjs';
import { checkArtifact, ownedProviderConfig } from './runtime-harness-parent-b4-graph-native-case.mjs';
import { matchesApprovalDisplay } from './runtime-harness-parent-b4-graph-replay.mjs';

const destination = { provider: 'openai', model: 'gpt-4o-mini', contextWindow: 128_000 };
const tool = 'terminal_exec';
const input = 'Run the one owned terminal fixture and report its result.';
const reply = 'The owned terminal fixture finished.';
const toolPolicy = 'permit (principal == Agent::"default-agent", action == Action::"execute_tool", resource == Tool::"terminal_exec");';
const digest = value => createHash('sha256').update(value).digest('hex');
const identifier = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const toolName = ({ function: fn }) => fn?.name;

function createActions(parentSignal) {
  let remaining = 4;
  return async work => {
    assert.ok(remaining-- > 0, 'Terminal evidence exceeded its four planned actions');
    const end = process.hrtime.bigint() + 450_000_000_000n;
    const signal = AbortSignal.any([parentSignal, AbortSignal.timeout(450_000)]);
    const result = await work(signal);
    signal.throwIfAborted();
    assert.ok(process.hrtime.bigint() < end, 'An owned terminal action exceeded its window');
    return result;
  };
}

async function readJson(response) {
  if (response.status !== 200 || !response.headers.get('content-type')?.startsWith('application/json') || !response.body) {
    await response.body?.cancel();
    assert.fail('The terminal fixture owner did not return the expected JSON');
  }
  const chunks = [];
  let size = 0;
  for await (const chunk of response.body) {
    size += chunk.byteLength;
    assert.ok(size <= 1024 * 1024, 'The terminal owner read exceeded its bound');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

function ownerRequest({ runtime, workspaceId, sessionId, signal }) {
  return (path, body) => fetch(new URL(path, runtime.base), {
    method: body === undefined ? 'GET' : 'POST', redirect: 'error', credentials: 'omit', cache: 'no-store', signal,
    headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId, 'X-UAR-Session-ID': sessionId,
      ...(body !== undefined && { 'Content-Type': 'application/json' }) },
    ...(body !== undefined && { body: JSON.stringify(body) }),
  }).then(readJson);
}

async function observeTerminalRun({ request, runId, sessionId, agent, callId, args, signal }) {
  const path = `/api/uar/runs/${runId}`;
  let approval;
  for (;;) {
    const [run, timeline] = await Promise.all([request(path), request(`${path}/events?after=0`)]);
    assert.deepEqual([run.run_id, run.conversation_id, run.agent_id, run.agent_revision, timeline.runId],
      [runId, sessionId, agent.agentId, agent.agentRevision, runId], 'The terminal owner read changed run or agent identity');
    assert.equal(timeline.gapReason, null, 'The terminal run lost its retained events');
    if (run.status === 'pending' || run.status === 'running') {
      const view = await request(`${path}/tool-approval/pending`);
      assert.ok(view.version === 1 && view.runId === runId, 'The terminal approval lookup changed owner run');
      if (view.pending) {
        const pending = view.pending;
        assert.ok(pending.version === 1 && pending.rootRunId === runId && pending.toolCallId === callId && pending.name === tool
          && identifier.test(pending.approvalId ?? '') && pending.challengeId === pending.approvalId
          && identifier.test(pending.issuerId ?? '') && identifier.test(pending.admissionId ?? '')
          && matchesApprovalDisplay(pending, displayed => isDeepStrictEqual(displayed, args)),
        'The owned terminal approval did not match the fixed invocation');
        // The standalone approval display can omit arguments. The retained
        // complete tool call precedes approval and supplies the exact payload.
        const calls = timeline.events.filter(row => row.eventName === 'agui.tool_call.complete');
        if (!calls.length) {
          await delay(100, undefined, { signal });
          continue;
        }
        assert.equal(calls.length, 1, 'The isolated owner proposed another tool call before approval');
        const [{ data, eventId }] = calls;
        assert.deepEqual([data.request_id, data.id, data.name, JSON.parse(data.arguments_json)], [runId, callId, tool, args],
          'The retained terminal call differed from the approved fixture payload');
        if (approval) assert.equal(pending.approvalId, approval.approvalId, 'The terminal fixture was offered another approval');
        else {
          const decision = await request(`${path}/tool-approval`, { approval_id: pending.approvalId, approved: true });
          assert.ok(decision.resolved === true && decision.decision === 'allow', 'The exact terminal approval did not resolve');
          approval = { runId, callId, approvalId: pending.approvalId, callEventId: eventId,
            payloadSha256: digest(data.arguments_json), decisionSha256: digest(JSON.stringify(decision)) };
        }
      }
      await delay(100, undefined, { signal });
      continue;
    }
    const events = timeline.events.filter(row => ['agui.tool_call.complete', 'agui.tool_result', 'agui.error', 'agui.done', 'agui.cancelled'].includes(row.eventName));
    const [call, display, terminal, close] = events;
    if (!terminal) {
      await delay(100, undefined, { signal });
      continue;
    }
    assert.ok(timeline.after === 0 && timeline.firstAvailableEventId === 1 && events.length <= 4
      && events.every(({ data, eventId }, index) => data.request_id === runId && Number.isSafeInteger(eventId)
        && eventId > (events[index - 1]?.eventId ?? 0)), 'The terminal evidence was incomplete or reordered');
    assert.deepEqual([call.eventName, call.data.id, call.data.name, JSON.parse(call.data.arguments_json), display.eventName],
      ['agui.tool_call.complete', callId, tool, args, 'agui.tool_result'], 'The owner dispatched a different terminal action');
    assert.equal(terminal.eventName, `agui.${run.status}`, 'The owner terminal event disagrees with its run');
    assert.ok(!close || (run.status === 'error' && close.eventName === 'agui.done' && close.data.usage === undefined),
      'The terminal action produced a conflicting closure');
    assert.ok(approval?.callEventId === call.eventId && approval.payloadSha256 === digest(call.data.arguments_json),
      'The terminal run finished without the exact owned fixture approval');
    return { approval, display: display.data, terminal: { runId, kind: run.status, code: terminal.data.code ?? null },
      eventsSha256: digest(JSON.stringify(timeline)) };
  }
}

export async function captureOwnedContextTerminal({ selection, candidatePath, identityPath, workspaceId, surrealArtifact, graphDocker, signal }) {
  const { scenarioId } = selection;
  const { command } = contextTerminalRecipe(scenarioId);
  const runAction = createActions(signal);
  const holder = {};
  const sessionId = randomUUID();
  const callId = `call-${randomUUID()}`;
  const arrivals = [];
  const completed = [];
  let args;
  const peer = await startProviderPeer((body, { rawBody }) => {
    assert.equal(body.model, destination.model, 'The terminal provider observed a different model');
    const wireSha256 = digest(rawBody);
    if (arrivals.length === 0) {
      assert.ok(args && body.messages.some(row => row.role === 'user' && row.content === input)
        && body.tools?.map(toolName).includes(tool) && body.messages.every(row => row.role !== 'tool'),
      'The terminal provider did not observe the intended first turn');
      arrivals.push({ wireSha256 });
      return { calls: [{ id: callId, name: tool, args }], receiptId: wireSha256 };
    }
    const rows = body.messages.filter(row => row.role === 'tool');
    assert.equal(arrivals.length, 1, 'The terminal turn reached the provider again');
    assert.equal(rows.length, 1, 'The provider did not receive the owned terminal result');
    const [{ tool_call_id: observedCall, content }] = rows;
    arrivals.push({ wireSha256, callId: observedCall, content });
    return { text: reply, receiptId: wireSha256 };
  }, { modelId: destination.model, onResponseWritten: ({ receiptId }) => completed.push(receiptId) });
  let observed;
  let failure;
  try {
    const { runtime, agent } = await runAction(async currentSignal => {
      await Promise.all([
        checkArtifact(candidatePath, selection.candidateArtifactSha256, currentSignal),
        checkArtifact(identityPath, selection.identityArtifactSha256, currentSignal),
        ...(surrealArtifact ? [checkArtifact(surrealArtifact.path, surrealArtifact.sha256, currentSignal)] : []),
      ]);
      const config = ownedProviderConfig(peer.baseUrl, destination);
      config.llm.max_retries = 0;
      const runtime = await startDedicatedRuntime({}, holder, { backend: 'surreal', label: `b4-context-terminal-${selection.venue}`,
        uarBinary: candidatePath, identityProxyBinary: identityPath, captureTerminalReceipt: true, attestSurrealDurability: true,
        nativeSurrealBinary: surrealArtifact?.path, graphDocker, toolPolicy, signal: currentSignal,
        config: { ...config, harness: { mode: 'typed' }, native_tools: {
          terminal_exec_enabled: true, terminal_shell: '/bin/sh', terminal_timeout_secs: 15, terminal_use_sandbox: false,
        } },
      });
      args = { command, working_dir: runtime.root, timeout_secs: 15 };
      const agent = await installContextAgent(runtime, workspaceId, destination.model, currentSignal, { terminal: true });
      const request = ownerRequest({ runtime, workspaceId, sessionId, signal: currentSignal });
      const inventory = await request('/api/uar/providers/enabled');
      assert.deepEqual([inventory.default_id, inventory.providers.map(row => [row.id, row.base_url, row.models.map(model => model.id)])],
        [destination.provider, [[destination.provider, peer.baseUrl, [destination.model]]]], 'The terminal tool was exposed to a different provider');
      return { runtime, agent };
    });
    const { runId, readback } = await runAction(async currentSignal => {
      const request = ownerRequest({ runtime, workspaceId, sessionId, signal: currentSignal });
      const admission = await request('/api/uar/runs', { agent_id: agent.agentId, session_id: sessionId, input });
      const { run_id: runId } = admission;
      assert.ok(identifier.test(runId ?? '') && admission.stream_url === `/api/uar/runs/${runId}/stream`, 'The terminal run was not admitted');
      return { runId, readback: await observeTerminalRun({ request, runId, sessionId, agent, callId, args, signal: currentSignal }) };
    });
    const { ownerId, principalKey, durable, runtimeConfigSha256 } = await runAction(async currentSignal => {
      const request = ownerRequest({ runtime, workspaceId, sessionId, signal: currentSignal });
      const session = await request(`/api/uar/sessions/${sessionId}`);
      assert.equal(session.id, sessionId, 'The terminal store owner came from another session');
      const ownerId = runtime.ownerSubject;
      const principalKey = session.owner_id;
      const durable = await runtime.readTerminalReceipt({ ownerId, principalKey, runId, callId, signal: currentSignal });
      const runtimeConfigSha256 = digest(await readFile(runtime.configPath, { signal: currentSignal }));
      return { ownerId, principalKey, durable, runtimeConfigSha256 };
    });
    observed = await runAction(async () => {
      const followup = arrivals[1] ?? null;
      const capture = { scenarioId, runId, callId, ownerId, principalKey, durable, followup, ...readback, runtimeConfigSha256, agent, sessionId };
      checkContextTerminalReceipt(capture);
      return capture;
    });
  } catch (error) {
    failure = error;
  }
  const cleanupErrors = [];
  try { cleanupErrors.push(...(await holder.handle?.stop() ?? [])); } catch (error) { cleanupErrors.push(error.message); }
  try { await peer.close(); } catch (error) { cleanupErrors.push(error.message); }
  if (cleanupErrors.length) {
    throw new AggregateError([...(failure ? [failure] : []), ...cleanupErrors.map(message => new Error(message))],
      'The terminal fixture or its cleanup did not settle');
  }
  if (failure) throw failure;
  assert.deepEqual(peer.errors, [], 'The owned terminal peer observed an unassigned request');
  assert.equal(arrivals.length, observed.followup ? 2 : 1, 'An unassigned terminal provider arrival escaped observation');
  assert.deepEqual(completed, arrivals.map(row => row.wireSha256), 'The controlled terminal peer did not settle its responses');
  return { ...observed, joined: true, providerFirstWireSha256: arrivals[0].wireSha256,
    ...(surrealArtifact && { databaseArtifactSha256: surrealArtifact.sha256 }) };
}
