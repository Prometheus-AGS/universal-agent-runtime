## ADDED Requirements

### Requirement: Model SideHop and RunPod lifecycle differences in offline adapters

The W04 owner SHALL satisfy the following contract. Implement SideHop and RunPod contracts against local HTTP fixtures with separate pricing, stop semantics, timeout and retry behavior.

#### Scenario: A08 R05, R06

- **GIVEN** a successful create with a lost reply
- **WHEN** recovery starts
- **THEN** SideHop reconciles without another create and RunPod reuses the authorized key and identical body within its safe window.
- **AND** Provider sees one resource. Inject an ambiguous SideHop inventory, expired key, changed body or revoked grant and require no fresh allocation.

#### Scenario: A09 R07, R09

- **GIVEN** controller loss after intent, after creation or during teardown
- **WHEN** recovery resumes
- **THEN** owned resources converge and foreign resources survive.
- **AND** Compare external inventory and peer list. Drop a delete response, simulate an outage, then restore service. Require pending status until verified.

#### Scenario: A12 R05, R06, R07, R08, R09

- **GIVEN** a failed image, no capacity, a stuck startup, a hard deadline or a worker lost midstream
- **WHEN** the event occurs
- **THEN** status identifies the cause, partial output and unresolved costs.
- **AND** No silent fallback or partial replay. Inject a false “closed” display while compute is still live and require evaluator failure.
