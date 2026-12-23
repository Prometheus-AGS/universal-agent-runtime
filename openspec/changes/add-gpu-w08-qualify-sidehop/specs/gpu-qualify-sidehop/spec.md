## ADDED Requirements

### Requirement: Qualify a disposable SideHop sandbox for experimental inference

The W08 owner SHALL satisfy the following contract. Run a public, sanitized sandbox image in a distinct experimental project with permission for its platform dependencies.

#### Scenario: C01 R01, R02, R03, R04

- **GIVEN** a single approved profile
- **WHEN** the provider reports running
- **THEN** one real synthetic completion crosses the isolated bridge after model verification.
- **AND** Actual GPU, process tree, image digest, private peer, hardware and residency reports, external observer and output. The engine’s controlled egress canary must remain untouched for a production claim.

#### Scenario: C02 R02, R07

- **GIVEN** an active stream and queued request
- **WHEN** the first is cancelled
- **THEN** the next completes. After a 60-second trial idle threshold the service withdraws and releases.
- **AND** Independent counters, timestamps, final usage and no unexpected endpoint. A status poll during idle must not defer teardown. Production default remains 600 seconds.

#### Scenario: C03 R05

- **GIVEN** the SideHop image
- **WHEN** it boots with required platform tools
- **THEN** a supervised Rust process survives the bootstrap command and serves privately without further command activity.
- **AND** Record effective timeout, readiness, CPU/GPU resources, background behavior, deletion, final cost and released hold. Confirm that no sandbox disk continuity is assumed.
