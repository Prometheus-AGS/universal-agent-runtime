Feature: A normal run can discover a deferred MCP tool within its authority

  @SCN-MCP-001
  Scenario: Bounded discovery and isolated model steps
    Given an isolated standalone runtime and a large eligible MCP catalog
    When two runs independently discover and use a late catalog tool
    Then the intended result, discovery limits, and isolation are evidenced

  @SCN-MCP-002
  Scenario: A withdrawn or changed binding cannot retain its selected tool
    Given an isolated standalone runtime and a large eligible MCP catalog
    When the trusted host withdraws and replaces selected bindings in separate runs
    Then fresh advertisement and refused stale dispatch are both evidenced

  @SCN-MCP-003
  Scenario: A small catalog remains directly callable
    Given an isolated standalone runtime and a small eligible MCP catalog
    When a normal run directly calls an eager tool
    Then its result reaches that same successfully completed run without search
