import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { ownerEvents } from './runtime-harness-parent-b4-stream-observer.mjs';

const sha = value => createHash('sha256').update(value).digest('hex');

export async function request(world, path, body, accept = 'application/json', signal = AbortSignal.timeout(75_000)) {
  return fetch(new URL(path, world.runtime.base), {
    method: body === undefined ? 'GET' : 'POST',
    redirect: 'error', credentials: 'omit', signal: AbortSignal.any([world.work, signal]),
    headers: { Accept: accept, 'Content-Type': 'application/json', 'x-uar-workspace-id': world.workspace },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

export async function json(world, path, body, expected = 200, signal) {
  const response = await request(world, path, body, 'application/json', signal);
  const value = await response.json();
  assert.equal(response.status, expected, `${path} returned ${response.status} (${value.code ?? 'no error code'})`);
  return value;
}

export function assertCompletedRun(run, admittedRunId) {
  assert.match(admittedRunId, /^[A-Za-z0-9_.-]+$/);
  assert.deepEqual([run.status, run.id, run.source, run.liveSource, run.terminal, run.liveTerminal, run.gap],
    ['done', admittedRunId, admittedRunId, admittedRunId, 'agui.done', 'agui.done', null]);
  assert.match(run.expectedAnswerSha256, /^[0-9a-f]{64}$/);
  assert.deepEqual([run.answerSha256, run.streamAnswerSha256], [run.expectedAnswerSha256, run.expectedAnswerSha256]);
}

export async function observeRun(world, result, expectedStatus, expectedAnswer, observeEvent) {
  assert.equal(result.status, 200);
  const id = result.body.run_id;
  assert.match(id, /^[A-Za-z0-9_.-]+$/);
  const path = `/api/uar/runs/${id}`;
  assert.equal(result.body.stream_url, `${path}/stream`);
  const stream = await request(world, `${path}/stream`, undefined, 'text/event-stream');
  let wireAnswer = '';
  let liveTerminal;
  for await (const event of ownerEvents(stream)) {
    assert.equal(liveTerminal, undefined, 'The live run emitted events after its terminal result');
    observeEvent?.(event);
    if (event.eventName === 'agui.message.delta') {
      assert.equal(event.data.request_id, id);
      wireAnswer += event.data.delta.text;
    }
    if (['agui.done', 'agui.error'].includes(event.eventName)) liveTerminal = event;
  }
  const retention = AbortSignal.timeout(10_000);
  let events;
  let run;
  do {
    events = await json(world, `${path}/events?after=0`, undefined, 200, retention);
    run = await json(world, path, undefined, 200, retention);
    if (run.status === expectedStatus && events.events.at(-1)?.eventName === 'agui.done') break;
    await delay(100, undefined, { signal: retention });
  } while (!retention.aborted);
  const terminal = events.events.at(-1);
  assert.equal(terminal?.data?.request_id, id);
  const deltas = events.events.filter(event => event.eventName === 'agui.message.delta');
  assert.ok(deltas.every(event => event.data.request_id === id));
  const text = deltas.map(event => event.data.delta.text).join('');
  if (expectedStatus === 'error') {
    const errors = events.events.filter(event => event.eventName === 'agui.error');
    assert.match(liveTerminal?.data.code, /^[a-z0-9_]+$/i);
    assert.deepEqual(errors.map(event => [event.data.request_id, event.data.code]), [[id, liveTerminal.data.code]]);
    assert.equal(wireAnswer, '');
    assert.equal(text, '');
  }
  return { id: run.run_id, agentId: run.agent_id, status: run.status, source: events.runId,
    terminal: terminal?.eventName, gap: events.gapReason, liveTerminal: liveTerminal?.eventName, liveSource: liveTerminal?.data.request_id,
    answerSha256: sha(text), streamAnswerSha256: sha(wireAnswer), expectedAnswerSha256: sha(expectedAnswer),
    ...(expectedStatus === 'error' && { errorCode: liveTerminal.data.code }) };
}

export async function routedRun(world, model, sessionId = randomUUID(), input = `routing-cooldown-${randomUUID()}`) {
  world.input = input;
  const response = await request(world, '/api/uar/runs', { agent_id: world.agentId, session_id: sessionId,
    input: world.input, ...(model !== undefined && { model }) });
  return { status: response.status, body: await response.json(), sessionId };
}

export async function registerPreferredAgent(world, purpose, budgets = null, instructions = [], { id, configure, fallbacks = ['B'] } = {}) {
  const agent = await json(world, '/api/agents/default-agent');
  world.agentId = id ?? `routing-${purpose}-${randomUUID()}`;
  const rule = letter => ({ provider: world.routingModels[letter][0], model: world.routingModels[letter][1] });
  const providerPolicy = { default: rule('A'), fallbacks: fallbacks.map(rule) };
  agent.id = world.agentId;
  agent.version = '1.0.0';
  agent.metadata = { ...agent.metadata, title: `Disposable ${purpose} routing fixture`, tags: ['disposable', 'verification'] };
  agent.runtime.entry = 'default';
  agent.prompt = { system: 'Answer the current user request without calling tools.', instructions };
  agent.policy.provider = providerPolicy;
  agent.policy.tools.allow = [`routing-${purpose}-no-host-tools`];
  agent.memory.kb.enabled = false;
  agent.extensions = { ...agent.extensions, budgets, 'uar.run_policy': { version: 1, memory_enabled: false,
    skills: { mode: 'none' }, tools: { mode: 'none' }, mcp_servers: { mode: 'none' },
    knowledge_bases: { mode: 'none' }, presentations: { mode: 'none' } } };
  configure?.(agent);
  await json(world, '/api/agents', agent, 201);
  const registered = await json(world, `/api/agents/${world.agentId}`);
  assert.equal(registered.id, world.agentId);
  assert.deepEqual(registered.policy.provider, providerPolicy);
  if (budgets !== null) assert.deepEqual(registered.extensions.budgets, budgets);
  return registered;
}

export async function observeRegisteredRun(world, result, registered, status, answer, observeEvent) {
  const agentRevision = registered.extensions['uar.catalog']?.revision;
  assert.match(agentRevision, /^sha256:[a-f0-9]{64}$/);
  const run = await observeRun(world, result, status, answer, observeEvent);
  const owned = await json(world, `/api/uar/runs/${run.id}`);
  assert.deepEqual([owned.agent_id, owned.agent_revision, owned.conversation_id], [registered.id, agentRevision, result.sessionId]);
  return { ...run, agentRevision };
}
