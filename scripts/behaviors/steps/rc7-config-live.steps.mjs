import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { After, Given, Then, When, setDefaultTimeout } from '@cucumber/cucumber';
import { chromium } from 'playwright';
import { startDedicatedRuntime } from '../../acceptance/fixtures/dedicated-runtime.mjs';
import { startEmbeddingStub } from '../../acceptance/fixtures/embedding-stub.mjs';

const evidenceRoot = resolve('.prometheus/verification/rc7-config-live');
const candidate = resolve('target/rc7-postgres-vlbv/x86_64-apple-darwin/debug/universal-agent-runtime');
const staticDir = resolve('target/rc7-postgres-vlbv/static');
const model = 'gpt-5.4-mini';
const providerId = letter => `rc7-provider-${letter.toLowerCase()}`;
const frozenOracle = JSON.parse(await readFile(resolve(
  'openspec/changes/uiux-config-boot-safety-and-live-reload/fixtures/cfg-oracle.json',
), 'utf8'));
const malformedYaml = frozenOracle.bootYaml.brokenYamlBytes;

setDefaultTimeout(60_000);

function json(response, status, payload) {
  response.writeHead(status, { 'content-type': 'application/json' });
  response.end(JSON.stringify(payload));
}

async function startProvider(letter) {
  const peer = { calls: [], rejectedProbes: 0, rejectProbe: false };
  const server = createServer(async (request, response) => {
    if (request.method === 'GET' && request.url === '/v1/models') {
      if (peer.rejectProbe) {
        peer.rejectedProbes += 1;
        return json(response, 503, { error: 'fixture activation refused' });
      }
      return json(response, 200, { object: 'list', data: [{ id: model, object: 'model', owned_by: 'fixture' }] });
    }
    if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
      return json(response, 404, { error: 'unexpected provider path' });
    }
    try {
      let raw = '';
      for await (const chunk of request) raw += chunk;
      const payload = JSON.parse(raw);
      peer.calls.push((JSON.stringify(payload.messages ?? []).match(/RC7-TURN-[a-f0-9-]+/g) ?? []));
      const header = { id: randomUUID(), created: Math.floor(Date.now() / 1000), model };
      const usage = { prompt_tokens: 8, completion_tokens: 3, total_tokens: 11 };
      const content = `RC7 provider ${letter}`;
      if (!payload.stream) {
        return json(response, 200, { ...header, object: 'chat.completion', usage,
          choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }] });
      }
      response.writeHead(200, { 'content-type': 'text/event-stream' });
      for (const [delta, reason] of [
        [{ role: 'assistant', content }, null],
        [{}, 'stop'],
      ]) {
        response.write(`data: ${JSON.stringify({ ...header, object: 'chat.completion.chunk',
          choices: [{ index: 0, delta, finish_reason: reason }], ...(reason ? { usage } : {}) })}\n\n`);
      }
      response.end('data: [DONE]\n\n');
    } catch {
      json(response, 400, { error: 'invalid fixture request' });
    }
  });
  await new Promise((ready, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', ready);
  });
  peer.baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  peer.close = () => new Promise((done, reject) => {
    server.close(error => error ? reject(error) : done());
    server.closeAllConnections();
  });
  return peer;
}

async function api(world, path, payload, timeout = 5_000) {
  const response = await fetch(new URL(path, world.runtime.base), {
    ...(payload === undefined ? {} : {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload),
    }),
    signal: AbortSignal.timeout(Math.floor(timeout)),
    redirect: 'error',
  });
  assert.equal(response.status, 200, path);
  return response.json();
}

async function freshTurn(world, expected) {
  const id = `RC7-TURN-${randomUUID()}`;
  const browser = world.browser ??= await chromium.launch();
  const page = await browser.newPage();
  try {
    await page.goto(new URL('/threads', world.runtime.base).href, { waitUntil: 'domcontentloaded' });
    await page.getByRole('button', { name: 'New thread', exact: true }).click();
    await page.getByRole('textbox', { name: 'Message input', exact: true }).fill(`Reply to ${id}`);
    const [response] = await Promise.all([
      page.waitForResponse(entry => entry.request().method() === 'POST'
        && new URL(entry.url()).pathname === '/api/chat/completion'),
      page.getByRole('button', { name: 'Send message', exact: true }).click(),
    ]);
    assert.equal(response.status(), 200, 'browser chat request');
    const request = response.request().postDataJSON();
    assert.equal(request.message, `Reply to ${id}`);
    assert.equal(request.model, undefined, 'fresh browser chat inherits the system model');
    const reply = `RC7 provider ${expected}`;
    const assistant = page.locator('[data-slot="aui_assistant-message-root"][data-role="assistant"]');
    if (expected === 'B') {
      const wire = response.text().then(async body => {
        const events = body.split(/\r?\n\r?\n/).flatMap(block => {
          const data = block.split(/\r?\n/).filter(line => line.startsWith('data:'))
            .map(line => line.slice(5).trimStart()).join('\n');
          return data && data !== '[DONE]' ? [JSON.parse(data)] : [];
        });
        const runId = await response.headerValue('x-uar-run-id');
        const text = events.filter(event => event.type === 'TEXT_MESSAGE_CONTENT' && event.runId === runId);
        const messageIds = new Set(text.map(event => event.messageId));
        const matches = messageId => text.filter(event => event.messageId === messageId).map(event => event.delta).join('') === reply;
        const wireSummary = {
          responseReadable: true,
          hasExpectedReply: [...messageIds].some(matches),
          finished: events.some(event => event.type === 'RUN_FINISHED' && event.runId === runId),
          failed: events.some(event => event.type === 'RUN_ERROR' && event.runId === runId),
          textDeltaLengths: text.map(event => event.delta.length),
          textMessageCount: messageIds.size,
        };
        if (!runId) return wireSummary;
        const history = await api(world, '/api/uar/runs/' + encodeURIComponent(runId) + '/events', undefined, 2_000)
          .catch(() => null);
        if (!history || history.runId !== runId) return wireSummary;
        const historyText = history.events.filter(event => event.eventName === 'agui.message.delta');
        return { ...wireSummary, historyGap: history.gapReason, historyTextDeltas: historyText.length,
          historyHasExpectedReply: historyText.map(event => event.data.delta.text).join('') === reply };
      }).catch(() => ({ responseReadable: false }));
      let visibleExpectedReply = false;
      let visibleTextLength = 0;
      let visibleReplyBlocks = 0;
      try {
        await assistant.scrollIntoViewIfNeeded();
        const markdown = assistant.locator('[data-slot="aui_assistant-message-content"] .aui-md');
        const deadline = performance.now() + 30_000;
        do {
          const blocks = await markdown.evaluateAll(nodes => nodes
            .filter(node => node.checkVisibility({ contentVisibilityAuto: true }))
            .map(node => node.innerText));
          const displayed = blocks.join(' ').replace(/\s+/g, ' ').trim();
          visibleExpectedReply = displayed === reply;
          visibleTextLength = displayed.length;
          visibleReplyBlocks = blocks.length;
          if (visibleExpectedReply) break;
          await delay(50);
        } while (performance.now() < deadline);
        assert.ok(visibleExpectedReply, 'visible browser assistant text differs from the B reply');
      } finally {
        const wireStatus = await Promise.race([wire, delay(5_000, { responseReadable: false })]);
        const currentCounts = ['A', 'B'].map(letter =>
          world.peers[letter].calls.filter(markers => markers.includes(id)).length);
        world.validEditBrowserTurn = { ...wireStatus, servedByA: currentCounts[0], servedByB: currentCounts[1],
          visibleExpectedReply, visibleTextLength, visibleReplyBlocks };
      }
    } else {
      await assistant.getByText(reply, { exact: true }).waitFor({ state: 'visible' });
    }
    const counts = ['A', 'B'].map(letter => world.peers[letter].calls.filter(markers => markers.includes(id)).length);
    assert.deepEqual(counts, expected === 'A' ? [1, 0] : [0, 1], 'only the selected provider received the unique turn');
    world.chatSurface = '/api/chat/completion';
    return counts;
  } finally {
    await page.close();
  }
}

Given('an isolated PostgreSQL runtime whose YAML default is provider A', { timeout: 420_000 }, async function () {
  // Infrastructure supplies its own isolated database and identity context.
  // The scenario observes only non-secret endpoints and the scoped setting row.
  this.holder = {};
  this.peers = {};
  for (const letter of ['A', 'B']) this.peers[letter] = await startProvider(letter);
  this.embeddingPeer = await startEmbeddingStub(384);
  const embeddingUrl = `http://127.0.0.1:${this.embeddingPeer.address().port}/v1`;
  const providers = ['A', 'B'].map(letter => ({
    id: providerId(letter), base_url: this.peers[letter].baseUrl,
    protocol: 'chat', enabled: true, default_model: model,
    models: [{ id: model, context_window: 32_768 }],
  }));
  this.runtime = await startDedicatedRuntime({}, this.holder, {
    backend: 'postgres', label: 'rc7-config-live', yamlConfig: true, uarBinary: candidate,
    config: {
      llm: {
        model: `${providerId('A')}/${model}`,
        // This loopback peer ignores authentication. No credential is supplied.
        embedding: { backend: 'openai', model: 'rc7-fixture-embedding', base_url: embeddingUrl,
          api_key: '', vector_dimension: 384, send_dimensions: false },
      },
      providers,
    },
    env: { UAR_STATIC_DIR: staticDir },
  });
  for (const letter of ['A', 'B']) {
    const result = await api(this, `/api/uar/providers/${providerId(letter)}/test`, { model, output_token_cap: 128 });
    assert.equal(result.ok, true, `fixture verification for provider ${letter}`);
  }
  this.beforeRows = this.runtime.readDefaultProviderRows();
  assert.equal(this.beforeRows.length, 1);
  assert.equal(this.beforeRows[0].source, 'config');
  assert.equal(this.beforeRows[0].updated_at, null);
  assert.equal(this.beforeRows[0].data, providerId('A'));
  await freshTurn(this, 'A');
});

Given('the operator is looking at runtime Settings', async function () {
  this.browser ??= await chromium.launch();
  const page = await this.browser.newPage();
  await Promise.all([
    page.waitForResponse(response => new URL(response.url()).pathname === '/api/config/reload-status' && response.ok()),
    page.goto(new URL('/admin/settings', this.runtime.base).href),
  ]);
  const region = page.getByRole('region', { name: 'Settings detail', exact: true });
  this.warning = region.getByTestId('config-reload-warning');
  assert.equal(await this.warning.count(), 0, 'no existing warning at baseline');
});

Given('provider B will reject the activation probe', function () {
  this.peers.B.rejectProbe = true;
});

When('the operator saves provider B as the YAML default', async function () {
  const config = JSON.parse(await readFile(this.runtime.configPath, 'utf8'));
  this.logStart = (await this.runtime.logEntries()).length;
  config.llm.model = `${providerId('B')}/${model}`;
  this.editedAt = performance.now();
  await writeFile(this.runtime.configPath, JSON.stringify(config, null, 2) + '\n');
});

When('the operator saves malformed YAML', async function () {
  this.editedAt = performance.now();
  await writeFile(this.runtime.configPath, malformedYaml);
});

Then('PostgreSQL and the effective default switch to B within two seconds', async function () {
  do {
    const remaining = Math.max(1, 2_000 - (performance.now() - this.editedAt));
    const live = await api(this, '/api/uar/providers/enabled', undefined, remaining);
    const rows = this.runtime.readDefaultProviderRows();
    if (live.default_id === providerId('B') && rows.length === 1 && rows[0].data === providerId('B')) {
      this.afterRows = rows;
      this.reloadMs = performance.now() - this.editedAt;
      assert.ok(this.reloadMs <= 2_000, 'observed rollout exceeded two seconds');
      return;
    }
    await delay(40);
  } while (performance.now() - this.editedAt < 2_000);
  assert.fail('PostgreSQL and effective route did not both switch to B within two seconds');
});

async function observeWarning(world, phrase, deadline) {
  const remaining = Math.max(1, deadline - (performance.now() - world.editedAt));
  await world.warning.waitFor({ state: 'visible', timeout: remaining });
  world.warningMs = performance.now() - world.editedAt;
  assert.ok(world.warningMs <= deadline, 'warning appeared outside its observation window');
  const text = await world.warning.innerText();
  assert.ok(text.includes('The previous default route is still active.'));
  assert.ok(text.includes(phrase));
  assert.ok(!text.includes(malformedYaml) && !text.includes(world.runtime.configPath), 'warning excludes file contents and path');
  world.warningObserved = true;
}

Then('Settings warns about the rejected YAML within two seconds', async function () {
  await observeWarning(this, 'Check the YAML configuration', 2_000);
});

Then('Settings warns that the selected provider could not be activated', async function () {
  await observeWarning(this, 'Check the selected default provider', 5_000);
});

Then('the PostgreSQL write precedes the activation failure', async function () {
  assert.ok(this.peers.B.rejectedProbes > 0, 'provider B received and rejected the real probe');
  const messages = (await this.runtime.logEntries()).slice(this.logStart).map(entry => entry.fields?.message);
  this.writeIndex = messages.indexOf('Watched provider default staged');
  this.failureIndex = messages.indexOf('Watched provider activation failed');
  assert.ok(this.writeIndex >= 0 && this.failureIndex > this.writeIndex, 'the staged SQL write preceded the probe failure');
});

Then('PostgreSQL retains the original default row and metadata', async function () {
  this.afterRows = this.runtime.readDefaultProviderRows();
  assert.deepEqual(this.afterRows, this.beforeRows);
  const live = await api(this, '/api/uar/providers/enabled');
  assert.equal(live.default_id, providerId('A'));
});

Then(/^only provider ([AB]) serves the next conversation turn$/, async function (letter) {
  [this.servedByA, this.servedByB] = await freshTurn(this, letter);
});

After({ timeout: 180_000 }, async function ({ pickle, result }) {
  const cleanup = await Promise.allSettled([
    this.browser?.close(),
    this.holder?.handle?.stop().then(errors => assert.deepEqual(errors, [])),
    this.embeddingPeer && new Promise((done, reject) => {
      this.embeddingPeer.close(error => error ? reject(error) : done());
      this.embeddingPeer.closeAllConnections();
    }),
    ...Object.values(this.peers ?? {}).map(peer => peer.close()),
  ]);
  const errors = cleanup.filter(outcome => outcome.status === 'rejected');
  const scenarioId = pickle.tags.find(tag => /^@SCN-RC7-00[123]$/.test(tag.name))?.name.slice(1);
  assert.ok(scenarioId, 'scenario must carry its adopted ID');
  const rawStatus = result?.status;
  const verdict = errors.length ? 'BLOCKED' : ({
    PASSED: 'PASS', FAILED: 'FAIL', UNDEFINED: 'BLOCKED', AMBIGUOUS: 'BLOCKED',
  }[rawStatus] ?? 'NOT_EXERCISED');
  await mkdir(evidenceRoot, { recursive: true });
  await writeFile(resolve(evidenceRoot, `${scenarioId}.json`), JSON.stringify({
    scenarioId, result: verdict, rawStatus, chatSurface: this.chatSurface,
    beforeRows: this.beforeRows, afterRows: this.afterRows,
    servedByA: this.servedByA, servedByB: this.servedByB,
    warningObserved: this.warningObserved ?? false, warningMs: this.warningMs,
    reloadMs: this.reloadMs, writeIndex: this.writeIndex, failureIndex: this.failureIndex,
    ...(this.validEditBrowserTurn ? { validEditBrowserTurn: this.validEditBrowserTurn } : {}),
  }, null, 2) + '\n', { flag: 'wx' });
  assert.equal(errors.length, 0, 'could not release all owned fixture resources');
});
