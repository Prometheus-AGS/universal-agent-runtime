// Dedicated loopback OpenAI-compatible peer for one governed live arm. The
// fixture owner assigns the candidate this peer and a private record MCP store.
import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import {endpoint,manageCapture,parseJson} from './capture.mjs';

const [bindingPath, caseId, variant = 'healthy'] = process.argv.slice(2);
const binding = parseJson(readFileSync(bindingPath, 'utf8'));
const arm = binding.cases[caseId];
assert.equal(arm.kind, 'live');
assert.equal(arm.variant,variant);
assert.ok(variant === 'healthy' || (caseId === 'two_tool_success' && variant === 'wrong-answer') ||
  (caseId === 'graph_child_success' && variant === 'child-usage-omitted'));
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const log = row => appendFileSync(arm.wire_journal, JSON.stringify({ attempt_id: arm.attempt_id, ...row }) + '\n');
const write = 'governed_record__record_write';
const read = 'governed_record__record_read';
let arrivals = 0;
const usage = { prompt_tokens: 7, completion_tokens: 3, total_tokens: 10 };
function call(id, name, args) {
  return { id, type: 'function', function: { name, arguments: JSON.stringify(args) } };
}
function reply(index, model) {
  if (caseId === 'two_tool_success') {
    if (index === 1) return call('governed-write', write, {key:'governed-key', value:'cobalt'});
    if (index === 2) return call('governed-read', read, {key:'governed-key'});
    if (index === 3) return variant === 'healthy' ? 'cobalt revision 1' : 'amber revision 9';
  }
  if (caseId === 'invalid_arguments') {
    if (index === 1) return call('governed-invalid', write, {key:'governed-key'});
    if (index === 2) return 'invalid arguments';
  }
  if (caseId === 'approval_denied') {
    if (index === 1) return call('governed-denied', write, {key:'governed-key', value:'cobalt'});
    if (index === 2) return 'write denied';
  }
  if (caseId === 'budget_exhausted') {
    if (index === 1) return call('governed-write', write, {key:'governed-key',value:'cobalt'});
    if (index === 2) return call('governed-read', read, {key:'governed-key'});
    if (index === 3) return 'read refused by budget';
  }
  if (['graph_child_success','cancel_child_drain'].includes(caseId)) {
    if (index === 1 && model === 'governed-root') return arm.child_agent_id;
    if (index === 2 && model === 'governed-child') {
      if (caseId === 'cancel_child_drain') return null;
      return 'child result cobalt';
    }
  }
  // Preserve an extra actual provider invocation as a product observation.
  // A terminal synthetic reply prevents an unintended tool effect.
  return 'unexpected governed invocation';
}
const server = createServer(async (req,res) => {
  const index = ++arrivals;
  let answered = false;
  res.on('close', () => log({event:'close',index,finished:answered}));
  try {
    assert.equal(req.method, 'POST');
    assert.ok(['/v1/chat/completions','/chat/completions'].includes(req.url));
    const chunks = [];
    let size = 0;
    for await (const c of req) { size += c.length; assert.ok(size <= 4 * 1024 * 1024); chunks.push(c); }
    const bytes = Buffer.concat(chunks);
    const body = parseJson(bytes);
    const messages = body.messages;
    const user = messages.filter(m => m.role === 'user').at(-1);
    const txt = typeof user?.content === 'string' ? user.content :
      Array.isArray(user?.content) ? user.content.filter(v => v.type === 'text').map(v => v.text).join('') : '';
    // The registered-agent classifier embeds the original request as structured routing data.
    const router = txt.match(/Routing data \(JSON\):\n(.+)\n\nReturn exactly one/s);
    const input = router ? parseJson(router[1]).request : txt;
    const history = messages.filter(m => m.role === 'tool').map(m => ({
      id:['governed-write','governed-read','governed-denied','governed-invalid'].includes(m.tool_call_id) ? m.tool_call_id : 'unexpected', content_sha256:hash(typeof m.content === 'string' ? m.content : JSON.stringify(m.content))
    }));
    const observedModel=['governed-root','governed-child'].includes(body.model) ? body.model : 'other';
    log({event:'request', index, model:observedModel, wire_sha256:hash(bytes),input_sha256:hash(input),
      history, offered:(body.tools ?? []).map(t => t.function.name).filter(n=>n===read || n===write)});
    const action = reply(index, body.model);
    if (action === null) {
      res.writeHead(200, {'Content-Type':'text/event-stream'}); res.flushHeaders(); return;
    }
    const reportedUsage = caseId === 'graph_child_success' && index === 2 && body.model === 'governed-child' &&
      variant === 'child-usage-omitted' ? null : usage;
    const called = typeof action === 'object';
    const choice = called ? {tool_calls:[action]} : {content:action};
    const finish = called ? 'tool_calls' : 'stop';
    const base = {id:'governed-'+index, model:body.model, created:1};
    if (body.stream) {
      const frame = (delta, reason, totals) => 'data: '+JSON.stringify({...base,object:'chat.completion.chunk',
        choices:[{index:0,delta,finish_reason:reason}],...(totals && reportedUsage ? {usage:reportedUsage} : {})})+'\n\n';
      const delta = called ? {role:'assistant',tool_calls:[{...action,index:0}]} : {role:'assistant',...choice};
      res.writeHead(200, {'Content-Type':'text/event-stream'});
      res.end(frame(delta,null,false)+frame({},finish,true)+'data: [DONE]\n\n');
    } else {
      res.writeHead(200, {'Content-Type':'application/json'});
      res.end(JSON.stringify({...base,object:'chat.completion',choices:[{index:0,message:{role:'assistant',...choice},finish_reason:finish}],...(reportedUsage ? {usage:reportedUsage} : {})}));
    }
    answered = true;
    log({event:'response',index, model:observedModel,call:called ? action : null,
      text_sha256:called ? null : hash(action),total_tokens:reportedUsage?.total_tokens ?? null});
  } catch {
    log({event:'refused',index});
    if (!res.headersSent) res.writeHead(422);
    res.end();
  }
});
manageCapture(server,arm,'provider',import.meta.url,variant,
  () => ({wire_sha256:hash(readFileSync(arm.wire_journal))}),process.argv);
server.listen(Number(endpoint(arm.provider_url,'/v1').port), '127.0.0.1', () => console.log('GOVERNED_PROVIDER_PORT='+server.address().port));
