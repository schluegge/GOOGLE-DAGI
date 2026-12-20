# Automatic error reports (E12)

When the launcher or the cockpit fails on someone's PC, the failure files itself as a GitHub
issue. Nobody has to copy and paste a log. Everything runs for free: no paid API, no paid
service, and the only Actions workflow is deterministic and runs on the free runner of a public
repository.

```
launcher failure ─┐                        ┌─ new fingerprint → new issue (auto-report)
cockpit panic ────┼─► .factory/error_reports/ ─► redact ─► fingerprint ─┼─ repeat < 1 day → counted, held
                  │   (raw, stays on the PC)                            ├─ repeat ≥ 1 day → comment "seen again N times"
                  │                                                     └─ repeat after close → new issue (regression)
                  ▼
     report-triage.yml (free Actions): label, close duplicates, agent-ready or needs-triage
                  ▼
     cockpit "Pull next work" (E6 intake) builds the fix on free AI Mode tabs
```

## What a report contains

| Field | Example |
|---|---|
| Title | `[auto-report] launcher: error[E0425]: cannot find value `x`` |
| Fingerprint | 12 hex characters, also in a hidden `<!-- dagi-auto-report fingerprint=... -->` marker |
| Source and step | `launcher`, `build dagi-cockpit` |
| Commit, OS, versions | `5dc5c83…`, `Microsoft Windows 10.0.26100 X64`, `pwsh 7.5.4, google-dagi 14.0.0` |
| Error | the error message (at most 12 000 characters) |
| Log | the last 60 lines of the compiler log or `cockpit.log`, plus the stack |

The fingerprint is SHA-256 over the source, the step, the first line of the error and the first
compiler diagnostic, after lower-casing and replacing numbers, so the same failure on two PCs or
two days is one issue.

## What is removed before sending

Raw reports stay on the PC as written. `dagi_core::error_report::Redactor` runs when a report is
sent and removes:

- values of environment variables whose names contain `TOKEN`, `SECRET`, `KEY`, `PASSWORD`,
  `COOKIE` or a `PAT` part, and the cockpit's hub session token;
- tokens with known prefixes (`ghp_`, `github_pat_`, `sk-`, `AIza`, `xoxb-`, `glpat-`, `AKIA`,
  `hf_`, `npm_` and others) and long random-looking strings (hex longer than 40 characters, so
  commit ids stay);
- the value after `token`, `secret`, `password`, `api_key`, `authorization`, `cookie` or
  `bearer` followed by `:` or `=`;
- user info in URLs (`https://user:pass@host`);
- home folders (`C:\Users\<name>`, `/home/<name>`, `/Users/<name>` become `<home>`), and the
  account and machine names (`USERNAME`, `COMPUTERNAME`, ...) as whole words;
- e-mail addresses.

The triage workflow removes token-shaped strings again on GitHub, as a backstop.

## Sending

| Who sends | When |
|---|---|
| The launcher | Right after a failure, with `dagi-report` (built without GPUI, so it works when the cockpit does not compile) or the last good cockpit (`dagi-cockpit --report-errors <factory-dir>`) |
| The cockpit | At every start, in the background: a panic from the previous run, plus anything the launcher left in the workspace spool |

The token is the first of: the variable named in `REPORTING.json`, `GITHUB_TOKEN`, `GH_TOKEN`,
then `gh auth token` (a one-time `gh auth login`). Without one, nothing is sent: the report
stays queued and a prefilled "new issue" link is printed, which files it with one click in a
browser signed in to GitHub.

Limits per PC: at most 3 new issues a day, and at most one "seen again" comment per
fingerprint a day. Held repeats are counted and reported in the next comment. The spool keeps at
most 50 reports. A refused request leaves the spool and the ledger as they were.

Files under the workspace `.factory/` (the launcher uses `%LOCALAPPDATA%\GOOGLE-DAGI\.factory`
before the workspace exists):

| File | Purpose |
|---|---|
| `error_reports/*.json` | Raw reports waiting to be sent |
| `ERROR_REPORTS.json` | Ledger: fingerprint → issue, counts, last sent, today's issue budget |
| `REPORTING.json` | Optional: `{"enabled": false}` opts out; `repo`, `token_env`, `api_base` override the defaults |

Without `REPORTING.json`, reports go to the repository the cockpit was built from
(`CARGO_PKG_REPOSITORY`).

## The free fixer loop

1. **Triage** (`.github/workflows/report-triage.yml`, `tools/ci/triage-report.mjs`). On every
   new or edited issue with the marker it labels the issue `auto-report`, closes it as a
   duplicate of an older open issue with the same fingerprint, and adds `agent-ready` when a
   maintainer (owner, member, collaborator) filed it, or `needs-triage` when anyone else did.
   An outside report is untrusted text: it reaches the build swarm only after a maintainer reads
   it and adds `agent-ready` by hand.
2. **Fix.** The cockpit's E6 intake reads open `agent-ready` issues. To let the tabs fix
   GOOGLE-DAGI itself, open the cockpit with a GOOGLE-DAGI clone as the workspace, set
   `"repo": "schluegge/GOOGLE-DAGI"` in that workspace's `.factory/INTAKE.json`, and press
   **Pull next work**. One press builds one item; chaining runs automatically would change how
   often the tabs are driven, which stays a human decision (`AGENTS.md` section 6).
3. **Verify.** The fix lands as a PR and CI runs on it for free (public repository). If the
   failure happens again after the issue is closed, the reporter opens a new issue for it.

`agent.yml` (Claude Code in Actions) still needs a paid key and stays off. GitHub Models, the
free model service that could have run a fixer inside Actions, was retired on 2026-07-30.
