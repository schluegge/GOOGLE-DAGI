# Enforced by: crates/dagi-core/src/error_report.rs (redaction, fingerprint, ledger, spool),
#   crates/dagi-api/src/report.rs (flush against a recorded-response server),
#   cockpit/src/report_route.rs (panic to report), tests/js/triage-report.test.mjs (triage),
#   tests/ps/bootstrap.test.ps1 (launcher spool). Live sending on Windows is A23.
Feature: Failures file themselves as GitHub issues, for free
  Scenario: A launcher failure becomes one redacted issue
    Given the launcher fails while building the cockpit
    When the failure is reported
    Then a raw report is written to .factory/error_reports/ and stays on the PC as written
    And the issue that is sent has the source, step, commit, OS, versions, error and log tail
    And it carries a 12-character fingerprint in a hidden marker
    And it contains no token, key=value secret, e-mail address, URL user info, home folder or account name

  Scenario: Repeats do not flood the tracker
    Given an issue exists for a fingerprint
    When the same failure happens again within a day
    Then it is counted and nothing is sent
    And after a day one comment says how many times it was seen
    And a machine opens at most 3 new issues a day
    And when the issue was closed, the next occurrence opens a new issue

  Scenario: No token, no network call
    Given there is no GITHUB_TOKEN, GH_TOKEN or gh sign-in
    When reports are flushed
    Then every report stays in the spool
    And a prefilled new-issue link for the newest report is printed

  Scenario: A failed request changes nothing
    When GitHub refuses a request
    Then the spool and the ledger are as they were before it

  Scenario: Only maintainer reports reach the build swarm
    Given an issue carries the reporter's marker
    When the triage workflow runs
    Then it is labelled auto-report
    And it is agent-ready only when an owner, member or collaborator filed it, needs-triage otherwise
    And a copy of an older open report with the same fingerprint is closed as a duplicate

  Scenario: Reporting can be switched off
    Given .factory/REPORTING.json says {"enabled": false}
    Then reports stay in the spool and are never sent
