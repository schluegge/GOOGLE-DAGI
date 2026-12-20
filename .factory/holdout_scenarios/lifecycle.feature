# Enforced by: dagi-core lifecycle_provision_tests (decide, tracks, back-off);
#   cockpit v14_wiring_tests::boot_walks_probe_recon_provision_prime_to_ready_without_a_human,
#   signed_out_pauses_priming_and_dispatch_and_reprobes, a_human_gate_pauses_everything_until_a_probe_clears_it,
#   a_lost_tab_is_re_primed_alone_and_its_node_requeued, an_unanswered_prime_is_retried_after_back_off;
#   background.test "PRIME_ROLES primes only the listed roles", "auth probe and recon share one utility tab";
#   content.playwright auth probe and human gate tests
Feature: The swarm boots and repairs itself without a human
  Scenario: From a connected extension to a ready swarm
    Given the cockpit is running and no tab is primed
    When the extension connects
    Then the cockpit probes sign-in, then requests DOM recon from the utility tab
    And provisions each drifted notebook the swarm uses, one at a time
    And primes each role tab once its notebook is synced
    And reaches the phase "ready" with no Ctrl+P and no click

  Scenario: Only explicit human checks stop the swarm
    Given the swarm is booting or running
    When the page shows a captcha or an unusual-traffic page, or Chrome is signed out
    Then no tab is primed and no DAG node is dispatched
    And the cockpit re-probes every 15 seconds and resumes by itself once the check is gone
    But when the sign-in state cannot be read, boot continues

  Scenario: A lost tab is replaced alone
    Given every role tab is primed and worker-1 runs a node
    When worker-1's tab is closed or cannot submit
    Then only worker-1 is primed again
    And its node returns to pending

  Scenario: A tab that never answers is retried with back-off
    Given a prime request got no TAB_PRIMED within 90 seconds
    Then it is retried after a doubling back-off capped at 5 minutes
    And after 3 failures with other tabs primed the phase is "degraded"
