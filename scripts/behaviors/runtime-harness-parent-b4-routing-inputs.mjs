import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, realpathSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { firstRoutingFixtureInputs, fixturePath, parentB4Inputs } from './support/runtime-harness-parent-b4-admission.mjs';
import { bindingKey, bindingPaths, bindings, sourcePaths, stepPaths } from './support/runtime-harness-parent-b4-bindings.mjs';

// Source-only inputs for the two exact routing roots. The parent freeze also
// binds its other roots, fixture identity, dependency pool and native receipts.
const root = realpathSync(process.cwd());
const source = parentB4Inputs(root);
const { approved, packetPlan, schedule, planIdentity } = source.readPlan();
const packet = packetPlan.behaviorCommandPlan;
const focused = packet.firstLocalRoutingGroupFreeze;
const commandIds = ['b4-case-routing-exact', 'b4-control-routing-exact'];
const commands = {};
const paths = new Set([focused.runner, focused.configuration, 'scripts/behaviors/support/runtime-harness-parent-b4-bindings.mjs',
  ...sourcePaths, ...stepPaths, ...bindingPaths]);
const cucumber = 'node_modules/@cucumber/cucumber';
const packageMetadata = JSON.parse(readFileSync(source.insideRoot(`${cucumber}/package.json`)));
assert.equal(packageMetadata.version, packet.cucumberVersion, 'The installed source parser differs from the pinned Cucumber version');
const { loadConfiguration, loadSources } = await import(pathToFileURL(source.insideRoot(`${cucumber}/lib/api/wrapper.mjs`)).href);
const environment = { cwd: root, env: process.env };

for (const commandId of commandIds) {
  const command = approved.boundaryPacket.commands.find(row => row.id === commandId);
  assert.ok(command && command.cwd === '.');
  const { variants, requiredSourcePaths } = firstRoutingFixtureInputs(packet, command);
  for (const path of requiredSourcePaths) paths.add(path);
  for (const variant of variants) {
    const binding = bindings[bindingKey(variant)];
    assert.deepEqual([binding?.commandId, binding?.uri, binding?.expandedName], [commandId, variant.uri, variant.expandedName]);
    assert.deepEqual(Object.keys(variant.inputs).sort(), [...binding.inputs].sort());
  }
  const firstOption = command.argv.indexOf('--config');
  assert.ok(firstOption > 0 && command.argv[firstOption + 1] === focused.configuration);
  const configured = await loadConfiguration({ file: focused.configuration, profiles: [], provided: command.argv.slice(firstOption) }, environment);
  const sources = configured.runConfiguration.sources;
  async function checkSelection(selection, expected) {
    const { plan, errors } = await loadSources(selection, environment);
    assert.deepEqual(errors, []);
    assert.deepEqual(plan.map(row => [row.uri, row.location.line, row.location.column, row.name]),
      expected.map(row => [row.uri, row.line, row.column, row.expandedName]));
  }
  await checkSelection(sources, variants);
  for (const scenarioId of command.scenarioIds) {
    await checkSelection({ ...sources, tagExpression: `${sources.tagExpression} and @${scenarioId}` },
      variants.filter(variant => variant.scenarioId === scenarioId));
  }
  commands[commandId] = { variants };
}

const [caseStart, controlStart] = commandIds.map(commandId => schedule.starts.find(row => row.definition === commandId));
assert.ok(caseStart && controlStart && caseStart.positionOneBased < controlStart.positionOneBased);
for (const id of focused.caseBuildRequirement.settledPhysicalStarts) {
  assert.ok(schedule.starts.some(row => row.id === id && row.positionOneBased < caseStart.positionOneBased));
}

const sourceInputSha256 = Object.fromEntries([...paths].sort().map(path => [path,
  createHash('sha256').update(source.readBound(path)).digest('hex')]));
process.stdout.write(`${JSON.stringify({ planIdentity, fixtureSetPath: fixturePath, commands, sourceInputSha256 }, null, 2)}\n`);
