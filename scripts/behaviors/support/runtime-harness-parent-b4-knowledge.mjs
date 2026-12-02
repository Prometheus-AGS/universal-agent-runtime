import { Buffer } from 'node:buffer';
import { createHash } from 'node:crypto';
import { constants } from 'node:fs';
import { open } from 'node:fs/promises';
import { isAbsolute } from 'node:path';
import { URL } from 'node:url';
import { isDeepStrictEqual, TextDecoder } from 'node:util';

const MAX_BYTES = 1024 * 1024;
const UUID = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
const DIGEST = /^[0-9a-f]{64}$/;
const TERMINAL_EVENTS = new Set(['agui.done', 'agui.error', 'agui.cancelled']);
const AUXILIARY_ATTEMPTS = new Set(['classifier', 'summary', 'knowledge_claims', 'graph_router']);
const sha = value => createHash('sha256').update(value).digest('hex');
const hasShape = (value, pattern) => typeof value === 'string' && pattern.test(value);
const id = value => hasShape(value, UUID);
const isDigest = value => hasShape(value, DIGEST);
const snippet = row => Array.from(row.content).slice(0, 240).join('');

function requireEvidence(condition, code) {
  if (!condition) throw Object.assign(new Error(`knowledge hybrid: ${code}`), { code });
}

function parseJson(bytes) {
  try {
    return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes));
  } catch {
    requireEvidence(false, 'invalid_evidence_json');
  }
}

async function readAttachment(input, signal) {
  requireEvidence(typeof input?.path === 'string' && isAbsolute(input.path) && isDigest(input.sha256),
    'unbound_attachment');
  signal?.throwIfAborted();
  const handle = await open(input.path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const info = await handle.stat();
    requireEvidence(info.isFile() && info.size > 0 && info.size <= MAX_BYTES, 'attachment_size');
    const bytes = Buffer.alloc(info.size + 1);
    let offset = 0;
    while (offset < bytes.length) {
      signal?.throwIfAborted();
      const { bytesRead } = await handle.read(bytes, offset, bytes.length - offset, offset);
      if (bytesRead === 0) break;
      offset += bytesRead;
    }
    const raw = bytes.subarray(0, offset);
    requireEvidence(offset === info.size && sha(raw) === input.sha256, 'attachment_digest');
    return raw;
  } finally {
    await handle.close();
  }
}

function vectorParameters(scope) {
  requireEvidence(id(scope?.kbId) && typeof scope.query === 'string' && scope.query.trim().length > 0
    && scope.query.length <= 512 && Number.isInteger(scope.widerLimit) && scope.widerLimit >= 3
    && scope.widerLimit <= 20 && Number.isFinite(scope.minScore) && scope.minScore >= 0
    && scope.minScore <= 1, 'vector_scope');
}

function ownerRequest({ baseUrl, workspaceId, signal }) {
  const origin = new URL(baseUrl);
  requireEvidence(['http:', 'https:'].includes(origin.protocol)
    && ['127.0.0.1', '[::1]'].includes(origin.hostname) && origin.port
    && origin.pathname === '/' && !origin.username && !origin.password && !origin.search && !origin.hash
    && hasShape(workspaceId, /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/) && signal, 'owned_endpoint_scope');
  return async (path, payload) => {
    const response = await globalThis.fetch(new URL(path, origin), {
      method: payload === undefined ? 'GET' : 'POST',
      body: payload === undefined ? undefined : JSON.stringify(payload),
      headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId,
        ...(payload === undefined ? {} : { 'Content-Type': 'application/json' }) },
      redirect: 'error',
      signal,
    });
    if (response.status !== 200 || !response.body) {
      await response.body?.cancel();
      requireEvidence(false, 'owner_readback_refused');
    }
    const chunks = [];
    let size = 0;
    for await (const chunk of response.body) {
      size += chunk.length;
      requireEvidence(size <= MAX_BYTES, 'owner_readback_size');
      chunks.push(chunk);
    }
    return Buffer.concat(chunks, size);
  };
}

// The admitted host owns the immutable uploaded documents and calls this before the browser sends the turn.
export async function captureKnowledgeHybridVectorReadback({ baseUrl, workspaceId, scope, signal }) {
  vectorParameters(scope);
  const request = ownerRequest({ baseUrl, workspaceId, signal });
  const path = `/api/knowledge/${scope.kbId}`;
  const search = limit => request(`${path}/search`, { query: scope.query, limit, min_score: scope.minScore });
  const knowledgeBase = await request(path);
  const vectorTopTwo = await search(2);
  const vectorWider = await search(scope.widerLimit);
  return { knowledgeBase, vectorTopTwo, vectorWider };
}

// The run ID comes from the admitted browser response after the turn settles.
export function captureKnowledgeHybridOwnerEvents({ baseUrl, workspaceId, runId, signal }) {
  requireEvidence(id(runId), 'owner_run_scope');
  const request = ownerRequest({ baseUrl, workspaceId, signal });
  return request(`/api/uar/runs/${runId}/events`);
}

function compareVectorReadbacks(scope, knowledgeBase, topTwo, wider) {
  const { ownerKey, embedding, a: referenceA, b: referenceB, c: referenceC } = scope;
  requireEvidence(typeof ownerKey === 'string' && ownerKey.length > 0 && ownerKey.length <= 512
    && embedding?.backend === 'fastembed' && typeof embedding.model === 'string' && embedding.model.length > 0
    && Number.isSafeInteger(embedding.dimension) && embedding.dimension > 0, 'ingestion_scope');
  requireEvidence(knowledgeBase?.id === scope.kbId && knowledgeBase.config?.retrieval_top_k === 2
    && Number.isFinite(knowledgeBase.config?.retrieval_min_score)
    && Math.fround(knowledgeBase.config.retrieval_min_score) === Math.fround(scope.minScore)
    && isDeepStrictEqual(knowledgeBase.config?.indexed_embedding, embedding), 'knowledge_base_readback');
  requireEvidence([referenceA, referenceB, referenceC].every(ref => id(ref?.documentId)
    && isDigest(ref.contentSha256) && Number.isSafeInteger(ref.index) && ref.index >= 0)
    && referenceA.documentId === referenceB.documentId && Math.abs(referenceA.index - referenceB.index) === 1
    && referenceA.documentId !== referenceC.documentId
    && new Set([referenceA.contentSha256, referenceB.contentSha256, referenceC.contentSha256]).size === 3,
  'frozen_chunk_scope');
  function vectorRow(row) {
    const metadata = row?.metadata;
    requireEvidence(id(row?.document_id) && typeof row.content === 'string' && Number.isFinite(row.score)
      && Math.fround(row.score) >= Math.fround(scope.minScore) && id(metadata?.ingestion_generation)
      && Number.isSafeInteger(metadata.index) && metadata.index >= 0
      && isDeepStrictEqual(metadata.embedding_space, embedding), 'vector_row_identity');
    // IngestionJob::chunk_id derives the physical ID. The public search omits it.
    const position = Buffer.alloc(8);
    position.writeBigUInt64BE(BigInt(metadata.index));
    const key = `${Buffer.byteLength(ownerKey)}:${ownerKey}:${row.document_id}`;
    const hex = createHash('sha256').update(key).update(metadata.ingestion_generation).update(position)
      .digest('hex').slice(0, 32);
    const chunkId = hex.replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, '$1-$2-$3-$4-$5');
    return { documentId: row.document_id, chunkId, generation: metadata.ingestion_generation,
      index: metadata.index, score: row.score, content: row.content, contentSha256: sha(row.content) };
  }
  requireEvidence(Array.isArray(topTwo?.results) && topTwo.results.length === 2 && Array.isArray(wider?.results)
    && wider.results.length >= 3 && wider.results.length <= scope.widerLimit, 'vector_width');
  const top = topTwo.results.map(vectorRow);
  const expanded = wider.results.map(vectorRow);
  const sameChunk = (row, ref) => row.documentId === ref.documentId && row.index === ref.index
    && row.contentSha256 === ref.contentSha256;
  const matchingNeighbors = expanded.filter(row => sameChunk(row, referenceB));
  const [a, c] = top;
  const [b] = matchingNeighbors;
  requireEvidence(sameChunk(a, referenceA) && sameChunk(c, referenceC)
    && isDeepStrictEqual(top, expanded.slice(0, 2)) && matchingNeighbors.length === 1
    && a.score > c.score && c.score > b.score && b.generation === a.generation
    && new Set(expanded.map(row => row.chunkId)).size === expanded.length,
  'vector_witness_not_discriminating');
  return { a, b, c, widerRank: expanded.indexOf(b) + 1 };
}

function only(items, code) {
  requireEvidence(items.length === 1, code);
  return items[0];
}

function ownerArtifacts(events, runId, type) {
  return events.events.filter(event => event.eventName === 'agui.artifact'
    && event.data?.request_id === runId && event.data.artifact_type === type).map(event => event.data);
}

function compareAttempt(scope, { a, b, c }, events, wireBytes) {
  const wire = parseJson(wireBytes);
  const wireSha256 = sha(wireBytes);
  requireEvidence(typeof scope.wireModel === 'string' && wire?.model === scope.wireModel
    && Array.isArray(wire.messages) && wire.messages.findLast(row => row?.role === 'user')?.content === scope.query,
  'wire_run_input');
  requireEvidence(id(scope.runId) && events?.runId === scope.runId && events?.after === 0
    && events?.gapReason === null && Array.isArray(events.events),
  'incomplete_owner_events');
  const terminal = only(events.events.filter(event => TERMINAL_EVENTS.has(event.eventName)
    && event.data?.request_id === scope.runId), 'terminal_observation');
  requireEvidence(terminal.eventName === 'agui.done', 'terminal_observation');
  const attempts = ownerArtifacts(events, scope.runId, 'attempt_manifest')
    .map(event => ({ event, manifest: parseJson(Buffer.from(event.content)) }));
  // The frozen witness is a tool-free answer. A failed submission can carry the
  // same retrieval, but only the completed answer is the source of the assessment.
  const { event, manifest } = only(attempts.filter(({ manifest }) => manifest?.outcome === 'completed'
    && !AUXILIARY_ATTEMPTS.has(manifest.attempt_kind)), 'completed_answer_unmatched');
  requireEvidence(manifest.final_wire?.serialized_sha256 === wireSha256, 'wire_attempt_unmatched');
  const adjacency = manifest.knowledge_document_adjacency;
  requireEvidence(id(manifest.attempt_id) && event.metadata?.attempt_id === manifest.attempt_id
    && event.artifact_id === `attempt-manifest-${scope.runId}-${manifest.attempt_id}`
    && manifest.submission === 'submitted' && ['primary', 'retry', 'fallback'].includes(manifest.attempt_kind)
    && manifest.final_wire.serialized_bytes === wireBytes.length
    && adjacency?.method === 'document_adjacency_rrf' && adjacency.attempt_id === manifest.attempt_id
    && Array.isArray(adjacency.results) && adjacency.results.length === 2, 'attempt_identity');
  const seed = only(adjacency.results.filter(row => row.chunk_id === a.chunkId), 'seed_rank_missing');
  const hit = only(adjacency.results.filter(row => row.chunk_id === b.chunkId), 'neighbor_rank_missing');
  requireEvidence(seed.vector_rank === 1 && seed.graph_rank === null && seed.seed_chunk_id === null
    && hit.vector_rank === null && hit.graph_rank === 1 && hit.seed_chunk_id === a.chunkId
    && isDeepStrictEqual([seed.fused_rank, hit.fused_rank].sort(), [1, 2]), 'adjacency_rank_mismatch');

  requireEvidence(typeof scope.sourceName === 'string' && scope.sourceName.length > 0
    && !/[\r\n]/.test(scope.sourceName) && Array.isArray(manifest.fragments), 'fragment_scope');
  requireEvidence([a, b, c].every(row => snippet(row).trim())
    && new Set([a, b, c].map(snippet)).size === 3, 'non_discriminating_source_snippets');
  const lines = [{ row: a, rank: seed.fused_rank }, { row: b, rank: hit.fused_rank }]
    .sort((left, right) => left.rank - right.rank)
    .map(({ row, rank }) => `[${rank}] (${scope.sourceName}) ${snippet(row)}`);
  const body = ('[RELEVANT KNOWLEDGE]\n'
    + 'Cite sources you use with their bracketed number, e.g. `[1]`, matching the list below.\n'
    + lines.join('\n')).trim();
  const fragmentSha256 = sha(`system\0memory_and_retrieval\0${body.replaceAll('\r\n', '\n')}`);
  const fragment = only(manifest.fragments.filter(row => row.id === 'retrieved.rag' && row.source === 'host.knowledge'),
    'knowledge_fragment_missing');
  const escape = value => value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
  const exactBlock = `<uar-retrieved-content>\n${escape(body)}\n</uar-retrieved-content>`;
  const systems = wire.messages.filter(row => row?.role === 'system' && typeof row.content === 'string');
  requireEvidence(fragment.authority === 'retrieved' && fragment.content_hash === fragmentSha256
    && adjacency.prepared_fragment_hash === fragmentSha256
    && systems.reduce((count, row) => count + row.content.split(exactBlock).length - 1, 0) === 1
    && systems.every(row => !row.content.includes(escape(snippet(c)))), 'knowledge_wire_fragment_mismatch');
  const neighborRank = { chunk_id: hit.chunk_id, vector_rank: hit.vector_rank, graph_rank: hit.graph_rank,
    seed_chunk_id: hit.seed_chunk_id, fused_rank: hit.fused_rank };
  return { hit: neighborRank, attemptId: manifest.attempt_id, wireSha256, fragmentSha256 };
}

function compareCitation(scope, b, events, hit) {
  const citationEvents = events.events.filter(event => event.eventName === 'agui.rag_citations'
    && event.data?.request_id === scope.runId);
  const citation = only(citationEvents.flatMap(event => event.data.citations).filter(row => row.chunk_id === b.chunkId),
    'neighbor_citation_missing');
  requireEvidence(citation.document_id === b.documentId && citation.document_name === scope.sourceName
    && citation.knowledge_base_id === scope.kbId && citation.marker === hit.fused_rank, 'neighbor_citation_identity');
  const artifact = only(ownerArtifacts(events, scope.runId, 'knowledge_claim_assessment'), 'claim_assessment_missing');
  const assessment = parseJson(Buffer.from(artifact.content));
  requireEvidence(assessment?.verdict === 'supported' && Array.isArray(assessment.claims)
    && artifact.metadata?.producer_run_id === scope.runId, 'claim_assessment_scope');
  const sourceSpan = only(assessment.claims.filter(claim => claim.verdict === 'supported')
    .flatMap(claim => claim.evidence).filter(row => row.chunk_id === b.chunkId
      && row.advisory_relation === 'supports'), 'neighbor_source_span_missing');
  const { byte_start: from, byte_end: to, quote } = sourceSpan;
  const submittedSourceBytes = Buffer.from(snippet(b));
  requireEvidence(sourceSpan.document_id === b.documentId && sourceSpan.knowledge_base_id === scope.kbId
    && sourceSpan.marker === citation.marker && sourceSpan.source_version === scope.sourceVersion
    && typeof scope.sourceVersion === 'string' && scope.sourceVersion.length > 0 && sourceSpan.superseded === false
    && Number.isSafeInteger(from) && Number.isSafeInteger(to) && from >= 0 && to > from
    && to <= submittedSourceBytes.length && typeof quote === 'string'
    && submittedSourceBytes.subarray(from, to).equals(Buffer.from(quote))
    && citation.snippet === quote && sha(quote) === scope.quoteSha256, 'neighbor_quote_mismatch');
  return { byteStart: from, byteEnd: to, sha256: scope.quoteSha256, sourceVersion: sourceSpan.source_version };
}

function verifyReadbacks({ scope, knowledgeBase, topTwo, wider, events, wire }) {
  vectorParameters(scope);
  const observed = compareVectorReadbacks(scope, knowledgeBase, topTwo, wider);
  const attempt = compareAttempt(scope, observed, events, wire);
  const quote = compareCitation(scope, observed.b, events, attempt.hit);
  const chunk = ({ documentId, chunkId, generation, index, score, contentSha256 }) =>
    ({ documentId, chunkId, generation, index, score, contentSha256 });
  return {
    runId: scope.runId,
    knowledgeBaseId: scope.kbId,
    vector: { topTwo: [chunk(observed.a), chunk(observed.c)], widerNeighborRank: observed.widerRank },
    neighbor: chunk(observed.b),
    embedding: scope.embedding,
    minScore: scope.minScore,
    attempt,
    quote,
  };
}

function requireRejection(code, evaluate) {
  try {
    evaluate();
  } catch (error) {
    if (error.code === code) return code;
    throw error;
  }
  requireEvidence(false, 'altered_evidence_accepted');
}

function challengeReadbacks(original, observation) {
  const { scope, events, wire } = original;
  const changedRank = globalThis.structuredClone(events);
  const attempt = ownerArtifacts(changedRank, scope.runId, 'attempt_manifest')
    .find(artifact => artifact.metadata?.attempt_id === observation.attempt.attemptId);
  const manifest = JSON.parse(attempt.content);
  const neighbor = manifest.knowledge_document_adjacency.results.find(row => row.chunk_id === observation.neighbor.chunkId);
  neighbor.vector_rank = observation.vector.widerNeighborRank;
  attempt.content = JSON.stringify(manifest);

  const failedAnswer = structuredClone(events);
  const failedAttempt = ownerArtifacts(failedAnswer, scope.runId, 'attempt_manifest')
    .find(artifact => artifact.metadata?.attempt_id === observation.attempt.attemptId);
  const failedManifest = JSON.parse(failedAttempt.content);
  failedManifest.outcome = 'stream_failed';
  failedAttempt.content = JSON.stringify(failedManifest);

  const changedSource = globalThis.structuredClone(events);
  const artifact = only(ownerArtifacts(changedSource, scope.runId, 'knowledge_claim_assessment'), 'claim_assessment_missing');
  const assessment = JSON.parse(artifact.content);
  const claimSource = assessment.claims.filter(claim => claim.verdict === 'supported').flatMap(claim => claim.evidence).find(row =>
    row.chunk_id === observation.neighbor.chunkId && row.advisory_relation === 'supports');
  claimSource.source_version = `${claimSource.source_version}-changed`;
  artifact.content = JSON.stringify(assessment);

  return [
    requireRejection('adjacency_rank_mismatch', () => verifyReadbacks({ ...original, events: changedRank })),
    requireRejection('completed_answer_unmatched', () => verifyReadbacks({ ...original, events: failedAnswer })),
    requireRejection('neighbor_quote_mismatch', () => verifyReadbacks({ ...original, events: changedSource })),
    requireRejection('wire_attempt_unmatched', () => verifyReadbacks({ ...original, wire: Buffer.concat([wire, Buffer.from('\n')]) })),
  ];
}

// Supporting KNOWLEDGE-01 evidence only. The enclosing case owns the full K01–K12 and browser observations.
export async function verifyKnowledgeHybrid({ inputs, mode, signal }) {
  requireEvidence(mode === 'case' || mode === 'control', 'hybrid_mode');
  const [scope, knowledgeBase, topTwo, wider, events, wire] = await Promise.all([
    'hybridScope', 'hybridKnowledgeBase', 'hybridVectorTopTwo', 'hybridVectorWider', 'hybridOwnerEvents',
    'hybridProviderWire',
  ].map(async name => {
    const bytes = await readAttachment(inputs[name], signal);
    return name === 'hybridProviderWire' ? bytes : parseJson(bytes);
  }));
  const readbacks = { scope, knowledgeBase, topTwo, wider, events, wire };
  const observation = verifyReadbacks(readbacks);
  return mode === 'case' ? observation : { observation, rejections: challengeReadbacks(readbacks, observation) };
}
