## 1. W08 · Qualify a disposable SideHop sandbox for experimental inference

- [ ] 1.1 Resolve prerequisites (W02, W04, W06) and bind the exact scope to a reviewed revision.
- [ ] 1.2 SideHop adapter and Flint. Run a public, sanitized sandbox image in a distinct experimental project with permission for its platform dependencies.

## 2. VLBV/BDD

- [ ] 2.1 C01 · Given a single approved profile, when the provider reports running, then one real synthetic completion crosses the isolated bridge after model verification. Actual GPU, process tree, image digest, private peer, hardware and residency reports, external observer and output. The engine’s controlled egress canary must remain untouched for a production claim.
- [ ] 2.2 C02 · Given an active stream and queued request, when the first is cancelled, then the next completes. After a 60-second trial idle threshold the service withdraws and releases. Independent counters, timestamps, final usage and no unexpected endpoint. A status poll during idle must not defer teardown. Production default remains 600 seconds.
- [ ] 2.3 C03 · Given the SideHop image, when it boots with required platform tools, then a supervised Rust process survives the bootstrap command and serves privately without further command activity. Record effective timeout, readiness, CPU/GPU resources, background behavior, deletion, final cost and released hold. Confirm that no sandbox disk continuity is assumed.
- [ ] 2.4 Given private traffic with no new command or file calls, when a stream is active, then it survives the trial idle threshold. Record any provider interruption as a failure and preserve the evidence without publishing an endpoint.

## 3. Disposition

- [ ] 3.1 **Gate C-S** records the same journey with sandbox-specific witnesses. Lab disposition only.
- [ ] 3.2 Record gaps, original observations and rollback evidence. Never treat this document as permission to execute.
