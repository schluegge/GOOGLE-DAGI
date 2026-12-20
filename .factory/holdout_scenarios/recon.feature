# Enforced by: dagi-core recon_persists_capabilities_and_preserves_inventory;
#   cockpit v14_wiring_tests::dispatch_heal_lesson_and_recon_flow; content.playwright RECON_DUMP test
Feature: Selectors are measured, not guessed
  Scenario: Recon records capabilities and tightens the accept list
    Given a primed tab
    When the cockpit requests DOM recon
    Then .factory/DOM_RECON gets a dump with the file input's accept list
    And HOST_INVENTORY.json keeps its other keys and gains aimode_capabilities
    And later packs upload as .md.txt when .md is not accepted
