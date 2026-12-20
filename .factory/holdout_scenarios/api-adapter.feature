# Enforced by: dagi-core compute tests (config validation, prompts, conversations, outcomes);
#   dagi-api tests (Anthropic SDK and OpenAI-compatible transports against a local mock server);
#   cockpit api_route tests (dispatch, heal, lesson, rate limit, bad key, rejected request,
#   human gate, pacing, API architect);
#   tests/js/api-adapter.test.mjs (api_dispatch example against a recorded-response mock server)
Feature: Nodes run on an API endpoint with the same packs, gates and lessons as a tab
  Scenario: The adapter is configuration, not code
    Given .factory/COMPUTE.json names an endpoint and an API worker for it
    When the cockpit starts
    Then the API worker joins the swarm ready, with no tab to open or prime
    And without COMPUTE.json the swarm is browser-only, exactly as before
    And an invalid COMPUTE.json is reported and ignored, and the browser swarm still starts

  Scenario: Keys never live in configuration
    Given an endpoint names api_key_env "MY_KEY"
    Then the key is read from that environment variable at call time
    And COMPUTE.json rejects anything that is not a variable name
    And plain http is accepted only for a loopback host

  Scenario: A node runs on an API worker like on a tab
    Given a ready code node and an idle API worker whose role accepts code
    When the scheduler dispatches the node
    Then the extension receives nothing for it
    And the request's system prompt is the role's notebook instructions followed by its sources
    And the user turn is the compact prompt with the CONTEXT pack inlined, holdouts included
    And the reply goes through tree-sitter, the compiler gate and the journal like a tab's reply

  Scenario: A heal continues the thread
    Given an API worker's answer failed a gate
    When the heal is dispatched to the same API worker
    Then the request carries the task, the failed answer and the HEAL pack, in that order
    And a healed node records a lesson exactly as a tab-healed node does

  Scenario: Transient failures wait and retry the same dispatch
    Given the endpoint answers 429, 5xx, 529 or times out after the in-call retries
    Then the same dispatch, with its packs, goes back to the queue
    And the worker rests 5 s, doubling per consecutive failure up to 5 minutes, or longer if Retry-After says so

  Scenario: Permanent failures stop at the right level
    Given the endpoint answers 401, 403 or 404, or the key variable is unset
    Then that API worker is disabled and its node returns to pending for another worker
    But given the endpoint answers 400, 413 or 422, or the model refuses
    Then only that node fails and the worker stays in the swarm

  Scenario: API workers are outside the browser's human gates
    Given a captcha or a sign-out has paused every tab
    Then API workers keep taking nodes
    And the lifecycle never primes, probes or provisions a notebook for an API worker

  Scenario: Requests are paced per endpoint
    Given an endpoint sets min_interval_ms 1000
    Then two requests to it never start less than 1 s apart, across all of its workers
    And each API worker has at most one request in flight

  Scenario: Both wire protocols
    Given an anthropic endpoint
    Then the request goes through the official Anthropic SDK with the system prompt as a cached block
    And models with server-side refusal fallbacks request them, and only the fallback's text is kept
    Given an openai endpoint
    Then the request is an OpenAI-compatible Chat Completions call with an optional bearer key
    And max_tokens_field selects max_tokens or max_completion_tokens
