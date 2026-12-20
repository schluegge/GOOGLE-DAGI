# Enforced by: dagi-core notebook_drift_detects_instruction_and_source_changes,
#   lifecycle_provision_tests (plan, verify, source matching);
#   cockpit v14_wiring_tests boot walk, a_bad_read_back_is_not_marked_synced_and_three_failures_skip_the_notebook,
#   a_tab_missing_its_synced_notebook_triggers_one_re_provision;
#   background.test PROVISION_NOTEBOOK tests; content.playwright "priming selects the role notebook",
#   "already-active notebook chip", provisioning tests
Feature: One notebook per role
  Scenario: Drift is visible until the notebook is synced
    Given role notebooks generated from .factory sources
    When VISION.md changes
    Then the worker notebook reports drift "source:VISION.md"
    And instruction drift appears only for roles whose instructions changed

  Scenario: Priming selects the notebook idempotently
    Given a tab primed for worker-1 with notebook "DF demo - worker"
    When the notebook chip is already active in the prompt bar
    Then the chip is not clicked again

  Scenario: Notebooks are created and synced automatically
    Given the worker notebook does not exist in AI Mode
    When the cockpit provisions it
    Then the notebook "DF demo - worker" is created with the worker instructions
    And every local source is uploaded
    And the notebook is marked synced only after the instructions and source names read back match

  Scenario: Changed and removed sources are reconciled
    Given the notebook holds an old VISION.md and a source that no longer exists locally
    When the cockpit provisions it
    Then the old VISION.md is replaced and the stale source deleted

  Scenario: Provisioning is idempotent
    Given a provisioning job was delivered again after a page load
    Then no second notebook is created and no source is uploaded twice

  Scenario: A failing notebook never blocks the swarm
    Given provisioning fails at a named step three times
    Then the notebook is skipped for the session and its tabs prime without it
