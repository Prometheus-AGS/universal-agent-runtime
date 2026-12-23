## Context

Provide quote, create, inspect, inventory, bootstrap, release and usage contracts behind UAR’s provider boundary. Use local HTTP fixtures and an independent resource journal. Persist the intent before dispatch. Keep provider management credentials outside workloads.

[SideHop](https://sidehop.com/docs/sandboxes/) uses a finite timeout, unique name, readiness-based billing, one-minute minimum, separate credit holds and disposable disk. [RunPod v2](https://docs.runpod.io/api-reference-v2/pods/create-a-pod) uses a stable idempotency key, identical request body within 24 hours and verified stopAt. The default Pod disposition is termination. Model the optional [stopped storage liability](https://docs.runpod.io/pods/manage-pods) separately.

## Decisions

Redacted request and response fixtures, fault schedule, observed create/delete counts, price calculations, terminal inventory and duplicate/adjusted receipt examples. No live provider requests.

## Risks and rollback

The same retry can recover one provider but allocate a second GPU on another. Keep the proposed change isolated. Withdraw candidate admission on failure. Preserve the previous binary, configuration and evidence. A route with an unresolved external effect stays under reconciliation and cannot be marked closed. Restore no worker by replaying an unconfirmed create.

## Verification

Wire transcripts, independent resource journal, simulated usage receipts and controllable failure injection. Evidence belongs to the phase packet. Each host, provider, profile and route needs its own observations. A witness can be reused only within the identical scope, candidate, run and attempt.
