## ADDED Requirements

### Requirement: Rehearse rollback and record an independent release decision for each route

The W10 owner SHALL satisfy the following contract. Rehearse disabling the route, reconciling the final rental, restoring the prior config and keeping local-only work running.

#### Scenario: E01 R01, R02, R03, R04, R05, R06, R07, R08, R09

- **GIVEN** a scoped release packet and independent reviewer
- **WHEN** the reviewer traces a visible outcome to the frozen contract, candidate, journal and actual effects
- **THEN** all required claims match exact witnesses and unrelated valid evidence survives a scoped rejection.
- **AND** Use a copy with a substituted binary witness and another missing a scenario. Both must withhold acceptance.

#### Scenario: E02 R01, R02, R04, R07, R08, R09

- **GIVEN** an admitted synthetic request and a preserved local configuration
- **WHEN** the operator disables remote placement during the request
- **THEN** new holds stop, existing work drains or cancels, remote effects and access retire, billing reconciles, and the prior local route still serves with unchanged baseline hashes.
- **AND** Compare per-host pre/post inventory, local output, peer and provider records. An open charge or orphan must block release even with a healthy local response.
