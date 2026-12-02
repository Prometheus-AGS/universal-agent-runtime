import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { graphBuildInputs } from './runtime-harness-parent-b4-graph-builds.mjs';
import { readFrontendBuildReceipt } from './runtime-harness-parent-b4-frontend-build.mjs';
import { coverageCommandId, coverageOutputs, coverageTranscripts, runProfile03Predecessor } from './runtime-harness-parent-b4-coverage.mjs';
import { contextCountTokenizerSha256 } from './runtime-harness-parent-b4-context-count.mjs';

const contextFeature = 'scripts/behaviors/features/runtime-harness-parent-b4-context.feature';
const feature = 'scripts/behaviors/features/runtime-harness-parent-b4-profiles.feature';
const graphFeature = 'scripts/behaviors/features/runtime-harness-parent-b4-graph.feature';
const routingFeature = 'scripts/behaviors/features/routing-exact-choice.feature';
const routingSteps = 'scripts/behaviors/steps/routing-exact-choice.steps.mjs';
const routingStreamSteps = 'scripts/behaviors/steps/routing-stream-interruption.steps.mjs';
const routingOwner = 'scripts/behaviors/support/runtime-harness-parent-b4-routing-owner.mjs';
const promptAudit = 'scripts/behaviors/support/runtime-harness-parent-b4-prompt-audit.mjs';
const protectedRoutingOracle = 'scripts/behaviors/support/runtime-harness-parent-b4-protected-routing-oracle.mjs';
const protectedRoutingSeed = 'scripts/behaviors/support/runtime-harness-parent-b4-protected-routing-seed.mjs';
const protectedRoutingJournals = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-journals.mjs';
const graphReplay = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-replay.mjs';
const graphCancel = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-cancel-case.mjs';
const graphTrace = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-trace.mjs';
const graphDenial = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-denial.mjs';
const graphAccounting = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-accounting.mjs';
const graphResume = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-resume.mjs';
const specProfile = 'scripts/behaviors/support/runtime-harness-parent-b4-spec-profile.mjs';
const coverage = 'scripts/behaviors/support/runtime-harness-parent-b4-coverage.mjs';
const historicalRouting = 'scripts/behaviors/support/runtime-harness-parent-b4-historical-routing.mjs';
const buildPath = 'target/runtime-harness-gap-closure/b4-build';
const coverageControlKey = 'PROFILE-03/control/coverage-falsifiers';
const exactDigest = /^[a-f0-9]{64}$/;
const graphCase = 'b4-case-graph';
const contextCase = 'b4-case-context';
const routingCase = 'b4-case-routing';
const exactRoutingCase = 'b4-case-routing-exact';
const exactRoutingControl = 'b4-control-routing-exact';
const graphBuildSource = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs';
const routingSources = [
  routingOwner,
  'scripts/acceptance/fixtures/dedicated-runtime.mjs',
  'scripts/behaviors/support/capability-fixture.mjs',
  'scripts/behaviors/support/deferred-mcp-peers.mjs',
  graphBuildSource,
  'scripts/behaviors/support/runtime-harness-parent-b4-stream-observer.mjs',
  'tests/fixtures/collaboration/agent-definition.json',
  'tests/fixtures/collaboration/package-manifest.json',
  'tests/fixtures/collaboration/deployment-binding.json',
];
const routingStreamSources = [
  'scripts/acceptance/fixtures/dedicated-runtime.mjs', graphBuildSource,
  'scripts/behaviors/support/runtime-harness-parent-b4-stream-peer.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-stream-observer.mjs',
];
const routingImageInput = {
  path: 'scripts/behaviors/fixtures/capability-dispatch/synthetic.png',
  sha256: 'abb052a97dde1d814840e556c20b348009f7eb10dbc6d9998145b211a4234bc3',
};
const routingCatalogInput = {
  path: 'catalog/provider_catalog.json',
  sha256: 'ea7e74b3ba7d335e5710aec713e88972aa18825512f2c16030b9aeab95694276',
};
export const routingContract = {
  path: '.kbd-orchestrator/phases/runtime-harness-gap-closure/acceptance-contract.json',
  sha256: 'b2878c3836ac887b0468e61e67e9a0828c0371ba3e9c8e7ff89d7c094265b75c',
};
const contextCount = 'scripts/behaviors/support/runtime-harness-parent-b4-context-case.mjs';
const contextNative = 'scripts/behaviors/support/runtime-harness-parent-b4-context-native.mjs';
const contextOracle = 'scripts/behaviors/support/runtime-harness-parent-b4-context-count.mjs';
const contextMediaCase = 'scripts/behaviors/support/runtime-harness-parent-b4-context-media-case.mjs';
const contextMediaSources = ['context-media', 'context-media-host', 'context-media-native', 'context-media-peer',
  'context-media-resume', 'context-media-roster'].map(name => `scripts/behaviors/support/runtime-harness-parent-b4-${name}.mjs`);
const contextTerminalCase = 'scripts/behaviors/support/runtime-harness-parent-b4-context-terminal-case.mjs';
const contextTerminalOracle = 'scripts/behaviors/support/runtime-harness-parent-b4-context-terminal.mjs';
const contextTokenizers = Object.fromEntries(Object.entries(contextCountTokenizerSha256).map(([name, sha256]) =>
  [name, { path: `${buildPath}/context-tokenizers/${name}.tiktoken`, sha256 }]));
function caseReportInputs(commandId) {
  const base = `${buildPath}/receipts/${commandId}`;
  return { caseGuard: `${base}.guard.json`, caseJson: `${base}.json`, caseMessages: `${base}.ndjson` };
}
const graphCaseInputs = caseReportInputs(graphCase);
const contextCaseInputs = caseReportInputs(contextCase);
const graphReplaySources = [
  'scripts/acceptance/fixtures/dedicated-runtime.mjs',
  'scripts/behaviors/runtime-harness-parent-b4-graph-worker.mjs',
  'scripts/behaviors/support/deferred-mcp-peers.mjs',
  graphBuildSource,
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-cancel.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-cancel-peer.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-journals.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-launch.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-native-case.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-peer.mjs',
  'scripts/behaviors/support/runtime-harness-parent-b4-graph-supervisor.mjs',
];

const phasePath = '.kbd-orchestrator/phases/runtime-harness-gap-closure';
const protectedRoutingCorpus = (scenarioId, sha256) => ({
  path: `${phasePath}/evidence/preflight/protected-routing-inputs/${scenarioId}.json`, sha256,
});
export const historicalRoutingCommands = [
  exactRoutingCase, exactRoutingControl, 'b4-case-routing', 'b4-control-routing', 'b4-case-admission', 'b4-control-admission',
];
const historicalSources = {
  historicalBinding: {
    path: `${phasePath}/evidence/execute/harness-governed-evaluation/2.3/pre-b4-reproduction-binding.json`,
    sha256: '4be5656267c3ac72b3138c12ffe68949682ad855174927446a046a3940a0e77b',
  },
  historicalDecision: {
    path: `${phasePath}/evidence/execute/harness-governed-evaluation/3.1/historical-routing-authority-event.json`,
    sha256: '5e3a8339decf6df5f19bf408207a8b593f073c61c768ca06093bf7bd0e87795f',
  },
  historicalProposal: {
    path: `${phasePath}/b4-historical-routing-disposition.draft.json`,
    sha256: 'bb21f7ecc23c68f7e5664b46421d0ea973e695d20e269fda6c8b559bc180f9a8',
  },
};
const historicalInputNames = [...Object.keys(historicalSources), ...historicalRoutingCommands.flatMap(command =>
  ['guard', 'json', 'messages'].map(kind => `${command}.${kind}`))];

export const specProfileInputs = {
  specReadback: {
    path: `${phasePath}/b4-spec-stage-readback.json`,
    sha256: '8521d403777800160a2cdb2a3e5f0be17eb98924c75a7e45e273ffaaf62273ca',
  },
  specVerification: {
    path: `${phasePath}/evidence/spec-verification.json`,
    sha256: '2e8accb89a2216b6c1e9889771ef0f66b6932f56b0571febdc794d397f075f19',
  },
  priorExecuteHandoff: {
    path: '.kbd-orchestrator/phases/skills-a2ui-library-and-runtime-observability/children/agui-a2ui-selection-architecture/children/handle-readiness-diagnostic-zero-length-ping/handoffs/execute.handoff.json',
    sha256: '75481309842d3934321224d24b6e9797988f3d56cc57bccbfcbcb896811afa82',
  },
};

export const sourcePaths = [contextFeature, feature, graphFeature, routingFeature];
export const stepPaths = ['scripts/behaviors/steps/runtime-harness-parent-b4.steps.mjs', routingSteps, routingStreamSteps];
export const evidenceMediaType = 'application/vnd.uar.b4-observation+json';

export const bindings = {
  'R-01/case/local-exact-choice': {
    commandId: exactRoutingCase, uri: routingFeature, expandedName: 'The selected model serves the next governed request',
    module: routingSteps, dependencies: [...routingSources, routingContract.path], inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-02/case/local-exact-choice': {
    commandId: exactRoutingCase, uri: routingFeature, expandedName: 'A model excluded by policy receives no request',
    module: routingSteps, dependencies: [...routingSources, routingContract.path], inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-01/control/local-exact-choice': {
    commandId: exactRoutingControl, uri: routingFeature, expandedName: 'A completed answer from the wrong provider fails acceptance',
    module: routingSteps, inputs: Object.keys(caseReportInputs(exactRoutingCase)), predecessor: exactRoutingCase,
  },
  'R-02/control/local-exact-choice': {
    commandId: exactRoutingControl, uri: routingFeature, expandedName: 'A generic unavailable error or provider dispatch fails acceptance',
    module: routingSteps, inputs: Object.keys(caseReportInputs(exactRoutingCase)), predecessor: exactRoutingCase,
  },
  'ROUTE-HIST-01/case/preferred-cooldown': {
    commandId: 'b4-case-routing', uri: routingFeature,
    expandedName: 'The first eligible fallback serves the run without a send to the cooled primary',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'ROUTE-HIST-01/control/preferred-cooldown': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The same preferred route succeeds while the primary is healthy',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'ROUTE-HIST-02/case/protected-fallback-fit': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A later fitting fallback receives the saved tool results intact',
    module: routingSteps, dependencies: [...routingSources, contextOracle],
    inputs: ['macos', 'corpus', 'cl100k_base'], predecessor: 'mac-builds', extraFrozenInputs: {
      corpus: protectedRoutingCorpus('R-05', 'c691876a80d8add10658a7c1c0f4f0d02dc28e538a390f8961ca89f791e9af0b'),
      cl100k_base: contextTokenizers.cl100k_base,
    },
  },
  'ROUTE-HIST-02/control/protected-fallback-fit': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A fallback result cannot hide a wrong order, reason, send or missing record',
    module: routingSteps, inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'ROUTE-HIST-04/case/policy-refusal': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'The exact choice refuses a policy-blocked model without substitution',
    module: routingSteps, inputs: Object.keys(caseReportInputs(exactRoutingCase)), predecessor: exactRoutingCase,
  },
  'ROUTE-HIST-04/case/unknown-choice': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'The exact choice refuses a missing model without substitution',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'ROUTE-HIST-04/control/policy-refusal': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The historical policy refusal rejects a generic refusal or a foreign send',
    module: routingSteps, inputs: Object.keys(caseReportInputs(exactRoutingCase)), predecessor: exactRoutingCase,
  },
  'ROUTE-HIST-04/control/unknown-choice': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The historical missing-model refusal rejects a generic refusal or a foreign send',
    module: routingSteps, inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'ROUTE-HIST-07/case/semantic-cut': {
    commandId: 'b4-case-routing', uri: routingFeature,
    expandedName: 'An interrupted implicit run retains its answer without fallback',
    module: routingStreamSteps, dependencies: routingStreamSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'ROUTE-HIST-07/control/semantic-cut': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'An implicit run can fall back before committing an answer',
    module: routingStreamSteps, dependencies: routingStreamSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'PROMPT-01/case/redacted-turn-manifest': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'Owners can inspect a completed turn without seeing protected prompt text',
    module: routingSteps, dependencies: [promptAudit, ...routingSources, ...graphReplaySources, 'scripts/acceptance/fixtures/embedding-stub.mjs'],
    inputs: Object.keys(graphBuildInputs), predecessor: 'graph-venue-builds',
  },
  'PROMPT-01/control/redacted-turn-manifest': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'Turn evidence rejects a missing policy or exposed prompt text',
    module: routingSteps, dependencies: [promptAudit, routingOwner, graphReplay],
    inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'PROMPT-02/case/fallback-preparation': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A compatible fallback prepares the same request with its own settings and limits',
    module: routingSteps, dependencies: [...routingSources, contextOracle], inputs: ['macos', 'cl100k_base'],
    predecessor: 'mac-builds', extraFrozenInputs: { cl100k_base: contextTokenizers.cl100k_base },
  },
  'PROMPT-02/control/fallback-preparation': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A fallback receipt cannot borrow the primary preparation',
    module: routingSteps, inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'PROMPT-04/case/lookalike': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A verified connection with a lookalike model name cannot inherit family settings',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'PROMPT-04/control/profiled': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The matched exact profile authorizes the family settings',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'PROMPT-05/case/missing-section': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'The selected profile refuses a missing required prompt section before dispatch',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'PROMPT-05/case/unsupported-role': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'The selected profile refuses an unsupported protected role before dispatch',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'PROMPT-05/control/valid': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The same selected route sends the turn with a valid exact profile',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-03/case/preferred-cooldown': {
    commandId: 'b4-case-routing', uri: routingFeature,
    expandedName: 'The healthy fallback serves the run while the preferred provider is in cooldown',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-03/control/preferred-cooldown': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The preferred provider serves the matching run while healthy',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-05/case/protected-history': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A larger eligible model receives the same saved tool results',
    module: routingSteps, dependencies: [...routingSources, protectedRoutingSeed, protectedRoutingOracle, protectedRoutingJournals, contextOracle],
    inputs: ['corpus', 'cl100k_base'], extraFrozenInputs: {
      corpus: protectedRoutingCorpus('R-05', 'c691876a80d8add10658a7c1c0f4f0d02dc28e538a390f8961ca89f791e9af0b'),
      cl100k_base: contextTokenizers.cl100k_base,
    },
  },
  'R-06/case/protected-history': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'An oversized saved conversation is refused without losing records',
    module: routingSteps, dependencies: [...routingSources, protectedRoutingSeed, protectedRoutingOracle, protectedRoutingJournals, contextOracle],
    inputs: ['corpus', 'cl100k_base'], extraFrozenInputs: {
      corpus: protectedRoutingCorpus('R-06', 'f46e6efedb9b6086f17b7000abb3d6bdbcf30eab5a5a9b3680684ff8f87bef03'),
      cl100k_base: contextTokenizers.cl100k_base,
    },
  },
  'R-05/control/protected-history': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A truncated copy cannot count as a successful fallback',
    module: routingSteps, dependencies: [protectedRoutingOracle, contextOracle, graphReplay],
    inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'R-06/control/protected-history': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The same policy serves the fitting conversation and refuses overflow',
    module: routingSteps, dependencies: [protectedRoutingOracle, contextOracle, graphReplay],
    inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'R-07/case/zero-cost': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A zero cost ceiling refuses an otherwise available priced run',
    module: routingSteps, dependencies: routingSources,
    inputs: ['macos', 'catalog', 'contract'], predecessor: 'mac-builds',
    extraFrozenInputs: { catalog: routingCatalogInput, contract: routingContract },
  },
  'R-08/case/root-deadline': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A zero execution allowance refuses the run before either provider receives it',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-08/control/root-deadline': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'The same route completes with a positive execution allowance',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-11/case/unregistered-exact-choice': {
    commandId: 'b4-case-routing', uri: routingFeature,
    expandedName: 'An unregistered explicit model is refused before either peer receives the request',
    module: routingSteps, dependencies: routingSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-11/control/unregistered-exact-choice': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A known registered explicit model is accepted by the retained routing proof',
    module: routingSteps, inputs: Object.keys(caseReportInputs(exactRoutingCase)), predecessor: exactRoutingCase,
  },
  'R-12/case/semantic-cut': {
    commandId: 'b4-case-routing', uri: routingFeature,
    expandedName: 'An interrupted explicit run retains its answer without replay',
    module: routingStreamSteps, dependencies: routingStreamSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-12/control/semantic-cut': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'An explicit run can retry before committing an answer',
    module: routingStreamSteps, dependencies: routingStreamSources, inputs: ['macos'], predecessor: 'mac-builds',
  },
  'R-13/case/tenant-source': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'A tenant policy refuses an explicit model before either provider sees the run',
    module: routingSteps, dependencies: routingSources, inputs: ['macos', 'contract'], predecessor: 'mac-builds',
    extraFrozenInputs: { contract: routingContract },
  },
  'R-13/control/tenant-source': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A healthy denied model cannot be mistaken for an unavailable model or a fallback',
    module: routingSteps, inputs: [...Object.keys(caseReportInputs(routingCase)), 'contract'], predecessor: routingCase,
    extraFrozenInputs: { contract: routingContract },
  },
  'R-14/case/tenant-source': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'Tenant policy routes an implicit turn to the permitted model',
    module: routingSteps, dependencies: routingSources, inputs: ['macos', 'contract'], predecessor: 'mac-builds',
    extraFrozenInputs: { contract: routingContract },
  },
  'R-14/control/tenant-source': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'A successful alternative requires a tenant exclusion of the healthy preferred model',
    module: routingSteps, inputs: [...Object.keys(caseReportInputs(routingCase)), 'contract'], predecessor: routingCase,
    extraFrozenInputs: { contract: routingContract },
  },
  'MAN-02/case/retry-manifests': {
    commandId: routingCase, uri: routingFeature,
    expandedName: 'The owner can trace a failed opening, its retry and the successful fallback',
    module: routingSteps, dependencies: [...routingSources, contextOracle],
    inputs: ['macos', 'cl100k_base'], predecessor: 'mac-builds', extraFrozenInputs: { cl100k_base: contextTokenizers.cl100k_base },
  },
  'MAN-02/control/retry-manifests': {
    commandId: 'b4-control-routing', uri: routingFeature,
    expandedName: 'Retry evidence rejects missing attempts, duplicate identities and borrowed usage',
    module: routingSteps, inputs: Object.keys(caseReportInputs(routingCase)), predecessor: routingCase,
  },
  'R-04/case/retained-image': {
    commandId: 'b4-case-admission', uri: routingFeature,
    expandedName: 'A follow-up keeps the original image and reaches a model with vision',
    module: routingSteps, dependencies: routingSources,
    inputs: ['macos', 'image'], predecessor: 'mac-builds', extraFrozenInputs: { image: routingImageInput },
  },
  'R-04/control/retained-image': {
    commandId: 'b4-control-admission', uri: routingFeature,
    expandedName: 'A matching text-only follow-up reaches the preferred model',
    module: routingSteps, dependencies: routingSources,
    inputs: ['macos', 'image'], predecessor: 'mac-builds', extraFrozenInputs: { image: routingImageInput },
  },
  'CTX-HIST-01/case/native-counts': {
    commandId: contextCase,
    uri: contextFeature,
    expandedName: 'Known and unknown models preserve honest token counts on Mac and Linux',
    module: contextCount,
    dependencies: [...graphReplaySources, graphReplay, contextNative, contextOracle],
    inputs: [...Object.keys(graphBuildInputs), ...Object.keys(contextTokenizers)],
    predecessor: 'graph-venue-builds',
    extraFrozenInputs: contextTokenizers,
  },
  'CTX-HIST-01/control/counting-falsifiers': {
    commandId: 'b4-control-context',
    uri: contextFeature,
    expandedName: 'Context evidence rejects a false exact count or missing counting revision',
    module: contextCount,
    dependencies: [contextOracle, graphReplay],
    inputs: [...Object.keys(contextCaseInputs), ...Object.keys(contextTokenizers)],
    predecessor: contextCase,
    extraFrozenInputs: contextTokenizers,
  },
  'CTX-HIST-02/case/native-media-roster': {
    commandId: contextCase,
    uri: contextFeature,
    expandedName: 'Protected images reach the provider only with a trusted counting bound',
    module: contextMediaCase,
    dependencies: [...graphReplaySources, graphReplay, contextNative, ...contextMediaSources,
      'scripts/behaviors/support/capability-fixture.mjs'],
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'CTX-HIST-02/control/media-falsifiers': {
    commandId: 'b4-control-context',
    uri: contextFeature,
    expandedName: 'Protected image evidence rejects invented effects and substituted ToolLoop steps',
    module: contextMediaCase,
    dependencies: [graphReplay, ...contextMediaSources],
    inputs: Object.keys(contextCaseInputs),
    predecessor: contextCase,
  },
  'CTX-HIST-03/case/native-terminal': {
    commandId: contextCase,
    uri: contextFeature,
    expandedName: 'A shortened terminal display preserves the original output for follow-up',
    module: contextTerminalCase,
    dependencies: [...graphReplaySources, graphReplay, contextNative, contextTerminalOracle,
      'scripts/behaviors/support/runtime-harness-parent-b4-context-terminal-native.mjs'],
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'CTX-HIST-03/control/terminal-falsifiers': {
    commandId: 'b4-control-context',
    uri: contextFeature,
    expandedName: 'Terminal evidence rejects a shortened receipt or a substituted follow-up',
    module: contextTerminalCase,
    dependencies: [graphReplay, contextTerminalOracle],
    inputs: Object.keys(contextCaseInputs),
    predecessor: contextCase,
  },
  'CTX-HIST-04/case/native-terminal': {
    commandId: contextCase,
    uri: contextFeature,
    expandedName: 'Terminal output within policy reaches storage display and follow-up unchanged',
    module: contextTerminalCase,
    dependencies: [...graphReplaySources, graphReplay, contextNative, contextTerminalOracle,
      'scripts/behaviors/support/runtime-harness-parent-b4-context-terminal-native.mjs'],
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'CTX-HIST-04/control/terminal-falsifiers': {
    commandId: 'b4-control-context',
    uri: contextFeature,
    expandedName: 'In-policy terminal evidence rejects byte changes and false truncation',
    module: contextTerminalCase,
    dependencies: [graphReplay, contextTerminalOracle],
    inputs: Object.keys(contextCaseInputs),
    predecessor: contextCase,
  },
  'GRAPH-01/case/native-trace': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'An owner can trace one completed child tool call on both native venues',
    module: graphTrace,
    dependencies: graphReplaySources,
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-01/control/trace-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Trace evidence rejects a wrong parent a changed iteration and a privacy disclosure',
    module: graphTrace,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'GRAPH-02/case/native-replay': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'An owner reconnects to the same failed graph run on both native venues',
    module: graphReplay,
    dependencies: graphReplaySources,
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-02/control/replay-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Reconnect evidence rejects an extra terminal or graph dispatch',
    module: graphReplay,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'GRAPH-03/case/native-denial': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'Operator and governing policy denials prevent actual tool effects',
    module: graphDenial,
    dependencies: graphReplaySources,
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-03/control/denial-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Denial evidence rejects an absent proposal or hidden tool dispatch',
    module: graphDenial,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'GRAPH-04/case/native-accounting': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'Graph limits account for root and child work and preserve uncertain reservations',
    module: graphAccounting,
    dependencies: graphReplaySources,
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-04/control/accounting-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Accounting rejects misattributed usage and premature reservation release',
    module: graphAccounting,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'GRAPH-05/case/native-cancellation': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'An owner cancels held local and remote graph work on both native venues',
    module: graphCancel,
    dependencies: graphReplaySources,
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-05/control/cancellation-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Cancellation rejects a later send and a false claim of remote cleanup',
    module: graphCancel,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'GRAPH-06/case/native-resume': {
    commandId: graphCase,
    uri: graphFeature,
    expandedName: 'A protected checkpoint resumes delivery without repeating the completed tool',
    module: graphResume,
    dependencies: [...graphReplaySources, 'catalog/provider_catalog.json'],
    inputs: Object.keys(graphBuildInputs),
    predecessor: 'graph-venue-builds',
  },
  'GRAPH-06/control/resume-falsifiers': {
    commandId: 'b4-control-graph',
    uri: graphFeature,
    expandedName: 'Checkpoint evidence rejects a repeated effect or skipped delivery',
    module: graphResume,
    inputs: Object.keys(graphCaseInputs),
    predecessor: graphCase,
  },
  'PROFILE-04/case/disposition-and-current-evidence': {
    commandId: 'b4-case-profiles',
    uri: feature,
    expandedName: 'The historical failures remain unknown and current behavior has separate evidence',
    module: historicalRouting,
    inputs: historicalInputNames,
    predecessor: 'historical-routing',
  },
  'PROFILE-06/case/spec-readback': {
    commandId: 'b4-case-profiles',
    uri: feature,
    expandedName: 'The Spec-stage record proves artifact verification only',
    module: specProfile,
    inputs: Object.keys(specProfileInputs),
    pinnedInputs: specProfileInputs,
  },
  [coverageControlKey]: {
    commandId: 'b4-control-profiles',
    uri: feature,
    expandedName: 'Misleading scope and coverage measurements are rejected',
    module: coverage,
    dependencies: ['scripts/behaviors/support/runtime-harness-parent-b4-frontend-build.mjs'],
    inputs: ['frontendScope', ...Object.keys(coverageOutputs), 'historicalVitest', 'historicalManifest'],
    predecessor: coverageCommandId,
  },
  'PROFILE-04/control/disposition-falsifiers': {
    commandId: 'b4-control-profiles',
    uri: feature,
    expandedName: 'Guessed historical results and incomplete current evidence are rejected',
    module: historicalRouting,
    inputs: historicalInputNames,
    predecessor: 'historical-routing',
  },
  'PROFILE-06/control/spec-falsifiers': {
    commandId: 'b4-control-profiles',
    uri: feature,
    expandedName: 'Stronger certification claims contradict the frozen Spec-stage record',
    module: specProfile,
    inputs: Object.keys(specProfileInputs),
    pinnedInputs: specProfileInputs,
  },
};

export const bindingPaths = [...new Set(Object.values(bindings).flatMap(({ module, dependencies = [] }) => [module, ...dependencies]))];

export function bindingKey({ scenarioId, mode, variantId }) {
  return `${scenarioId}/${mode}/${variantId}`;
}

function requireCoverageOutputBindings(inputs) {
  for (const [name, path] of Object.entries(coverageOutputs)) {
    assert.deepEqual(inputs[name], { path, predecessor: coverageCommandId }, 'Unexpected frontend coverage producer input');
  }
}

export function runFrozenCoveragePredecessor({ root, fixture, commands, physicalStart, predecessorEvidence, readFrozenInput,
  readPredecessor, runOwned, signal }) {
  const binding = bindings[coverageControlKey];
  const variants = fixture.commands[binding.commandId]?.variants?.filter(variant => bindingKey(variant) === coverageControlKey);
  assert.equal(variants?.length, 1, 'The direct coverage root needs its unique frozen control binding');
  const [{ inputs }] = variants;
  assert.deepEqual(Object.keys(inputs).sort(), [...binding.inputs].sort(), 'Invalid frontend oracle input names');
  requireCoverageOutputBindings(inputs);
  const command = commands.find(({ id }) => id === coverageCommandId);
  readFrontendBuildReceipt({ venue: 'macos', fixture, commands, evidence: predecessorEvidence, read: readPredecessor });
  return runProfile03Predecessor({ root, fixture, command, physicalStart, inputs, frontendBuild: predecessorEvidence,
    readFrozenInput, runOwned, signal });
}

function historicalInputs(inputs, fixture, readInput, readPredecessor) {
  for (const [name, expected] of Object.entries(historicalSources)) {
    assert.deepEqual(inputs[name], expected, 'The reviewed historical source binding changed');
    readInput(expected.path, expected.sha256);
  }
  const resolved = { ...historicalSources };
  for (const command of historicalRoutingCommands) {
    const base = `${buildPath}/receipts/${command}`;
    const guardPath = `${base}.guard.json`;
    assert.deepEqual(inputs[`${command}.guard`], { path: guardPath, predecessor: command }, 'Unexpected routing guard predecessor');
    const guardBytes = readPredecessor(guardPath);
    const guard = JSON.parse(guardBytes);
    assert.deepEqual([guard.commandId, guard.attempt, guard.contractDigest, guard.candidateSourceSha256, guard.disposition],
      [command, fixture.attempt, fixture.contractDigest, fixture.candidateSourceSha256, 'RECONCILED_CHILD'],
      'An earlier routing command lacks a reconciled same-attempt guard receipt');
    resolved[`${command}.guard`] = { path: guardPath, sha256: createHash('sha256').update(guardBytes).digest('hex') };
    for (const [kind, path] of [['json', `${base}.json`], ['messages', `${base}.ndjson`]]) {
      const report = guard.reports?.[kind];
      assert.deepEqual(inputs[`${command}.${kind}`], { path, predecessor: command }, 'Unexpected routing report predecessor');
      assert.ok(report?.path === path && exactDigest.test(report.sha256), 'The routing guard omitted its exact report digest');
      readPredecessor(path, report.sha256);
      resolved[`${command}.${kind}`] = { path, sha256: report.sha256 };
    }
  }
  return resolved;
}

export function evidenceInputs(variant, fixture, commands, readInput, readPredecessor) {
  const key = bindingKey(variant);
  const binding = Object.hasOwn(bindings, key) ? bindings[key] : null;
  assert.ok(binding, 'Missing reviewed producer and oracle');
  assert.deepEqual(Object.keys(variant.inputs).sort(), [...binding.inputs].sort(), 'Invalid oracle input names');
  if (binding.pinnedInputs) assert.deepEqual(variant.inputs, binding.pinnedInputs, 'The retained oracle input identity changed');
  const extra = binding.extraFrozenInputs ?? {};
  for (const [name, input] of Object.entries(extra)) {
    assert.deepEqual(variant.inputs[name], input, 'The frozen supplemental input identity changed');
    readInput(input.path, input.sha256);
  }
  if (binding.predecessor === 'historical-routing') return historicalInputs(variant.inputs, fixture, readInput, readPredecessor);
  if (['graph-venue-builds', 'mac-builds'].includes(binding.predecessor)) {
    const venues = binding.predecessor === 'mac-builds' ? ['macos'] : Object.keys(graphBuildInputs);
    const builds = Object.fromEntries(venues.map(venue => {
      const input = graphBuildInputs[venue];
      assert.deepEqual(variant.inputs[venue], input, 'Unexpected native graph build predecessor');
      const sha256 = createHash('sha256').update(readPredecessor(input.path)).digest('hex');
      return [venue, { path: input.path, sha256 }];
    }));
    return { ...builds, ...extra };
  }
  if ([graphCase, contextCase, exactRoutingCase, routingCase].includes(binding.predecessor)) {
    const commandId = binding.predecessor;
    const caseInputs = caseReportInputs(commandId);
    for (const [name, path] of Object.entries(caseInputs)) {
      assert.deepEqual(variant.inputs[name], { path, predecessor: commandId }, 'Unexpected guarded case predecessor input');
    }
    const bytes = readPredecessor(caseInputs.caseGuard);
    const guard = JSON.parse(bytes);
    assert.deepEqual([guard.commandId, guard.attempt, guard.contractDigest, guard.candidateSourceSha256, guard.disposition],
      [commandId, fixture.attempt, fixture.contractDigest, fixture.candidateSourceSha256, 'RECONCILED_CHILD'],
      'Controls require the reconciled same-attempt case report');
    const inputs = { caseGuard: { path: caseInputs.caseGuard, sha256: createHash('sha256').update(bytes).digest('hex') } };
    for (const [name, kind] of [['caseJson', 'json'], ['caseMessages', 'messages']]) {
      const path = caseInputs[name];
      const report = guard.reports?.[kind];
      assert.ok(report?.path === path && exactDigest.test(report.sha256), 'The case guard omitted the report digest');
      readPredecessor(path, report.sha256);
      inputs[name] = { path, sha256: report.sha256 };
    }
    return { ...inputs, ...extra };
  }
  const resolved = {};
  for (const [name, input] of Object.entries(variant.inputs)) {
    if (binding.predecessor && Object.hasOwn(coverageOutputs, name)) continue;
    assert.ok(exactDigest.test(input.sha256), 'A frozen oracle input requires an exact digest');
    readInput(input.path, input.sha256);
    resolved[name] = { path: input.path, sha256: input.sha256 };
  }
  if (!binding.predecessor) return resolved;

  // The fixture freezes acquisition identities. Raw outputs are sealed only after the earlier direct root.
  requireCoverageOutputBindings(variant.inputs);
  const descriptor = readPredecessor(coverageOutputs.frontendRun);
  const run = JSON.parse(descriptor);
  const coverageCommand = commands.find(({ id }) => id === coverageCommandId);
  assert.ok(coverageCommand, 'Missing exact frontend producer command');
  assert.deepEqual([
    run.commandId, run.physicalStart, run.attemptId, run.contractDigest, run.candidateSourceSha256, run.argv, run.cwd,
  ], [coverageCommandId, `local/${coverageCommandId}`, fixture.attemptId, fixture.contractDigest, fixture.candidateSourceSha256,
    coverageCommand.argv, coverageCommand.cwd], 'Frontend coverage observation differs from the exact adopted predecessor');
  readFrontendBuildReceipt({ venue: 'macos', fixture, commands, evidence: run.frontendBuild, read: readPredecessor });
  resolved.frontendBuild = { ...run.frontendBuild };
  for (const [name, path] of Object.entries(coverageTranscripts)) {
    const transcript = run.transcripts?.[name];
    assert.ok(transcript?.path === path && exactDigest.test(transcript.sha256), 'The frontend host observation omitted its raw transcript');
    readPredecessor(path, transcript.sha256);
  }
  resolved.frontendRun = {
    path: coverageOutputs.frontendRun,
    sha256: createHash('sha256').update(descriptor).digest('hex'),
  };
  for (const [name, digest] of [['frontendTests', run.testsSha256], ['frontendCoverage', run.coverageSha256]]) {
    assert.ok(exactDigest.test(digest), 'The frontend host observation omitted a raw output digest');
    const path = coverageOutputs[name];
    readPredecessor(path, digest);
    resolved[name] = { path, sha256: digest };
  }
  return resolved;
}
