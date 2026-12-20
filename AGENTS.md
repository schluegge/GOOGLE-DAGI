# AGENTS.md: operating manual for AI contributors

This repository is meant to be maintained by AI agents, with no human in the loop. Humans set the
direction in `.factory/VISION.md` and `.factory/ROADMAP.json` and answer `needs-human` issues.
Everything else, from picking up an issue to merging, happens through the loop described here.
Read this file completely before changing anything.

## 1. What this repository is

GOOGLE-DAGI is a local control plane (the Rust **cockpit**) that drives browser tabs of an AI
chat surface in the user's own Chrome over the DevTools protocol (E3 attach), with a Chrome MV3
**extension** and native-messaging bridge kept as a fallback until E3b removes them. The tabs are
stateless compute. The cockpit owns the truth: the DAG, its SQLite journal, the compiler and AST
gates, the holdout scenarios and the reviewer verdict.

| Path | What lives there |
|---|---|
| `crates/dagi-core/` | Deterministic core: wire framing, attachment store, context/heal packs, notebooks, selector registry, lessons, recon, lifecycle, provisioning, compute config, CDP attach pieces (`cdp.rs`), telemetry. No UI, no I/O beyond `.factory/`. |
| `crates/dagi-api/` | E5 transport: Anthropic Messages (official `anthropic` SDK) and OpenAI-compatible endpoints behind one blocking port; `mock` feature for tests. |
| `crates/dagi-mcp/` | E8 MCP server (`rmcp`, stdio): read tools over the journal and `.factory/`, write tools limited to findings, sealed tests and instruction proposals. `dagi-cockpit --mcp` runs it. |
| `cockpit/` | GPUI desktop app (`dagi-cockpit`): scheduler, SQLite journal, CDP attach bridge (`cdp_bridge.rs`), IPC hub on `127.0.0.1`, native-messaging proxy. |
| `extension/` | `content.js` (DOM automation, used by both bridges), `cdp_shim.js` (its `chrome.runtime` under the attach bridge, embedded in the cockpit), and the fallback MV3 `background.js`. |
| `bootstrap/` | Windows: `Get-GoogleDagi.ps1` (git + clone/update, then installs) and `Install-GoogleDagi.ps1` (toolchain, hash-gated build, extension identity, native host registration). |
| `dist-workspace.toml`, `cockpit/wix/` | Release config for dist (generates `.github/workflows/release.yml`) and the per-user MSI definition. |
| `tests/js/` | Node contract test (Rust frames into `background.js`) and Playwright fixture tests for `content.js`. |
| `.factory/` | Durable project state: vision, roadmap, assumptions, infra requests, reuse ledger, holdout scenarios. |
| `tools/ci/` | Gates used by CI and by you locally. |
| `docs/` | Architecture, wire protocol, pre-mortem. |

## 2. Commands (run them all before you push)

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny check
```

```bash
mkdir -p /tmp/dagi-ws/.factory
cargo run -q --locked -p dagi-core --example emit_frames -- /tmp/dagi-ws > /tmp/frames.json
cargo run -q --locked -p dagi-core --example dump_defaults > /tmp/defaults.json
node tools/ci/check-consistency.mjs /tmp/defaults.json
DF_FRAMES=/tmp/frames.json node --test tests/js/background.test.mjs
cargo build -q --locked -p dagi-api --example api_dispatch
DF_API_DISPATCH=target/debug/examples/api_dispatch node --test tests/js/api-adapter.test.mjs
node --test tests/js/cdp_shim.test.mjs
cargo build -q --locked -p dagi-mcp
(cd tests/js && npm ci)
DF_MCP_BIN=target/debug/dagi-mcp node --test tests/js/mcp-server.test.mjs
```

```bash
(cd tests/js && npm ci && npx playwright install chromium)
node --test tests/js/content.playwright.test.mjs
```

The attach bridge against real Chromium (about 75 s; CI job `attach`):

```bash
DF_CHROME="$(cd tests/js && node -e "console.log(require('playwright').chromium.executablePath())")" \
  cargo test --locked -p dagi-cockpit cdp_attach -- --nocapture
```

```bash
pwsh -NoProfile -File tests/ps/bootstrap.test.ps1
```

```bash
shellcheck tools/*.sh tools/ci/*.sh
npx --yes jscpd@5.4.4 --threshold 3 --min-tokens 60 --reporters console --ignore "**/target/**,**/node_modules/**" extension cockpit/src crates
```

Mutation testing runs nightly; to run it yourself (slow, about 15 minutes):

```bash
env -u CARGO_TARGET_DIR cargo mutants -p dagi-core --no-shuffle -j 4 -o mutants.out
tools/ci/mutation-gate.sh mutants.out/mutants.out 85
```

Linux builds of the cockpit need `libxkbcommon-dev` and `libxkbcommon-x11-dev`. The toolchain
comes from `rust-toolchain.toml`; do not override it.

## 3. Invariants (CI enforces each one; do not work around them)

1. **Specs and implementation never change in the same PR.** `tests/` and
   `.factory/holdout_scenarios/` are the spec; `extension/`, `cockpit/src/`, `crates/*/src/`,
   `crates/*/examples/` and `bootstrap/` are the implementation. `tools/ci/spec-guard.sh` fails a
   PR that touches both. A spec PR gets the `spec-change` label and is **never auto-merged**.
2. **The test count never drops** in an implementation PR, and holdout scenarios are never deleted.
   If a test is wrong, open a spec PR that explains why.
3. **Cross-file contracts stay in lockstep**, checked by `tools/ci/check-consistency.mjs`:
   - the native host name in `extension/background.js` and in the installer;
   - the manifest version and the workspace version;
   - the selector registry defaults in Rust (`selectors::default_registry`) and in `content.js`.
   Change both sides in one PR.
4. **Host-to-extension frames stay under 1 MB.** `wire::CHUNK_RAW_BYTES` is 700000 raw bytes.
   Do not raise it.
5. **Never call `input.click()` on a file input** in `content.js` (it opens the OS picker). Use the
   `DataTransfer` paths that already exist.
6. **Loopback only.** IPC binds `127.0.0.1`, never `0.0.0.0`. The attach bridge connects only to a
   `ws://` loopback address and only to tabs it created; it never sends `Runtime.enable` and never
   uses bindings (automation fingerprints in the user's own profile). The extension's host
   permissions stay limited to `google.com`.
7. **No new dependency unless it is permissively licensed** (see `deny.toml`), from crates.io or
   npm, and recorded in `.factory/REUSE_LEDGER.json` with its version and the reason.
8. **No `unsafe`** (`unsafe_code = "forbid"` workspace-wide). No `TODO`, `FIXME`, placeholder
   values or empty `catch` blocks.
9. **PowerShell:** `#Requires -Version 7.0` alone on line 1, then a blank line. No here-strings,
   no `Invoke-Expression`, no hidden windows. The Windows CI job parses the installer and runs
   PSScriptAnalyzer.
10. **Files are UTF-8 without BOM, LF line endings** (`.gitattributes` makes `.bat`/`.cmd` CRLF).
11. **GitHub Actions are pinned to full commit SHAs** with the tag in a comment.

## 4. The loop

1. Work comes from issues labelled `agent-ready`. The nightly workflow files them automatically
   (mutation survivors, toolchain or dependency breakage, selector drift). Humans may file them
   with the "Agent task" template.
2. `.github/workflows/agent.yml` runs the agent on a `claude/` branch.
3. You open a PR using `.github/pull_request_template.md`. Keep it to one concern.
4. `ci-gate` is the single required check. `automerge.yml` turns on squash auto-merge for `claude/`
   and Dependabot branches unless the PR is labelled `spec-change` or `needs-human`.
5. After merge, update `.factory/ROADMAP.json` if a milestone moved.
6. Releasing is a version bump: a merged change to `[workspace.package] version` (with the
   manifest version) starts `release.yml`, which builds the Windows MSI and publishes a GitHub
   Release. Do not hand-edit `release.yml`; see `docs/RELEASES.md`.

## 5. Definition of done

- Every command in section 2 exits 0 locally.
- New behaviour has a test that fails without the change (mutation testing will find it if not).
- Any new external fact (crate version, API signature, platform limit) is in
  `.factory/REUSE_LEDGER.json`, with how it was verified.
- Any unverified assumption is in `.factory/ASSUMPTIONS.md`.
- The PR description says what changed, why, and which invariant or holdout covers it.

## 6. When to stop and escalate

Add the `needs-human` label, explain in one comment what decision is needed, and stop, when:

- the task needs a credential, a paid service, or a live Google session (see
  `.factory/INFRA_REQUESTS.json`);
- a fix would need a spec change you cannot justify from `VISION.md`;
- the change would touch the Terms-of-Service posture (pacing, automation scope);
- the same issue has failed CI twice in a row: do not try a third time.

Never disable a gate, lower a threshold, skip a test or loosen `deny.toml` to get green.
