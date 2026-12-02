@b4-graph
Feature: Graph runs retain replay and cancellation outcomes

  @b4-case @GRAPH-01
  Scenario: An owner can trace one completed child tool call on both native venues
    Then the frozen graph evidence satisfies "GRAPH-01/case/native-trace"

  @b4-case @GRAPH-02
  Scenario: An owner reconnects to the same failed graph run on both native venues
    Then the frozen graph evidence satisfies "GRAPH-02/case/native-replay"

  @b4-case @GRAPH-03
  Scenario: Operator and governing policy denials prevent actual tool effects
    Then the frozen graph evidence satisfies "GRAPH-03/case/native-denial"

  @b4-case @GRAPH-04
  Scenario: Graph limits account for root and child work and preserve uncertain reservations
    Then the frozen graph evidence satisfies "GRAPH-04/case/native-accounting"

  @b4-case @GRAPH-05
  Scenario: An owner cancels held local and remote graph work on both native venues
    Then the frozen graph evidence satisfies "GRAPH-05/case/native-cancellation"

  @b4-case @GRAPH-06
  Scenario: A protected checkpoint resumes delivery without repeating the completed tool
    Then the frozen graph evidence satisfies "GRAPH-06/case/native-resume"

  @b4-control @GRAPH-01
  Scenario: Trace evidence rejects a wrong parent a changed iteration and a privacy disclosure
    Then the frozen graph evidence satisfies "GRAPH-01/control/trace-falsifiers"

  @b4-control @GRAPH-02
  Scenario: Reconnect evidence rejects an extra terminal or graph dispatch
    Then the frozen graph evidence satisfies "GRAPH-02/control/replay-falsifiers"

  @b4-control @GRAPH-03
  Scenario: Denial evidence rejects an absent proposal or hidden tool dispatch
    Then the frozen graph evidence satisfies "GRAPH-03/control/denial-falsifiers"

  @b4-control @GRAPH-04
  Scenario: Accounting rejects misattributed usage and premature reservation release
    Then the frozen graph evidence satisfies "GRAPH-04/control/accounting-falsifiers"

  @b4-control @GRAPH-05
  Scenario: Cancellation rejects a later send and a false claim of remote cleanup
    Then the frozen graph evidence satisfies "GRAPH-05/control/cancellation-falsifiers"

  @b4-control @GRAPH-06
  Scenario: Checkpoint evidence rejects a repeated effect or skipped delivery
    Then the frozen graph evidence satisfies "GRAPH-06/control/resume-falsifiers"
