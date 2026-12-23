## ADDED Requirements

### Requirement: Qualify the installed offline GPU lifecycle on both Macs

The W05 owner SHALL satisfy the following contract. Integrate the fake worker, bounded queue, streaming, cancellation, idle race, orphan recovery, residual storage and cost display.

#### Scenario: A01 R01

- **GIVEN** a locally eligible request
- **WHEN** submitted
- **THEN** local output completes and no rental appears.
- **AND** Record zero network calls and zero holds. Force local exhaustion with cloud forbidden and require a readable refusal.

#### Scenario: A02 R01, R08

- **GIVEN** missing consent, expired permission, restricted data, an unapproved region or an excessive quote
- **WHEN** dispatch is attempted
- **THEN** it fails before upload or create.
- **AND** Compare outbound capture, ledger and provider inventory. Change only the invalid field and expect the permitted synthetic case. Revoke a previously valid grant immediately before create, activation and dispatch in separate fixtures. At each point refuse the next effect, disclose no further input and independently reconcile any rental already created.

#### Scenario: A03 R02, R07

- **GIVEN** two simultaneous compatible jobs
- **WHEN** cold
- **THEN** one allocation and two distinct results appear.
- **AND** One external create and one hold. A different trust domain must never coalesce. Four waiting slots fill, then the next request is refused.

#### Scenario: A04 R03

- **GIVEN** a running container
- **WHEN** the tokenizer, template, shard, engine build or guard receipt is substituted
- **THEN** no activation occurs.
- **AND** Observe no user prompt at the worker. A correct bundle still requires successful private generation.

#### Scenario: A05 R02, R07

- **GIVEN** a stream silent for 601 virtual seconds
- **WHEN** the idle deadline passes
- **THEN** the generation survives.
- **AND** Observe zero deletes while active. After completion, probes continue and one release begins at 600 seconds of actual idle.

#### Scenario: A06 R02, R07

- **GIVEN** two waiters
- **WHEN** one cancels
- **THEN** the other proceeds. When the last active generation cancels, the engine acknowledges or the worker is quarantined.
- **AND** Compare abort events with emitted chunks. Drop the acknowledgment and require uncertain status. Cancel the last waiter during boot and observe cleanup of a late allocation.

#### Scenario: A07 R07

- **GIVEN** a request arriving exactly at idle expiry
- **WHEN** both transition orders are replayed
- **THEN** either the old generation accepts it or it waits for a new one.
- **AND** No delivery to a draining worker. Inject a late callback with an old epoch and verify it cannot restore the route.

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

#### Scenario: A10 R08

- **GIVEN** 100 units and a 60-unit hold
- **WHEN** the 45-unit final receipt arrives twice
- **THEN** available, held and spent are 55, 0 and 45.
- **AND** One settlement in the independent journal. Inject a corrected invoice and require a linked adjustment. Race two 60-unit holds and accept only one.

#### Scenario: A11 R02, R03

- **GIVEN** a streamed tool proposal
- **WHEN** arguments arrive in fragments
- **THEN** UAR validates the complete proposal before any action.
- **AND** A mock tool counter stays at zero for a forbidden proposal, incomplete JSON, interrupted stream and revoked consent. One authorized synthetic invocation is counted once.

#### Scenario: A12 R05, R06, R07, R08, R09

- **GIVEN** a failed image, no capacity, a stuck startup, a hard deadline or a worker lost midstream
- **WHEN** the event occurs
- **THEN** status identifies the cause, partial output and unresolved costs.
- **AND** No silent fallback or partial replay. Inject a false “closed” display while compute is still live and require evaluator failure.
