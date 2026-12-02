import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { startMcpPeer } from './deferred-mcp-peers.mjs';

const markerPattern = /^[A-Za-z0-9_-]{1,96}$/;
const toolName = 'replay_lookup';
const serverName = 'b4replay';
const qualifiedTool = `${serverName}__${toolName}`;
const tools = [{
  name: toolName,
  description: 'Read a value from the dedicated graph replay fixture',
  inputSchema: {
    type: 'object', required: ['marker'], additionalProperties: false,
    properties: { marker: { type: 'string' } },
  },
  annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false },
}];

function callDigest(issuingRun, callId) {
  return createHash('sha256').update(issuingRun).update('\0').update(callId).digest('hex');
}

function resolveCall(events, runId, callId) {
  const receipt = events.filter(({ eventName, data }) => {
    if (eventName !== 'agui.runtime.step' || data?.status !== 'tool_succeeded'
      || data.request_id !== runId || data.graph?.run_id !== runId || typeof data.tool?.run_id !== 'string') return false;
    return data.tool.call_id === callDigest(data.tool.run_id, callId);
  });
  assert.equal(receipt.length, 1, 'The owned tool effect requires one matching native completion');
  const { graph, tool } = receipt[0].data;
  if (tool.run_id !== runId) {
    assert.ok(events.some(({ eventName, data }) => eventName.startsWith('agui.subagent.')
      && data?.request_id === runId && data.lifecycle?.child_run_id === tool.run_id
      && data.lifecycle.child_thread_id === tool.child_thread_id && isDeepStrictEqual(data.lifecycle.graph, graph)),
    'The tool effect does not belong to an observed child of the root');
  }
  return { nodeId: graph.node_id, iteration: graph.iteration, nativeCallId: tool.call_id, issuingRunId: tool.run_id };
}

export async function startGraphAccountingToolPeer({ expectedCalls, onEffect }) {
  const byMarker = new Map(expectedCalls.map(({ marker, callId }) => [marker, callId]));
  assert.equal(byMarker.size, expectedCalls.length, 'Graph accounting fixture reuses a tool marker');
  const effects = [];
  let captureFailed = false;
  const peer = await startMcpPeer(tools, (name, args) => {
    assert.ok(name === toolName && byMarker.has(args.marker) && isDeepStrictEqual(args, { marker: args.marker }),
      'Unexpected graph accounting tool invocation');
    return `Observed ${args.marker}`;
  }, {
    maxEvents: 128,
    recordExchange(request, response) {
      const callId = byMarker.get(request.params?.arguments?.marker);
      if (!callId || request.params?.name !== toolName || response.result?.isError !== false
        || effects.some(row => row.callId === callId)) {
        captureFailed = true;
        return;
      }
      effects.push({ callId, ...onEffect(callId), request, response });
    },
    recordCaptureFailure() { captureFailed = true; },
  });
  return {
    url: peer.url, serverName, qualifiedTool,
    async close() {
      await peer.close();
      assert.ok(!captureFailed && peer.activeRequests() === 0, 'Graph accounting peer failed to settle');
    },
    bindEffects(events, runId) {
      assert.ok(!captureFailed && peer.activeRequests() === 0 && effects.length === expectedCalls.length,
        'Graph accounting peer did not witness all admitted tool effects');
      return effects.map(row => ({ ...row, ...resolveCall(events, runId, row.callId) }));
    },
  };
}

// Start exactly one dedicated peer for this replay arm, before admitting the
// run. Keep the transport open for both captures so a later call is visible.
export async function startGraphReplayToolPeer({ venue, attemptId, marker, resultMarker = marker, callId = null }) {
  assert.ok(['macos', 'linux'].includes(venue) && markerPattern.test(attemptId)
    && typeof marker === 'string' && markerPattern.test(marker)
    && typeof resultMarker === 'string' && markerPattern.test(resultMarker)
    && (callId === null || (typeof callId === 'string' && markerPattern.test(callId))), 'Invalid graph MCP fixture selector');
  const expectedArguments = { marker };
  const exchanges = [];
  let captureFailure = false;
  let selectedRun;
  let lastObservedCount;
  const peer = await startMcpPeer(tools, (name, args) => {
    assert.ok(callId !== null && name === toolName && isDeepStrictEqual(args, expectedArguments), 'Unexpected graph tool call');
    return `Observed ${resultMarker}`;
  }, {
    maxEvents: 64,
    recordExchange(request, response) {
      // A foreign or malformed call is a failed capture. Never retain its body.
      if (captureFailure || exchanges.length >= 8 || callId === null || request.jsonrpc !== '2.0'
        || request.params?.name !== toolName || !isDeepStrictEqual(request.params.arguments, expectedArguments)
        || response.result?.isError !== false || !['string', 'number'].includes(typeof request.id)) {
        captureFailure = true;
        return;
      }
      exchanges.push({ request: { jsonrpc: request.jsonrpc, id: request.id, method: request.method,
        params: { name: request.params.name, arguments: structuredClone(request.params.arguments) } }, response });
    },
    recordCaptureFailure() { captureFailure = true; },
  });
  return {
    url: peer.url,
    serverName,
    qualifiedTool,
    async close() {
      await peer.close();
      if (lastObservedCount !== undefined) {
        assert.ok(!captureFailure && peer.activeRequests() === 0 && exchanges.length === lastObservedCount,
          'The graph tool journal changed after its last capture');
      }
    },
    async readEffects({ venue: observedVenue, attemptId: observedAttempt, runId, events, signal }) {
      signal.throwIfAborted();
      assert.ok(observedVenue === venue && observedAttempt === attemptId && (!selectedRun || selectedRun === runId),
        'Graph tool capture crossed a venue, attempt, or run');
      selectedRun = runId;
      assert.ok(!captureFailure && peer.activeRequests() === 0, 'The graph tool peer has an incomplete exchange');
      const expectedCount = callId === null ? 0 : 1;
      assert.equal(exchanges.length, expectedCount, 'Unexpected count of actual graph tool effects');
      if (callId === null) assert.ok(!events.some(({ eventName, data }) => eventName === 'agui.runtime.step' && data.tool != null),
        'The no-tool graph arm reported a native tool attempt');
      const effects = exchanges.map(({ request, response }, index) => ({
        ...resolveCall(events, runId, callId), runId, request, response, effectId: `mcp-effect-${index + 1}`,
      }));
      lastObservedCount = exchanges.length;
      return { venue, attemptId, runId, sealed: true, effects: structuredClone(effects) };
    },
  };
}
