import { isDeepStrictEqual } from 'node:util';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, readFileSync, realpathSync } from 'node:fs';
import { isAbsolute, resolve } from 'node:path';
import { homedir } from 'node:os';

export const phaseId = 'runtime-harness-gap-closure';
export const focusedRoutingPhaseId = 'uar-verification-simplification';
const parentPhasePath = `.kbd-orchestrator/phases/${phaseId}`;
const focusedPhasePath = '.kbd-orchestrator/phases/uar-post-lifecycle-verification-readiness/children/uar-verification-simplification';
const parentPlan = Object.freeze({
  phasePath: parentPhasePath, planRevision: 178,
  planContract: 'c86c9123885dae3df27679e2c2a9741f32b195d395e2b435c2468b52c9b3b980',
  packetPlanPath: `${parentPhasePath}/b4-command-packet.terminal-deferral.draft.json`,
  packetPlanSha256: 'ef56ef027a0d50a8ac5977987a5639405bd1558e97c09e2a8cab79f45c489a03',
});
const focusedPlan = Object.freeze({
  phasePath: focusedPhasePath, planRevision: 179,
  planContract: 'e7064fa8c26c6de7d666721caaa06c961c3ba75542a685dd62205b2154a5565d',
  packetPlanPath: `${focusedPhasePath}/focused-routing-packet.draft.json`,
  packetPlanSha256: '9aca17a1278f4f67013f0970c1a88ea2be72a68dae5464c3654d44966ea8bebc',
});
const focusedCommands = ['macos-build-server-full', 'build-external-identity-provider',
  'b4-case-routing-exact', 'b4-control-routing-exact'];
export const parentB4Schedule = Object.freeze({
  path: `${parentPhasePath}/b4-physical-execution-schedule.terminal-deferral.draft.json`,
  sha256: '7ca71ab4383b8edf12906793acb24bf494eeac7bea03493057c8fad487b1e7e0',
});
export const fixturePath = `target/${phaseId}/b4-build/fixture-set.json`;
export const launchAgentArtifactReceiptPath = `target/${phaseId}/b4-build/receipts/routing-launchagent-artifacts.json`;
const admissionSource = 'scripts/behaviors/support/runtime-harness-parent-b4-admission.mjs';
const sha256 = /^[a-f0-9]{64}$/;

function requireBinding(condition, reason) {
  if (!condition) throw new Error(reason);
}

function equal(actual, expected, reason) {
  requireBinding(isDeepStrictEqual(actual, expected), reason);
}

function hash(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

export function firstRoutingFixtureInputs(packet, command) {
  const focused = packet.firstLocalRoutingGroupFreeze;
  requireBinding(Array.isArray(focused?.variantBindings) && Array.isArray(focused.requiredSourcePaths),
    'The pinned packet has no exact routing freeze requirements');
  equal(focused.fixtureSetPath, fixturePath, 'The pinned routing fixture path differs from admission');
  const variants = focused.variantBindings.filter(row => row.commandId === command.id)
    .map(({ bindingKey, commandId, ...variant }) => {
      equal(bindingKey, `${variant.scenarioId}/${variant.mode}/${variant.variantId}`, 'The pinned routing key changed');
      return variant;
    });
  equal(variants.map(row => row.scenarioId), command.scenarioIds, 'The pinned routing variants differ from the adopted selection');
  return { variants, requiredSourcePaths: focused.requiredSourcePaths };
}

export function parentB4Inputs(root, selectedPhase = phaseId) {
  requireBinding(isAbsolute(root) && realpathSync(root) === root, 'Expected the canonical staged candidate root');
  requireBinding(selectedPhase === phaseId || selectedPhase === focusedRoutingPhaseId, 'Unexpected B4 phase selection');
  const focused = selectedPhase === focusedRoutingPhaseId;
  const { phasePath, planRevision, planContract, packetPlanPath, packetPlanSha256 } = focused ? focusedPlan : parentPlan;
  function insideRoot(path) {
    requireBinding(typeof path === 'string' && !isAbsolute(path) && !path.includes('\\')
      && path.split('/').every((part) => part && part !== '.' && part !== '..'), 'Expected a concrete relative binding path');
    return resolve(root, path);
  }

  function ownedPath(path) {
    const absolute = insideRoot(path);
    requireBinding(realpathSync(absolute) === absolute, `Unexpected symlink in ${path}`);
    return absolute;
  }

  function readBound(path, digest) {
    const absolute = ownedPath(path);
    requireBinding(lstatSync(absolute).isFile(), `Expected regular file ${path}`);
    const bytes = readFileSync(absolute);
    if (digest !== undefined) requireBinding(sha256.test(digest) && hash(bytes) === digest, `Digest mismatch for ${path}`);
    return bytes;
  }

  function readJson(path, digest) {
    return JSON.parse(readBound(path, digest));
  }

  const continuationPath = `${phasePath}/b5/attempt-002`;
  const continuation = focused && existsSync(insideRoot(`${continuationPath}/candidate-freeze.json`));

  function verifyAuthorization(approved) {
    const recoveryFreezePath = `${phasePath}/b5/attempt-001/candidate-freeze.json`;
    const repair = continuation || (focused && existsSync(insideRoot(recoveryFreezePath)));
    const boundary = repair ? 'B5' : 'B4';
    const authorization = readJson(`${phasePath}/boundary-authorization.json`);
    equal([authorization.kind, authorization.schemaVersion, authorization.phaseId],
      ['kbd.boundary-authorization', 1, selectedPhase], 'Expected native B4 authorization record for the selected phase');
    const events = authorization.events.filter((event) => event.boundary === 'B4');
    requireBinding(events.length === 1, 'The selected packet needs one native B4 authorization');
    const [initialEvent] = events;
    const repairEvents = authorization.events.filter(event => event.boundary === 'B5');
    const hostCorrection = continuation && repairEvents.length === 3;
    const event = repair ? repairEvents.at(-1) : initialEvent;
    if (repair) requireBinding(repairEvents.length === (hostCorrection ? 3 : continuation ? 2 : 1)
      && authorization.events.length === repairEvents.length + 1
      && repairEvents.every((item, i) => Date.parse(item.authorizedAt) > Date.parse((repairEvents[i - 1] ?? initialEvent).authorizedAt)),
    'Focused recovery requires the ordered B4 and B5 authorizations');
    requireBinding(sha256.test(event.contractDigest) && event.contractDigest !== planContract
      && typeof event.authorizer === 'string' && event.authorizer.length > 0
      && Number.isFinite(Date.parse(event.authorizedAt)) && Date.parse(event.authorizedAt) <= Date.now(),
    'The native B4 authorization must bind the implementation-complete contract');

    const amended = readJson(`${phasePath}/adopted/${event.contractDigest}.json`, event.contractDigest);
    const amendmentFile = `${phasePath}/amendments/${hostCorrection ? 'b5-launcher-host-readback' : continuation ? 'b5-launcher-only-continuation'
      : repair ? 'b5-offline-cache-recovery' : 'b4-implementation-complete'}.json`;
    const amendmentBytes = readBound(amendmentFile);
    const amendment = JSON.parse(amendmentBytes);
    const signature = ownedPath(`${amendmentFile}.sig`);
    const signers = resolve(homedir(), '.config/prometheus/kbd-scope-allowed-signers');
    requireBinding(lstatSync(signature).isFile() && lstatSync(signers).isFile() && typeof amendment.approver === 'string'
      && amendment.approver.length > 0, 'Missing native implementation-complete signing authority');
    // Native admission verifies canonical manifest bytes with one trailing LF.
    const signatureInput = amendmentBytes.at(-1) === 10 ? amendmentBytes : Buffer.concat([amendmentBytes, Buffer.from('\n')]);
    const verified = spawnSync('/usr/bin/ssh-keygen', ['-Y', 'verify', '-f', signers, '-I', amendment.approver,
      '-n', 'prometheus-kbd-scope-amendment', '-s', signature], { input: signatureInput, stdio: ['pipe', 'ignore', 'ignore'], timeout: 5_000 });
    requireBinding(verified.status === 0 && verified.signal === null, 'Native implementation-complete signature failed verification');
    equal([amendment.kind, amendment.action, amendment.namespace, amendment.phaseId, amendment.projectId, amendment.runId,
      amendment.previousContractDigest, amendment.newContractDigest],
    ['kbd.scope-authority', 'amend-contract', 'prometheus-kbd-scope-amendment', selectedPhase, approved.identity.projectId,
      approved.identity.runId, hostCorrection ? repairEvents[1].contractDigest : continuation ? repairEvents[0].contractDigest
        : repair ? initialEvent.contractDigest : planContract, event.contractDigest],
    'The signed boundary amendment has a different lineage');
    equal(amendment.scenarioChanges, { added: [], modified: [], removed: [] }, 'The amendment changes adopted scenario scope');
    requireBinding(Number.isFinite(Date.parse(amendment.timestamp)) && Date.parse(amendment.timestamp) <= Date.parse(event.authorizedAt),
      'The implementation-complete amendment must precede authorization');
    equal(amended.identity, approved.identity, 'The implementation-complete contract changed phase identity');
    equal(approved.status, { implementationComplete: false }, 'The Plan contract must precede implementation completion');
    equal(amended.status, { implementationComplete: true }, 'The adopted implementation is incomplete');
    const { adoptionSource: _oldSource, status: _oldStatus, closure: planClosure, ...planScope } = approved;
    const { adoptionSource: _newSource, status: _newStatus, closure: boundaryClosure, ...boundaryScope } = amended;
    equal(planClosure.implementationComplete, false, 'The Plan closure already claims implementation completion');
    equal(boundaryClosure, { ...planClosure, implementationComplete: true }, 'The amendment changed scope beyond implementation completion');
    const selectedCommands = continuation ? approved.boundaryPacket.commands.slice(2) : approved.boundaryPacket.commands;
    if (continuation) {
      const { budgets, boundaryPacket, ...originalScope } = planScope;
      const { budgets: continuedBudgets, boundaryPacket: continuedPacket, ...continuedScope } = boundaryScope;
      equal(continuedScope, originalScope, 'Launcher continuation changed the adopted scenario assertions');
      equal(continuedBudgets, { ...budgets, toolCalls: 6, timeMinutes: 177, repairAttempts: 2 },
        'Launcher continuation exceeds its two starts and carried usage');
      const { commands, expectedEffects, receipts, requiredApprovals, ...packetScope } = boundaryPacket;
      const { commands: continuedCommands, expectedEffects: _effects, receipts: _receipts,
        requiredApprovals: _approvals, ...continuedPacketScope } = continuedPacket;
      equal(continuedPacketScope, packetScope, 'Launcher continuation changed the cleanup or stopping conditions');
      equal(continuedCommands, selectedCommands, 'Launcher continuation changed the routing commands');
    } else if (repair) {
      const { budgets: planBudgets, ...originalScope } = planScope;
      const { budgets: repairBudgets, ...recoveryScope } = boundaryScope;
      equal(recoveryScope, originalScope, 'Recovery changed the adopted scenarios or commands');
      equal(repairBudgets, { ...planBudgets, toolCalls: 5, timeMinutes: 177, repairAttempts: 1 },
        'Recovery exceeds the single remaining packet and carried B4 usage');
    } else {
      equal(boundaryScope, planScope, 'The implementation-complete contract changed the adopted boundary');
    }

    // KBD authenticates the event and detached signature before exposing the owned, immutable staging root.
    const attemptPath = continuation ? continuationPath : `${phasePath}/${boundary.toLowerCase()}/attempt-001`;
    const freezePath = continuation ? `${attemptPath}/candidate-freeze.json`
      : repair ? recoveryFreezePath : `${phasePath}/b4-candidate-freeze.json`;
    const manifest = readBound(freezePath);
    const freeze = JSON.parse(manifest);
    equal(freeze.kind, 'kbd.b4-candidate-freeze', 'Expected native candidate freeze');
    equal(freeze.identity, { ...approved.identity, planRevision, contractDigest: event.contractDigest },
      'The candidate freeze is outside the authorized contract');
    equal(freeze.authorization, event, 'The candidate freeze cites a different B4 authorization');
    requireBinding(sha256.test(freeze.workspaceProductDiffSha256) && Number.isFinite(Date.parse(freeze.frozenAt))
      && Date.parse(freeze.frozenAt) >= Date.parse(event.authorizedAt), 'Invalid authorized candidate identity');
    equal(freeze.packet, selectedCommands, 'The frozen packet differs from the adopted packet');
    equal(readJson(`${attemptPath}/packet.json`), freeze.packet,
      'The native attempt has a different packet');
    let importedMacBuilds;
    if (repair) {
      const producerPath = `${phasePath}/${continuation ? 'b5' : 'b4'}/attempt-001`;
      const evidence = readBound(`${producerPath}/boundary-results.json`, freeze.priorEvidenceSha256);
      const prior = JSON.parse(evidence);
      const priorFreeze = readJson(continuation ? `${producerPath}/candidate-freeze.json`
        : `${phasePath}/b4-candidate-freeze.json`, prior.candidateFreezeSha256);
      requireBinding(priorFreeze.stagedRoot !== root, 'Recovery requires a private stage separate from the prior stage');
      const repairPreflightPath = `${phasePath}/routing-${hostCorrection ? 'launcher-host-readback'
        : continuation ? 'launcher-continuation' : 'b5'}-source-preflight.json`;
      const preflight = readJson(repairPreflightPath, freeze.sourcePreflightSha256);
      equal(preflight.identity, { ...approved.identity, planRevision, contractDigest: planContract },
        'Recovery preflight belongs to a different Plan');
      equal(continuation ? preflight.priorB5ResultsSha256 : preflight.priorB4ResultsSha256, hash(evidence),
        'Recovery preflight cites a different prior result');
      for (const [path, digest] of Object.entries(preflight.sourceInputSha256)) {
        equal(freeze.inputSha256[path], digest, `Recovery substituted frozen input ${path}`);
        readBound(path, digest);
      }
      const candidatePath = `${attemptPath}/candidate-source.json`;
      const candidate = readJson(candidatePath, freeze.workspaceProductDiffSha256);
      equal(candidate.baseCommit, preflight.candidateRecipe.baseCommit, 'Recovery changed the product commit');
      equal(candidate.baseTree, preflight.candidateRecipe.baseTree, 'Recovery changed the product tree');
      equal(candidate.submoduleCommits, preflight.candidateRecipe.pinnedSubmodules, 'Recovery changed product submodules');
      equal(candidate.overlays, Object.fromEntries(preflight.candidateRecipe.verificationOverlayPaths
        .map(path => [path, preflight.sourceInputSha256[path]])), 'Recovery changed the verification overlay');
      equal(candidate.offlineGitCheckout, preflight.host.offlineGitCheckout, 'Recovery changed the approved cache recipe');
      equal(candidate.preflightSha256, freeze.sourcePreflightSha256, 'Recovery source manifest cites a different preflight');
      requireBinding(prior.status === 'BLOCKED' && prior.contractDigest === (continuation ? repairEvents[0] : initialEvent).contractDigest
        && prior.scenarios.length === 2 && prior.scenarios.every(row => row.status === 'NOT_EXERCISED')
        && amendment.reason.includes(hash(evidence)) && amendment.reason.includes(freeze.sourcePreflightSha256)
        && event.reason.includes(freeze.sourcePreflightSha256), 'The recovery omitted its signed setup inputs or prior attempt');
      if (continuation) {
        equal(freeze.canonicalKbdExecutable, preflight.host.canonicalKbdExecutable, 'The canonical KBD executable changed');
        if (hostCorrection) {
          const held = readJson(`${phasePath}/b5/launcher-prestart-hold.json`, preflight.prestartHoldSha256);
          equal([held.authorization, held.physicalStarts, held.replacementExecutable],
            [repairEvents[1], 0, freeze.canonicalKbdExecutable], 'The host correction omitted the prior zero-start authorization');
          requireBinding(amendment.reason.includes(preflight.prestartHoldSha256), 'The host correction omitted the signed hold');
        }
        const buildCommands = approved.boundaryPacket.commands.slice(0, 2);
        const priorCandidate = readJson(`${producerPath}/candidate-source.json`, priorFreeze.workspaceProductDiffSha256);
        const priorFixture = readJson(`${producerPath}/fixture-set.json`, priorFreeze.inputSha256[fixturePath]);
        equal([candidate.baseCommit, candidate.baseTree, candidate.submoduleCommits, candidate.offlineGitCheckout],
          [priorCandidate.baseCommit, priorCandidate.baseTree, priorCandidate.submoduleCommits, priorCandidate.offlineGitCheckout],
        'Launcher continuation changed the retained executable inputs');
        equal(priorFreeze.packet.slice(0, 2), buildCommands, 'Imported build commands differ from the Plan');
        equal([priorFreeze.nativeSdk, priorFreeze.nativeOrtLibrary, priorFreeze.inputSha256['pnpm-lock.yaml']],
          [freeze.nativeSdk, freeze.nativeOrtLibrary, freeze.inputSha256['pnpm-lock.yaml']], 'Imported build environment changed');
        equal([preflight.host.nativeTools, preflight.host.path], [priorFixture.nativeTools, priorFixture.buildEnvironment.PATH],
          'Imported build toolchain changed');
        requireBinding(prior.commands.slice(0, 2).every(row => row.status === 'PASS'), 'Both original builds must have settled');
        importedMacBuilds = { attemptId: 'b5-attempt-001', attempt: 2, contractDigest: prior.contractDigest,
          candidateSourceSha256: priorFreeze.workspaceProductDiffSha256, commands: buildCommands,
          aggregateSha256: preflight.importedMacAggregateSha256, nativeTools: preflight.host.nativeTools,
          path: preflight.host.path };
        readBound('target/runtime-harness-gap-closure/b4-build/receipts/graph-builds-macos.json', importedMacBuilds.aggregateSha256);
      }
    }
    if (focused) {
      const rootStat = lstatSync(root);
      requireBinding(freeze.stagedRoot === root && rootStat.isDirectory() && rootStat.uid === process.getuid()
        && (rootStat.mode & 0o077) === 0, 'Focused B4 requires its own private candidate root');
      equal(freeze.packet.map(command => command.id), continuation ? focusedCommands.slice(2) : focusedCommands,
        'Focused B4 admits only the exact routing packet');
    }
    return { freeze, freezePath, event, repair, importedMacBuilds, candidateManifestSha256: hash(manifest) };
  }

  function readPlan() {
    const approved = readJson(`${phasePath}/adopted/${planContract}.json`, planContract);
    const packetPlan = readJson(packetPlanPath, packetPlanSha256);
    equal(approved.identity.phaseId, selectedPhase, 'The adopted Plan is outside the selected phase');
    let schedule = focused ? packetPlan.schedule : readJson(parentB4Schedule.path, parentB4Schedule.sha256);
    if (continuation) {
      const starts = schedule.starts.slice(2).map((row, i) => ({ ...row, positionOneBased: i + 1,
        dependsOn: i === 0 ? [] : row.dependsOn }));
      schedule = { ...schedule, starts, budget: { ...schedule.budget, toolCalls: 2,
        serialCeilingSeconds: starts.reduce((sum, row) => sum + row.totalSeconds, 0)
          + schedule.packetFinalization.totalSeconds + 300 } };
    }
    return { approved, packetPlan, schedule, planIdentity: { ...approved.identity, planRevision, contractDigest: planContract } };
  }

  function admit(approved) {
    const { freeze, freezePath, event, repair, importedMacBuilds, candidateManifestSha256 } = verifyAuthorization(approved);
    function verifyInput(path, expected) {
      const pin = freeze.inputSha256[path];
      requireBinding(sha256.test(pin) && (expected === undefined || expected === pin), `Missing or changed candidate input pin for ${path}`);
      return readBound(path, pin);
    }
    verifyInput(admissionSource);
    const fixture = JSON.parse(verifyInput(fixturePath));
    equal([fixture.kind, fixture.attempt, fixture.attemptId, fixture.contractDigest, fixture.candidateSourceSha256],
      ['uar.b4-fixture-set/v1', continuation ? 3 : repair ? 2 : 1,
        continuation ? 'b5-attempt-002' : repair ? 'b5-attempt-001' : 'attempt-001',
        event.contractDigest, freeze.workspaceProductDiffSha256],
      'Fixture set differs from the native freeze');
    requireBinding(!Object.hasOwn(fixture, 'importedMacBuilds'), 'Imported predecessors must come from signed authority');
    if (focused) {
      equal(Object.keys(fixture.commands).sort(), focusedCommands.slice(2), 'Focused fixture includes an unselected command');
      requireBinding(!Object.hasOwn(fixture, 'contextMedia'), 'Focused fixture includes the parent context-media prerequisite');
    }
    if (importedMacBuilds) {
      equal([fixture.nativeTools, fixture.buildEnvironment?.PATH], [importedMacBuilds.nativeTools, importedMacBuilds.path],
        'The routing launcher changed signed tool identity or PATH');
      fixture.importedMacBuilds = importedMacBuilds;
    }
    return { freeze, freezePath, event, candidateManifestSha256, fixture, verifyInput };
  }

  return { insideRoot, ownedPath, readBound, readJson, readPlan, admit, continuation };
}
