## Context

Integrate the disabled controller, operator status, scripted worker and both provider fixtures. Run the entire frozen A01–A12 inventory independently on the 64 GB M1 Max and 16 GB M4. Use an isolated candidate, virtual time and an observer outside UAR. Keep existing installations, ports, data and credentials unchanged.

Show the route, refusal reason, queue, grant scope, cost, cancellation state, cleanup status and remaining storage. Admit one active generation and four waiting requests. After 600 seconds of true idle, withdraw the endpoint atomically. Hard deadlines are independent of idle. Reconcile startup, abandoned work and uncertain cleanup without replaying partial output.

## Decisions

One per-host scenario matrix, correlated UI and ledger records, network and resource witnesses, cost reconciliation and unchanged baseline hashes. Proposed per-host ceiling of 20 minutes, 4 CPUs, 6 GiB RAM and 8 GiB scratch. Offline only, no downloads.

## Risks and rollback

The operator must be able to cancel one request and trust that the final bill matches actual effects. Keep the proposed change isolated. Withdraw candidate admission on failure. Preserve the previous binary, configuration and evidence. A route with an unresolved external effect stays under reconciliation and cannot be marked closed. Restore no worker by replaying an unconfirmed create.

## Verification

**Gate A** closes the installed offline journey on both Macs. Evidence belongs to the phase packet. Each host, provider, profile and route needs its own observations. A witness can be reused only within the identical scope, candidate, run and attempt.
