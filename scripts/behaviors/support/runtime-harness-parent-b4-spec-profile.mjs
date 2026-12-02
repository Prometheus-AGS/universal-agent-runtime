import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { specProfileInputs } from './runtime-harness-parent-b4-bindings.mjs';

function readOriginal(inputs, key) {
  const approved = specProfileInputs[key];
  assert.deepEqual(inputs[key], approved, `${key} must identify the retained original`);
  const bytes = readFileSync(approved.path);
  assert.equal(createHash('sha256').update(bytes).digest('hex'), approved.sha256);
  return JSON.parse(bytes);
}

function assertOriginalClaims(snapshot, verification, handoff) {
  assert.equal(snapshot.phase, 'runtime-harness-gap-closure');
  assert.equal(snapshot.recordedAtRevision, 1036);
  assert.equal(snapshot.planRevision, 178);
  assert.equal(snapshot.stageId, 'spec');
  assert.equal(snapshot.statusAtReadback, 'in_progress');
  assert.deepEqual(snapshot.canonicalContract, { observation: 'missing', binding: null });
  assert.equal(snapshot.profileCertificationReceiptPresentAtReadback, false, 'Runtime certification was absent');
  assert.equal(snapshot.verification.classification, 'spec_artifacts_only');
  assert.equal(snapshot.verification.tier, 0);
  assert.equal(snapshot.verification.runtimeTestsRunInReferencedReceipt, false, 'The original receipt observed no runtime tests');
  assert.deepEqual(snapshot.verification.source, specProfileInputs.specVerification);
  assert.equal(verification.kind, snapshot.verification.classification);
  assert.equal(verification.tier, snapshot.verification.tier);
  assert.equal(verification.runtimeTestsRun, snapshot.verification.runtimeTestsRunInReferencedReceipt);

  const prior = snapshot.originalPriorReadinessReflection;
  assert.equal(prior.phaseStatusAtReadback, 'complete');
  assert.deepEqual(prior.canonicalStages, {});
  assert.equal(prior.reflectionArtifactPresent, false, 'A prior reflection artifact was absent');
  assert.equal(prior.reflectionHandoffPresent, false);
  assert.deepEqual(prior.executionHandoff, specProfileInputs.priorExecuteHandoff);
  assert.equal(handoff.stage, 'execute');
  assert.equal(handoff.nextStage, 'reflect');
}

export function verifyProfile06({ inputs, mode }) {
  const snapshot = readOriginal(inputs, 'specReadback');
  const verification = readOriginal(inputs, 'specVerification');
  const handoff = readOriginal(inputs, 'priorExecuteHandoff');
  assertOriginalClaims(snapshot, verification, handoff);

  const rejectedClaims = [];
  if (mode === 'control') {
    const controls = [
      {
        claim: 'runtime certification',
        change: (copy) => { copy.profileCertificationReceiptPresentAtReadback = true; },
        error: /Runtime certification was absent/,
      },
      {
        claim: 'runtime test pass',
        change: (copy) => { copy.verification.runtimeTestsRunInReferencedReceipt = true; },
        error: /The original receipt observed no runtime tests/,
      },
      {
        claim: 'completed prior readiness reflection',
        change: (copy) => { copy.originalPriorReadinessReflection.reflectionArtifactPresent = true; },
        error: /A prior reflection artifact was absent/,
      },
    ];
    for (const { claim, change, error } of controls) {
      const copy = structuredClone(snapshot);
      change(copy);
      assert.throws(() => assertOriginalClaims(copy, verification, handoff), { name: 'AssertionError', message: error });
      rejectedClaims.push(claim);
    }
    assertOriginalClaims(snapshot, verification, handoff);
  }

  return {
    originalSpecRevision: snapshot.recordedAtRevision,
    originalSpecVerification: verification.kind,
    originalSpecVerificationTier: verification.tier,
    originalReceiptRanRuntimeTests: verification.runtimeTestsRun,
    originalPriorReflectionHandoffPresent: snapshot.originalPriorReadinessReflection.reflectionHandoffPresent,
    rejectedClaims,
  };
}
