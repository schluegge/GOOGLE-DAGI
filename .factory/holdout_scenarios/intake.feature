# Enforced by: dagi-core intake tests (sources, ranking, dedup, ledger, config validation);
#   dagi-api github tests (pagination, headers, errors against a local recorded-response server);
#   cockpit intake_route tests (pull, run outcome, requeue, escalation, release)
Feature: The swarm takes its next work from findings, issues and the roadmap
  Scenario: One ranked queue from three sources
    Given a critical finding, an open agent-ready issue, a ready roadmap milestone and a low finding
    When "Pull next work" is pressed four times, each run completing
    Then the items are built in that order
    And issues are taken oldest first and milestones in ROADMAP.json order

  Scenario: Only eligible work enters the queue
    Given a pull request, a closed issue, an issue without agent-ready, and agent-ready issues labelled needs-human or spec-change
    Then none of them is ever picked
    And a planned milestone is picked only when every milestone in its depends_on is done

  Scenario: The same work is one item
    Given a finding titled "Login: crash!" and an issue titled "login crash"
    Then only one of them is queued, the higher-ranked one
    And repeated findings with the same title are one item at their highest severity

  Scenario: The pulled item runs like a typed intent
    When an item is pulled
    Then the architect receives the intent "[intake <key>] <title>" followed by the item body
    And the item is claimed in .factory/INTAKE.json
    And nothing else is pulled while it is claimed

  Scenario: Outcomes are recorded and failures cannot loop
    Given a claimed item
    When every node of its run is verified
    Then the item is done and never picked again
    But when a node exhausts its heals
    Then the item goes back to the queue
    And after its second failed run it is escalated and never picked again automatically

  Scenario: A typed intent or a lost run frees the queue
    Given a claimed item
    When a human types an intent, or the cockpit restarts without recovering the item's run
    Then the item is released without counting a failure

  Scenario: Intake survives a missing source
    Given GitHub cannot be reached or refuses the token
    Then the error is logged and the item is taken from findings and the roadmap
    And a malformed line in FINDINGS.jsonl is skipped and counted, never fatal

  Scenario: Credentials never live in configuration
    Given .factory/INTAKE.json names token_env "GITHUB_TOKEN"
    Then the token is read from that variable at fetch time and sent only as a bearer header
    And the file rejects anything that is not a variable name, and repo values that are not owner/name
    And api_base accepts https, or http only for a loopback host
    And a redirect is never followed
