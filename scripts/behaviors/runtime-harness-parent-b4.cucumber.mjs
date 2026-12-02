export default {
  paths: [
    'scripts/behaviors/features/runtime-harness-parent-b4-context.feature',
    'scripts/behaviors/features/runtime-harness-parent-b4-profiles.feature',
    'scripts/behaviors/features/runtime-harness-parent-b4-graph.feature',
    'scripts/behaviors/features/routing-exact-choice.feature',
  ],
  import: [
    'scripts/behaviors/steps/runtime-harness-parent-b4.steps.mjs',
    'scripts/behaviors/steps/routing-exact-choice.steps.mjs',
    'scripts/behaviors/steps/routing-stream-interruption.steps.mjs',
  ],
  language: 'en',
  order: 'defined',
  parallel: 0,
  retry: 0,
  strict: true,
  publish: false,
};
