# Partially enforced by: dagi-core role_pools_and_verdicts. Full loop is milestone M16.
Feature: Review nodes gate completion
  Scenario: Reviewer verdicts are parsed strictly
    Given a reviewer reply whose first line is "REJECT: unbounded read"
    Then the verdict is Reject with the reason and following findings
    And a reply without APPROVE/REJECT on its first line is Unparsed
