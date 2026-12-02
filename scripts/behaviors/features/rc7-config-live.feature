Feature: A local operator safely changes the live default provider from YAML
  The production configuration watcher reconciles a config-owned default on PostgreSQL.

  @SCN-RC7-001
  Scenario: A valid YAML edit switches the next turn
    Given an isolated PostgreSQL runtime whose YAML default is provider A
    When the operator saves provider B as the YAML default
    Then PostgreSQL and the effective default switch to B within two seconds
    And only provider B serves the next conversation turn

  @SCN-RC7-002
  Scenario: An invalid YAML edit leaves the working route available
    Given an isolated PostgreSQL runtime whose YAML default is provider A
    And the operator is looking at runtime Settings
    When the operator saves malformed YAML
    Then Settings warns about the rejected YAML within two seconds
    And PostgreSQL retains the original default row and metadata
    And only provider A serves the next conversation turn

  @SCN-RC7-003
  Scenario: Activation fails after persistence and restores the previous configuration
    Given an isolated PostgreSQL runtime whose YAML default is provider A
    And the operator is looking at runtime Settings
    And provider B will reject the activation probe
    When the operator saves provider B as the YAML default
    Then Settings warns that the selected provider could not be activated
    And the PostgreSQL write precedes the activation failure
    And PostgreSQL retains the original default row and metadata
    And only provider A serves the next conversation turn
