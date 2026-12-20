# Enforced by: dagi-core chunk_roundtrip_3_5_mb_and_frames_fit_native_messaging_cap,
#   reassembler_rejects_tampered_chunk, accept_matching_follows_browser_rules;
#   tests/js/background.test.mjs; tests/js/content.playwright.test.mjs (upload tests)
Feature: Per-task context travels as attachments
  Scenario: Large attachments fit Chrome's native messaging limit
    Given a 3.5 MB attachment
    When the cockpit builds dispatch frames
    Then every frame is smaller than 1 MB
    And the extension reassembles the exact bytes and SHA-256

  Scenario: Corrupted transport never reaches the page
    Given an attachment chunk that was altered in transit
    When the extension reassembles it
    Then the SHA-256 check fails and ATTACH_RESULT reports ok=false
    And the tab submits the full inline prompt

  Scenario Outline: Upload through whatever surface the page offers
    Given an AI Mode page that accepts files through a <surface>
    When a DISPATCH_PROMPT carries 2 attachments
    Then both files arrive with exact names, sizes and MIME types
    And the compact prompt is submitted after uploads finish
    Examples:
      | surface    |
      | file input |
      | drop zone  |
      | paste      |

  Scenario: No upload surface
    Given an AI Mode page with no upload surface
    When a DISPATCH_PROMPT carries attachments
    Then ATTACH_RESULT reports ok=false and the full inline prompt is submitted
