# Enforced by: dagi-core notebook_drift_detects_instruction_and_source_changes;
#   content.playwright "priming selects the role notebook", "already-active notebook chip"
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
