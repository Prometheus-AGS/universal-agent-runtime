// Start once per isolated arm before the CLI. Reads the owner projection and
// independent journals, then publishes the exact observed byte identities.
import assert from 'node:assert/strict';
import {endpoint,fingerprint,parseJson,privacyMarker} from './capture.mjs';
import { createHash } from 'node:crypto';
import { readFile, writeFile, link, unlink } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
const [bindingFile, caseId] = process.argv.slice(2);
const binding = parseJson(await readFile(bindingFile, 'utf8'));
const live = binding.cases[caseId];
const base = endpoint(live.base_url, '/');
const marker = privacyMarker(live, caseId);
const deadline = Date.now() + binding.timeout_seconds * 1000 * (Object.keys(binding.cases).length + 1);
async function get(path) {
  const response = await fetch(new URL(path,base),{redirect:'error',signal:AbortSignal.timeout(Math.max(1,deadline-Date.now()))});
  assert.ok(response.ok);
  return parseJson(await response.text());
}
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const read = async () => Promise.all([live.wire_journal,live.tool_journal,live.record_store].map(path=>readFile(path)));
assert.ok(fingerprint(import.meta.url)===live.observer_sha256 && fingerprint(new URL('./capture.mjs',import.meta.url))===live.control_sha256,'Unbound observer implementation');
async function control(role,settle) {
  const url=endpoint(live[role+'_control_url'],'/settle/'+live.attempt_id);
  if (!settle) url.pathname='/ready/'+live.attempt_id;
  const response=await fetch(url,{method:settle?'POST':'GET',redirect:'error',
    signal:AbortSignal.timeout(Math.max(1,deadline-Date.now()))});
  assert.ok(response.ok,'Capture peer unavailable');
  const fact=parseJson(await response.text());
  assert.ok(fact.role===role && fact.attempt_id===live.attempt_id && fact.control_sha256===live.control_sha256 &&
    fact.source_sha256===live[role+'_sha256'] && fact.argv_sha256===live[role+'_argv_sha256'] &&
    fact.variant===(role==='provider'?live.variant:'record'), 'Capture peer binding mismatch');
  if (settle) assert.ok(fact.listener_closed===true,'Data listener remains open');
  else {
    const data=endpoint(role==='provider'?live.provider_url:live.mcp_url,role==='provider'?'/v1':'/mcp');
    assert.ok(fact.address?.address==='127.0.0.1' && fact.address.port===Number(data.port),'Peer listener binding mismatch');
  }
  return fact;
}
const ready=await Promise.all(['provider','mcp'].map(r=>control(r,false)));
const initial = await read();
assert.equal(initial[0].length,0);
assert.equal(initial[1].length,0);
assert.ok(initial[2].length>0 && Object.keys(parseJson(initial[2])).length===0,'Record state is occupied');
const select = runs => runs.filter(r => r.conversation_id === live.session_id && r.agent_id === live.agent_id);
assert.ok(select(await get('/api/uar/runs')).length===0,'Owned session already has a run');
await writeFile(live.closed_capture+'.ready',JSON.stringify({attempt_id:live.attempt_id,ready,observer_sha256:live.observer_sha256}),{flag:'wx',mode:0o600});
while (Date.now()<deadline) {
  const matches = select(await get('/api/uar/runs'));
  assert.ok(matches.length<=1);
  const run = matches[0];
  if (run && ['done','error','cancelled'].includes(run.status)) {
    const id = encodeURIComponent(run.run_id);
    const page = await get('/api/uar/runs/'+id+'/events');
    assert.equal(page.gapReason,null);
    assert.equal(page.runId,run.run_id);
    const expectedTerminal = {done:'agui.done',error:'agui.error',cancelled:'agui.cancelled'}[run.status];
    const terminal = page.events.filter(e => e.eventName === expectedTerminal && e.data.request_id === run.run_id);
    if (!terminal.length || (run.status === 'error' && !terminal.at(-1).data.code)) {
      await delay(80);
      continue;
    }
    const issued = new Set();
    const ended = new Set();
    for (const e of page.events) {
      const life = e.data.lifecycle;
      if (!life?.child_thread_id || life.parent_run_id !== run.run_id) continue;
      issued.add(life.child_thread_id);
      if (life.terminal_outcome) ended.add(life.child_thread_id);
    }
    const [wire] = await read();
    // Wait for every actually opened provider connection to close; the held
    // child deliberately emits no completion and must be closed by the host.
    const lines = wire.toString().trim().split('\n').filter(Boolean);
    const rows = lines.map(line=>parseJson(line));
    const opened = rows.filter(r=>r.event==='request');
    const closed = rows.filter(r=>r.event==='close');
    if (opened.length && opened.every(r=>closed.some(c=>c.index===r.index))
      && [...issued].every(t=>ended.has(t))) {
      // No new request may be accepted beyond these barriers. Both independent
      // data servers wait out all admitted connections, then hash their files.
      const transport=await control('mcp',false);
      if (transport.open_sessions!==0 || transport.initialized!==transport.retired) { await delay(80); continue; }
      assert.ok(transport.unbound_closes===0,'Unbound MCP session closure');
      const [provider,mcp]=await Promise.all(['provider','mcp'].map(r=>control(r,true)));
      const final=await read();
      assert.ok(sha(final[0])===provider.wire_sha256 && sha(final[1])===mcp.tool_sha256 &&
        sha(final[2])===mcp.store_sha256,'Peer bytes changed after settlement');
      const finalPage=await get('/api/uar/runs/'+id+'/events');
      assert.ok(finalPage.gapReason===null && finalPage.cursor===page.cursor,'Run changed during peer settlement');
      let privacyProjection;
      if (marker !== undefined) {
        const writes = finalPage.events.filter(e => e.eventName === 'agui.tool_result'
          && e.data.request_id === run.run_id && e.data.id === 'governed-write' && e.data.success === true);
        assert.ok(writes.length === 1, 'Private projection source event missing');
        const { eventId, data } = writes[0];
        const source = parseJson(data.content);
        assert.ok(source._meta?.uar_eval06_canary === marker, 'Private projection source field missing');
        privacyProjection = { marker_sha256: live.privacy_marker_sha256,
          source_event_id: eventId, source_content_sha256: sha(data.content) };
      }
      const end = {case:caseId,run_id:run.run_id,attempt_id:live.attempt_id,...binding.scope,
        provider,mcp,observer_sha256:live.observer_sha256,
        wire_sha256:provider.wire_sha256,tool_sha256:mcp.tool_sha256,store_sha256:mcp.store_sha256,
        terminal_cursor:page.cursor,terminal_status:run.status,
        terminal_event_id:terminal.at(-1).eventId,terminal_event_name:expectedTerminal,
        terminal_error_sha256:terminal.at(-1).data.code ? sha(terminal.at(-1).data.code) : null,drained_children:[...ended].sort(),
        ...(privacyProjection === undefined ? {} : {privacy_projection:privacyProjection})};
      const temp = live.closed_capture+'.pending';
      await writeFile(temp,JSON.stringify(end)+'\n',{flag:'wx',mode:0o600});
      await link(temp,live.closed_capture);
      await unlink(temp);
      process.exitCode=0;
      break;
    }
  }
  await delay(80);
}
assert.ok(Date.now()<deadline,'governed observer deadline');
