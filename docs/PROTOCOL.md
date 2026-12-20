# Wire protocol

Two bridges carry the same messages; only one drives Chrome at a time. **Attach (E3, primary):**
the cockpit talks to your own Chrome over the DevTools protocol, see "CDP attach bridge" below.
**Extension (fallback until E3b):** three hops, drawn here. Every message is a JSON object with a
`type` field.

```
cockpit (GPUI) ──TCP 127.0.0.1, newline JSON──► dagi-cockpit --native-host (proxy)
                                                  │ Chrome native messaging
                                                  │ (u32 native-endian length + JSON)
                                                  ▼
                                        background.js (service worker)
                                                  │ chrome.tabs.sendMessage
                                                  ▼
                                          content.js (one per role tab)
```

## Hop 1: cockpit ⇄ proxy (loopback TCP)

- The cockpit binds `127.0.0.1:<bridge_port>` (default 49222), never `0.0.0.0`.
- **Authentication.** At startup the cockpit writes a 32-byte random token, hex-encoded, to
  `<workspace>/.factory/hub.token`. The proxy's first line must be
  `{"type":"HUB_AUTH","token":"<hex>"}`. The hub waits at most 5 s for that line, reads at most
  512 bytes of it, compares the token in constant time, and otherwise closes the connection
  without replying. A restarted cockpit issues a new token, and the proxy re-reads the file on
  every connection attempt. See `crates/dagi-core/src/hub_auth.rs`.
- After authentication, both sides exchange newline-delimited JSON objects.

## Hop 2: proxy ⇄ extension (native messaging)

- Chrome's limit: **host to extension at most 1 MB per message**, extension to host at most
  64 MiB. The proxy itself accepts frames up to 16 MiB from Chrome.
- The native host is registered as `com.googledagi.cockpit` under
  `HKCU\Software\Google\Chrome\NativeMessagingHosts`. Its `allowed_origins` names only the
  extension ID derived from the per-machine key the installer generates.

## Cockpit → extension messages

| type | Fields | Purpose |
|---|---|---|
| `SELECTOR_REGISTRY` | `registry` | Pushes `.factory/SELECTORS.json`; cached in `chrome.storage`, forwarded to every tab. |
| `NOTEBOOK_MAP` | `notebooks` (role slug → notebook name) | Which notebook each role opens. |
| `PRIME_ROLES` | `roles[]`, `useCanvas` | Lifecycle (E1): open, or re-use, and prime exactly these role tabs. Sent for missing roles only. |
| `PRIME_SWARM_TABS`, `ENSURE_SWARM_TABS` | `workerCount`, `useCanvas` | Manual override (Ctrl+P, toolbar button): re-prime every role tab. |
| `AUTH_PROBE` | none | Ask the utility tab whether Chrome is signed in and whether a human check is showing. |
| `RECON_REQUEST` | `role` (`provisioner` for the utility tab, `system` for all role tabs) | Ask tabs to dump the interactive DOM. With no role tabs open, the utility tab answers. |
| `PROVISION_NOTEBOOK` | `msgId`, `role` (notebook slug), `notebook`, `setInstructions`, `instructions`, `removeSources[]` | E2: create or open the notebook, write its instructions, delete `removeSources`, upload the files staged under `msgId`, read everything back. |
| `ATTACH_MANIFEST` | `forMsgId`, `compactPrompt`, `freshThread`, `attachments[]` | Announces the files for the dispatch `forMsgId`. |
| `ATTACH_BEGIN` | `forMsgId`, `attId`, `name`, `mime`, `size`, `sha256`, `chunks` | Starts one file. |
| `ATTACH_CHUNK` | `forMsgId`, `attId`, `seq`, `data` (base64 of ≤700000 raw bytes) | One piece of the file. |
| `ATTACH_END` | `forMsgId`, `attId` | File complete. `background.js` checks size and SHA-256. |
| `DISPATCH_PROMPT` | `msgId`, `role`, `nodeId`, `prompt`, `useCanvas` | Run one prompt. Staged attachments for `msgId` are collected first (20 s limit). |

Frame order for provisioning is the same: `ATTACH_MANIFEST` (empty `compactPrompt`), the files,
then `PROVISION_NOTEBOOK` with the same `msgId`.

Frame order for a dispatch with attachments: `ATTACH_MANIFEST`, then for each file
`ATTACH_BEGIN`, `ATTACH_CHUNK`… and `ATTACH_END`, and only then `DISPATCH_PROMPT`. The cockpit
queues attachment frames ahead of prompts (`outbound_frames` drains before `outbound_queue`).

## Extension → cockpit messages

| type | Fields | Meaning |
|---|---|---|
| `BRIDGE_HANDSHAKE` | `roles` | The extension connected; the cockpit answers with `SELECTOR_REGISTRY` and `NOTEBOOK_MAP`, marks every role not in `roles` unprimed and restarts the lifecycle. |
| `AUTH_STATE` | `role`, `content` (`{signedIn: true\|false\|null, humanGate: "" or reason}`) | Answer to `AUTH_PROBE`; any assigned tab also sends it when a human check appears or clears. `null` means neither a sign-in link nor an account marker was found: boot proceeds. |
| `NOTEBOOK_PROVISIONED` | `msgId`, `nodeId` (notebook slug), `content` (`{ok, step, created, instructionsSha, sources[], error}`) | Provisioning outcome. `instructionsSha` is the SHA-256 of the instructions read back from the page (CRLF → LF, trailing whitespace trimmed). The cockpit marks the notebook synced only if `provision::verify` accepts the read-back. |
| `TAB_PRIMED` | `role`, `canvasArmed`, `content` (`{notebook, notebookSelected}`) | A role tab is ready. |
| `TAB_CLOSED` | `role` | A role tab was closed. The cockpit re-primes that role only. Never sent for the utility tab. |
| `ATTACH_STAGED` | `msgId`, `content` (`ok` or error), `nodeId` (file name) | One file reassembled, or why not. |
| `ATTACH_RESULT` | `msgId`, `nodeId`, `content` (`{ok, method, chips, files, error?}`) | Upload outcome in the page. On failure the tab submits the full inline prompt. |
| `THREAD_RESET` | `role`, `content` (`in-page` or `reload`) | How the fresh thread was opened: the page's own "new chat" control, or a tab reload and re-prime. |
| `RECON_DUMP` | `role`, `content` (`{url, registryVersion, elements[]}`) | DOM recon. Saved to `.factory/DOM_RECON/<ts>.json`; capabilities go to `HOST_INVENTORY.json`. |
| `RESPONSE_CAPTURED` | `msgId`, `role`, `nodeId`, `content` | The answer text, captured only after submit, never from an earlier answer. |

## Background → content messages (inside Chrome)

`PRIME_TAB {role, armCanvas, notebook, registry}`, `ASSIGN_ROLE {role, registry}` (utility tab),
`AUTH_PROBE`, `PROVISION_NOTEBOOK {…, files, resume}` (re-delivered with `resume: true` after a
page load mid-run; every step is idempotent), `NEW_THREAD`, `RECON_DUMP`, `SELECTOR_REGISTRY`, and the
dispatch job `{msgId, nodeId, prompt, compactPrompt, freshThread, attachments: [{name, mime,
size, chunks}]}`.

## Versioning

- The registry has a `version` field (now 2: notebook UI, sign-in and human-check keys). A
  workspace `SELECTORS.json` with an older version is replaced by the defaults; one at the current
  or a newer version wins.
- `content.js` applies a pushed registry only if it has a `version`,
  and merges it over its built-in defaults.
- `check-consistency.mjs` fails CI when the built-in defaults in `content.js` differ from
  `selectors::default_registry()` in Rust.

## Lifecycle (E1)

The cockpit runs `dagi_core::swarm_ext::lifecycle::decide` on every bridge event and every 2 s:

| Phase | Meaning | Next action |
|---|---|---|
| `offline` | No bridge connected (attach or extension) | none; the status names the missing one-time step |
| `human-gate` | A captcha or unusual-traffic page | re-probe every 15 s; no priming, no dispatch |
| `auth-required` | Chrome is signed out of Google | re-probe every 15 s; no priming, no dispatch |
| `calibrating` | Auth probe or recon outstanding | `AUTH_PROBE`, then `RECON_REQUEST` to the utility tab |
| `provisioning` | A notebook the swarm uses has drifted | one `PROVISION_NOTEBOOK` at a time; tabs whose notebook is synced prime meanwhile |
| `priming` | Some role tabs are not primed | `PRIME_ROLES` for the missing roles |
| `degraded` | Some tabs primed, a role failed to prime 3+ times | keeps retrying with back-off (5 s doubling, cap 5 min) |
| `ready` | Every role tab primed | none |

Timeouts: auth 30 s (two unanswered probes: boot continues with auth unknown), recon 30 s (three
unanswered: continue with recorded capabilities), provisioning 180 s, priming 90 s. A notebook
that fails to sync 3 times is skipped for the session; its tabs prime without it.

## CDP attach bridge (E3)

`cockpit/src/cdp_bridge.rs` replaces hops 1 and 2 and `background.js`. The cockpit consumes the
same `outbound_frames` / `outbound_queue` and produces the same inbound messages, so everything
above (and the lifecycle) is unchanged.

```
cockpit ──WebSocket ws://127.0.0.1:<port>/devtools/browser/<id> (CDP)──► your Chrome
          │ Target.createTarget / attachToTarget {flatten}: only tabs the cockpit created
          ▼
   tab: isolated world "dagi" = cdp_shim.js + content.js (document start, after DOMContentLoaded)
```

- **Discovery.** `<user-data-dir>/DevToolsActivePort`: line 1 the port, line 2
  `/devtools/browser/<id>` (`cdp::parse_active_port`). Default user-data dir:
  `%LOCALAPPDATA%\Google\Chrome\User Data` (Windows), `~/.config/google-chrome` (Linux),
  `~/Library/Application Support/Google/Chrome` (macOS); override with
  `--chrome-user-data-dir=<path>`. Only `ws://` on a loopback host is accepted.
- **Per tab:** `Target.createTarget {url: about:blank}` → `Target.attachToTarget {flatten: true}`
  → `Page.enable` → `Page.addScriptToEvaluateOnNewDocument {worldName: "dagi", source: shim +
  content.js}` → `Page.navigate` to AI Mode. `Runtime.enable` is never sent.
- **Cockpit → tab:** `Runtime.evaluate {contextId: <dagi world>, expression:
  "globalThis.__dfDeliver(<msg>)", awaitPromise, returnByValue}`. The shim calls content.js's
  `chrome.runtime.onMessage` listeners and resolves with what `sendResponse` was given (used by
  `NEW_THREAD`).
- **Tab → cockpit (polled):** every 150 ms per tab, `Runtime.evaluate "__dfPump()"` in the dagi
  world returns `{doc, ready, msgs: [json…]}`. `doc` is a random id per document: a new id means
  a page load (used to resume a provisioning job, max 3 times). `ready` turns true once
  content.js runs. Each pump also runs one capture check (`__dfTick`). Only messages with
  `source: "aimode_content"` and a string `type` are accepted. The world's context id comes from
  `Page.createIsolatedWorld {frameId: <targetId>, worldName: "dagi"}`, which returns the world
  the document-start script already runs in.
- **Attachments.** `ATTACH_*` frames are reassembled in the cockpit (`cdp::Stager`, SHA-256 and
  size checked) and handed to content.js inside `DISPATCH_PROMPT.attachments` /
  `PROVISION_NOTEBOOK.files` as `{name, mime, size, chunks: [base64]}`. `ATTACH_STAGED` is still
  reported.
- **Closed tab.** `Target.detachedFromTarget` for a role tab becomes `TAB_CLOSED {role}`; for the
  utility tab during provisioning, `NOTEBOOK_PROVISIONED {ok: false, step: "utility-tab-closed"}`.
- **Connect.** A synthetic `BRIDGE_HANDSHAKE {roles: []}` starts the lifecycle; tabs an earlier
  run created (`.factory/cdp_targets.json`) are closed first.
- **Ownership.** `SharedBus.bridge_owner` is `Native` or `Cdp`. While Chrome can be attached
  (`cdp_wanted`), an authenticated extension connection is parked: nothing is read from it or
  written to it until it may claim. Attach reconnects with back-off (2 s doubling, cap 60 s);
  after 3 failed attempts in a row the extension may take over.
