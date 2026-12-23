## ADDED Requirements

### Requirement: Qualify a disposable native RunPod worker and verify termination

The W07 owner SHALL satisfy the following contract. Launch the native candidate with explicit provider deadline, verify a model, stream and terminate.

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

#### Scenario: C04 R06

- **GIVEN** a fresh RunPod Pod
- **WHEN** deployed from the native image
- **THEN** verify the effective scheduled deadline, no published inference ports, no Python dependency, no retained mounts and clean termination.
- **AND** Provider readback, image manifest and runtime observation, Pod inventory and storage query. A stopped Pod alone fails the disposable policy.
