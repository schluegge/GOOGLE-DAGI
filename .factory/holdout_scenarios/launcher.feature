# Enforced by: tests/ps/bootstrap.test.ps1 (check commands, build promotion and pruning, pointer
#   recovery, update lock, shortcut and nightly-task command lines, argument forwarding, release
#   package contents and checksum, release preconditions); the CI windows job (parse and
#   PSScriptAnalyzer). The Task Scheduler and shortcut calls themselves run only on Windows (A22).
Feature: One launcher keeps the cockpit current on the user's PC without GitHub Actions
  Scenario: A new build replaces the running one only after it passes
    Given a promoted build is running from <build root>/builds/<id>
    And main has a new commit that changes the cockpit sources
    When the launcher runs
    Then it pulls main, builds dagi-cockpit and runs the selected checks
    And only when both succeed is the new exe copied to a new builds/<id> and current.json moved to it
    And the cockpit and the native messaging host start from that copy, never from cargo's output

  Scenario: A broken commit never takes the cockpit away
    Given a promoted build exists
    When the build or the checks fail
    Then the failure report goes to the clipboard and last_bootstrap_error.txt
    And the last good build starts, with exit code 2
    And the deployed fallback extension is left as it was
    And the next launch with the same sources starts the last good build at once, without rebuilding
    And a new commit or -ForceRebuild tries again

  Scenario: Offline or with local edits the launcher still starts
    Given git pull cannot fast-forward
    When the launcher runs
    Then it warns and continues with the files already in the clone

  Scenario: Updates never collide
    Given one update holds the update lock
    When a second run starts
    Then it does not build, and starts the last good build when there is one

  Scenario: Nightly updates are visible and need no admin rights
    When the launcher runs with -RegisterNightlyUpdate
    Then a daily task runs the clone's own Get-GoogleDagi.ps1 as the signed-in user with -NoLaunch
    And its window is minimized, never hidden
    And -UnregisterNightlyUpdate removes it

  Scenario: Releases come only from a checked, pushed, unmodified commit
    When the launcher runs with -PublishRelease
    Then a release is refused for local changes, an unpushed commit or a build from another commit
    And the zip holds the cockpit, the extension without this PC's key, the bootstrap scripts and BUILD.json
    And a sha256sum-style file matches the zip
    And gh uploads both as release v<version>-g<short commit>, skipping a tag that already exists
