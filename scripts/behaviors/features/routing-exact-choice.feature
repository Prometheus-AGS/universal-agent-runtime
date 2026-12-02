Feature: An explicit model choice controls a governed run

  @R-01 @b4-case @routing-exact-case
  Scenario: The selected model serves the next governed request
    Given a disposable UAR with verified models A and B for "R-01"
    And the agent binding allows A and B
    When I request model A explicitly for my run
    Then model A alone receives the request and supplies the completed answer

  @R-02 @b4-case @routing-exact-case
  Scenario: A model excluded by policy receives no request
    Given a disposable UAR with verified models A and B for "R-02"
    And the agent binding allows B only
    When I request model A explicitly for my run
    Then UAR returns the binding refusal before either provider receives the request

  @R-01 @b4-control @routing-exact-control
  Scenario: A completed answer from the wrong provider fails acceptance
    Then the routing evidence rejects wrong-provider dispatch for R-01

  @R-02 @b4-control @routing-exact-control
  Scenario: A generic unavailable error or provider dispatch fails acceptance
    Then the routing evidence rejects a generic refusal or any send for R-02

  @ROUTE-HIST-01 @b4-routing @b4-case
  Scenario: The first eligible fallback serves the run without a send to the cooled primary
    Given a disposable runtime with a registered agent preferring A with fallback B for "ROUTE-HIST-01" in the "case" arm
    And a controlled failure puts A into host cooldown
    When I start a fresh implicit governed run
    Then only model "B" serves the completed run while A is "in cooldown"

  @ROUTE-HIST-01 @b4-routing @b4-control
  Scenario: The same preferred route succeeds while the primary is healthy
    Given a disposable runtime with a registered agent preferring A with fallback B for "ROUTE-HIST-01" in the "control" arm
    When I start a fresh implicit governed run
    Then only model "A" serves the completed run while A is "healthy"

  @ROUTE-HIST-02 @b4-routing @b4-case
  Scenario: A later fitting fallback receives the saved tool results intact
    Then failover skips the healthy model that cannot fit the saved tool results

  @ROUTE-HIST-02 @b4-routing @b4-control
  Scenario: A fallback result cannot hide a wrong order, reason, send or missing record
    Then the retained fallback-fit evidence rejects a wrong order, reason, send or missing record

  @ROUTE-HIST-04 @b4-routing @b4-case
  Scenario: The exact choice refuses a policy-blocked model without substitution
    Then the retained exact policy refusal proves the historical forbidden choice in the "case" arm

  @ROUTE-HIST-04 @b4-routing @b4-case
  Scenario: The exact choice refuses a missing model without substitution
    Then an unregistered qualified model is refused without a provider send

  @ROUTE-HIST-04 @b4-routing @b4-control
  Scenario: The historical policy refusal rejects a generic refusal or a foreign send
    Then the retained exact policy refusal proves the historical forbidden choice in the "control" arm

  @ROUTE-HIST-04 @b4-routing @b4-control
  Scenario: The historical missing-model refusal rejects a generic refusal or a foreign send
    Then the retained missing-model refusal rejects changed reason or any provider send

  @ROUTE-HIST-07 @b4-routing @b4-case
  Scenario: An interrupted implicit run retains its answer without fallback
    Then the owned stream settles "ROUTE-HIST-07" in the "case" arm

  @ROUTE-HIST-07 @b4-routing @b4-control
  Scenario: An implicit run can fall back before committing an answer
    Then the owned stream settles "ROUTE-HIST-07" in the "control" arm

  @PROMPT-01 @b4-routing @b4-case
  Scenario: Owners can inspect a completed turn without seeing protected prompt text
    Then the owner can inspect a completed turn without seeing protected prompt text

  @PROMPT-01 @b4-routing @b4-control
  Scenario: Turn evidence rejects a missing policy or exposed prompt text
    Then the guarded turn evidence rejects a missing policy or exposed prompt text

  @PROMPT-02 @b4-routing @b4-case
  Scenario: A compatible fallback prepares the same request with its own settings and limits
    Then an opening failure causes the fallback to prepare the original request

  @PROMPT-02 @b4-routing @b4-control
  Scenario: A fallback receipt cannot borrow the primary preparation
    Then the guarded fallback evidence rejects borrowed preparation

  @PROMPT-04 @b4-routing @b4-case
  Scenario: A verified connection with a lookalike model name cannot inherit family settings
    Then the exact model profile governs the "lookalike" arm

  @PROMPT-04 @b4-routing @b4-control
  Scenario: The matched exact profile authorizes the family settings
    Then the exact model profile governs the "profiled" arm

  @PROMPT-05 @b4-routing @b4-case
  Scenario: The selected profile refuses a missing required prompt section before dispatch
    Then the exact prompt profile settles the "missing-section" arm

  @PROMPT-05 @b4-routing @b4-case
  Scenario: The selected profile refuses an unsupported protected role before dispatch
    Then the exact prompt profile settles the "unsupported-role" arm

  @PROMPT-05 @b4-routing @b4-control
  Scenario: The same selected route sends the turn with a valid exact profile
    Then the exact prompt profile settles the "valid" arm

  @R-03 @b4-routing @b4-case
  Scenario: The healthy fallback serves the run while the preferred provider is in cooldown
    Then the settled cooldown routing evidence proves R-03 in the "case" arm

  @R-03 @b4-routing @b4-control
  Scenario: The preferred provider serves the matching run while healthy
    Then the settled cooldown routing evidence proves R-03 in the "control" arm

  @R-05 @b4-routing @b4-case
  Scenario: A larger eligible model receives the same saved tool results
    Then both native hosts prove the saved conversation outcome for "R-05"

  @R-06 @b4-routing @b4-case
  Scenario: An oversized saved conversation is refused without losing records
    Then both native hosts prove the saved conversation outcome for "R-06"

  @R-05 @b4-routing @b4-control
  Scenario: A truncated copy cannot count as a successful fallback
    Then the guarded saved conversation outcomes prove the paired control for "R-05"

  @R-06 @b4-routing @b4-control
  Scenario: The same policy serves the fitting conversation and refuses overflow
    Then the guarded saved conversation outcomes prove the paired control for "R-06"

  @R-07 @b4-routing @b4-case
  Scenario: A zero cost ceiling refuses an otherwise available priced run
    Then the registered zero cost ceiling prevents both provider sends

  @R-08 @b4-routing @b4-case
  Scenario: A zero execution allowance refuses the run before either provider receives it
    Then the registered execution allowance governs the run in the "case" arm

  @R-08 @b4-routing @b4-control
  Scenario: The same route completes with a positive execution allowance
    Then the registered execution allowance governs the run in the "control" arm

  @R-11 @b4-routing @b4-case
  Scenario: An unregistered explicit model is refused before either peer receives the request
    Then the settled missing-model evidence proves R-11

  @R-11 @b4-routing @b4-control
  Scenario: A known registered explicit model is accepted by the retained routing proof
    Then the earlier retained routing result proves a known qualified model can serve

  @R-12 @b4-routing @b4-case
  Scenario: An interrupted explicit run retains its answer without replay
    Then the owned stream settles "R-12" in the "case" arm

  @R-12 @b4-routing @b4-control
  Scenario: An explicit run can retry before committing an answer
    Then the owned stream settles "R-12" in the "control" arm

  @R-13 @b4-routing @b4-case
  Scenario: A tenant policy refuses an explicit model before either provider sees the run
    Then the two owned tenant policies govern exact choice and implicit routing

  @R-13 @b4-routing @b4-control
  Scenario: A healthy denied model cannot be mistaken for an unavailable model or a fallback
    Then the retained tenant-policy pair rejects a health exclusion or unexpected send for "R-13"

  @R-14 @b4-routing @b4-case
  Scenario: Tenant policy routes an implicit turn to the permitted model
    Then the settled tenant-policy pair proves R-14

  @R-14 @b4-routing @b4-control
  Scenario: A successful alternative requires a tenant exclusion of the healthy preferred model
    Then the retained tenant-policy pair rejects a health exclusion or unexpected send for "R-14"

  @MAN-02 @b4-routing @b4-case
  Scenario: The owner can trace a failed opening, its retry and the successful fallback
    Then the owner retains distinct receipts for both failed opens and the fallback

  @MAN-02 @b4-routing @b4-control
  Scenario: Retry evidence rejects missing attempts, duplicate identities and borrowed usage
    Then the retained retry evidence rejects missing attempts, shared identities and borrowed usage

  @R-04 @b4-admission @b4-case
  Scenario: A follow-up keeps the original image and reaches a model with vision
    Then a warm session routes its follow-up in the "case" arm

  @R-04 @b4-admission @b4-control
  Scenario: A matching text-only follow-up reaches the preferred model
    Then a warm session routes its follow-up in the "control" arm
