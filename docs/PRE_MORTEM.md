# Pre-mortem: how this repository fails, and what stops each failure

Imagine it is a year from now and the repository is dead. This file lists the most likely
causes, written before they happen. Each one is tied to a guard that exists in the repository
today. Agents: when you add a guard, add its row here; when a failure slips past, add a row
with the guard that would have caught it.

## A. The product breaks without a commit

| # | Failure | Guard | Where |
|---|---|---|---|
| A1 | Google changes the AI Mode DOM and every selector misses | Selectors live in a versioned registry pushed at handshake, so a fix is a JSON edit with no rebuild. `RECON_DUMP` measures the live page. The selector-drift issue template feeds the agent loop. | `.factory/SELECTORS.json`, `selectors::default_registry`, `.github/ISSUE_TEMPLATE/selector-drift.yml` |
| A2 | Uploads stop working (accept list or surface changes) | Three injection surfaces tried in order. If any upload fails, the full inline prompt is submitted instead, so the output is never worse than v13. Recon tightens the accept list (`.md` falls back to `.md.txt`). | `content.js attachFiles`, holdout `attachments.feature` |
| A3 | Notebooks are unavailable (EEA, account type, rollout reversed) | Notebook selection is optional. A missing picker logs and continues with a plain thread. | holdout `notebooks.feature` |
| A4 | A stale answer from an earlier node is captured as this node's code | Capture is armed only after submit, and the response baseline is snapshotted beforehand. Covered by a Playwright test. | `content.playwright.test.mjs` |
| A5 | Chrome lowers native-messaging limits | Frames stay at 700 KB raw, well under the 1 MB cap; a contract test streams Rust frames through `background.js`. | `wire::CHUNK_RAW_BYTES`, `background.test.mjs` |
| A6 | Automating google.com conflicts with its terms | Tabs stay visible and interactive, pacing resembles a person's, and host permissions are google.com only. Any change to that posture is `needs-human`. | `AGENTS.md` section 6, `manifest.json` |

## B. The build rots

| # | Failure | Guard | Where |
|---|---|---|---|
| B1 | A new stable Rust breaks the build, or a dependency raises its MSRV | The toolchain is pinned in `rust-toolchain.toml`. A nightly canary on `stable` files a bump issue, or a breakage issue if it fails. | `nightly.yml toolchain-canary` |
| B2 | `cargo update` pulls a broken or yanked crate | `Cargo.lock` is committed and every build uses `--locked`. A nightly canary runs `cargo update` and the tests, and files an issue if they fail. Dependabot groups minor and patch bumps. | `nightly.yml dependency-canary`, `dependabot.yml` |
| B3 | A security advisory lands on a dependency | cargo-deny checks advisories on every PR and nightly. (It already caught RUSTSEC-2026-0459 in bundled SQLite and RUSTSEC-2026-0543 in chrono before the first commit.) | `deny.toml`, `ci.yml hygiene` |
| B4 | A copyleft licence sneaks in | cargo-deny licence allowlist; only crates.io is allowed as a source. | `deny.toml` |
| B5 | A GitHub Action is hijacked or retagged | Every action is pinned to a full commit SHA. Dependabot proposes SHA bumps. Workflow token permissions default to read-only. | `.github/workflows/*`, `apply-repo-settings.sh` |
| B6 | Windows-only code breaks and nobody notices on Linux CI | A Windows job runs `cargo check`, parses the installer's PowerShell AST and runs PSScriptAnalyzer. | `ci.yml windows` |
| B7 | The JS selector defaults drift from the Rust ones, or the host name, version or manifest drift apart | The consistency check fails on any mismatch. | `tools/ci/check-consistency.mjs` |

## C. The AI-only loop goes wrong

| # | Failure | Guard | Where |
|---|---|---|---|
| C1 | An agent "fixes" a failing test by weakening or deleting it | Spec-guard: specs and implementation never change in the same PR, the test count cannot drop, and holdouts cannot be deleted. Spec PRs are labelled and never auto-merged. | `tools/ci/spec-guard.sh`, `automerge.yml` |
| C2 | Tests pass but assert nothing (coverage theatre) | Nightly mutation testing with an 85% kill-rate gate. Survivors become `agent-ready` issues. (Before the first commit the gate measured 65% and forced a hardening pass to 100%: 222 of 222 viable mutants caught.) | `nightly.yml mutation`, `tools/ci/mutation-gate.sh` |
| C3 | An agent disables a gate to get green | Gates live in CI and branch rules, not in agent-editable config. A single required check, `ci-gate`, aggregates every job. Changes to `.github/` or `tools/ci/` are invariants in `AGENTS.md`. | `.github/rulesets/main.json`, `ci.yml ci-gate` |
| C4 | Agent PRs never trigger CI (a PR opened with `GITHUB_TOKEN` starts no workflows) | The agent runs through the Claude GitHub App or an App/PAT token. This is noted in the workflow and in INFRA-002. | `agent.yml`, `.factory/INFRA_REQUESTS.json` |
| C5 | An agent loops forever on one issue | `--max-turns 80`, a 90-minute timeout, one concurrency group per issue, and the escalate-after-two-failures rule. | `agent.yml`, `AGENTS.md` section 6 |
| C6 | Anyone on the internet triggers the agent with `@claude` | claude-code-action only runs for actors with write access. Issue triggers need the `agent-ready` label, which only maintainers can set. | `agent.yml` |
| C7 | Copy-paste growth makes the code unmaintainable for agents | jscpd duplication gate at 3%. | `ci.yml hygiene` |
| C8 | The agent loses context between sessions | Durable state lives in `.factory/` (vision, roadmap, assumptions, ledger, infra requests), with `AGENTS.md` as the single entry point and `CLAUDE.md` importing it. | `.factory/`, `AGENTS.md` |
| C9 | The repository waits forever on a human for something only a human can do | Such needs are written down as `INFRA_REQUESTS.json` entries and `needs-human` issues rather than silent stalls. Everything else can proceed without them. | `.factory/INFRA_REQUESTS.json` |
| C10 | Nightly issues spam the tracker | `file-issue.sh` comments on the open issue with the same title instead of opening a duplicate. | `tools/ci/file-issue.sh` |

## D. Security

| # | Failure | Guard | Where |
|---|---|---|---|
| D1 | A web page talks to the loopback hub. A no-CORS POST to `127.0.0.1:<port>` delivers a JSON body line, which could inject fake captured code into the build loop. | Per-session token in `.factory/hub.token`. The first line on every connection must be `HUB_AUTH` with that token, compared in constant time; otherwise the connection is closed. An integration test sends exactly this attack. Found during this pre-mortem and fixed before the first commit. | `dagi_core::hub_auth`, holdout `ipc-security.feature` |
| D2 | A path in a model response escapes the workspace | Every write goes through anchored canonicalisation. | `cockpit resolve_safe_path` |
| D3 | A secret is committed | Secret scanning and push protection are on; `.gitignore` covers keys, `.env` and per-machine identity files. | `apply-repo-settings.sh`, `.gitignore` |
| D4 | `pull_request_target` runs untrusted code with secrets | The auto-merge workflow never checks out PR code and runs only `gh pr merge`. | `automerge.yml` |
| D5 | The extension gains broad permissions | The consistency check rejects any host permission other than google.com, and any `key` in the committed manifest. | `check-consistency.mjs` |
| D7 | The DevTools connection gives the cockpit full control of your everyday browser, signed-in accounts included | Loopback only (`ws://` on 127.0.0.1, checked); Chrome's own Allow dialog; only tabs the cockpit created are attached; content.js runs in an isolated world the page cannot reach; no remote port is opened (Chrome's switch, not `--remote-debugging-port`); no `Runtime.enable` or bindings (automation fingerprints); earlier runs' tabs are closed, nothing else | `cdp_bridge.rs`, `dagi_core::cdp`, holdout `browser-attach.feature` |
| D6 | Errors are silently swallowed and failures go unseen | No empty `catch` in the extension, enforced by the consistency check. Expected failures go through `noteIgnored(where)`. | `check-consistency.mjs` |

## E. Things this repository cannot guard by itself

- **Live verification against the real AI Mode.** CI has no Google session (INFRA-001). Until
  someone runs the live smoke test, the registry defaults are educated guesses checked only
  against fixtures. That is the largest residual risk, and it is tracked as M15.
- **Branch protection exists only once applied.** `.github/rulesets/main.json` does nothing until
  `tools/apply-repo-settings.sh` runs with admin rights (INFRA-003).
- **The agent loop needs a credential** (INFRA-002). Without it, the nightly jobs still file
  issues, but nobody works them.

## F. The 2029 endgame

The failure modes of the supervised factory (F1 to F9: page and terms changes, trusting Canvas too
early, supervisor lock-in, quotas, lost explainability, supervisor cost, finding loops, prompt
injection, Canvas output changes) and their planned guards are in
[`SUPERVISED_FACTORY.md`](SUPERVISED_FACTORY.md) section 6. Move a row here once its guard exists.
