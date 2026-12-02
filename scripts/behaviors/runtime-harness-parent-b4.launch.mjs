import { isDeepStrictEqual } from 'node:util';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { closeSync, existsSync, lstatSync, openSync, readdirSync, readFileSync, readlinkSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, isAbsolute, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { firstRoutingFixtureInputs, fixturePath, focusedRoutingPhaseId, launchAgentArtifactReceiptPath, parentB4Inputs,
  parentB4Schedule, phaseId } from './support/runtime-harness-parent-b4-admission.mjs';

import { focusedGraphB4Inputs, graphFocusProjectKey } from './support/runtime-harness-graph06-admission.mjs';

const launcher = 'scripts/behaviors/runtime-harness-parent-b4.launch.mjs';
const config = 'scripts/behaviors/runtime-harness-parent-b4.cucumber.mjs';
const bindingsSource = 'scripts/behaviors/support/runtime-harness-parent-b4-bindings.mjs';
const reportsSource = 'scripts/behaviors/support/runtime-harness-parent-b4-reports.mjs';
const graphBuildSource = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-builds.mjs';
const graphLaunchSource = 'scripts/behaviors/support/runtime-harness-parent-b4-graph-launch.mjs';
const promptAuditSource = 'scripts/behaviors/support/runtime-harness-parent-b4-prompt-audit.mjs';
const contextMediaRosterSource = 'scripts/behaviors/support/runtime-harness-parent-b4-context-media-roster.mjs';
const linuxGraphQualification = {
  path: `target/${phaseId}/preflight/owned-process-group.a2xhaT/linux-container-receipt.json`,
  sha256: '7d37dd06aa87e5c6e66e3c4003284e101b0d08afe95477c8975eefc97407bf1f',
};
const reportsDir = `target/${phaseId}/b4-build/receipts`;
const nodePath = '/usr/local/bin/node';
const cli = 'node_modules/@cucumber/cucumber/bin/cucumber.js';
const pathValue = '/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin';
const root = realpathSync(process.cwd());
const selectedPhase = process.env.UAR_B4_PHASE_ID ?? phaseId;
const focused = selectedPhase === focusedRoutingPhaseId;
const baseInputs = parentB4Inputs(root, selectedPhase);
const { insideRoot, ownedPath, readBound, readJson, continuation } = baseInputs;
const graphFocusProject = process.env[graphFocusProjectKey];
const rootStarted = process.hrtime.bigint();
const sha256 = /^[a-f0-9]{64}$/;
const commandId = process.env.UAR_B4_SELECTION_ID;
const receipt = {
  kind: 'uar.b4-guarded-command/v1',
  commandId: /^b4-(case|control)-(?:routing-exact|[a-z]+)$/.test(commandId ?? '') ? commandId : null,
  disposition: 'BLOCKED',
  cucumberStarts: 0,
};
let receiptFile;

function requireBinding(condition, reason) {
  if (!condition) throw new Error(reason);
}

function equal(actual, expected, reason) {
  requireBinding(isDeepStrictEqual(actual, expected), reason);
}

function hash(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function verifyDependencyPool(qualification) {
  const manifest = readJson(qualification.pool.path, qualification.pool.sha256);
  equal(manifest.cucumberVersion, qualification.cucumberVersion, 'Unqualified Cucumber version');
  equal(manifest.pnpmLockSha256, qualification.pnpmLock.sha256, 'Unqualified Cucumber lock graph');
  equal(manifest.rootPackage, dirname(dirname(cli)), 'The qualified package has a different entry');
  readBound(qualification.pnpmLock.path, qualification.pnpmLock.sha256);
  const moduleRoot = ownedPath('node_modules');
  const manifestPaths = new Set();
  for (const entry of manifest.fileManifest) {
    const absolute = insideRoot(entry.path);
    requireBinding(absolute.startsWith(`${moduleRoot}${sep}`) && !manifestPaths.has(absolute), 'Invalid dependency manifest path');
    manifestPaths.add(absolute);
    const metadata = lstatSync(absolute);
    if (entry.type === 'symlink') {
      requireBinding(metadata.isSymbolicLink() && !isAbsolute(entry.target) && readlinkSync(absolute) === entry.target
        && realpathSync(absolute).startsWith(`${moduleRoot}${sep}`), `Unqualified dependency link ${entry.path}`);
    } else {
      requireBinding(entry.type === 'file' && metadata.isFile() && metadata.size === entry.bytes
        && (metadata.mode & 0o111) === entry.execBits, `Unqualified dependency file ${entry.path}`);
      readBound(entry.path, entry.sha256);
    }
  }
  function verifyTree(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = resolve(dir, entry.name);
      if (entry.isDirectory()) verifyTree(path);
      else requireBinding(manifestPaths.delete(path), `Unexpected staged dependency ${entry.name}`);
    }
  }
  verifyTree(moduleRoot);
  requireBinding(manifestPaths.size === 0, 'The staged dependencies are incomplete');
}

function verifyConfiguration({ useConfiguration, runConfiguration }, sources, support, tags, files) {
  // This version's CLI parser wraps each provided tag expression in parentheses.
  const tagExpression = `(${tags})`;
  equal(useConfiguration, {
    backtrace: false, dryRun: false, forceExit: false, failFast: false,
    format: ['progress', `json:${files.json}`, `message:${files.messages}`], formatOptions: {},
    plugin: [], pluginOptions: {}, import: support, language: 'en', loader: [], name: [], order: 'defined',
    paths: sources, parallel: 0, publish: false, require: [], requireModule: [], retry: 0, retryTagFilter: '',
    shard: '', strict: true, tags: tagExpression, workerOptions: {}, worldParameters: {},
  }, 'Effective Cucumber configuration differs from the admitted configuration');
  equal(runConfiguration, {
    sources: { paths: sources, defaultDialect: 'en', names: [], tagExpression, order: 'defined', shard: '' },
    support: { requireModules: [], requirePaths: [], importPaths: support, loaders: [] },
    runtime: { dryRun: false, failFast: false, filterStacktraces: true, parallel: 0, retry: 0, retryTagFilter: '', strict: true,
      workerOptions: {}, worldParameters: {} },
    formats: { stdout: 'progress', files: { [files.json]: 'json', [files.messages]: 'message' }, publish: false, options: {} },
    plugins: { specifiers: [], options: {} },
  }, 'Effective Cucumber runtime differs from the frozen source and report coordinates');
}

function checkVariants({ fixture, command, mode, bindingKey, bindings, readEvidence }) {
  const graphResumeOnly = ['b4-case-graph', 'b4-control-graph'].includes(command.id)
    && isDeepStrictEqual(command.scenarioIds, ['GRAPH-06']);
  const registered = Object.entries(bindings).filter(([key, binding]) => binding.commandId === command.id
    && (!graphResumeOnly || key.startsWith('GRAPH-06/')));
  const missing = command.scenarioIds.filter((id) => !registered.some(([key]) => key.startsWith(`${id}/${mode}/`)));
  receipt.unboundScenarioIds = missing;
  requireBinding(missing.length === 0, `Missing qualified ${mode} producers or oracles for: ${missing.join(', ')}`);
  const variants = fixture.commands[command.id]?.variants;
  requireBinding(Array.isArray(variants) && variants.length > 0, 'No frozen source variants for the selected command');
  equal(variants.map(bindingKey), registered.map(([key]) => key), 'Frozen variant order differs from reviewed producer bindings');
  equal([...new Set(variants.map(({ scenarioId }) => scenarioId))], command.scenarioIds,
    'Frozen scenario order differs from the adopted command');
  return variants.map((variant) => {
    const binding = bindings[bindingKey(variant)];
    equal([variant.uri, variant.expandedName], [binding.uri, binding.expandedName], 'Frozen variant differs from its qualified source');
    requireBinding(Number.isSafeInteger(variant.line) && variant.line > 0
      && Number.isSafeInteger(variant.column) && variant.column > 0, 'Invalid frozen source coordinates');
    return { ...variant, inputs: readEvidence(variant) };
  });
}

function after(start, seconds) {
  return start + BigInt(seconds) * 1_000_000_000n;
}

function earlier(first, second) {
  return first < second ? first : second;
}

function deadlineDelay(deadline) {
  const milliseconds = Number((deadline - process.hrtime.bigint()) / 1_000_000n);
  return Math.max(1, Math.min(milliseconds, 2_147_483_647));
}

function runChild(args, workDeadline, terminalDeadline, graceSeconds, stopGraphWorkers, nativeFailure) {
  return new Promise((done) => {
    const child = spawn(nodePath, args, { cwd: root, env: process.env, stdio: 'inherit', shell: false });
    let stopped = null;
    let escalation;
    let finished = false;
    let forced = false;
    function force() {
      if (forced || child.exitCode !== null || child.signalCode !== null) return;
      forced = true;
      child.kill('SIGKILL');
    }
    function finish(result) {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      clearTimeout(escalation);
      clearTimeout(terminalTimer);
      process.off('SIGTERM', interrupted);
      process.off('SIGINT', interrupted);
      nativeFailure?.removeEventListener('abort', failedNativeSetup);
      done({ ...result, settledMonotonicNs: String(process.hrtime.bigint()) });
    }
    function stop(reason) {
      if (stopped) return;
      stopped = reason;
      stopGraphWorkers?.();
      child.kill('SIGTERM');
      const escalationAt = earlier(terminalDeadline, after(process.hrtime.bigint(), graceSeconds));
      escalation = setTimeout(force, deadlineDelay(escalationAt));
    }
    const timer = setTimeout(() => stop('work deadline'), deadlineDelay(workDeadline));
    const interrupted = () => stop('host signal');
    const failedNativeSetup = () => stop('native prompt audit failed');
    process.once('SIGTERM', interrupted);
    process.once('SIGINT', interrupted);
    const terminalTimer = setTimeout(() => {
      if (!stopped) stop('terminal deadline');
      force();
      child.unref();
      finish({ exitCode: null, signal: null, stopped, childSettled: false });
    }, deadlineDelay(terminalDeadline));
    child.once('spawn', () => { receipt.cucumberStarts = 1; });
    child.once('error', () => { stopped ??= 'could not manage the owned Cucumber process'; });
    child.once('close', (exitCode, signal) => {
      finish({ exitCode, signal, stopped, childSettled: true });
    });
    if (nativeFailure?.aborted) failedNativeSetup();
    else nativeFailure?.addEventListener('abort', failedNativeSetup, { once: true });
  });
}

try {
  requireBinding(receipt.commandId && fileURLToPath(import.meta.url) === ownedPath(launcher), 'Unexpected launcher identity');
  requireBinding(graphFocusProject === undefined || (graphFocusProject && selectedPhase === phaseId),
    'Native focused GRAPH-06 requires the parent phase');
  const inputs = graphFocusProject === undefined ? baseInputs
    : focusedGraphB4Inputs(baseInputs, root, graphFocusProject, commandId, fixturePath);
  const { approved, packetPlan, schedule } = inputs.readPlan();
  const command = approved.boundaryPacket.commands.find(({ id }) => id === commandId);
  const graphResumeOnly = ['b4-case-graph', 'b4-control-graph'].includes(commandId)
    && isDeepStrictEqual(command?.scenarioIds, ['GRAPH-06']);
  if ((continuation || graphResumeOnly) && process.platform === 'darwin') delete process.env.__CF_USER_TEXT_ENCODING;
  const phaseEnvironment = focused ? ['UAR_B4_PHASE_ID'] : [];
  if (graphFocusProject !== undefined) phaseEnvironment.push(graphFocusProjectKey);
  phaseEnvironment.sort();
  equal(Object.keys(process.env).sort(), ['PATH', 'UAR_B4_FIXTURE_SET', ...phaseEnvironment, 'UAR_B4_SELECTION_ID'],
    'The B4 launcher requires the adopted cleared environment');
  equal([process.env.PATH, process.env.UAR_B4_FIXTURE_SET], [pathValue, fixturePath], 'Unexpected B4 environment values');
  const packet = packetPlan.behaviorCommandPlan;
  const physical = schedule.starts.find(({ definition, id }) => definition === commandId && id === `macos/controller/${commandId}`);
  requireBinding(command?.cwd === '.' && physical, 'No exact adopted controller root for this selection');
  equal(command, packet.commands.find(({ id }) => id === commandId), 'The command differs from the pinned packet plan');
  equal(hash(JSON.stringify(command.argv)), physical.argvSha256, 'The argument bytes differ from the scheduled root');
  equal(physical.selectorIds, command.scenarioIds, 'The physical selector differs from the adopted command');
  const mode = command.kind === 'negativeControl' ? 'control' : 'case';
  const reference = mode === 'case' ? 'scenarioCommandRef' : 'negativeControlCommandRef';
  for (const id of command.scenarioIds) {
    requireBinding(approved.scenarioMatrix.some((row) => row.id === id) && packet.scenarioCommandRefs[id]?.[reference] === commandId,
      `The adopted scenario matrix does not authorize ${id} in this command`);
  }

  const delimiter = command.argv.indexOf('--');
  const phaseArgument = focused ? [`UAR_B4_PHASE_ID=${focusedRoutingPhaseId}`] : [];
  const prefix = graphFocusProject === undefined ? ['env', '-i', `PATH=${pathValue}`, ...phaseArgument,
    `UAR_B4_FIXTURE_SET=${fixturePath}`, `UAR_B4_SELECTION_ID=${commandId}`, nodePath, launcher, '--']
    : [nodePath, launcher, '--'];
  equal(command.argv.slice(0, delimiter + 1), prefix, 'The adopted launcher prefix changed');
  equal(process.argv.slice(2), command.argv.slice(delimiter), 'Launcher argv differs from the exact adopted argv');
  const args = command.argv.slice(delimiter + 1);
  const files = { json: `${reportsDir}/${commandId}.json`, messages: `${reportsDir}/${commandId}.ndjson` };
  const tags = args[4];
  equal(args, [cli, '--config', config, '--tags', tags, '--order', 'defined', '--parallel', '0', '--retry', '0', '--strict',
    '--format', 'progress', '--format', `json:${files.json}`, '--format', `message:${files.messages}`],
  'Unexpected flags in the guarded Cucumber command');

  const { freeze, event, fixture, candidateManifestSha256, verifyInput } = inputs.admit(approved);
  receipt.contractDigest = event.contractDigest;
  receipt.candidateSourceSha256 = freeze.workspaceProductDiffSha256;
  receipt.physicalStart = physical.id;
  if (focused) {
    const physicalStarts = schedule.starts.map(row => row.id);
    equal(physicalStarts, continuation ? packetPlan.focusedFixture.physicalStarts.slice(2) : packetPlan.focusedFixture.physicalStarts,
      'The focused physical roster differs from its adoption');
    requireBinding(!Object.hasOwn(fixture, 'contextMedia') && !schedule.starts.some(row => row.definition === 'b4-case-context'),
      'The focused packet includes the parent context-media prerequisite');
    receipt.focusedAdmission = { phaseId: selectedPhase, physicalStarts, contextMediaAbsent: true };
  }
  if (physical.id === schedule.nativeVenue?.root) {
    const bytes = readBound(launchAgentArtifactReceiptPath);
    const readback = JSON.parse(bytes);
    equal([readback.kind, readback.physicalStart, readback.candidateManifestSha256, readback.lineage],
      ['uar.b4-launchagent-artifact-readback/v1', physical.id, candidateManifestSha256,
        { attemptId: fixture.attemptId, contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256 }],
    'The native artifact readback differs from the admitted routing candidate');
    requireBinding(/^\d{1,20}$/.test(readback.observedMonotonicNs) && BigInt(readback.observedMonotonicNs) <= rootStarted,
      'The native artifact readback did not precede the guarded routing start');
    requireBinding(sha256.test(readback.artifacts?.binarySha256) && sha256.test(readback.artifacts?.installedBundleSha256)
      && readback.artifacts.installedBundleSha256 === readback.artifacts.servedBundleSha256
      && Number.isSafeInteger(readback.artifacts.servedFiles) && readback.artifacts.servedFiles > 0,
    'The native artifact readback lacks matching installed and served bytes');
    receipt.launchAgentArtifacts = { path: launchAgentArtifactReceiptPath, sha256: hash(bytes) };
  }
  for (const path of [launcher, config, bindingsSource, reportsSource, graphBuildSource]) verifyInput(path);
  const { bindings, sourcePaths, stepPaths, bindingPaths, bindingKey, evidenceInputs, evidenceMediaType } =
    await import('./support/runtime-harness-parent-b4-bindings.mjs');
  receipt.attempt = fixture.attempt;
  const nativeCase = { 'b4-case-context': 'CTX-HIST-01/case/native-counts',
    'b4-case-graph': graphResumeOnly ? 'GRAPH-06/case/native-resume' : 'GRAPH-02/case/native-replay' }[commandId];
  const promptAudit = commandId === 'b4-case-routing' && command.scenarioIds.includes('PROMPT-01');
  const contextEntry = commandId === 'b4-case-context' ? 'CTX-HIST-01' : undefined;
  const exactRoutingCase = commandId === 'b4-case-routing-exact';
  if (exactRoutingCase || commandId === 'b4-control-routing-exact') {
    const { variants: expected, requiredSourcePaths } = firstRoutingFixtureInputs(packet, command);
    const selected = fixture.commands[commandId]?.variants;
    requireBinding(Array.isArray(selected), 'The frozen candidate has no exact routing variants');
    equal(selected, expected, 'The frozen routing variants differ from the pinned selectors or receipt inputs');
    for (const path of requiredSourcePaths) verifyInput(path);
  }
  if (nativeCase || promptAudit) {
    const { graphBuildInputs, publishGraphVenueBuildsFromSettlements } = await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
    const setupDeadline = rootStarted + BigInt(physical.fixtureSetupSeconds) * 1_000_000_000n;
    for (const venue of Object.keys(graphBuildInputs)) {
      await publishGraphVenueBuildsFromSettlements({ root, venue, fixture, commands: freeze.packet,
        signal: AbortSignal.timeout(deadlineDelay(setupDeadline)) });
    }
  }
  const selectedBindingPaths = graphFocusProject === undefined ? bindingPaths : Object.entries(bindings)
    .filter(([key]) => key.startsWith('GRAPH-06/'))
    .flatMap(([, binding]) => [binding.module, ...(binding.dependencies ?? [])]);
  for (const path of new Set([...sourcePaths, ...stepPaths, ...selectedBindingPaths])) verifyInput(path);
  const readEvidence = (variant) => evidenceInputs(variant, fixture, freeze.packet, verifyInput, readBound);
  const variants = checkVariants({ fixture, command, mode, bindingKey, bindings, readEvidence });
  const selectsContextMedia = contextEntry && variants.some(variant => variant.scenarioId === 'CTX-HIST-02');
  const selectedTerminalCases = contextEntry ? variants.filter(variant => ['CTX-HIST-03', 'CTX-HIST-04'].includes(variant.scenarioId)) : [];
  const contextMedia = selectsContextMedia ? fixture.contextMedia : undefined;
  let contextMediaRoster;
  let contextMediaWindows;
  if (selectsContextMedia) {
    requireBinding(contextMedia?.peerScript?.path === 'scripts/post_lifecycle/controlled_peer.py'
      && contextMedia?.image?.path === 'scripts/behaviors/fixtures/capability-dispatch/synthetic.png'
      && ['macos', 'linux'].every(venue => typeof contextMedia.interpreters?.[venue]?.path === 'string'
        && contextMedia.interpreters[venue].path.startsWith('/') && sha256.test(contextMedia.interpreters[venue].sha256)),
    'The context media case lacks exact frozen native peer inputs');
    verifyInput(contextMedia.peerScript.path, contextMedia.peerScript.sha256);
    for (const path of [contextMediaRosterSource, 'scripts/behaviors/support/runtime-harness-parent-b4-context-media.mjs',
      'scripts/behaviors/support/capability-fixture.mjs']) verifyInput(path);
    const { contextMediaRosterInputs, contextMediaWorkerWindows, projectContextMediaRosterPlacement } =
      await import('./support/runtime-harness-parent-b4-context-media-roster.mjs');
    const { image, ...sourcePins } = contextMediaRosterInputs;
    equal(contextMedia.image, image, 'The native media pin differs from the original roster');
    const rosterInputs = Object.fromEntries(Object.entries(contextMediaRosterInputs).map(([name, { path, sha256 }]) =>
      [name, verifyInput(path, sha256)]));
    const placement = projectContextMediaRosterPlacement(rosterInputs, physical);
    equal(contextMedia.rosterPlacement, placement, 'The context media fixture changed the original roster or its placement');
    verifyInput(parentB4Schedule.path, parentB4Schedule.sha256);
    receipt.contextMediaRosterSha256 = hash(JSON.stringify(placement));
    contextMediaRoster = { inputs: { ...sourcePins, schedule: parentB4Schedule }, placementSha256: receipt.contextMediaRosterSha256 };
    contextMediaWindows = contextMediaWorkerWindows(placement, physical);
  }
  let contextTerminal;
  if (selectedTerminalCases.length > 0) {
    requireBinding(contextMediaWindows, 'Terminal output needs its preceding context media lease');
    const { contextTerminalWindows } = await import('./support/runtime-harness-parent-b4-context-terminal-case.mjs');
    contextTerminal = Object.fromEntries(selectedTerminalCases.map(({ scenarioId }) => [scenarioId, contextTerminalWindows(physical, 'case', scenarioId)]));
  }

  const qualification = { ...packet.launcherQualification, cucumberVersion: packet.cucumberVersion };
  const node = qualification.verifiedLaunchers.macos;
  equal([process.platform, process.arch, process.version, process.execPath, hash(readFileSync(nodePath))],
    ['darwin', 'x64', node.nodeVersion, nodePath, node.nodeSha256], 'Unexpected native Mac coordinator or Node executable');
  verifyDependencyPool(qualification);
  const qualifiedApi = insideRoot(`${dirname(dirname(cli))}/lib/api/wrapper.mjs`);
  const { loadConfiguration, loadSources } = await import(pathToFileURL(qualifiedApi).href);
  const environment = { cwd: root, env: process.env };
  const resolved = await loadConfiguration({ file: config, profiles: [], provided: args.slice(3) }, environment);
  verifyConfiguration(resolved, sourcePaths, stepPaths, tags, files);
  const { plan, errors } = await loadSources(resolved.runConfiguration.sources, environment);
  requireBinding(errors.length === 0 && plan.length > 0, 'No valid selected Cucumber source plan');
  const toTuple = ({ uri, location, name }) => [uri, location.line, location.column, name];
  const frozenTuple = ({ uri, line, column, expandedName }) => [uri, line, column, expandedName];
  equal(plan.map(toTuple), variants.map(frozenTuple), 'Expanded source selection differs from the frozen plan');
  for (const id of command.scenarioIds) {
    const scoped = await loadSources({
      ...resolved.runConfiguration.sources,
      tagExpression: `${resolved.runConfiguration.sources.tagExpression} and @${id}`,
    }, environment);
    requireBinding(scoped.errors.length === 0, `Could not qualify the selected tag for ${id}`);
    equal(scoped.plan.map(toTuple), variants.filter(({ scenarioId }) => scenarioId === id).map(frozenTuple),
      `Expanded source cases do not have the exact tag for ${id}`);
  }

  requireBinding(typeof fixture.packetStartedMonotonicNs === 'string' && /^\d{1,20}$/.test(fixture.packetStartedMonotonicNs),
    'The frozen packet lacks its native monotonic clock origin');
  const packetStarted = BigInt(fixture.packetStartedMonotonicNs);
  requireBinding(packetStarted <= rootStarted, 'The packet clock starts after the selected root');
  const packetTerminal = after(packetStarted, schedule.budget.serialCeilingSeconds - schedule.packetFinalization.totalSeconds);
  const terminalDeadline = earlier(after(rootStarted, physical.totalSeconds), packetTerminal);
  const workDeadline = earlier(after(rootStarted, physical.fixtureSetupSeconds + physical.workSeconds + physical.venueWorkSeconds),
    after(packetTerminal, -physical.terminalSeconds));
  const selectionBudget = physical.reservations.find(({ id }) => id === 'root-input-selection-and-identity').totalSeconds;
  const terminalBudget = physical.reservations.find(({ id }) => id === 'parent-child-settlement-and-final-retention').totalSeconds;
  const inputDeadline = earlier(workDeadline, after(rootStarted, selectionBudget));
  requireBinding(process.hrtime.bigint() < inputDeadline && workDeadline < terminalDeadline, 'The adopted start and cleanup windows are exhausted');

  const directory = ownedPath(reportsDir);
  const directoryMetadata = lstatSync(directory);
  requireBinding(directoryMetadata.isDirectory() && directoryMetadata.uid === process.getuid() && (directoryMetadata.mode & 0o077) === 0,
    'The Cucumber report directory must be private and owned');
  for (const path of Object.values(files)) {
    requireBinding(!lstatSync(insideRoot(path), { throwIfNoEntry: false }), `Refusing to overwrite ${path}`);
  }
  if (exactRoutingCase) {
    const { verifyRetainedGraphVenueBuilds } = await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
    const setupDeadline = earlier(workDeadline, after(rootStarted, physical.fixtureSetupSeconds));
    await verifyRetainedGraphVenueBuilds({ root, venue: 'macos', fixture, commands: freeze.packet,
      signal: AbortSignal.timeout(deadlineDelay(setupDeadline)) });
  }
  receiptFile = openSync(insideRoot(`${reportsDir}/${commandId}.guard.json`), 'wx', 0o600);
  let graphWorkers;
  let graphSettlement;
  let promptAuditTask;
  const promptAuditAbort = new AbortController();
  const nativeFailure = new AbortController();
  function settleGraphWorkers(accept) {
    if (!graphWorkers) return undefined;
    graphSettlement ??= graphWorkers.stop(accept);
    return graphSettlement;
  }
  const setupAbort = new AbortController();
  const interruptedDuringSetup = () => setupAbort.abort(new Error('Host interrupted graph fixture setup'));
  process.once('SIGINT', interruptedDuringSetup);
  process.once('SIGTERM', interruptedDuringSetup);
  try {
    if (nativeCase) {
      verifyInput(graphLaunchSource);
      const linuxQualification = JSON.parse(verifyInput(linuxGraphQualification.path, linuxGraphQualification.sha256));
      const { readGraphVenueBuilds } = await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
      const { startGraphReplayWorkers } = await import('./support/runtime-harness-parent-b4-graph-launch.mjs');
      const inputs = variants.find(variant => bindingKey(variant) === nativeCase).inputs;
      const builds = readGraphVenueBuilds({ inputs, fixture, commands: freeze.packet, read: readBound });
      const leaseMs = deadlineDelay(workDeadline);
      const terminalMs = deadlineDelay(terminalDeadline);
      const setupSignal = AbortSignal.any([setupAbort.signal, AbortSignal.timeout(leaseMs)]);
      const databaseImage = !graphResumeOnly && (!contextEntry || contextTerminal)
        ? packetPlan.commandContext.launchBindings.executorObservations.linuxImages.surreal : undefined;
      const nativeContextCountMs = Math.min(leaseMs, contextMediaWindows?.countMs ?? 2_710_000);
      const nativeContextMediaMs = Math.min(leaseMs, contextMediaWindows?.workMs ?? nativeContextCountMs);
      const terminalWorkMs = contextTerminal ? Object.values(contextTerminal).flatMap(windows => Object.values(windows)).reduce((sum, ms) => sum + ms, 0) : 0;
      const nativeWorkMs = contextEntry ? Math.min(leaseMs, nativeContextMediaMs + terminalWorkMs) : leaseMs;
      const nativeTerminalMs = contextMedia
        ? Math.min(terminalMs, nativeWorkMs + contextMediaWindows.recoveryMs) : terminalMs;
      graphWorkers = await startGraphReplayWorkers({ root, ownedPath, fixture, builds, qualification, linuxQualification,
        databaseImage, leaseMs: nativeWorkMs, terminalMs: nativeTerminalMs, signal: setupSignal,
        entryScenario: graphResumeOnly ? 'GRAPH-06' : contextEntry,
        contextTerminal,
        contextMedia: contextMedia && { ...contextMedia, rosterHandoff: contextMediaRoster,
          countWindowMs: nativeContextCountMs, workWindowMs: nativeContextMediaMs, pairWindows: contextMediaWindows.pair } });
      receipt.graphBuildReceipts = builds.map(({ venue, path, sha256 }) => ({ venue, path, sha256 }));
      receipt.graphLinuxSurreal = graphWorkers.linuxSurreal;
    }
    if (promptAudit) {
      verifyInput(promptAuditSource);
      verifyInput(graphLaunchSource);
      const linuxQualification = JSON.parse(verifyInput(linuxGraphQualification.path, linuxGraphQualification.sha256));
      const { readGraphVenueBuilds } = await import('./support/runtime-harness-parent-b4-graph-builds.mjs');
      const { supervisePromptAudit } = await import('./support/runtime-harness-parent-b4-prompt-audit.mjs');
      const selection = variants.find(variant => bindingKey(variant) === 'PROMPT-01/case/redacted-turn-manifest');
      requireBinding(selection, 'The selected routing root lacks its native PROMPT-01 variant');
      const builds = readGraphVenueBuilds({ inputs: selection.inputs, fixture, commands: freeze.packet, read: readBound });
      const workSignal = AbortSignal.any([setupAbort.signal, promptAuditAbort.signal, AbortSignal.timeout(deadlineDelay(workDeadline))]);
      promptAuditTask = supervisePromptAudit({ root, source: { insideRoot, ownedPath }, fixture, builds, qualification,
        linuxQualification, physical, workDeadline, terminalDeadline, signal: workSignal });
      promptAuditTask.catch(error => { if (!promptAuditAbort.signal.aborted) nativeFailure.abort(error); });
    }
    setupAbort.signal.throwIfAborted();
    requireBinding(process.hrtime.bigint() < workDeadline, 'The work window elapsed before the Cucumber start');
    receipt.child = await runChild(args, workDeadline, terminalDeadline, terminalBudget, () => {
      settleGraphWorkers(false)?.catch(() => {});
      promptAuditAbort.abort();
    }, nativeFailure.signal);
  } finally {
    try {
      if (graphWorkers) receipt.graphWorkerSettlement = await settleGraphWorkers(receipt.child?.exitCode === 0 && !receipt.child?.stopped);
      if (promptAuditTask) {
        promptAuditAbort.abort();
        try {
          receipt.promptAuditSettlement = await promptAuditTask;
        } catch (error) {
          const venues = error.promptAuditVenues ?? [];
          const retired = venues.length === 2 && venues.every(row => row.runtimeDirectoryAbsent === true);
          receipt.promptAuditSettlement = error.promptAuditSettlement ?? { status: retired ? 'interrupted' : 'unresolved', venues };
          throw error;
        }
      }
    } finally {
      process.off('SIGINT', interruptedDuringSetup);
      process.off('SIGTERM', interruptedDuringSetup);
    }
  }
  const requireTerminalTime = () => requireBinding(process.hrtime.bigint() < terminalDeadline, 'Root terminal evidence deadline elapsed');
  receipt.reports = {};
  for (const [kind, path] of Object.entries(files)) {
    requireTerminalTime();
    if (existsSync(insideRoot(path))) receipt.reports[kind] = { path, sha256: hash(readBound(path)) };
  }
  requireBinding(receipt.child.exitCode === 0 && !receipt.child.signal && !receipt.child.stopped,
    'The owned Cucumber child did not finish cleanly');
  requireTerminalTime();
  const legacy = readJson(files.json, receipt.reports.json.sha256);
  const messages = readBound(files.messages, receipt.reports.messages.sha256).toString('utf8').trimEnd().split('\n').map((line) => JSON.parse(line));
  const { reconcileReports } = await import('./support/runtime-harness-parent-b4-reports.mjs');
  requireTerminalTime();
  const caseGraph = commandId === 'b4-case-graph';
  const reconciled = reconcileReports(legacy, messages, variants, {
    commandId, attempt: fixture.attempt, contractDigest: event.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256,
  }, evidenceMediaType, { includeEvidence: caseGraph || Boolean(contextTerminal), routingCleanup: exactRoutingCase });
  if (caseGraph && graphResumeOnly) {
    const settled = receipt.graphWorkerSettlement;
    requireBinding(Array.isArray(settled) && settled.length === 2
      && ['linux', 'macos'].every(venue => settled.filter(row => row.venue === venue
        && row.result?.code === 0 && row.result.signal === null
        && row.forced === false && row.runtimeDirectoryAbsent === true).length === 1)
      && settled.find(row => row.venue === 'linux').containerAbsent === true,
    'GRAPH-06 did not retire both owned runtime stores and the Linux worker container');
  } else if (caseGraph) {
    for (const binding of ['GRAPH-04/case/native-accounting', 'GRAPH-05/case/native-cancellation']) {
      const selected = reconciled.find(row => row.binding === binding);
      const linux = selected?.evidence?.venues?.find(row => row.venue === 'linux');
      requireBinding(linux?.databaseArtifactSha256 === receipt.graphLinuxSurreal?.sha256 && !!linux?.databaseArtifactSha256,
        'The Linux graph case used a different staged database binary');
    }
  }
  if (contextTerminal) {
    for (const scenarioId of Object.keys(contextTerminal)) {
      const selected = reconciled.find(row => row.binding === `${scenarioId}/case/native-terminal`);
      const linux = selected?.evidence?.venues?.find(row => row.venue === 'linux');
      requireBinding(linux?.databaseArtifactSha256 === receipt.graphLinuxSurreal?.sha256 && !!linux?.databaseArtifactSha256,
        'The Linux terminal case used a different staged database binary');
    }
  }
  receipt.observations = reconciled.map(({ binding, cucumberAttemptId }) => ({ binding, cucumberAttemptId }));
  receipt.resolvedVariantInputs = variants.map(({ inputs }) => inputs);
  requireTerminalTime();
  receipt.disposition = 'RECONCILED_CHILD';
} catch (error) {
  if (Array.isArray(error.graphWorkerSettlement)) receipt.graphWorkerSettlement = error.graphWorkerSettlement;
  receipt.disposition = receipt.cucumberStarts === 0 ? 'BLOCKED' : 'UNRECONCILED_CHILD';
  receipt.reason = error.message;
  process.exitCode = 1;
} finally {
  const record = `${JSON.stringify(receipt)}\n`;
  if (receiptFile !== undefined) {
    try {
      writeFileSync(receiptFile, record);
    } finally {
      closeSync(receiptFile);
    }
  }
  process.stderr.write(record);
}
