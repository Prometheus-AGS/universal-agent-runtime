# GRAPH-06 checkpoint resume handoff

When a child has already performed its tool action and the graph stops before delivering its answer, restarting the service must complete that answer once under the original rules. The Mac and Linux runs both demonstrated this on RC.7 candidate `7315234249b4466f51abec895e4b4d730ed05143e8fccd3fb05b3bdca7f6f826`. Both reopened the saved checkpoint after graceful shutdown and a catalog change. The control rejected a repeated effect, missing delivery and substituted rules on each capture.

## Integrating the source

The numbered patches carry the reviewed compile repair, three launcher exports, governed child admission, checkpoint value digest, trusted world-state provenance, native setup and tool receipt assertion. They target the local RC.7 working source. The frozen candidate and the surrounding working tree have separate identities. The before and after SHA-256 values for the 13 working-source paths are in [working-source-digests.json](working-source-digests.json).

The integration base is still needed. At origin/main commit `06c7a0e5083039d43e079e8719ebb05f1b8952ee`, the checkpoint writer predates the effect-receipt logic and the GRAPH-06 native setup and resume verifier modules are absent. Merging this handoff would place the review materials in the repository. An executable runtime change requires the matching RC.7 source baseline, application of the numbered changes missing there, and verification of the resulting candidate. All seven patches were reverse-applied and reapplied in sequence to copies of the working files. All 13 returned to their original SHA-256 values.

## Qualification evidence

The [recorded KBD observation](evidence/observation.json) identifies the candidate and the digests of its six command outputs. The [qualification proof](evidence/qualified-proof.json) links the build identities, native Mac and Linux witnesses, case and control. The [independent review](evidence/independent-review.md) describes the observed outcome and its limits. Qualification covered a controlled stop and graceful restart per platform. This handoff does not qualify a build of the PR branch or a release installation.
