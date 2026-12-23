## 1. W07 · Qualify a disposable native RunPod worker and verify termination

- [ ] 1.1 Resolve prerequisites (W02, W04, W06) and bind the exact scope to a reviewed revision.
- [ ] 1.2 RunPod adapter and Flint. Launch the native candidate with explicit provider deadline, verify a model, stream and terminate.

## 2. VLBV/BDD

- [ ] 2.1 C01 · Given a single approved profile, when the provider reports running, then one real synthetic completion crosses the isolated bridge after model verification. Actual GPU, process tree, image digest, private peer, hardware and residency reports, external observer and output. The engine’s controlled egress canary must remain untouched for a production claim.
- [ ] 2.2 C02 · Given an active stream and queued request, when the first is cancelled, then the next completes. After a 60-second trial idle threshold the service withdraws and releases. Independent counters, timestamps, final usage and no unexpected endpoint. A status poll during idle must not defer teardown. Production default remains 600 seconds.
- [ ] 2.3 C04 · Given a fresh RunPod Pod, when deployed from the native image, then verify the effective scheduled deadline, no published inference ports, no Python dependency, no retained mounts and clean termination. Provider readback, image manifest and runtime observation, Pod inventory and storage query. A stopped Pod alone fails the disposable policy.
- [ ] 2.4 Given a stopped Pod with a lingering charge or an uncertain termination, when the operator views the result, then cleanup remains unresolved and new exposure is blocked until inventory and cost reconcile.

## 3. Disposition

- [ ] 3.1 **Gate C-R** records live Pod evidence, compute release, storage state and settlement.
- [ ] 3.2 Record gaps, original observations and rollback evidence. Never treat this document as permission to execute.
