import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';

const enabledRegistryPath = '/api/uar/providers/enabled';
const maxRegistryBytes = 1024 * 1024;
const protocols = new Set(['auto', 'chat', 'responses']);
const digest = value => createHash('sha256').update(value).digest('hex');

function identifier(value) {
  if (typeof value !== 'string' || !value || value !== value.trim() || /[\u0000-\u001f\u007f]/.test(value)) {
    throw new Error('Invalid registry identity');
  }
  return value;
}

function limit(value) {
  if (value === null) return null;
  if (!Number.isSafeInteger(value) || value < 0) throw new Error('Invalid registry limit');
  return value;
}

function endpointView(value) {
  try {
    const endpoint = new URL(value);
    if (endpoint.protocol !== 'https:' && endpoint.protocol !== 'http:') throw new Error();
    endpoint.username = '';
    endpoint.password = '';
    endpoint.search = '';
    endpoint.hash = '';
    return { scheme: endpoint.protocol.slice(0, -1), identitySha256: digest(endpoint.href) };
  } catch {
    throw new Error('Invalid registry endpoint');
  }
}

function modelView(model) {
  if (model?.enabled !== true) throw new Error('Expected an enabled model');
  const capabilityKeys = ['supports_vision', 'supports_tools', 'supports_reasoning', 'supports_structured_output', 'supports_streaming'];
  if (!capabilityKeys.every(name => typeof model[name] === 'boolean')) throw new Error('Invalid model capabilities');
  const pricing = model.pricing_identity;
  const execution = model.execution_profile;
  return {
    modelId: identifier(model.id),
    contextWindow: limit(model.context_window),
    maxOutputTokens: limit(model.max_output_tokens),
    configuredCapabilities: Object.fromEntries(capabilityKeys.map(name => [name, model[name]])),
    pricingIdentity: pricing == null ? null : { providerId: identifier(pricing.provider_id), modelId: identifier(pricing.model_id) },
    profile: execution == null ? null : {
      id: identifier(execution.profile?.id), revision: limit(execution.profile?.revision), settingsRevision: limit(execution.settingsRevision),
    },
  };
}

function distinct(rows, field) {
  if (new Set(rows.map(row => row[field])).size !== rows.length) throw new Error('Ambiguous enabled registry identity');
  return rows.sort((left, right) => left[field] < right[field] ? -1 : Number(left[field] > right[field]));
}

function project(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.byteLength > maxRegistryBytes) throw new Error('Invalid enabled registry body');
  const raw = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes));
  if (!Array.isArray(raw?.providers)) throw new Error('Missing effective providers');
  const providers = distinct(raw.providers.map(provider => {
    if (provider?.enabled !== true || !protocols.has(provider.protocol) || !Array.isArray(provider.models)) {
      throw new Error('Invalid enabled provider');
    }
    return {
      providerId: identifier(provider.id),
      endpoint: endpointView(provider.base_url),
      protocol: provider.protocol,
      defaultModel: provider.default_model == null ? null : identifier(provider.default_model),
      models: distinct(provider.models.map(modelView), 'modelId'),
    };
  }), 'providerId');
  return {
    schema: 'uar.b4.enabled-registry-projection/v1',
    defaultProviderId: raw.default_id == null ? null : identifier(raw.default_id),
    providers,
  };
}

// The external host supplies one bounded, authenticated GET to the exact
// installed candidate. This observer never receives the host's credentials.
export async function startEnabledRegistryProjection({ readAuthorizedEnabledRegistry, signal }) {
  if (typeof readAuthorizedEnabledRegistry !== 'function' || !(signal instanceof AbortSignal)) {
    throw new Error('Missing bounded host registry reader');
  }
  signal.throwIfAborted();
  const lifetime = new AbortController();
  const requestSignal = AbortSignal.any([signal, lifetime.signal]);
  let disposition = 'UNUSED';
  let projectionSha256 = null;
  let pending = null;
  let stopping = null;

  const server = createServer((request, response) => {
    response.setHeader('cache-control', 'no-store');
    response.setHeader('connection', 'close');
    if (request.method !== 'GET' || request.url !== enabledRegistryPath) {
      response.writeHead(404).end();
      return;
    }
    if ('authorization' in request.headers || 'x-uar-admin-key' in request.headers || 'cookie' in request.headers
        || request.headers['transfer-encoding'] || (request.headers['content-length'] ?? '0') !== '0') {
      response.writeHead(400).end();
      return;
    }
    if (disposition !== 'UNUSED' || requestSignal.aborted) {
      response.writeHead(410).end();
      return;
    }
    disposition = 'READING';
    pending = (async () => {
      try {
        const bytes = await readAuthorizedEnabledRegistry({ path: enabledRegistryPath, signal: requestSignal });
        requestSignal.throwIfAborted();
        if (response.destroyed) throw new Error('Registry recipient disconnected');
        const body = JSON.stringify(project(bytes));
        projectionSha256 = digest(body);
        response.writeHead(200, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) });
        await new Promise((resolve, reject) => {
          response.once('close', () => {
            if (!response.writableFinished) reject(new Error('Registry response did not finish'));
          });
          response.end(body, resolve);
        });
        disposition = 'PROJECTED';
      } catch {
        disposition = 'FAILED';
        if (!response.headersSent && !response.destroyed) response.writeHead(502).end();
      }
    })();
  });
  server.maxRequestsPerSocket = 1;
  const stop = () => {
    if (!stopping) {
      lifetime.abort();
      stopping = new Promise(resolve => server.close(resolve));
      server.closeAllConnections();
    }
    return stopping;
  };
  signal.addEventListener('abort', stop, { once: true });
  try {
    server.listen({ host: '127.0.0.1', port: 0 });
    await once(server, 'listening', { signal: requestSignal });
    requestSignal.throwIfAborted();
  } catch (error) {
    await stop();
    signal.removeEventListener('abort', stop);
    throw error;
  }
  return {
    url: `http://127.0.0.1:${server.address().port}${enabledRegistryPath}`,
    observation: () => ({ disposition, projectionSha256 }),
    async close(terminalSignal) {
      signal.removeEventListener('abort', stop);
      const closed = stop();
      terminalSignal.throwIfAborted();
      await new Promise((resolve, reject) => {
        const abort = () => reject(terminalSignal.reason);
        terminalSignal.addEventListener('abort', abort, { once: true });
        Promise.all([closed, pending]).then(resolve, reject).finally(() => terminalSignal.removeEventListener('abort', abort));
      });
      return { disposition, projectionSha256 };
    },
  };
}
