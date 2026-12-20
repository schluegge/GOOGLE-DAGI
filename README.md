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
- **Your own Chrome, no extension (E3).** The cockpit attaches to your everyday, signed-in Chrome
  over the DevTools protocol (127.0.0.1 only) after a one-time switch, opens its own tabs and
  never touches the others. The page cannot see the bridge: content.js runs in an isolated
  world, and `Runtime.enable` is never used.
- **Self-booting swarm (E1, E2).** Once Chrome connects, the cockpit checks sign-in, reads the
  AI Mode page, creates and syncs each role's notebook (verified by reading it back) and primes
  the tabs. A closed tab is replaced on its own. It only stops for a person when Google shows a
  captcha or Chrome is signed out, and resumes by itself afterwards.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PROTOCOL.md](docs/PROTOCOL.md) and, for where this is heading (zero-touch operation), [docs/ENDGAME.md](docs/ENDGAME.md).

## Install (Windows 10/11, Chrome)

Download `dagi-cockpit-x86_64-pc-windows-msvc.msi` from the
[latest release](https://github.com/schluegge/GOOGLE-DAGI/releases/latest) and open it. It
installs for your user only (no admin rights, no build tools, nothing to compile) and adds a
**GOOGLE-DAGI Cockpit** shortcut to the Start menu and the desktop. The installer is not code
signed yet, so SmartScreen asks first: **More info** → **Run anyway**. A newer MSI upgrades in
place. Then do the one-time Chrome step described at the end of the quick start below. How
releases are built: [docs/RELEASES.md](docs/RELEASES.md).

To build from source instead (and get nightly self-updates from `main`), use the quick start.

## Quick start from source (Windows 10/11, PowerShell 7, Chrome)

`bootstrap/Get-GoogleDagi.ps1` is the only file you need. It installs git if it's missing,
clones this public repository (no GitHub account or sign-in needed) and runs the installer.
In any PowerShell window, run this one line. It downloads the script to your user folder and
starts it with PowerShell 7:

```powershell
Invoke-WebRequest -UseBasicParsing -Uri 'https://raw.githubusercontent.com/schluegge/GOOGLE-DAGI/main/bootstrap/Get-GoogleDagi.ps1' -OutFile "$env:USERPROFILE\Get-GoogleDagi.ps1"; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:USERPROFILE\Get-GoogleDagi.ps1"
```

Offline or behind a proxy that blocks the download? Copy the script's contents to your clipboard
and run `Get-Clipboard -Raw | Set-Content -Path "$env:USERPROFILE\Get-GoogleDagi.ps1" -Encoding UTF8; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:USERPROFILE\Get-GoogleDagi.ps1"` instead.

If `pwsh` is not recognised, install PowerShell 7 first, in any PowerShell window:

```powershell
winget install --id Microsoft.PowerShell -e --source winget
```

After the first run, update and rebuild with:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:USERPROFILE\Get-GoogleDagi.ps1"
```

### Hands-off updates (no GitHub Actions needed)

Run it once more with two switches and you never have to type it again:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:USERPROFILE\Get-GoogleDagi.ps1" -InstallShortcut -RegisterNightlyUpdate
```

- **GOOGLE-DAGI shortcut** (Start menu and desktop): pulls `main`, rebuilds only when the sources
  changed, runs the checks, then starts the cockpit. Offline it just starts the current build.
- **Last good build**: a new build replaces the running one only after it compiled and passed the
  checks (`-Checks Quick`, the default, tests the core crates; `Full` tests the whole workspace;
  `None` skips them). If it fails, the error goes to your clipboard and the previous build starts.
  Sources that already failed are not rebuilt on every click; the next commit (or `-ForceRebuild`)
  tries again. Builds live in `<drive>:\DarkFactoryBuild\google-dagi\builds` (the newest 3 are kept,
  `-KeepBuilds` changes that), so a running cockpit never blocks an update.
- **Nightly update**: Task Scheduler runs the same update daily at 03:00 (`-NightlyAt 05:30` to
  change it), as you and without admin rights, in a minimized window, without starting the cockpit,
  so the next start is instant. It runs while you are signed in and catches up at the next sign-in
  if the PC was off. `-UnregisterNightlyUpdate` removes it.
- **Your PC as the release server**: `-PublishRelease` zips the checked build (cockpit, fallback
  extension, bootstrap scripts, `BUILD.json`) with a SHA-256 file and uploads it with the GitHub CLI
  as release `v<version>-g<commit>`. It needs `winget install --id GitHub.cli -e` and `gh auth login`
  once, a clean clone, and a pushed commit. Add it next to `-RegisterNightlyUpdate` to publish nightly.

Exit codes: 0 ready, 1 failed with nothing to start, 2 running on the last good build because the
update failed (Task Scheduler shows this as a failed run).

What happens (idempotent, no admin rights except the one-time Build Tools install):
1. The source is cloned to `<drive>:\DarkFactoryBuild\src\GOOGLE-DAGI` on your largest fixed non-system drive.
2. Build output and temp files go to `<drive>:\DarkFactoryBuild\google-dagi`.
3. The Visual Studio C++ Build Tools are installed with winget if they are missing. This shows a UAC prompt, downloads 3–6 GB and takes 10–30 minutes.
4. rustup is reused if you have it, or installed on the build drive (SHA-256 checked). The compiler version pinned in `rust-toolchain.toml` is installed.
5. `dagi-cockpit` is built. The first build takes 10–20 minutes and later runs skip it when the sources are unchanged. Compiler output streams live.
6. Your Chrome version is checked (144 or newer is needed), the fallback extension is deployed with a stable per-machine ID and its native messaging host registered under `HKCU`, and the cockpit starts.

Then, once only, in your everyday Chrome (signed in to Google): open
`chrome://inspect/#remote-debugging`, turn on **Allow remote debugging for this browser
instance**, and click **Allow** when Chrome asks about the connection. From then on the cockpit
opens its own window of AI Mode tabs, provisions notebooks and primes the tabs by itself; its
status line shows the phase (`offline`, `calibrating`, `provisioning`, `priming`, `ready`) and,
while offline, which one-time step is missing. Ctrl+P re-primes everything by hand. To attach to
another Chrome profile folder, run the installer with `-ChromeUserDataDir <path>`.

Fallback, only if attaching does not work on your PC: `chrome://extensions` → **Developer mode**
→ **Load unpacked** → the folder the installer prints. The extension waits while Chrome can be
attached, so the two never drive Chrome at the same time.

If anything fails, the error (with the first and last lines of the compiler log) is copied to
your clipboard and saved to `.factory/last_bootstrap_error.txt`. Paste it back to the agent.

## Repository layout

```
crates/dagi-core/    deterministic core (framing, packs, notebooks, selectors, lessons, lifecycle, CDP attach, hub auth)
cockpit/             GPUI desktop app: DAG, scheduler, SQLite journal, CDP attach bridge, IPC hub
extension/           content.js + cdp_shim.js (page side of the attach bridge); fallback MV3 background.js
bootstrap/           Windows installer
tests/js/            contract test (Rust frames → background.js), shim test and Playwright fixtures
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
