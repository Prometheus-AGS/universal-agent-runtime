// Private control socket owned by the fixture supervisor. A settled receipt is
// emitted only after the actual data listener has stopped accepting connections
// and Node has observed closure of every already accepted connection.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';

export const sha = bytes => createHash('sha256').update(bytes).digest('hex');
export function parseJson(bytes) {
  try { return JSON.parse(bytes); } catch { throw Error('Invalid governed fixture JSON'); }
}
export const fingerprint = url => sha(readFileSync(new URL(url)));

export function privacyMarker(live, caseId) {
  if (live.privacy_marker_sha256 === undefined) return undefined;
  const marker = 'UAR-EVAL06-PRIVATE:' + live.attempt_id;
  assert.ok(caseId === 'two_tool_success' && live.privacy_marker_sha256 === sha(marker), 'Unbound privacy marker');
  return marker;
}

export function endpoint(raw, path) {
  const url = new URL(raw);
  assert.ok(url.protocol === 'http:' && url.hostname === '127.0.0.1' && Number(url.port) > 0 &&
    !url.username && !url.password && !url.search && !url.hash && url.pathname === path, 'Invalid isolated capture endpoint');
  return url;
}

export function manageCapture(server, live, role, sourceUrl, variant, inspect, argv, available = () => ({}), maySettle = () => true) {
  assert.ok(['provider','mcp'].includes(role) && /^[a-f0-9-]{36}$/.test(live.attempt_id));
  const path = '/settle/'+live.attempt_id;
  const control = endpoint(live[role+'_control_url'], path);
  const source = fingerprint(sourceUrl), helper = fingerprint(import.meta.url);
  assert.ok(source === live[role+'_sha256'] && helper === live.control_sha256, 'Unbound peer implementation');
  const identity = {attempt_id:live.attempt_id,role,source_sha256:source,control_sha256:helper,variant,argv_sha256:sha(JSON.stringify(argv))};
  let closing = false;
  const admin = createServer(async (req,res) => {
    const send = (status,body) => res.writeHead(status,{'Content-Type':'application/json','Connection':'close'}).end(JSON.stringify(body));
    if (req.method === 'GET' && req.url === '/ready/'+live.attempt_id && !closing && server.listening) {
      send(200,{...identity,address:server.address(),...available()}); return;
    }
    if (req.method !== 'POST' || req.url !== path || closing || !server.listening || !maySettle()) { send(409,{}); return; }
    closing = true;
    try {
      await new Promise((resolve,reject) => server.close(error => error ? reject(error) : resolve()));
      await new Promise(resolve => setImmediate(resolve));
      assert.ok(maySettle(),'Peer acquired work during settlement');
      send(200,{...identity,listener_closed:!server.listening,...available(),...inspect()});
    } catch {
      send(503,{error:'capture_settlement_unavailable'});
    } finally {
      admin.close();
    }
  });
  admin.listen(Number(control.port),'127.0.0.1');
}
