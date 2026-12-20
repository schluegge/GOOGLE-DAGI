# Wire protocol

There are three hops. Every message is a JSON object with a `type` field.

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
| `PRIME_SWARM_TABS`, `ENSURE_SWARM_TABS` | `workerCount`, `useCanvas` | Open, or re-use, one tab per role and prime it. |
| `RECON_REQUEST` | `role` (or `system` for all) | Ask tabs to dump the interactive DOM. |
| `ATTACH_MANIFEST` | `forMsgId`, `compactPrompt`, `freshThread`, `attachments[]` | Announces the files for the dispatch `forMsgId`. |
| `ATTACH_BEGIN` | `forMsgId`, `attId`, `name`, `mime`, `size`, `sha256`, `chunks` | Starts one file. |
| `ATTACH_CHUNK` | `forMsgId`, `attId`, `seq`, `data` (base64 of ≤700000 raw bytes) | One piece of the file. |
| `ATTACH_END` | `forMsgId`, `attId` | File complete. `background.js` checks size and SHA-256. |
| `DISPATCH_PROMPT` | `msgId`, `role`, `nodeId`, `prompt`, `useCanvas` | Run one prompt. Staged attachments for `msgId` are collected first (20 s limit). |

Frame order for a dispatch with attachments: `ATTACH_MANIFEST`, then for each file
`ATTACH_BEGIN`, `ATTACH_CHUNK`… and `ATTACH_END`, and only then `DISPATCH_PROMPT`. The cockpit
queues attachment frames ahead of prompts (`outbound_frames` drains before `outbound_queue`).

## Extension → cockpit messages

| type | Fields | Meaning |
|---|---|---|
| `BRIDGE_HANDSHAKE` | `roles` | The extension connected; the cockpit answers with `SELECTOR_REGISTRY` and `NOTEBOOK_MAP`. |
| `TAB_PRIMED` | `role`, `canvasArmed`, `content` (`{notebook, notebookSelected}`) | A role tab is ready. |
| `TAB_CLOSED` | `role` | The user closed a role tab. |
| `ATTACH_STAGED` | `msgId`, `content` (`ok` or error), `nodeId` (file name) | One file reassembled, or why not. |
| `ATTACH_RESULT` | `msgId`, `nodeId`, `content` (`{ok, method, chips, files, error?}`) | Upload outcome in the page. On failure the tab submits the full inline prompt. |
| `THREAD_RESET` | `role`, `content` (`in-page` or `reload`) | How the fresh thread was opened: the page's own "new chat" control, or a tab reload and re-prime. |
| `RECON_DUMP` | `role`, `content` (`{url, registryVersion, elements[]}`) | DOM recon. Saved to `.factory/DOM_RECON/<ts>.json`; capabilities go to `HOST_INVENTORY.json`. |
| `RESPONSE_CAPTURED` | `msgId`, `role`, `nodeId`, `content` | The answer text, captured only after submit, never from an earlier answer. |

## Background → content messages (inside Chrome)

`PRIME_TAB {role, armCanvas, notebook, registry}`, `NEW_THREAD`, `RECON_DUMP`, `SELECTOR_REGISTRY`, and the
dispatch job `{msgId, nodeId, prompt, compactPrompt, freshThread, attachments: [{name, mime,
size, chunks}]}`.

## Versioning

- The registry has a `version` field. `content.js` applies a pushed registry only if it has one,
  and merges it over its built-in defaults.
- `check-consistency.mjs` fails CI when the built-in defaults in `content.js` differ from
  `selectors::default_registry()` in Rust.
