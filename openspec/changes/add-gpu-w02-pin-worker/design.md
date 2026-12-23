## Context

Track the flint-loader integration here until W00 confirms the canonical implementation repository. Record its verified revision and link implementation work there. Do not create a replacement loader in UAR. Pin a redistributable small text model, tokenizer, template, quantization, adapter set, native reference corpus, engine build and image digest. Separate artifact acquisition, network helper and engine supervision.

Require signed artifact custody, read-only verified bytes, loader-guard before activation, approved templates and a tool-proposal gate. UAR retains tool authority. Keep the production candidate Python-free. A vLLM comparison requires a separate development grant. Coordinate with [UAR #575](https://github.com/Prometheus-AGS/universal-agent-runtime/issues/575) while retaining separate CUDA evidence.

## Decisions

Reproducible manifest and reference hashes, license record, image inventory, process and network boundaries, health and cancellation fixtures and negative guard receipts. Defer live parity to W09.

## Risks and rollback

A healthy process can serve the wrong weights or interpret a poisoned template. Keep the proposed change isolated. Withdraw candidate admission on failure. Preserve the previous binary, configuration and evidence. A route with an unresolved external effect stays under reconciliation and cannot be marked closed. Restore no worker by replaying an unconfirmed create.

## Verification

Reproducible manifest, process diagram, image inventory, supervisor contract, model health and cancellation fixtures. Evidence belongs to the phase packet. Each host, provider, profile and route needs its own observations. A witness can be reused only within the identical scope, candidate, run and attempt.
