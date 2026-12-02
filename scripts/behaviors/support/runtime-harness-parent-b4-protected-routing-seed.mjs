import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, open } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { parentB4Inputs, phaseId } from './runtime-harness-parent-b4-admission.mjs';
import { graphBuildObservationPath } from './runtime-harness-parent-b4-graph-builds.mjs';

const producer = 'scripts/behaviors/support/runtime-harness-parent-b4-protected-routing-seed.mjs';
const runtimeFixture = 'scripts/acceptance/fixtures/dedicated-runtime.mjs';
const inputDirectory = `.kbd-orchestrator/phases/${phaseId}/evidence/preflight/protected-routing-inputs`;
const buildDirectory = `target/${phaseId}/b4-build`;
const rootStart = 'macos/controller/b4-case-routing';
const identifier = /^[A-Za-z0-9_-]{1,128}$/;
const inputDigests = {
  'R-05': 'c691876a80d8add10658a7c1c0f4f0d02dc28e538a390f8961ca89f791e9af0b',
  'R-06': 'f46e6efedb9b6086f17b7000abb3d6bdbcf30eab5a5a9b3680684ff8f87bef03',
};

export async function openProtectedRoutingSeed({ root, venue, scenarioId, physicalStart, databaseImage, signal }) {
  signal.throwIfAborted();
  assert.ok(Object.hasOwn(inputDigests, scenarioId) && ['macos', 'linux'].includes(venue)
    && physicalStart === rootStart && process.platform === (venue === 'macos' ? 'darwin' : 'linux') && process.arch === 'x64',
  'Protected routing seed is outside its native B4 case');
  const source = parentB4Inputs(root);
  assert.equal(root, process.cwd(), 'The protected store fixture changed candidate mounts');
  assert.equal(source.ownedPath(producer), fileURLToPath(import.meta.url));
  const { approved, schedule } = source.readPlan();
  const { fixture, freeze, verifyInput } = source.admit(approved);
  verifyInput(producer);
  verifyInput(runtimeFixture);
  verifyInput('scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs');
  verifyInput('scripts/acceptance/fixtures/flint-forge-uar-db.sh');
  const reservationId = `${venue}/${scenarioId}/unshared-predicate-actions`;
  assert.ok(schedule.starts.find(row => row.id === physicalStart)?.reservations.some(row => row.id === reservationId),
    'Protected routing seed has no adopted native reservation');
  const grants = fixture.protectedRoutingStores?.filter(row => row.reservationId === reservationId);
  assert.equal(grants?.length, 1, 'The frozen B4 fixture did not grant one exact protected store write');
  const [grant] = grants;
  const input = { path: `${inputDirectory}/${scenarioId}.json`, sha256: inputDigests[scenarioId] };
  assert.deepEqual([grant.physicalStart, grant.producer, grant.operation, grant.input, grant.databaseImage],
    [physicalStart, producer, 'insert-one-disposable-session', input, databaseImage]);
  assert.ok(/^unix:\/\/\/[^\s?#]+$/.test(grant.docker?.host ?? '')
    && /^[a-f0-9-]{36}$/.test(grant.docker?.daemonId ?? ''), 'The isolated PostgreSQL daemon has no exact qualification');
  const { messages, input: followUp, scenarioId: materializedScenario } = JSON.parse(verifyInput(input.path, input.sha256));
  assert.equal(materializedScenario, scenarioId);
  assert.deepEqual(messages.map(({ role }) => role), ['user', 'assistant', 'tool', 'tool', 'assistant']);
  assert.deepEqual(messages[1].tool_calls.map(({ id }) => id), messages.slice(2, 4).map(({ tool_call_id }) => tool_call_id));

  async function executable(commandId, expectedPath) {
    const { kind, lineage, observation } = source.readJson(graphBuildObservationPath(venue, commandId));
    const command = freeze.packet.find(row => row.id === commandId);
    assert.equal(kind, 'uar.b4-native-build-observation/v1');
    assert.deepEqual(lineage, { venue, attemptId: fixture.attemptId, contractDigest: fixture.contractDigest,
      candidateSourceSha256: fixture.candidateSourceSha256 });
    assert.deepEqual([observation.physicalStart, observation.argv, observation.cwd, observation.exitCode, observation.signal,
      observation.childSettled, observation.artifactPath], [`${venue}/${commandId}`, command.argv, command.cwd, 0, null, true, expectedPath]);
    const path = source.ownedPath(expectedPath);
    const hash = createHash('sha256');
    for await (const chunk of createReadStream(path, { signal })) hash.update(chunk);
    assert.equal(hash.digest('hex'), observation.artifactSha256, 'The executable differs from the settled and staged build');
    return path;
  }
  const postgresId = venue === 'macos' ? 'macos-build-postgres' : 'build-postgres';
  const [uarBinary, identityProxyBinary] = await Promise.all([
    executable(postgresId, `${buildDirectory}/receipts/postgres-runtime-${venue}`),
    executable('build-external-identity-provider', `${buildDirectory}/${venue}/identity/debug/uar-jwt-proxy`),
  ]);

  // This reservation can open one disposable store for the frozen attempt.
  // Keep the claim on partial setup or an uncertain write for B4 reconciliation.
  const receiptDirectory = source.ownedPath(`${buildDirectory}/receipts`);
  const stat = await lstat(receiptDirectory);
  assert.ok(stat.isDirectory() && stat.uid === process.getuid() && (stat.mode & 0o077) === 0,
    'Protected routing requires the private B4 receipt directory');
  signal.throwIfAborted();
  const storeId = randomUUID();
  const claim = await open(`${receiptDirectory}/protected-routing-store-${venue}-${scenarioId}.started.json`, 'wx', 0o600);
  try {
    await claim.writeFile(JSON.stringify({ reservationId, physicalStart, attemptId: fixture.attemptId,
      candidateSourceSha256: fixture.candidateSourceSha256, contractDigest: fixture.contractDigest, input,
      store: { id: storeId, name: `uar-bdd-postgres-${storeId.slice(0, 8)}`, label: `uar.kbd.routing-store=${storeId}`,
        docker: grant.docker, image: databaseImage } }) + '\n');
    await claim.sync();
  } finally {
    await claim.close();
  }

  let insertAttempted = false;
  return { storeId, docker: grant.docker, uarBinary, identityProxyBinary,
    bind(base, sql) {
      return async ({ workspaceId, bootstrapSessionId }) => {
        signal.throwIfAborted();
        assert.ok([workspaceId, bootstrapSessionId].every(id => typeof id === 'string' && identifier.test(id)));
        assert.equal(insertAttempted, false, 'A protected seed insertion has already been attempted');
        insertAttempted = true;
        const ownerRead = sessionId => fetch(new URL(`/api/uar/sessions/${sessionId}`, base), {
          redirect: 'error', credentials: 'omit', signal,
          headers: { Accept: 'application/json', 'x-uar-workspace-id': workspaceId },
        });
        const bootstrap = await ownerRead(bootstrapSessionId);
        assert.equal(bootstrap.status, 200, 'Verified owner bootstrap session is unavailable');
        const { id, owner_id: ownerId } = await bootstrap.json();
        assert.ok(id === bootstrapSessionId && typeof ownerId === 'string' && ownerId.startsWith('v1:k:') && ownerId.length <= 1024,
          'The owner bootstrap did not resolve a verified principal');
        const sessionId = randomUUID();
        const storageId = `principal-session:${Buffer.byteLength(ownerId)}:${ownerId}:${sessionId}`;
        const createdAt = new Date().toISOString();
        const messageMetadata = Object.fromEntries(messages.map((_, index) => [index, { message_id: randomUUID(), run_id: null,
          client_turn_id: null, created_at: createdAt, status: 'complete' }]));
        const session = { id: sessionId, owner_id: ownerId, messages, message_metadata: messageMetadata,
          system_prompt: null, created_at: createdAt, last_activity: createdAt };
        // Rust's Session Message serializer emits these fields in this order.
        // Reconstruct the occurrence digest from the original input and IDs.
        const occurrences = messages.map(({ role, content, tool_call_id, tool_calls }, index) => [index, true,
          messageMetadata[index].message_id, { role, content, ...(tool_call_id && { tool_call_id }),
            ...(tool_calls && { tool_calls: tool_calls.map(({ id, type, function: { name, arguments: args } }) =>
              ({ id, type, function: { name, arguments: args } })) }) }]);
        const expectedSealSha256 = createHash('sha256').update(JSON.stringify([ownerId, sessionId, occurrences])).digest('hex');
        const encode = value => `convert_from(decode('${Buffer.from(value).toString('hex')}', 'hex'), 'UTF8')`;
        const key = encode(storageId);
        // The only mutation is a fresh INSERT with no conflict update. An uncertain insert is never retried.
        assert.equal(sql(`INSERT INTO sessions (id, data, created_at, updated_at)
          VALUES (${key}, (${encode(JSON.stringify(session))})::jsonb, NOW(), NOW()) RETURNING id;`), storageId);
        const observe = () => {
          const stored = JSON.parse(sql(`SELECT data FROM sessions WHERE id = ${key};`));
          const storedMessages = stored.messages.slice(0, messages.length);
          const messageIds = Object.keys(messageMetadata).map(key => stored.message_metadata[key]?.message_id);
          assert.deepEqual([stored.id, stored.owner_id, storedMessages], [sessionId, ownerId, messages]);
          assert.deepEqual(messageIds, Object.values(messageMetadata).map(row => row.message_id));
          const seal = stored.protected_history;
          if (seal) assert.deepEqual([seal.owner_id, seal.session_id, seal.prefix_len, seal.prefix_sha256],
            [ownerId, sessionId, messages.length, expectedSealSha256]);
          const orderedIds = stored.messages.map((_, index) => stored.message_metadata[index]?.message_id ?? null);
          const appended = stored.messages.slice(messages.length).map(({ role, content }, index) => ({ role,
            messageId: orderedIds[messages.length + index], runId: stored.message_metadata[messages.length + index]?.run_id,
            contentSha256: createHash('sha256').update(JSON.stringify(content)).digest('hex') }));
          return { prefixSha256: createHash('sha256').update(JSON.stringify([storedMessages, messageIds])).digest('hex'),
            recordCount: stored.messages.length, recordsSha256: createHash('sha256').update(JSON.stringify([stored.messages, orderedIds])).digest('hex'),
            messageIds, appended, expectedSealSha256, sealedPrefixSha256: seal?.prefix_sha256, sealedRecordCount: seal?.prefix_len,
            sealedAgentRevision: seal?.agent_revision, sealedGrantSha256: seal?.grant_sha256 };
        };
        const before = observe();
        assert.equal(before.sealedPrefixSha256, undefined, 'The fixture must leave protected history enrollment to UAR');
        const cold = await ownerRead(sessionId);
        assert.equal(cold.status, 200, 'The normal owner read did not cold-load the protected seed');
        const loaded = await cold.json();
        assert.deepEqual([loaded.id, loaded.owner_id, loaded.messages], [sessionId, ownerId, messages]);
        assert.deepEqual(Object.keys(messageMetadata).map(key => loaded.message_metadata[key]?.message_id), before.messageIds);
        return { ownerId, sessionId, followUp, before, observe };
      };
    },
  };
}
