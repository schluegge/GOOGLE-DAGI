# Enforced by: dagi-mcp unit tests (tool logic, path safety, exact tool set);
#   tests/js/mcp-server.test.mjs (official MCP TypeScript SDK client over stdio against a seeded
#   workspace)
Feature: A supervisor sees the run through MCP and can only add findings, sealed tests and proposals
  Scenario: Any MCP client can attach over stdio
    Given a workspace the cockpit has run in
    When an MCP client launches "dagi-cockpit --mcp <workspace>" or "dagi-mcp <workspace>"
    Then the server identifies as dagi-cockpit and offers tools
    And it offers exactly dag_status, node_get, journal_tail, lessons_get, telemetry_query, artifact_path, file_finding, add_sealed_test and propose_instruction
    And the six read tools are marked read-only
    And the server never issues a hub token, opens a window or creates the journal

  Scenario: The supervisor reads the run
    Given a journal with an older finished run and a newer active run
    Then dag_status reports the newer run with every node's state and the count per state
    And node_get returns one node's prompt, retries, last error and accepted content, capped at a UTF-8 boundary
    And journal_tail returns the newest events oldest first, filterable by run and node
    And telemetry_query and lessons_get return the factory's telemetry and lessons
    And artifact_path returns the absolute path of every Completed node's target inside the workspace

  Scenario: A finding reaches work intake with its evidence
    When the supervisor files a finding with a screenshot path and an inline console log
    Then one line in the E6 intake shape is appended to .factory/FINDINGS.jsonl
    And each evidence item is stored in .factory/attachments and cited by its workspace path
    And a repeated title is appended again and the reply counts the earlier reports

  Scenario: Evidence cannot pull in files from elsewhere
    Given a file outside the workspace and outside every --evidence-dir
    When the supervisor cites it as evidence, directly, through "..", or through a link
    Then the finding is refused and nothing is written
    And a file inside a directory passed with --evidence-dir is accepted

  Scenario: Sealed tests stay sealed
    When the supervisor adds a sealed test at a relative path
    Then it is written under .factory/sealed and nowhere else
    And absolute paths, drive prefixes and ".." are refused
    And a link inside .factory/sealed cannot carry the write outside it

  Scenario: Instruction proposals are candidates, not changes
    When the supervisor proposes an instruction for a notebook role
    Then a candidate line is appended to .factory/INSTRUCTION_PROPOSALS.jsonl
    And the same proposal twice is stored once
    And an unknown role is refused

  Scenario: No path from the supervisor to product files or gates
    Then no tool writes a product file, changes a gate, edits selectors or dispatches a prompt
    And every tool failure is a tool error with a reason, not a crash of the server
