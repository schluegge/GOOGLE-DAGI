# GOOGLE-DAGI

A local control plane that runs a swarm of AI Mode browser tabs as a build system. Each tab
has a role: architect, workers, reviewer, researcher, visual QA. A DAG of tasks goes in;
compiled, reviewed code comes out. The Rust cockpit plans, schedules, checks and remembers.
The tabs only think.

> **Not affiliated with Google.** This is an independent project that automates a browser tab
> you are already signed in to. You are responsible for following the terms of the services you
> use with it.

## What v14 adds

- **Attachments instead of pasted context.** Each node gets a `CONTEXT_<node>.md` pack
  (complete dependency files, signatures, spec, holdouts) and its heal attempts get
  `HEAL_<node>.md`. These are streamed through native messaging in frames under 1 MB and
  attached in the page. The prompt shrinks to one line, and if an upload fails the full
  inline prompt is sent instead.
- **One notebook per role.** A notebook's custom instructions become that role's system prompt,
  and its sources (vision, ledger, lessons) become its long-term memory. Every node starts in a
  fresh thread, so context never leaks from one node to the next.
- **A selector registry and DOM recon**, so a Google UI change is fixed by editing JSON, not by
  rebuilding the extension.
- **Roles by node kind** (code, test, research, review, visual) and a reviewer verdict loop.
- **Lessons:** an error that was healed once becomes a rule for the next run.
- **An authenticated loopback hub** (per-session token): web pages cannot inject into the build loop.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Quick start (Windows 10/11, PowerShell 7, Chrome)

```powershell
git clone https://github.com/schluegge/GOOGLE-DAGI.git E:\GOOGLE-DAGI
```

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File E:\GOOGLE-DAGI\bootstrap\Install-GoogleDagi.ps1 -Workspace E:\projects\demo
```

The installer is idempotent and needs no admin rights. It:
1. anchors caches and build output on your largest non-system drive (`<drive>:\DarkFactoryBuild`);
2. installs Rust and the MSVC build tools with winget, only if they are missing;
3. builds `dagi-cockpit`, and skips the build when the sources have not changed;
4. deploys the extension with a stable per-machine ID;
5. registers the native messaging host under `HKCU`;
6. starts the cockpit.

Then, once only: open `chrome://extensions`, turn on **Developer mode**, click **Load unpacked**
and choose the folder the installer prints.

If the installer fails, it writes `.factory/last_bootstrap_error.txt` and copies a short
diagnostic to your clipboard.

## Repository layout

```
crates/dagi-core/    deterministic core (framing, packs, notebooks, selectors, lessons, hub auth)
cockpit/             GPUI desktop app: DAG, scheduler, SQLite journal, IPC hub
extension/           Chrome MV3 extension (background.js, content.js)
bootstrap/           Windows installer
tests/js/            contract test (Rust frames → background.js) and Playwright fixtures
.factory/            durable project state: vision, roadmap, ledger, assumptions, holdouts
tools/ci/            CI gates (spec-guard, mutation gate, consistency, issue filing)
.github/             workflows, ruleset, templates
docs/                architecture, protocol, pre-mortem
```

## Development

Contributors, human or AI, start with [AGENTS.md](AGENTS.md). It lists every command, invariant
and gate. The short version:

```bash
cargo test --workspace --locked
```

Linux builds need `libxkbcommon-dev` and `libxkbcommon-x11-dev`. The compiler version is
pinned in `rust-toolchain.toml` (gpui-kit needs rustc 1.100 or newer).

## How the repository maintains itself

The repository is designed so that it can run with no human intervention:

- `nightly.yml` runs mutation testing, a canary on the newest stable toolchain and a canary on
  updated dependencies, and files `agent-ready` issues for whatever it finds;
- `agent.yml` works those issues on `claude/` branches;
- `ci-gate` plus spec-guard decide whether a PR may merge, and `automerge.yml` merges it;
- spec changes and `needs-human` issues are the only things that wait for a person.

Before this loop can run on a fresh fork, three things are needed. They are tracked in
[.factory/INFRA_REQUESTS.json](.factory/INFRA_REQUESTS.json):
1. an `ANTHROPIC_API_KEY` (or `CLAUDE_CODE_OAUTH_TOKEN`) repository secret, with the Claude GitHub App installed;
2. running `tools/apply-repo-settings.sh` once with admin rights, to apply the ruleset, labels and security settings;
3. a live Windows Chrome session to calibrate the selectors.

[docs/PRE_MORTEM.md](docs/PRE_MORTEM.md) lists how this design is expected to fail, and the
guard for each failure.

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
