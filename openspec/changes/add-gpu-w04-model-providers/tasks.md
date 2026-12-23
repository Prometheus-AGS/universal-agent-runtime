## 1. W04 · Model SideHop and RunPod lifecycle differences in offline adapters

- [ ] 1.1 Resolve prerequisites (W01) and bind the exact scope to a reviewed revision.
- [ ] 1.2 UAR provider adapters. Implement SideHop and RunPod contracts against local HTTP fixtures with separate pricing, stop semantics, timeout and retry behavior.

## 2. VLBV/BDD

- [ ] 2.1 A08 · Given a successful create with a lost reply, when recovery starts, then SideHop reconciles without another create and RunPod reuses the authorized key and identical body within its safe window. Provider sees one resource. Inject an ambiguous SideHop inventory, expired key, changed body or revoked grant and require no fresh allocation.
- [ ] 2.2 A09 · Given controller loss after intent, after creation or during teardown, when recovery resumes, then owned resources converge and foreign resources survive. Compare external inventory and peer list. Drop a delete response, simulate an outage, then restore service. Require pending status until verified.
- [ ] 2.3 A12 · Given a failed image, no capacity, a stuck startup, a hard deadline or a worker lost midstream, when the event occurs, then status identifies the cause, partial output and unresolved costs. No silent fallback or partial replay. Inject a false “closed” display while compute is still live and require evaluator failure.
- [ ] 2.4 Given an approved simulated volume, when stop, restart and termination are replayed, then the journal distinguishes compute from storage, requires a fresh deadline and identity on restart and preserves independent volume ownership. No preexisting disk is deleted.

## 3. Disposition

- [ ] 3.1 Wire transcripts, independent resource journal, simulated usage receipts and controllable failure injection.
- [ ] 3.2 Record gaps, original observations and rollback evidence. Never treat this document as permission to execute.
