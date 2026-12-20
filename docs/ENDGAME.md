# Endgame: zero-touch operation

Goal: after **one** human act (sign in to Google once, in a profile the cockpit owns), everything
runs on its own: browser, extension, notebooks, role tabs, work intake, verification and repair.
The cockpit is a **reconciler**. It holds the desired state, measures the observed state, and
issues the smallest action that closes the gap, forever, idempotently.

## 1. What is still manual today (v14)

| Step | Today | Endgame |
|---|---|---|
| Load the extension | Human: chrome://extensions → Load unpacked | Cockpit launches its own browser profile with the extension loaded |
| Sign in to Google | Human | Human, **once** per profile (the only irreducible step) |
| Create notebooks, set instructions, add sources | Not automated at all: `content.js` can only *select* a notebook by name | Provisioning reconciler creates and syncs them from `.factory/notebooks/` |
| Prime role tabs | Human: Ctrl+P or the toolbar button | Automatic once the bridge is up, auth is OK and notebooks are synced |
| Re-prime after a crash or closed tab | Partly (`TAB_CLOSED` is reported) | Health loop restores the role pool |
| Fix selectors after a Google UI change | Human edits `SELECTORS.json` | Self-heal: recon dump → proposed selectors → replay-validated → applied |
| Choose what to build | Human types an intent | Intake from `ROADMAP.json` and `agent-ready` issues |

## 2. The system state machine

Each state has a **probe** (how it is measured) and a **remedy** (what the cockpit does by
itself). Only two remedies need a person, and the cockpit says so explicitly instead of hanging.

```mermaid
stateDiagram-v2
  [*] --> BrowserUp: launch profile
  BrowserUp --> BridgeUp: native host connects (HUB_AUTH)
  BridgeUp --> AuthOk: auth probe passes
  BridgeUp --> AuthRequired: no Google session
  AuthRequired --> AuthOk: human signs in once
  AuthOk --> Calibrated: recon + capability check
  Calibrated --> Provisioned: notebooks match .factory hashes
  Calibrated --> Primed: notebooks unavailable (EEA etc.) - degrade
  Provisioned --> Primed: role pool primed
  Primed --> Running: DAG intake
  Running --> Degraded: tab lost, selector miss, upload fails
  Degraded --> Running: automatic remedy
  Running --> HumanGate: captcha, quota wall, ToS prompt
  HumanGate --> Running: human clears it
```

| State | Probe | Automatic remedy |
|---|---|---|
| BrowserUp | Supervised browser process alive | Relaunch with the same profile; exponential backoff |
| BridgeUp | `BRIDGE_HANDSHAKE` within 20 s of launch | Re-register the native host; relaunch the browser |
| AuthOk | Content script sees the account control / no sign-in button | Open the sign-in page in the profile and wait: **human, once** |
| Calibrated | Recon fingerprint matches the registry version | Self-heal selectors (section 5) |
| Provisioned | `NOTEBOOKS.json` synced hashes = local hashes for every role | Provisioning reconciler (section 4) |
| Primed | Every role in the pool reported `TAB_PRIMED` within the heartbeat window | Re-prime missing roles only |
| Running | Nodes progress; no tab silent longer than its timeout | Reload the tab, re-prime, re-dispatch from the journal |
| HumanGate | Captcha, unusual-traffic page, quota or consent dialog detected | Pause **all** tabs, notify, never attempt to solve |

## 3. Browser ownership

The cockpit owns a dedicated profile under the build root (`browser-profile/`). It never touches
the user's everyday Chrome profile.

- **Preferred: Chrome for Testing**, downloaded by the installer from Google's official
  storage and SHA-256 checked. Chrome 137 removed `--load-extension` from branded Chrome builds, but
  it still works in Chromium and Chrome for Testing
  ([PSA](https://groups.google.com/a/chromium.org/g/chromium-extensions/c/1-g8EFx2BBY)).
  Launch: `--user-data-dir=<root>\browser-profile --load-extension=<root>\extension
  --no-first-run --no-default-browser-check`. No remote debugging port and no
  `--enable-automation`: the bridge stays native messaging.
- **Fallback: branded Chrome with a dedicated profile.** One additional human step, done once:
  Load unpacked. The persistent manifest key keeps the extension ID stable, so it survives restarts and
  updates.
- **Rejected:** force-install policy. On Windows machines not joined to a domain,
  `ExtensionInstallForcelist` only installs Chrome Web Store extensions
  ([Google](https://support.google.com/chrome/a/answer/7532015)). Publishing a google.com
  automation extension to the Web Store is not a realistic path.
- The native host is registered under every key a Chrome flavour may read (Chrome, Chrome for
  Testing, Chromium). See assumption A8.

## 4. Notebook provisioning reconciler

Desired state already exists: `dagi-core::notebooks::materialize` writes
`.factory/notebooks/<role>/INSTRUCTIONS.md` and `sources/*`, and `NotebookEntry::drift()` reports
what differs from the last sync. What's missing is the actuator.

- **Planner (pure, in dagi-core, fully unit-testable):** `(desired, observed) -> Vec<Action>`, where
  an action is `CreateNotebook`, `SetInstructions`, `AddSource`, `RemoveSource` or `Verify`. It is
  deterministic and idempotent: an empty plan means nothing to do.
- **Wire:** `PROVISION_NOTEBOOK {name, instructions, addSources[], removeSources[]}`, with sources
  streamed through the existing `ATTACH_*` frames, followed by `NOTEBOOK_PROVISIONED {name,
  instructionsSha, sources[{name, sha}], ok, error}`.
- **Actuator (`content.js`):** Notebooks panel → open the notebook by name, or create it → More →
  Edit instructions → replace the text → Save → Add sources → upload (the same `DataTransfer` path as
  attachments) → remove stale sources → **read back** the instructions and the source list. Only
  `mark_synced` after the read-back matches. The selectors come from the registry: Google documents
  the flow as notebooks in the left panel, then More → Edit instructions, then Add sources
  ([Google](https://support.google.com/websearch/answer/17499802)).
- **Triggers:** first boot, any drift (for example `LESSONS.md` changed after a run), and a daily
  verification pass.
- **Degrade:** notebooks unavailable (EEA, rollout) → roles run with the instructions inlined into
  the compact prompt's attachment pack. Recorded in `HOST_INVENTORY.json` and shown in the cockpit.

## 5. Selector self-heal

1. A selector miss raises `SELECTOR_MISS {key, url}`, then runs a recon dump of the live DOM.
2. A repair node (researcher role, or an API model, section 7) receives the dump and the failing key,
   and proposes a new registry entry.
3. **Replay validation:** Playwright loads the saved DOM snapshot and checks that the candidate
   resolves to exactly one element with the expected role and label. No validation, no apply.
4. The entry is applied under a new `SELECTORS.json` version. The change is also filed upstream
   as a `selector-drift` issue with the snapshot attached, so the repository's defaults heal for
   everyone and the AI-only loop gets work.

## 6. Pacing, safety, human gates

- Requests are paced per tab and globally, with jitter. There is a hard cap on concurrent tabs. A
  "quiet hours" schedule is optional.
- Detection of captcha, unusual-traffic or consent pages → `HumanGate`. All tabs pause; the
  cockpit notifies; nothing tries to bypass it.
- Credentials are never handled: sign-in happens in the browser, by the person, once.
- Automated use of Google Search may conflict with Google's terms. This is the main
  non-technical risk of the browser adapter, and the reason for section 7.

## 7. Pluggable compute (the real zero-human endgame)

The core is hexagonal: the scheduler dispatches **nodes with a kind** to **workers with a role**.
A browser tab is one adapter. The endgame adds a second one:

| Adapter | What it is | When |
|---|---|---|
| `browser` | AI Mode tabs via the extension (v14) | Interactive use; notebooks; image input |
| `api` | Any OpenAI-compatible or Anthropic Messages endpoint; instructions = system prompt, packs = attachments or inline | Unattended runs, CI, the self-maintaining repo |

The same packs, the same gates (schema, AST, compiler, holdouts, reviewer) and the same lessons
apply to both. A run can mix them, for example browser workers with an API reviewer. Choosing an
adapter is configuration, not code. Only the API adapter is free of every human gate and every
terms-of-service question, which makes it the truly zero-touch path. The browser adapter stays for
the person at the desk.

## 8. Milestones

| ID | Deliverable | Verifiable here? |
|---|---|---|
| E1 | System state machine and auto-prime on Primed-readiness; health loop re-primes lost roles | Done: `lifecycle` unit tests, cockpit bus tests |
| E2 | Provisioning planner (dagi-core), wire messages, `content.js` actuator, registry keys for the notebook UI | Done against fixtures. Live UI: needs INFRA-001 (A10) |
| E3 | Browser supervisor: Chrome for Testing download and launch, profile ownership, auth probe, native-host keys | Launch logic: yes. Windows plus a live sign-in: needs the PC |
| E4 | Selector self-heal with replay validation | Yes, with saved DOM fixtures |
| E5 | `api` compute adapter behind the scheduler | Done: `compute` and `dagi-api` unit tests, cockpit `api_route` tests, `api-adapter.test.mjs` against recorded-response mocks. Live key: optional (A12). Configuration: `docs/COMPUTE.md` |
| E6 | Work intake from `ROADMAP.json`, `agent-ready` issues and supervisor findings | Done: `intake` and `github` unit tests, cockpit `intake_route` tests against a recorded-response GitHub server. Configuration: `docs/INTAKE.md` |
| E7 to E11 | Canvas adapter, cockpit MCP server, optional supervisor loop, runtime observability, cost router | See `SUPERVISED_FACTORY.md` |

The step after zero-touch, a closed loop with an optional Claude or ChatGPT supervisor, is in
[`SUPERVISED_FACTORY.md`](SUPERVISED_FACTORY.md).
