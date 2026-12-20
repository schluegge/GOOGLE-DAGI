# Enforced by: cockpit cdp_bridge::tests::cdp_attach_boots_dispatches_and_repairs_in_real_chromium
#   (CI job "attach", real Chromium); v14_wiring_tests::the_offline_status_names_the_attach_step,
#   the_extension_may_claim_only_when_attach_is_not_trying, ipc_hub_parks_the_extension_while_attach_owns_chrome;
#   dagi-core cdp::tests (DevToolsActivePort parsing, loopback-only URLs, pump parsing, tab registry,
#   staging, provisioning resume); tests/js/cdp_shim.test.mjs
Feature: The cockpit drives the user's own signed-in Chrome, with no extension
  Scenario: One-time switch, then no human
    Given Chrome 144 or newer with "Allow remote debugging for this browser instance" turned on once
    And the user clicked Allow when Chrome asked about the connection
    When the cockpit starts
    Then it reads DevToolsActivePort from the Chrome user-data folder and connects to 127.0.0.1 only
    And it opens its own tabs, probes sign-in, runs recon, provisions notebooks and primes every role
    And reaches the phase "ready" with no extension installed

  Scenario: Only the cockpit's own tabs are touched
    Given the user has other tabs open in the same Chrome
    When the swarm boots, dispatches and repairs itself
    Then the cockpit attaches only to tabs it created
    And tabs it created in an earlier run are closed when it attaches again

  Scenario: The page cannot see or spoof the bridge
    Given a role tab is primed
    Then content.js runs in an isolated world named "dagi"
    And the page's own scripts see no __dfPump, __dfDeliver, __dfTick or shimmed chrome.runtime
    And page messages are polled from that world, so Runtime.enable and bindings are never used

  Scenario: A closed tab is replaced alone
    Given every role tab is primed
    When the user closes worker-1's tab
    Then only worker-1 is primed again, in a new tab
    And the other roles keep their tabs and prime state

  Scenario: The extension is a fallback, never a second driver
    Given Chrome has remote debugging on and the cockpit is attaching
    When the extension connects
    Then its connection is parked: nothing it sends reaches the cockpit and nothing is sent to it
    And it takes over only when the attach bridge has let go or failed three times in a row

  Scenario: Waiting for the user is visible
    Given remote debugging is off, or Chrome is waiting for Allow
    Then the cockpit status says which one-time step is missing
    And it retries with back-off from 2 to 60 seconds
