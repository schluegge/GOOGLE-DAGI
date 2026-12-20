# Enforced by: dagi-core lessons_dedupe_by_error_class; cockpit dispatch_heal_lesson_and_recon_flow
Feature: The swarm learns from healed failures
  Scenario: A healed node becomes a lesson
    Given a node whose first answer fails the tree-sitter gate
    When the heal attempt (sent with a HEAL pack in the same thread) passes
    Then LESSONS.md records the error class with the fix summary
    And the same error class in a different file reinforces the lesson instead of duplicating it
