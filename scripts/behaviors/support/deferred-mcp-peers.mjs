import { createServer } from 'node:http';
import { performance } from 'node:perf_hooks';

const MAX_REQUEST_BYTES = 2 * 1024 * 1024;
const REQUEST_TIMEOUT_MS = 10_000;
const MODEL = 'fixture';

function replyJson(response, status, payload) {
  response.writeHead(status, { 'Content-Type': 'application/json' });
  response.end(JSON.stringify(payload));
}

async function readJson(request, observeRaw) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > MAX_REQUEST_BYTES) throw new Error('fixture request exceeds body limit');
    chunks.push(chunk);
  }
  const raw = Buffer.concat(chunks).toString('utf8');
  observeRaw?.(raw);
  return JSON.parse(raw);
}

async function listenLoopback(handle) {
  const server = createServer({
    headersTimeout: REQUEST_TIMEOUT_MS,
    requestTimeout: REQUEST_TIMEOUT_MS,
    connectionsCheckingInterval: 1_000,
  }, handle);
  await new Promise((ready, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      server.removeListener('error', reject);
      ready();
    });
  });
  let closing;
  return {
    origin: `http://127.0.0.1:${server.address().port}`,
    close() {
      closing ??= new Promise((done, reject) => {
        server.close(error => error ? reject(error) : done());
        server.closeAllConnections();
      });
      return closing;
    },
  };
}

function rpcResult(id, result) {
  return { jsonrpc: '2.0', id, result };
}

/** A stateless Streamable HTTP MCP peer with a monotonic request journal. */
export async function startMcpPeer(tools, resultFor, { recordExchange, recordCaptureFailure, maxEvents = Infinity } = {}) {
  const catalog = structuredClone(tools);
  const names = new Set(catalog.map(tool => tool.name));
  const events = [];

  function handleMessage(message) {
    const { id, method, params } = message;
    if (id == null) return null;
    if (events.length >= maxEvents) throw new Error('fixture MCP event limit exceeded');
    const at = performance.now();
    if (method === 'tools/call') {
      const name = params?.name;
      const args = params?.arguments ?? {};
      events.push({ method, name, at, ...(!recordExchange && { arguments: structuredClone(args) }) });
      let response;
      try {
        if (!names.has(name)) throw new Error('tool absent from fixture catalog');
        const result = resultFor(name, args);
        if (typeof result !== 'string') throw new Error('fixture tool result must be text');
        response = rpcResult(id, { content: [{ type: 'text', text: result }], isError: false });
      } catch {
        response = rpcResult(id, {
          content: [{ type: 'text', text: 'fixture tool rejected the invocation' }],
          isError: true,
        });
      }
      recordExchange?.(message, response);
      return response;
    }
    events.push({ method, at });
    if (method === 'initialize') {
      return rpcResult(id, {
        protocolVersion: params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name: 'deferred-mcp-fixture', version: '1.0.0' },
      });
    }
    if (method === 'tools/list') return rpcResult(id, { tools: catalog });
    if (method === 'ping') return rpcResult(id, {});
    return { jsonrpc: '2.0', id, error: { code: -32601, message: 'fixture method not found' } };
  }

  let activeRequests = 0;
  const { origin, close } = await listenLoopback(async (request, response) => {
    if (request.url !== '/mcp') { response.writeHead(404).end(); return; }
    if (request.method !== 'POST') {
      response.writeHead(405, { Allow: 'POST' }).end();
      return;
    }
    activeRequests += 1;
    try {
      const body = await readJson(request);
      const batch = Array.isArray(body);
      const replies = (batch ? body : [body]).map(handleMessage).filter(Boolean);
      if (!replies.length) { response.writeHead(202).end(); return; }
      replyJson(response, 200, batch ? replies : replies[0]);
    } catch {
      recordCaptureFailure?.();
      if (!response.destroyed) replyJson(response, 400, { error: 'invalid fixture MCP request' });
    } finally {
      activeRequests -= 1;
    }
  });
  return { url: `${origin}/mcp`, events, close, activeRequests: () => activeRequests };
}

/** An OpenAI-compatible loopback peer. The caller scripts the model decisions. */
export async function startProviderPeer(onRequest, { onResponseWritten, modelId = MODEL, strictRoutes = false } = {}) {
  const errors = [];
  let sequence = 0;
  let arrivals = 0;
  const { origin, close } = await listenLoopback(async (request, response) => {
    arrivals++;
    if (request.method === 'GET' && request.url === '/v1/models') {
      replyJson(response, 200, {
        object: 'list',
        data: [{ id: modelId, object: 'model', owned_by: 'fixture' }],
      });
      return;
    }
    if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
      if (strictRoutes && errors.length < 32) errors.push({ stage: 'unexpected fixture provider route' });
      response.writeHead(404).end();
      return;
    }

    const id = `chatcmpl-deferred-mcp-${++sequence}`;
    let stage = 'invalid fixture provider request';
    try {
      let rawBody;
      const body = await readJson(request, raw => { rawBody = raw; });
      if (!Array.isArray(body.messages) || (body.tools != null && !Array.isArray(body.tools))) {
        throw new Error(stage);
      }
      const toolsBytes = Buffer.byteLength(JSON.stringify(body.tools ?? []), 'utf8');
      stage = 'fixture provider callback failed';
      const clientClosed = response.destroyed ? Promise.resolve({ responseFinished: response.writableFinished })
        : new Promise(resolve => response.once('close', () => resolve({ responseFinished: response.writableFinished })));
      const outcome = await onRequest(body, { toolsBytes, clientClosed, rawBody });
      if (response.destroyed) return;
      if (outcome?.unavailable === true) {
        replyJson(response, 503, { error: { message: 'Owned fixture provider is unavailable' } });
        return;
      }
      stage = 'invalid fixture provider response';
      const hasCalls = Array.isArray(outcome?.calls) && outcome.calls.length > 0;
      const textChunks = outcome?.textChunks;
      const usage = outcome?.usage;
      if (usage !== undefined && (!Number.isSafeInteger(usage.prompt_tokens) || usage.prompt_tokens < 0
        || !Number.isSafeInteger(usage.completion_tokens) || usage.completion_tokens < 0
        || usage.total_tokens !== usage.prompt_tokens + usage.completion_tokens)) throw new Error(stage);
      const chunked = Array.isArray(textChunks) && textChunks.length > 0 && textChunks.length <= 640
        && textChunks.every(chunk => typeof chunk === 'string' && chunk.length > 0 && chunk.length <= 32);
      if (textChunks !== undefined && (!chunked || hasCalls || body.stream !== true)) throw new Error(stage);
      if (!hasCalls && !chunked && typeof outcome?.text !== 'string') throw new Error(stage);
      const calls = hasCalls ? outcome.calls.map(({ id: callId, name, args }) => {
        if (typeof callId !== 'string' || typeof name !== 'string') throw new Error(stage);
        return {
          id: callId,
          type: 'function',
          function: { name, arguments: JSON.stringify(args ?? {}) },
        };
      }) : [];
      const finishReason = hasCalls ? 'tool_calls' : 'stop';
      const envelope = { id, created: Math.floor(Date.now() / 1000), model: modelId };
      if (outcome.cutBeforeSemantic) {
        stage = 'fixture provider pre-semantic cut failed';
        if (body.stream !== true || usage !== undefined || response.destroyed) throw new Error(stage);
        response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
        const roleOnly = { ...envelope, object: 'chat.completion.chunk',
          choices: [{ index: 0, delta: { role: 'assistant' }, finish_reason: null }] };
        await new Promise((resolve, reject) => response.write(`data: ${JSON.stringify(roleOnly)}\n\n`,
          error => error ? reject(error) : resolve()));
        const socket = response.socket;
        if (!socket || socket.destroyed || response.writableEnded) throw new Error(stage);
        response.destroy();
        if (!socket.destroyed) throw new Error(stage);
        outcome.cutBeforeSemantic();
        return;
      }
      if (onResponseWritten) response.once('finish', () => {
        try { onResponseWritten({ requestId: id, receiptId: outcome.receiptId, usage }); }
        catch { if (errors.length < 32) errors.push({ id, stage: 'fixture provider response journal failed' }); }
      });
      if (body.stream !== true) {
        const message = hasCalls
          ? { role: 'assistant', content: null, tool_calls: calls }
          : { role: 'assistant', content: outcome.text };
        replyJson(response, 200, {
          ...envelope, object: 'chat.completion',
          choices: [{ index: 0, message, finish_reason: finishReason }], ...(usage && { usage }),
        });
        return;
      }
      const delta = hasCalls
        ? { role: 'assistant', tool_calls: calls.map((call, index) => ({ index, ...call })) }
        : { role: 'assistant', content: outcome.text };
      const frame = (value, reason) => `data: ${JSON.stringify({
        ...envelope, object: 'chat.completion.chunk',
        choices: [{ index: 0, delta: value, finish_reason: reason }],
      })}\n\n`;
      response.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
      const content = chunked ? textChunks.map((text, index) => frame({ ...(index === 0 && { role: 'assistant' }), content: text }, null)).join('')
        : frame(delta, null);
      const usageFrame = usage ? `data: ${JSON.stringify({ ...envelope, object: 'chat.completion.chunk', choices: [], usage })}\n\n` : '';
      response.end(content + frame({}, finishReason) + usageFrame + 'data: [DONE]\n\n');
    } catch {
      // Record only the failure stage. Callback assertions may contain wire data.
      if (errors.length < 32) errors.push({ id, stage });
      if (!response.destroyed) {
        if (response.headersSent) response.destroy();
        else replyJson(response, 422, { error: { message: stage } });
      }
    }
  });
  return { baseUrl: `${origin}/v1`, close, errors, arrivals: () => arrivals };
}
