@b4-profiles
Feature: Runtime certification evidence retains its original scope

  @b4-case @PROFILE-04
  Scenario: The historical failures remain unknown and current behavior has separate evidence
    Then the frozen profile evidence satisfies "PROFILE-04/case/disposition-and-current-evidence"

  @b4-case @PROFILE-06
  Scenario: The Spec-stage record proves artifact verification only
    Then the frozen profile evidence satisfies "PROFILE-06/case/spec-readback"

  @b4-control @PROFILE-03
  Scenario: Misleading scope and coverage measurements are rejected
    Then the frozen profile evidence satisfies "PROFILE-03/control/coverage-falsifiers"

  @b4-control @PROFILE-04
  Scenario: Guessed historical results and incomplete current evidence are rejected
    Then the frozen profile evidence satisfies "PROFILE-04/control/disposition-falsifiers"

  @b4-control @PROFILE-06
  Scenario: Stronger certification claims contradict the frozen Spec-stage record
    Then the frozen profile evidence satisfies "PROFILE-06/control/spec-falsifiers"
