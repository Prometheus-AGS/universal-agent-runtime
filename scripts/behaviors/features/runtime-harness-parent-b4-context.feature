@b4-context
Feature: Model-aware context counting preserves count provenance

  @b4-case @CTX-HIST-01
  Scenario: Known and unknown models preserve honest token counts on Mac and Linux
    Then the frozen context evidence satisfies "CTX-HIST-01/case/native-counts"

  @b4-control @CTX-HIST-01
  Scenario: Context evidence rejects a false exact count or missing counting revision
    Then the frozen context evidence satisfies "CTX-HIST-01/control/counting-falsifiers"

  @b4-case @CTX-HIST-02
  Scenario: Protected images reach the provider only with a trusted counting bound
    Then the frozen context media case evidence satisfies "CTX-HIST-02/case/native-media-roster"

  @b4-control @CTX-HIST-02
  Scenario: Protected image evidence rejects invented effects and substituted ToolLoop steps
    Then the frozen context media control evidence satisfies "CTX-HIST-02/control/media-falsifiers"

  @b4-case @CTX-HIST-03
  Scenario: A shortened terminal display preserves the original output for follow-up
    Then the frozen terminal case evidence satisfies "CTX-HIST-03/case/native-terminal"

  @b4-control @CTX-HIST-03
  Scenario: Terminal evidence rejects a shortened receipt or a substituted follow-up
    Then the frozen terminal control evidence satisfies "CTX-HIST-03/control/terminal-falsifiers"

  @b4-case @CTX-HIST-04
  Scenario: Terminal output within policy reaches storage display and follow-up unchanged
    Then the frozen terminal case evidence satisfies "CTX-HIST-04/case/native-terminal"

  @b4-control @CTX-HIST-04
  Scenario: In-policy terminal evidence rejects byte changes and false truncation
    Then the frozen terminal control evidence satisfies "CTX-HIST-04/control/terminal-falsifiers"
