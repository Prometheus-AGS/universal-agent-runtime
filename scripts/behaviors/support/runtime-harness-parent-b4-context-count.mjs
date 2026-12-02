import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';

const scenarioId = 'CTX-HIST-01';
const countingRevision = 'approximate-cl100k-json-v1';
// The vocabularies from the exact tiktoken-rs version in Cargo.lock.
export const contextCountTokenizerSha256 = Object.freeze({
  cl100k_base: '223921b76ee99bde995b7ff738513eef100fb51d18c93597a113bcffe865b2a7',
  o200k_base: '446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d',
});
const vocabSize = { cl100k_base: 100256, o200k_base: 199998 };
const pieces = {
  cl100k_base: /'(?i:[sdmt]|ll|ve|re)|[^\r\n\p{L}\p{N}]?\p{L}+|\p{N}{1,3}| ?[^\p{White_Space}\p{L}\p{N}]+[\r\n]*|\p{White_Space}+$|\p{White_Space}*[\r\n]|\p{White_Space}+(?![^\p{White_Space}])|\p{White_Space}/gu,
  o200k_base: /[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?|[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?|\p{N}{1,3}| ?[^\p{White_Space}\p{L}\p{N}]+[\r\n/]*|\p{White_Space}*[\r\n]+|\p{White_Space}+(?![^\p{White_Space}])|\p{White_Space}+/gu,
};
export const contextCountModels = Object.freeze({ mapped: 'gpt-4o', unknown: 'b4-context-unknown-tokenizer' });
const encodingFields = {
  mapped: { wireModel: contextCountModels.mapped, traceEncoding: 'O200kBase', encoding: 'o200k_base', fallback: false },
  unknown: { wireModel: contextCountModels.unknown, traceEncoding: 'Cl100kFallback', encoding: 'cl100k_base', fallback: true },
};
const digest = /^[a-f0-9]{64}$/;
const sha = value => createHash('sha256').update(value).digest('hex');

function fact(condition, code) {
  if (!condition) throw Object.assign(new Error(`${scenarioId} ${code}`), { code });
}

function readTokenizer(bytes, encoding) {
  fact(bytes instanceof Uint8Array && sha(bytes) === contextCountTokenizerSha256[encoding], 'count_reference_tokenizer_changed');
  const ranks = new Map();
  for (const line of Buffer.from(bytes).toString('ascii').trimEnd().split('\n')) {
    const [encoded, rank] = line.split(' ');
    ranks.set(encoded, Number(rank));
  }
  fact(ranks.size === vocabSize[encoding], 'count_reference_tokenizer_changed');
  return ranks;
}

function countText(raw, encoding, ranks) {
  // These synthetic turns have no tokenizer control markers. Treat one as
  // evidence of a different fixture instead of measuring it as plain text.
  fact(!/<\|(?:endoftext|fim_prefix|fim_middle|fim_suffix|endofprompt)\|>/.test(raw), 'count_fixture_control_marker');
  let total = 0;
  let coveredCharacters = 0;
  for (const [piece] of raw.matchAll(pieces[encoding])) {
    coveredCharacters += piece.length;
    const bytes = Buffer.from(piece, 'utf8');
    fact(bytes.length <= 4096, 'count_fixture_token_piece_too_long');
    if (ranks.has(bytes.toString('base64'))) {
      total += 1;
      continue;
    }
    const starts = Array.from({ length: bytes.length + 1 }, (_, offset) => offset);
    for (;;) {
      let bestRank = Infinity;
      let mergeAt = -1;
      for (let index = 0; index < starts.length - 2; index += 1) {
        const rank = ranks.get(bytes.subarray(starts[index], starts[index + 2]).toString('base64'));
        if (rank < bestRank) {
          bestRank = rank;
          mergeAt = index + 1;
        }
      }
      if (mergeAt < 0) break;
      starts.splice(mergeAt, 1);
    }
    total += starts.length - 1;
  }
  fact(coveredCharacters === raw.length, 'count_reference_tokenization_incomplete');
  return total;
}

export function createCl100kWireCounter(tokenizerBytes) {
  const ranks = readTokenizer(tokenizerBytes, 'cl100k_base');
  return raw => countText(raw, 'cl100k_base', ranks);
}

function verifyCountedContext(arm, attempt, body, input, model, encoding, ranks) {
  const owner = JSON.parse(arm.ownerInspection);
  const reduction = owner.context_reduction;
  const prefix = body.messages?.slice(0, 2);
  fact(prefix?.length === 2 && prefix[0]?.role === 'system' && prefix[1]?.role === 'user'
    && prefix[1].content === input && prefix.every(row => typeof row.content === 'string' && row.tool_calls == null),
  'count_preparation_messages_changed');
  // World-state messages follow the two reducer rows. Rebuild their typed
  // serialization and accept it only when the runtime's own digest matches.
  const messages = prefix.map(({ role, content }) => ({ role, content }));
  const preparedSha256 = sha(JSON.stringify(messages));
  fact(owner.run_id === arm.runId && /^sha256:[a-f0-9]{64}$/.test(arm.agentRevision ?? '') && owner.agent_revision === arm.agentRevision
    && reduction?.final_messages === messages.length
    && reduction.final_sha256 === `sha256:${preparedSha256}` && reduction.protected_groups_preserved === true,
  'count_preparation_witness_changed');
  // In the production model-keyed count there are three role/separator
  // tokens per message and three reply-priming tokens on this plain fixture.
  const count = key => 3 + messages.reduce((total, row) => total + 3 + countText(row.content, key, ranks[key]), 0);
  const tokens = count(encoding);
  const other = encoding === 'o200k_base' ? 'cl100k_base' : 'o200k_base';
  fact(tokens !== count(other), 'count_fixture_does_not_distinguish_encodings');
  fact(tokens === reduction.final_tokens && attempt.compaction?.final_tokens === tokens
    && attempt.compaction.final_messages === messages.length, 'count_independent_context_count_changed');
  const [system] = messages;
  const policyRows = [...system.content.matchAll(/\[EFFECTIVE RUN POLICY\]\r?\n(\{[^\r\n]+\})/g)];
  fact(policyRows.length === 1, 'count_preparation_policy_unbound');
  const policy = JSON.parse(policyRows[0][1]);
  fact(policy.model?.provider_id === 'openai' && policy.model.model_id === model, 'count_preparation_policy_changed');
  const offset = policyRows[0].index + policyRows[0][0].length - policyRows[0][1].length;
  policy.model.model_id = '<fixture-model>';
  const comparableSystem = system.content.slice(0, offset) + JSON.stringify(policy)
    + system.content.slice(offset + policyRows[0][1].length);
  return { tokens, preparedSha256, pairedContextSha256: sha(JSON.stringify([comparableSystem, input])) };
}

function ownerAttempt(history, runId) {
  fact(history?.runId === runId && history.after === 0 && history.firstAvailableEventId === 1
    && history.gapReason === null && Array.isArray(history.events) && history.events.length > 0
    && history.events.every((row, index) => Number.isSafeInteger(row.eventId) && row.eventId > (history.events[index - 1]?.eventId ?? 0)),
  'count_owner_history_unavailable');
  const terminal = history.events.filter(({ eventName }) => ['agui.done', 'agui.error', 'agui.cancelled'].includes(eventName));
  fact(terminal.length === 1 && terminal[0] === history.events.at(-1) && terminal[0].eventName === 'agui.done'
    && terminal[0].data?.request_id === runId, 'count_owner_terminal_unexpected');
  const attempts = history.events.flatMap(({ eventName, data }) => {
    if (eventName !== 'agui.artifact' || data?.artifact_type !== 'attempt_manifest') return [];
    fact(data.request_id === runId && typeof data.content === 'string', 'count_attempt_owner_changed');
    const attempt = JSON.parse(data.content);
    fact(typeof attempt.attempt_id === 'string' && attempt.attempt_id === data.metadata?.attempt_id, 'count_attempt_owner_changed');
    return ['primary', 'retry', 'fallback'].includes(attempt.attempt_kind) ? [attempt] : [];
  });
  fact(attempts.length === 1 && attempts[0].attempt_kind === 'primary' && attempts[0].submission === 'submitted',
    'count_expected_one_submitted_attempt');
  return attempts[0];
}

async function readBody(response, contentType) {
  if (response.status !== 200 || !response.headers.get('content-type')?.startsWith(contentType) || !response.body) {
    await response.body?.cancel();
    fact(false, 'count_owner_response_unavailable');
  }
  const chunks = [];
  let bytes = 0;
  for await (const chunk of response.body) {
    bytes += chunk.length;
    fact(bytes <= 2 * 1024 * 1024, 'count_owner_response_too_large');
    chunks.push(chunk);
  }
  return new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks));
}

function requireLiveFinish(stream, runId) {
  fact(typeof stream === 'string' && Buffer.byteLength(stream) <= 2 * 1024 * 1024, 'count_live_run_unobserved');
  const finished = stream.split(/\r?\n\r?\n/).filter(frame => /^event: RUN_FINISHED$/m.test(frame));
  fact(finished.length === 1 && finished[0].split(/\r?\n/).some(line =>
    line.startsWith('data: ') && JSON.parse(line.slice(6)).runId === runId), 'count_live_run_did_not_finish');
}

/** An admitted host supplies a fresh candidate, session and independent
 * request and tracing observers. This uses the ordinary owner run entry. */
export async function captureContextTokenArm({ frozen, mode, baseUrl, providerBaseUrl, workspaceId, sessionId, agentId, input,
  readTokenCursor, readTokenServiceLog, readProviderCalls, signal }) {
  const expected = encodingFields[mode];
  const base = new URL(baseUrl);
  const provider = new URL(providerBaseUrl);
  const id = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
  fact(expected && [base, provider].every(url => url.protocol === 'http:' && ['127.0.0.1', '[::1]'].includes(url.hostname)
    && !url.username && !url.password && !url.search && !url.hash)
    && base.pathname === '/' && provider.pathname === '/v1'
    && [workspaceId, sessionId, agentId].every(value => typeof value === 'string' && id.test(value))
    && typeof input === 'string' && sha(input) === frozen.inputSha256, 'count_owner_scope_unbound');
  const model = `openai/${expected.wireModel}`;
  const requests = (path, accept, payload) => fetch(new URL(path, base), {
    method: payload ? 'POST' : 'GET', signal, redirect: 'error', credentials: 'omit', cache: 'no-store',
    headers: { Accept: accept, 'x-uar-workspace-id': workspaceId, ...(payload && { 'Content-Type': 'application/json' }) },
    ...(payload && { body: JSON.stringify(payload) }),
  });
  const providerReadback = await readBody(await requests('/api/uar/providers/enabled', 'application/json'), 'application/json');
  const enabled = JSON.parse(providerReadback);
  fact(enabled.default_id === 'openai' && isDeepStrictEqual(enabled.providers?.map(row =>
    [row.id, row.base_url, row.models?.map(item => item.id)]), [['openai', provider.href, [expected.wireModel]]]),
  'count_owned_provider_changed');
  const cursor = await readTokenCursor(signal);
  fact(Number.isSafeInteger(cursor) && cursor >= 0, 'count_trace_cursor_unavailable');
  const admission = JSON.parse(await readBody(await requests('/api/uar/runs', 'application/json', {
    agent_id: agentId, session_id: sessionId, input,
  }), 'application/json'));
  const runId = admission.run_id;
  fact(typeof runId === 'string' && id.test(runId) && admission.stream_url === `/api/uar/runs/${runId}/stream`,
    'count_admitted_run_changed');
  const runPath = `/api/uar/runs/${runId}`;
  const stream = await readBody(await requests(`${runPath}/stream?stream_mode=agui_spec`, 'text/event-stream'), 'text/event-stream');
  requireLiveFinish(stream, runId);
  const [ownerHistory, ownerInspection, tokenServiceLog, providerCalls] = await Promise.all([
    requests(`${runPath}/events?after=0`, 'application/json').then(response => readBody(response, 'application/json')),
    requests(runPath, 'application/json').then(response => readBody(response, 'application/json')),
    readTokenServiceLog(cursor, signal),
    readProviderCalls(runId, signal),
  ]);
  return { runId, model, stream, ownerHistory, ownerInspection, tokenServiceLog, providerCalls,
    providerInventorySha256: sha(providerReadback),
    venue: frozen.venue, attemptId: frozen.attemptId, contractDigest: frozen.contractDigest,
    candidateSourceSha256: frozen.candidateSourceSha256 };
}

function verifyArm(arm, mode, frozen, ranks) {
  const expected = encodingFields[mode];
  const destination = `openai/${expected.wireModel}`;
  fact(typeof arm?.runId === 'string' && arm.runId.length > 0 && arm.model === destination
    && arm.attemptId === frozen.attemptId && arm.candidateSourceSha256 === frozen.candidateSourceSha256
    && arm.venue === frozen.venue && arm.contractDigest === frozen.contractDigest, 'count_candidate_scope_changed');
  const { runtimeConfigSha256, agentReadbackSha256, providerInventorySha256 } = arm;
  fact([runtimeConfigSha256, agentReadbackSha256, providerInventorySha256].every(value => digest.test(value)),
    'count_configuration_evidence_unbound');
  requireLiveFinish(arm.stream, arm.runId);
  const attempt = ownerAttempt(JSON.parse(arm.ownerHistory), arm.runId);
  const wire = attempt.final_wire;
  fact(attempt.destination_model === destination && wire?.destination_model === destination,
    'count_destination_changed');

  const rows = arm.tokenServiceLog.filter(row => row.target?.endsWith('::uar::runtime::context::token_service')
    && row.fields?.message === 'Resolved token estimate encoding'
    && [destination, expected.wireModel].includes(row.fields.model));
  fact(rows.length > 0 && rows.every(({ fields }) => fields.token_encoding === expected.traceEncoding
    && fields.token_estimate_fallback === expected.fallback), 'count_model_encoding_changed');
  // Mapped message encoding and certainty about a destination's complete
  // wire framing are separate observations on this real provider route.
  fact(wire.count_quality === 'approximate' && wire.counting_revision === countingRevision && wire.fit_guarantee === false
    && isDeepStrictEqual(attempt.predicted_usage, { input_tokens: wire.counted_input_tokens,
      output_reserve: wire.reserved_output_tokens, quality: 'approximate', counting_revision: countingRevision }),
  'count_approximation_provenance_changed');
  fact(arm.providerCalls?.length === 1 && arm.providerCalls[0].path === '/v1/chat/completions'
    && arm.providerCalls[0].method === 'POST' && arm.providerCalls[0].runId === arm.runId,
  'count_provider_observation_changed');
  const raw = arm.providerCalls[0].rawBody;
  fact(typeof raw === 'string' && Buffer.byteLength(raw) > 0 && Buffer.byteLength(raw) <= 1024 * 1024
    && wire.serialized_request === true && wire.serialized_bytes === Buffer.byteLength(raw) && wire.serialized_sha256 === sha(raw),
  'count_wire_bytes_changed');
  const body = JSON.parse(raw);
  const input = body.messages?.findLast(row => row.role === 'user')?.content;
  const exactInput = typeof input === 'string' ? input
    : Array.isArray(input) && input.length === 1 && input[0]?.type === 'text' ? input[0].text : undefined;
  fact(body.model === expected.wireModel && typeof exactInput === 'string' && sha(exactInput) === frozen.inputSha256,
    'count_fixture_input_changed');
  const { tokens: contextTokens, preparedSha256, pairedContextSha256 } = verifyCountedContext(arm, attempt,
    body, exactInput, expected.wireModel, expected.encoding, ranks);
  const tokens = countText(raw, 'cl100k_base', ranks.cl100k_base);
  fact(tokens > 0 && wire.counted_input_tokens === tokens, 'count_independent_wire_count_changed');
  return { runId: arm.runId, model: arm.model, selectedEncoding: expected.traceEncoding,
    fallback: expected.fallback, countedContextTokens: contextTokens, countedInputTokens: tokens, countingRevision, fitGuarantee: false,
    preparedSha256, pairedContextSha256, runtimeConfigSha256, agentReadbackSha256, agentRevision: arm.agentRevision, providerInventorySha256,
    wireSha256: wire.serialized_sha256 };
}

/** Reconcile raw observations from two isolated real runs. The owner still
 * needs to supply both native captures and the pinned independent tokenizer. */
export function checkContextTokenCount({ frozen, mapped, unknown, tokenizer }) {
  fact(frozen?.scenarioId === scenarioId && frozen.attemptId === 'attempt-001' && ['macos', 'linux'].includes(frozen.venue)
    && [frozen.contractDigest, frozen.candidateSourceSha256, frozen.inputSha256].every(value => digest.test(value))
    && isDeepStrictEqual(frozen.tokenizerSha256, contextCountTokenizerSha256),
  'count_scope_unbound');
  const ranks = Object.fromEntries(Object.keys(contextCountTokenizerSha256).map(key => [key, readTokenizer(tokenizer[key], key)]));
  const known = verifyArm(mapped, 'mapped', frozen, ranks);
  const fallback = verifyArm(unknown, 'unknown', frozen, ranks);
  fact(known.runId !== fallback.runId && known.wireSha256 !== fallback.wireSha256, 'count_arms_reused');
  fact(known.pairedContextSha256 === fallback.pairedContextSha256, 'count_arms_not_comparable');
  return { venue: frozen.venue, scenarioId, mapped: known, unknown: fallback };
}

export function challengeContextTokenCount(capture) {
  const observation = checkContextTokenCount(capture);
  const rejections = [
    wire => { wire.count_quality = 'exact'; wire.fit_guarantee = true; },
    wire => { delete wire.counting_revision; },
  ].map(mutate => {
    const copy = structuredClone(capture);
    const history = JSON.parse(copy.unknown.ownerHistory);
    const event = history.events.find(({ eventName, data }) => eventName === 'agui.artifact'
      && data?.artifact_type === 'attempt_manifest' && JSON.parse(data.content).attempt_kind === 'primary');
    const manifest = JSON.parse(event.data.content);
    mutate(manifest.final_wire);
    event.data.content = JSON.stringify(manifest);
    copy.unknown.ownerHistory = JSON.stringify(history);
    try {
      checkContextTokenCount(copy);
    } catch (error) {
      fact(error.code === 'count_approximation_provenance_changed', 'count_control_wrong_rejection');
      return error.code;
    }
    fact(false, 'count_invalid_provenance_accepted');
  });
  return { ...observation, rejections };
}
