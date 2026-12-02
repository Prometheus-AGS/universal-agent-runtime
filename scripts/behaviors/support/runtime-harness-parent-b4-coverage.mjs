import { createHash, randomUUID } from 'node:crypto';
import { constants, createReadStream } from 'node:fs';
import { link, lstat, open, realpath, unlink } from 'node:fs/promises';
import { posix as path } from 'node:path';
import { isDeepStrictEqual } from 'node:util';

const SCENARIO = 'PROFILE-03';
export const coverageCommandId = 'frontend-unit-coverage';
const COVERAGE_START = `local/${coverageCommandId}`;
const COVERAGE_ARGV_SHA = '2902e9641ca8f24f46ee2356104407304c6af0f36e21ed6982bdae1b35bb3308';
const BUILD_ROOT = 'target/runtime-harness-gap-closure/b4-build';
export const coverageOutputs = Object.freeze({
  frontendRun: `${BUILD_ROOT}/receipts/frontend-unit-coverage-host.json`,
  frontendTests: `${BUILD_ROOT}/receipts/frontend-unit-tests.json`,
  frontendCoverage: `${BUILD_ROOT}/coverage/coverage-final.json`,
});
const VITEST_CONFIG = 'frontend/vitest.config.ts';
const VITEST_CONFIG_SHA = '4c6b249ab742a50e83699e1fe0405da2d49ed8fd2b2b80a34355c035ff478f88';
const VITEST_LOCK = 'frontend/pnpm-lock.yaml';
const VITEST_LOCK_SHA = '9589994a7b347b8897b4313f7efd33d126276b7a3905c1d89ee9f7aec5928620';
const EXPECTED_RUNTIME = { node: 'v24.18.0', corepack: '0.35.0', pnpm: '11.15.0', vitest: '5.1.0', coverageV8: '5.1.0' };
export const coverageTranscripts = Object.freeze({
  stdout: `${BUILD_ROOT}/receipts/frontend-unit-coverage.stdout`,
  stderr: `${BUILD_ROOT}/receipts/frontend-unit-coverage.stderr`,
});
const INCLUDE = ['src/**/*.{ts,tsx}'];
const EXCLUDE = ['src/**/*.test.{ts,tsx}', 'src/test/**', '**/*.d.ts'];
const METRICS = ['lines', 'statements', 'functions', 'branches'];
const THRESHOLDS = Object.fromEntries(METRICS.map(name => [name, 60]));
const COVERAGE_CONFIG = { project: 'unit', provider: 'v8', include: INCLUDE, exclude: EXCLUDE, thresholds: THRESHOLDS };
const HISTORICAL_TESTS_SHA = 'b67b98b1397b757596d69f988339893c568880b593cab399cea9c74caef0e169';
const HISTORICAL_MANIFEST_SHA = 'ee58516e85f23b6e7efb0977b22ff7454a664448f007f31852fccbe455fec0ba';
const MAX_INPUT = 128 * 1024 * 1024;

const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const isDigest = value => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const isCount = value => Number.isSafeInteger(value) && value >= 0;
const isRecord = value => value !== null && typeof value === 'object' && !Array.isArray(value);

function requireFact(condition, code, details = {}) {
  if (!condition) throw Object.assign(new Error(`${SCENARIO} ${code}`), { code, details });
}

async function readJson(filename, signal, expectedDigest) {
  const file = await open(filename, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  let bytes;
  try {
    const info = await file.stat();
    requireFact(info.isFile() && info.size <= MAX_INPUT, 'coverage_attachment_invalid');
    bytes = Buffer.alloc(info.size + 1);
    let offset = 0;
    while (offset < bytes.length) {
      signal?.throwIfAborted();
      const { bytesRead } = await file.read(bytes, offset, bytes.length - offset, offset);
      if (bytesRead === 0) break;
      offset += bytesRead;
    }
    requireFact(offset === info.size, 'coverage_attachment_digest_mismatch');
    bytes = bytes.subarray(0, offset);
  } finally {
    await file.close();
  }
  const sha256 = sha(bytes);
  requireFact(expectedDigest === undefined || sha256 === expectedDigest, 'coverage_attachment_digest_mismatch');
  try {
    return { value: JSON.parse(bytes), sha256 };
  } catch {
    throw Object.assign(new Error(`${SCENARIO} coverage_attachment_invalid_json`), { code: 'coverage_attachment_invalid_json' });
  }
}

async function checkedJson(input, signal) {
  requireFact(input && isDigest(input.sha256) && typeof input.path === 'string' && path.isAbsolute(input.path),
    'coverage_attachment_unbound');
  return (await readJson(input.path, signal, input.sha256)).value;
}

function scopedPath(root, filename) {
  requireFact(typeof filename === 'string' && path.isAbsolute(root) && path.isAbsolute(filename),
    'coverage_nonabsolute_report_path');
  const relative = path.relative(root, filename);
  requireFact(relative.startsWith('src/') && !relative.startsWith('src/test/')
    && /\.(ts|tsx)$/.test(relative) && !/\.(d\.ts|test\.tsx?)$/.test(relative), 'coverage_report_path_out_of_scope');
  return relative;
}

function mappedCoverage(map, root) {
  requireFact(isRecord(map), 'coverage_map_missing');
  const byFile = new Map();
  for (const [filename, record] of Object.entries(map)) {
    const relative = scopedPath(root, filename);
    requireFact(isRecord(record) && scopedPath(root, record.path) === relative && !byFile.has(relative),
      'coverage_path_ambiguous');
    byFile.set(relative, record);
  }
  return byFile;
}

function matchingKeys(entries, counters) {
  return isRecord(entries) && isRecord(counters) && isDeepStrictEqual(Object.keys(entries).sort(), Object.keys(counters).sort());
}

function counts(values) {
  requireFact(values.every(isCount), 'coverage_counter_invalid');
  return { covered: values.filter(value => value > 0).length, total: values.length };
}

function rawFileMetrics(file) {
  requireFact(matchingKeys(file.statementMap, file.s) && matchingKeys(file.fnMap, file.f)
    && matchingKeys(file.branchMap, file.b), 'coverage_counter_schema_mismatch');
  const byLine = new Map();
  for (const [key, statement] of Object.entries(file.statementMap)) {
    const line = statement?.start?.line;
    const hits = file.s[key];
    requireFact(isCount(line) && line > 0 && isCount(hits), 'coverage_line_counter_invalid');
    byLine.set(line, Math.max(byLine.get(line) ?? 0, hits));
  }
  const branchCounters = [];
  for (const [key, branch] of Object.entries(file.branchMap)) {
    const hits = file.b[key];
    requireFact(Array.isArray(branch?.locations) && Array.isArray(hits) && hits.length === branch.locations.length,
      'coverage_branch_counter_schema_mismatch');
    branchCounters.push(...hits);
  }
  return {
    lines: counts([...byLine.values()]),
    statements: counts(Object.values(file.s)),
    functions: counts(Object.values(file.f)),
    branches: counts(branchCounters),
  };
}

function aggregate(byFile) {
  const totals = Object.fromEntries(METRICS.map(name => [name, { covered: 0, total: 0 }]));
  const perFile = {};
  for (const [filename, file] of byFile) {
    perFile[filename] = rawFileMetrics(file);
    for (const metric of METRICS) {
      totals[metric].covered += perFile[filename][metric].covered;
      totals[metric].total += perFile[filename][metric].total;
    }
  }
  return { totals, perFile };
}

function actualTests(tests) {
  requireFact(tests?.success === true && Array.isArray(tests.testResults) && tests.testResults.length > 0
    && tests.numFailedTestSuites === 0 && tests.numPassedTests > 0 && tests.numFailedTests === 0,
  'coverage_no_successful_test_run');
  requireFact(tests.testResults.every(result => result.status === 'passed' && Array.isArray(result.assertionResults)),
    'coverage_test_result_mismatch');
  const assertions = tests.testResults.flatMap(result => result.assertionResults);
  const passed = assertions.filter(assertion => assertion.status === 'passed').length;
  const failed = assertions.filter(assertion => assertion.status === 'failed').length;
  requireFact(assertions.length === tests.numTotalTests && passed === tests.numPassedTests
    && failed === tests.numFailedTests, 'coverage_test_result_mismatch');
  return { executed: passed + failed, discovered: assertions.length, passed, failed };
}

function historicalReadback(tests, manifest, scope, inputs) {
  requireFact(inputs.historicalVitest.sha256 === HISTORICAL_TESTS_SHA
    && inputs.historicalManifest.sha256 === HISTORICAL_MANIFEST_SHA, 'coverage_historical_identity_mismatch');
  const rows = manifest.profiles?.filter(row => row.name === 'unit-coverage');
  requireFact(rows?.length === 1 && rows[0].exitCode === 1 && rows[0].sha256 === HISTORICAL_TESTS_SHA,
    'coverage_historical_process_mismatch');
  const byFile = mappedCoverage(tests.coverageMap, scope.historicalFrontendRoot);
  requireFact(byFile.size === 360 && tests.numPassedTests === 288 && tests.numFailedTests === 0,
    'coverage_historical_inventory_mismatch');
  const { totals, perFile } = aggregate(byFile);
  return { files: 360, rawExit: 1, tests: actualTests(tests), totals, perFile, paths: [...byFile.keys()].sort() };
}

function comparePaths(current, historical) {
  const currentPaths = Object.keys(current.perFile).sort();
  const historicPaths = new Set(historical.paths);
  const common = currentPaths.filter(filename => historicPaths.has(filename));
  return {
    commonFiles: common.length,
    currentOnly: currentPaths.filter(filename => !historicPaths.has(filename)),
    historicalOnly: historical.paths.filter(filename => !Object.hasOwn(current.perFile, filename)),
  };
}

function inventoryIsBound(scope) {
  const names = scope.expectedPaths;
  return Array.isArray(names) && names.length > 0 && names.every((name, index) => typeof name === 'string'
    && scopedPath(scope.frontendRoot, path.join(scope.frontendRoot, name)) === name && (index === 0 || names[index - 1] < name))
    && sha(names.join('\n') + '\n') === scope.expectedPathsSha256;
}

function verifyCurrent({ scope, run, tests, coverage, testsSha, coverageSha, frontendBuildSha }) {
  requireFact(scope.schemaVersion === 1 && scope.scenarioId === SCENARIO && run.schemaVersion === 1
    && run.commandId === coverageCommandId && run.attemptId === scope.attemptId
    && typeof scope.attemptId === 'string' && scope.attemptId.length > 0
    && isDigest(scope.contractDigest) && run.contractDigest === scope.contractDigest
    && isDigest(scope.candidateSourceSha256) && run.candidateSourceSha256 === scope.candidateSourceSha256
    && run.cwd === scope.cwd && run.frontendRoot === scope.frontendRoot
    && isDigest(frontendBuildSha) && run.frontendBuild?.sha256 === frontendBuildSha
    && run.testsSha256 === testsSha && run.coverageSha256 === coverageSha
    && isDigest(scope.vitestConfigSha256) && run.vitestConfigSha256 === scope.vitestConfigSha256
    && isDeepStrictEqual(run.argv, scope.argv), 'coverage_candidate_run_mismatch');
  requireFact(run.rawExit === 0 && run.project === 'unit' && run.provider === 'v8', 'coverage_command_failed');
  requireFact(run.physicalStart === COVERAGE_START && run.vitestLockSha256 === VITEST_LOCK_SHA
    && isDeepStrictEqual(run.runtimeVersions, EXPECTED_RUNTIME) && isDigest(scope.resolvedDependencyGraphSha256)
    && run.resolvedDependencyGraphSha256 === scope.resolvedDependencyGraphSha256,
  'coverage_runtime_unqualified');
  requireFact(isDeepStrictEqual(run.include, INCLUDE) && isDeepStrictEqual(run.exclude, EXCLUDE)
    && isDeepStrictEqual(run.thresholds, THRESHOLDS), 'coverage_config_scope_mismatch');
  const testCounts = actualTests(tests);
  const byFile = mappedCoverage(coverage, scope.frontendRoot);
  const actualPaths = [...byFile.keys()].sort();
  requireFact(inventoryIsBound(scope) && isDeepStrictEqual(actualPaths, scope.expectedPaths), 'coverage_source_inventory_mismatch');
  const { totals, perFile } = aggregate(byFile);
  requireFact(METRICS.every(name => isCount(totals[name].total) && totals[name].total > 0), 'coverage_empty_denominator');
  const below = METRICS.filter(name => totals[name].covered * 100 < THRESHOLDS[name] * totals[name].total);
  requireFact(below.length === 0, 'coverage_below_threshold', { below });
  requireFact(isDeepStrictEqual(tests.coverageMap, coverage), 'coverage_report_pair_mismatch');
  return { attemptId: run.attemptId, candidateSourceSha256: run.candidateSourceSha256, rawExit: run.rawExit,
    frontendBuildSha256: frontendBuildSha, testCounts, fileCount: actualPaths.length,
    sourceInventorySha256: scope.expectedPathsSha256, totals, perFile };
}

async function inputsForVerification({ inputs, signal }) {
  const names = ['frontendScope', 'frontendRun', 'frontendTests', 'frontendCoverage', 'historicalVitest', 'historicalManifest'];
  const reads = await Promise.allSettled(names.map(name => checkedJson(inputs[name], signal)));
  const rejected = reads.find(read => read.status === 'rejected');
  if (rejected) throw rejected.reason;
  const [scope, run, tests, coverage, historical, manifest] = reads.map(read => read.value);
  return { caseInput: { scope, run, tests, coverage, testsSha: inputs.frontendTests.sha256,
    coverageSha: inputs.frontendCoverage.sha256, frontendBuildSha: inputs.frontendBuild?.sha256 },
    historical: historicalReadback(historical, manifest, scope, inputs),
    historicalCoverage: historical.coverageMap };
}

export async function verifyProfile03Case(context) {
  const { caseInput, historical } = await inputsForVerification(context);
  const current = verifyCurrent(caseInput);
  return { scenarioId: SCENARIO, current, historical, pathComparison: comparePaths(current, historical) };
}

async function retainedTranscript(filename, signal) {
  const metadata = await lstat(filename);
  requireFact(metadata.isFile() && await realpath(filename) === filename && metadata.uid === process.getuid()
    && (metadata.mode & 0o077) === 0 && metadata.size <= MAX_INPUT, 'coverage_transcript_unowned');
  const hash = createHash('sha256');
  for await (const bytes of createReadStream(filename, { flags: constants.O_RDONLY | constants.O_NOFOLLOW, signal })) hash.update(bytes);
  return hash.digest('hex');
}

/** The physical scheduler owns containment, the clean command environment,
 * and the deadline. This producer owns the one exact argv and its receipt. */
export async function runProfile03Predecessor({ root, fixture, command, physicalStart, inputs, frontendBuild, readFrozenInput, runOwned, signal }) {
  signal.throwIfAborted();
  requireFact(process.platform === 'darwin' && process.arch === 'x64' && physicalStart === COVERAGE_START
    && command?.kind === 'scenario' && command.id === coverageCommandId && command.cwd === '.'
    && isDeepStrictEqual(command.scenarioIds, [SCENARIO]) && sha(JSON.stringify(command.argv)) === COVERAGE_ARGV_SHA
    && isDigest(frontendBuild?.sha256) && typeof runOwned === 'function', 'coverage_physical_start_changed');
  requireFact(root === await realpath(root), 'coverage_candidate_root_changed');
  const [scope, historicalTests, historicalManifest] = ['frontendScope', 'historicalVitest', 'historicalManifest'].map(name => {
    const input = inputs[name];
    requireFact(input && isDigest(input.sha256), 'coverage_attachment_unbound');
    return JSON.parse(readFrozenInput(input.path, input.sha256));
  });
  const frontendRoot = path.join(root, 'frontend');
  requireFact(fixture.attempt === 1 && scope.schemaVersion === 1 && scope.scenarioId === SCENARIO
    && scope.attemptId === 'attempt-001' && isDigest(scope.contractDigest) && scope.contractDigest === fixture.contractDigest
    && isDigest(scope.candidateSourceSha256)
    && scope.candidateSourceSha256 === fixture.candidateSourceSha256 && scope.attemptId === fixture.attemptId
    && scope.frontendRoot === frontendRoot && frontendRoot === await realpath(frontendRoot) && scope.cwd === command.cwd
    && isDeepStrictEqual(scope.argv, command.argv) && scope.vitestConfigSha256 === VITEST_CONFIG_SHA && inventoryIsBound(scope)
    && isDigest(scope.resolvedDependencyGraphSha256),
  'coverage_candidate_scope_changed');
  for (const [file, sha256] of [[VITEST_CONFIG, VITEST_CONFIG_SHA], [VITEST_LOCK, VITEST_LOCK_SHA]]) readFrozenInput(file, sha256);
  const historical = historicalReadback(historicalTests, historicalManifest, scope, inputs);
  const output = Object.fromEntries(Object.entries(coverageOutputs).map(([name, relative]) => [name, path.join(root, relative)]));
  for (const [name, filename] of Object.entries(output)) {
    // The report directory is a fresh Vitest-owned child. The runner may
    // remove or recreate it before writing, so validate its parent here.
    const parent = name === 'frontendCoverage' ? path.join(root, BUILD_ROOT) : path.dirname(filename);
    const owner = await lstat(parent);
    requireFact(await realpath(parent) === parent && owner.isDirectory() && owner.uid === process.getuid()
      && (owner.mode & 0o077) === 0, 'coverage_output_root_unowned');
    const beforeStart = name === 'frontendCoverage' ? path.dirname(filename) : filename;
    requireFact(await lstat(beforeStart).then(() => false, error => {
      if (error.code !== 'ENOENT') throw error;
      return true;
    }), 'coverage_output_already_present');
  }
  let settled;
  const stdout = await open(path.join(root, coverageTranscripts.stdout), 'wx', 0o600);
  try {
    const stderr = await open(path.join(root, coverageTranscripts.stderr), 'wx', 0o600);
    try {
      signal.throwIfAborted();
      settled = await runOwned({ physicalStart, argv: Object.freeze([...command.argv]), cwd: root,
        stdout: stdout.fd, stderr: stderr.fd, signal });
      await stdout.sync();
      await stderr.sync();
    } finally {
      await stderr.close();
    }
  } finally {
    await stdout.close();
  }
  signal.throwIfAborted();
  requireFact(settled?.physicalStart === physicalStart && settled.cwd === root && settled.processTreeSettled === true
    && settled.stdioClosed === true && settled.child?.pid > 0 && settled.child.exitCode === 0 && settled.child.signalCode === null
    && isDeepStrictEqual(settled.child.spawnargs, command.argv), 'coverage_command_failed');
  requireFact(isDeepStrictEqual(settled.runtimeVersions, EXPECTED_RUNTIME)
    && settled.resolvedDependencyGraphSha256 === scope.resolvedDependencyGraphSha256 && settled.privateTempSettled === true
    && isDeepStrictEqual(settled.effectiveCoverage, COVERAGE_CONFIG),
  'coverage_runtime_unqualified');
  for (const filename of [output.frontendTests, output.frontendCoverage]) {
    const actual = await lstat(filename);
    requireFact(await realpath(filename) === filename && actual.isFile() && actual.uid === process.getuid()
      && (actual.mode & 0o022) === 0, 'coverage_report_unowned');
  }
  const [tests, coverage] = await Promise.all([readJson(output.frontendTests, signal), readJson(output.frontendCoverage, signal)]);
  for (const [file, sha256] of [[VITEST_CONFIG, VITEST_CONFIG_SHA], [VITEST_LOCK, VITEST_LOCK_SHA]]) readFrozenInput(file, sha256);
  const transcripts = Object.fromEntries(await Promise.all(Object.entries(coverageTranscripts).map(async ([name, file]) =>
    [name, { path: file, sha256: await retainedTranscript(path.join(root, file), signal) }])));
  const run = { schemaVersion: 1, commandId: command.id, physicalStart, attemptId: fixture.attemptId,
    contractDigest: fixture.contractDigest, candidateSourceSha256: fixture.candidateSourceSha256, cwd: command.cwd, frontendRoot, frontendBuild,
    argv: settled.child.spawnargs, rawExit: settled.child.exitCode, vitestConfigSha256: VITEST_CONFIG_SHA,
    vitestLockSha256: VITEST_LOCK_SHA, runtimeVersions: settled.runtimeVersions,
    resolvedDependencyGraphSha256: settled.resolvedDependencyGraphSha256,
    ...settled.effectiveCoverage, transcripts,
    testsSha256: tests.sha256, coverageSha256: coverage.sha256 };
  const current = verifyCurrent({ scope, run, tests: tests.value, coverage: coverage.value,
    testsSha: tests.sha256, coverageSha: coverage.sha256, frontendBuildSha: frontendBuild.sha256 });
  signal.throwIfAborted();
  const record = output.frontendRun;
  const scratch = `${record}.${randomUUID()}.part`;
  const file = await open(scratch, 'wx', 0o600);
  try {
    try {
      await file.writeFile(JSON.stringify(run) + '\n');
      await file.sync();
    } finally {
      await file.close();
    }
    signal.throwIfAborted();
    await link(scratch, record);
  } finally {
    await unlink(scratch);
  }
  return { scenarioId: SCENARIO, current, historical, pathComparison: comparePaths(current, historical) };
}

function challenge(input, id, mutate, expected, details) {
  const changed = structuredClone(input);
  mutate(changed);
  try {
    verifyCurrent(changed);
  } catch (error) {
    requireFact(error?.code === expected && (details === undefined || isDeepStrictEqual(error.details, details)),
      'coverage_control_wrong_rejection', { id, expected, observed: error?.code });
    return { id, rejection: expected, ...(details === undefined ? {} : { details }) };
  }
  requireFact(false, 'coverage_control_accepted', { id });
}

export async function verifyProfile03Control(context) {
  const { caseInput, historical, historicalCoverage } = await inputsForVerification(context);
  const current = verifyCurrent(caseInput);
  const control = (id, mutate, code, details) => challenge(caseInput, id, mutate, code, details);
  return { scenarioId: SCENARIO, current, historical, controls: [
    control('changed_exclusion', input => input.run.exclude.push('src/features/**'), 'coverage_config_scope_mismatch'),
    control('missing_eligible_file', input => delete input.coverage[Object.keys(input.coverage).sort()[0]], 'coverage_source_inventory_mismatch'),
    control('historical_as_current', input => {
      input.coverage = Object.fromEntries(Object.entries(historicalCoverage).map(([filename, row]) => {
        const currentPath = path.join(input.scope.frontendRoot, scopedPath(input.scope.historicalFrontendRoot, filename));
        return [currentPath, { ...row, path: currentPath }];
      }));
    }, 'coverage_source_inventory_mismatch'),
    control('only_branches_below_gate', input => {
      for (const file of Object.values(input.coverage)) Object.values(file.b).forEach(hits => hits.fill(0));
    }, 'coverage_below_threshold', { below: ['branches'] }),
    control('empty_reported_as_full', input => {
      input.run.reportedBranchesPercent = 100;
      for (const file of Object.values(input.coverage)) { file.branchMap = {}; file.b = {}; }
    }, 'coverage_empty_denominator'),
    control('all_skipped', input => { input.tests.numPendingTests = input.tests.numTotalTests; input.tests.numPassedTests = 0; },
      'coverage_no_successful_test_run'),
  ] };
}
