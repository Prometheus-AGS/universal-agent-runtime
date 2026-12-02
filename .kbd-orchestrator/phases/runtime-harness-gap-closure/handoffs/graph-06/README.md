# GRAPH-06 checkpoint resume handoff

When a child has already performed its tool action and the graph stops before delivering its answer, restarting the service must complete that answer once under the original rules. The Mac and Linux runs both demonstrated this on RC.7 candidate `7315234249b4466f51abec895e4b4d730ed05143e8fccd3fb05b3bdca7f6f826`. Both reopened the saved checkpoint after graceful shutdown and a catalog change. The control rejected a repeated effect, missing delivery and substituted rules on each capture.

## Integrating the source

The numbered patches carry the reviewed compile repair, three launcher exports, governed child admission, checkpoint value digest, trusted world-state provenance, native setup and tool receipt assertion. They target the local RC.7 working source. The frozen candidate and the surrounding working tree have separate identities. The before and after SHA-256 values for the 13 working-source paths are in [working-source-digests.json](working-source-digests.json).

The Mac retained Git tree `9cbc0041cea9a2b9baf7ba3c18c1e857d9fd6091` and the staged native source. The UAR repository contained 1,842 commit objects at recovery, none with that root tree. [PR #559](https://github.com/Prometheus-AGS/universal-agent-runtime/pull/559) reconstructs the compiler and verifier prerequisites on published main. It includes the compile repair and the matching test fixtures.

[PR #558](https://github.com/Prometheus-AGS/universal-agent-runtime/pull/558) now contains the executable changes. It restores the original delivery-only rule comparison, governed child admission, checkpoint digest handling and trusted world-state provenance. The native launcher, worker support and receipt verifier use the reviewed source from the signed attempt. The numbered patches document the earlier working-tree handoff. The candidate-specific qualification status is recorded in the PR description.

## Qualification evidence

The [recorded KBD observation](evidence/observation.json) identifies the candidate and the digests of its six command outputs. The [qualification proof](evidence/qualified-proof.json) links the build identities, native Mac and Linux witnesses, case and control. The [independent review](evidence/independent-review.md) describes the observed outcome and its limits. Qualification covered a controlled stop and graceful restart per platform. These receipts identify the original native inventory. Qualification of an installation requires the release process.
