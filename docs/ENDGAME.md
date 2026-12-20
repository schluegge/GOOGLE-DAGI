# Endgame: zero-touch operation

Goal: after **one** human act (turn on remote debugging in your own signed-in Chrome once, and
allow the cockpit), everything runs on its own: tabs, notebooks, role priming, work intake,
verification and repair.
The cockpit is a **reconciler**. It holds the desired state, measures the observed state, and
issues the smallest action that closes the gap, forever, idempotently.

## 1. What is still manual today (v14)

| Step | Today | Endgame |
|---|---|---|
| Load the extension | Done (E3): not needed; the cockpit attaches to your Chrome over the DevTools protocol | One-time switch at chrome://inspect/#remote-debugging plus Allow |
| Sign in to Google | Human | Already done: it is your everyday, signed-in Chrome |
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

## 3. Browser ownership (E3: attach to your own Chrome)

The swarm runs in **your everyday, signed-in Chrome**. There is no separate profile, no browser
download and no extension to load. Since Chrome 144, turning on "Allow remote debugging for this
browser instance" at `chrome://inspect/#remote-debugging` makes Chrome write
`<user-data-dir>/DevToolsActivePort` (port, then `/devtools/browser/<id>`). A local client
connects to `ws://127.0.0.1:<port><path>` and Chrome asks the user to allow it. Google's
`chrome-devtools-mcp --autoConnect` uses the same mechanism (checked in its npm source).

- **One-time human steps:** turn the switch on once, and click Allow when Chrome asks. The
  cockpit status names whichever step is missing ("turn on chrome://inspect/#remote-debugging",
  "click Allow in Chrome's remote debugging dialog") and retries with back-off from 2 to 60 s.
- **Only our tabs.** The cockpit opens its own tabs (`Target.createTarget`; the first in a new
  window) and attaches only to those. Tab ids are recorded in `.factory/cdp_targets.json`, so the
  next run closes what the previous one left open. Your other tabs are never read or touched.
- **Isolated world, polled.** `content.js` runs in an isolated world named `dagi`, injected at
  document start (`Page.addScriptToEvaluateOnNewDocument {worldName}`). Page scripts cannot see
  it. Page → cockpit messages wait in an outbox in that world and are drained a few times a
  second with `Runtime.evaluate`. **`Runtime.enable` is never called and no binding is used**:
  both are well-known automation fingerprints, and these tabs run in your own Google profile.
  Only `Page.enable` is used (document-start scripts need it).
- **No throttling.** Each drain also runs one capture check, so a hidden tab's throttled timers
  never delay a captured answer.
- **Fallback until proven on the PC:** the extension and its native host are still installed.
  While Chrome can be attached, an extension connection is parked; it takes over only after the
  attach bridge has let go or failed three times in a row. E3b removes the extension.

Rejected, with reasons:

| Option | Why not |
|---|---|
| Chrome for Testing in a cockpit-owned profile (`--load-extension`) | Google sign-in may be refused in test builds; a second profile means a second sign-in; a ~330 MB download per Chrome release |
| `--remote-debugging-port` on the everyday profile | Chrome 136+ ignores it for the default user-data dir, by design |
| Extension install over the DevTools pipe (`Extensions.loadUnpacked`) | Persistence reports conflict; pipe handles on Windows need `unsafe` (forbidden here) |
| Force-install policy | Only Web Store extensions on machines without a domain |
| Gemini Notebook API for provisioning | Checked 2026-12-20: no notebook instructions field, no source delete, Cloud project and OAuth client required (A20) |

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
| `browser` | AI Mode tabs in your own Chrome (attach, E3; extension as fallback) | Interactive use; notebooks; image input |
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
| E3 | Attach to your own Chrome over CDP (DevToolsActivePort, isolated world, polled outbox), extension kept as fallback | Done: real-Chromium test in CI (`attach` job). Windows approval dialog (A17): needs the PC |
| E3b | Remove the extension, native host and registry keys once attach works on the PC | After the first PC run |
| E4 | Selector self-heal with replay validation | Yes, with saved DOM fixtures |
| E5 | `api` compute adapter behind the scheduler | Done: `compute` and `dagi-api` unit tests, cockpit `api_route` tests, `api-adapter.test.mjs` against recorded-response mocks. Live key: optional (A12). Configuration: `docs/COMPUTE.md` |
| E6 | Work intake from `ROADMAP.json`, `agent-ready` issues and supervisor findings | Done: `intake` and `github` unit tests, cockpit `intake_route` tests against a recorded-response GitHub server. Configuration: `docs/INTAKE.md` |
| E7 to E11 | Canvas adapter, cockpit MCP server, optional supervisor loop, runtime observability, cost router | See `SUPERVISED_FACTORY.md` |

The step after zero-touch, a closed loop with an optional Claude or ChatGPT supervisor, is in
[`SUPERVISED_FACTORY.md`](SUPERVISED_FACTORY.md).
