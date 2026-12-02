import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';

const digest = value => createHash('sha256').update(value).digest('hex');
const sha256 = /^[a-f0-9]{64}$/;
const durableSha256 = /^sha256:[a-f0-9]{64}$/;
const displayBytes = 32_000;
const tool = 'terminal_exec';
const recipes = [['stdout', 173], ['stderr', 491]];
const prefix = name => `uar-b4-${name}:`;

export const contextTerminalScenarios = Object.freeze(['CTX-HIST-03', 'CTX-HIST-04']);
export function contextTerminalRecipe(scenarioId) {
  assert.ok(contextTerminalScenarios.includes(scenarioId), 'Unknown context terminal scenario');
  const shortened = scenarioId === 'CTX-HIST-03';
  const streamBytes = shortened ? 20_000 : 64;
  const width = name => streamBytes - prefix(name).length - 1;
  const command = recipes.map(([name, value]) =>
    `printf '${prefix(name)}%0${width(name)}d\\n' ${value}${name === 'stderr' ? ' >&2' : ''}`).join(' && ');
  const streams = Object.fromEntries(recipes.map(([name, value]) => [`${name}`, `${prefix(name)}${String(value).padStart(width(name), '0')}\n`]));
  return { shortened, streamBytes, command, streams };
}

function checkShortenedDisplay(output, original, command) {
  assert.ok(typeof output === 'string' && Buffer.byteLength(output) <= displayBytes,
    'The terminal display exceeded its presentation budget');
  const transcript = `stdout:\n${original.stdout}\nstderr:\n${original.stderr}\nexit_code: 0\nok: true\ncommand: ${command}`;
  const header = /^Warning: truncated output \(original token count: [1-9]\d*\)\nTotal output lines: (\d+)\n\n/.exec(output);
  assert.ok(header && Number(header[1]) === transcript.split('\n').length,
    'The terminal display lost its original-size label');
  const [head, removed, tail, ...otherCuts] = output.slice(header[0].length).split(/\n\[\.\.\. (\d+) bytes truncated \.\.\.\]\n/);
  assert.ok(otherCuts.length === 0 && head && tail && Number(removed) > 0 && transcript.startsWith(head)
    && transcript.endsWith(tail) && Buffer.byteLength(head + tail) + Number(removed) === Buffer.byteLength(transcript),
    'The terminal display did not account for the original transcript bytes');
}

/** Compare three separately owned observations of one terminal operation. */
export function checkContextTerminalReceipt({ scenarioId, runId, callId, ownerId, principalKey, approval, durable, display, followup, terminal }) {
  const { shortened, streamBytes, command, streams } = contextTerminalRecipe(scenarioId);
  const value = { ok: true, exit_code: 0, ...streams, stdout_bytes: streamBytes, stderr_bytes: streamBytes, command };
  assert.ok(typeof runId === 'string' && runId.length > 0 && typeof callId === 'string' && callId.length > 0
    && typeof ownerId === 'string' && ownerId.length > 0 && typeof principalKey === 'string' && principalKey.startsWith('v1:k:'),
  'The terminal observation has no owned run and call');
  assert.ok(approval?.runId === runId && approval.callId === callId && typeof approval.approvalId === 'string'
    && approval.approvalId.length > 0 && sha256.test(approval.decisionSha256), 'The terminal effect lost its own approval decision');
  assert.deepEqual([durable.run_id, durable.call_id, durable.owner_id, durable.principal_key, durable.tool, durable.source, durable.outcome, durable.completeness],
    [runId, callId, ownerId, principalKey, tool, 'terminal', 'succeeded', { status: 'complete' }], 'The stored terminal receipt lost its original owner or completion');
  assert.ok(!durable.secret_projection?.redacted && (durable.secret_projection?.omitted_raw_segments ?? 0) === 0,
    'The stored terminal receipt is a projected copy');
  assert.deepEqual(durable.typed_value, value, 'The stored terminal receipt replaced the original typed output');
  assert.ok(durableSha256.test(durable.typed_value_sha256) && Number.isSafeInteger(durable.typed_value_bytes)
    && durable.retained_bytes === durable.typed_value_bytes + 2 * streamBytes,
  'The stored terminal receipt lost its total size or typed digest');
  assert.deepEqual(durable.raw_segments?.map(segment => segment.name), recipes.map(([name]) => name),
    'The stored terminal receipt lost a named original stream');
  for (const { name, bytes_base64: encoded, byte_len: length, sha256: expectedDigest } of durable.raw_segments) {
    const bytes = Buffer.from(streams[name]);
    assert.deepEqual([encoded, length, expectedDigest], [bytes.toString('base64'), bytes.byteLength, `sha256:${digest(bytes)}`],
      'The stored terminal stream differs from the emitter bytes');
  }
  assert.deepEqual([display.request_id, display.id, display.name, display.success], [runId, callId, tool, true],
    'The terminal display belongs to another effect');
  const projected = JSON.parse(display.content);
  if (shortened) checkShortenedDisplay(projected, streams, command);
  else {
    assert.deepEqual(projected, value, 'An in-policy terminal display changed the typed result');
    assert.equal(`sha256:${digest(display.content)}`, durable.typed_value_sha256, 'An in-policy terminal display changed the original bytes');
  }
  assert.equal(terminal.runId, runId, 'The follow-up terminal belongs to another run');
  if (followup === null) {
    assert.ok(shortened, 'An in-policy terminal result needs its actual provider follow-up');
    assert.deepEqual([terminal.kind, terminal.code], ['error', 'protected_history_overflow'],
      'The owner did not receive the typed refusal for protected output');
  } else {
    assert.deepEqual([terminal.kind, terminal.code], ['done', null], 'The protected follow-up did not complete');
    assert.ok(followup.callId === callId && sha256.test(followup.wireSha256) && typeof followup.content === 'string'
      && Buffer.byteLength(followup.content) === durable.typed_value_bytes && `sha256:${digest(followup.content)}` === durable.typed_value_sha256,
    'The provider follow-up replaced the protected result');
    assert.deepEqual(JSON.parse(followup.content), value, 'The provider follow-up lost the original typed output');
  }
  return { scenarioId, runId, callId, outcome: terminal.kind, stdoutBytes: streamBytes, stderrBytes: streamBytes,
    displaySha256: digest(display.content), storedSha256: durable.typed_value_sha256, wireSha256: followup?.wireSha256 ?? null };
}

export function challengeContextTerminalReceipt(capture) {
  const observed = checkContextTerminalReceipt(capture);
  const cases = capture.scenarioId === 'CTX-HIST-03' ? [
    ['stored_display_only', copy => { copy.durable.typed_value = JSON.parse(copy.display.content); }, /replaced the original typed output/],
    ['missing_raw_stream', copy => { copy.durable.raw_segments.pop(); }, /lost a named original stream/],
    ['missing_original_size', copy => { copy.display.content = JSON.stringify(JSON.parse(copy.display.content).split('\n\n')[1]); }, /lost its original-size label/],
    ['projected_or_silent_followup', copy => {
      if (copy.followup) copy.followup.content = JSON.parse(copy.display.content);
      else copy.terminal.code = 'provider_error';
    }, /replaced the protected result|did not receive the typed refusal/],
  ] : [
    ['changed_stored_output', copy => { copy.durable.typed_value.stdout += 'x'; }, /replaced the original typed output/],
    ['falsely_truncated', copy => { copy.display.content = JSON.stringify('Warning: truncated output'); }, /display changed the typed result/],
    ['changed_followup_byte', copy => { copy.followup.content = copy.followup.content.replace('uar-b4-stdout:', 'var-b4-stdout:'); },
      /provider follow-up replaced the protected result/],
  ];
  return { ...observed, rejections: cases.map(([name, alter, failure]) => {
    const copy = structuredClone(capture);
    alter(copy);
    assert.throws(() => checkContextTerminalReceipt(copy), failure);
    return name;
  }) };
}
