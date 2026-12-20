# Enforced by: dagi-core hub_auth::tests::* and cockpit v14_wiring_tests::ipc_hub_only_accepts_the_session_token
Feature: The loopback IPC hub only talks to the native-messaging proxy

  Background:
    Given the cockpit has started and written a fresh token to ".factory/hub.token"

  Scenario: A web page cannot inject bridge messages
    When a browser sends a no-CORS POST to the hub port whose body is a valid bridge message
    Then the hub closes the connection without replying
    And no message reaches the bus

  Scenario: A stale or guessed token is refused
    When a client opens with a HUB_AUTH frame carrying any other token
    Then the hub closes the connection and no message reaches the bus

  Scenario: The proxy authenticates first
    When the native host proxy connects
    Then its first line is the HUB_AUTH frame with the token read from the workspace
    And the following bridge messages reach the bus

  Scenario: A restarted cockpit invalidates old tokens
    When the cockpit restarts
    Then it writes a new token and the old one is refused
