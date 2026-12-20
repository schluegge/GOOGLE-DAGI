# Security policy

## Reporting

Please report vulnerabilities privately through GitHub's "Report a vulnerability" button
(Security → Advisories). Do not open a public issue. Expect an acknowledgement within seven days.

## Threat model in brief

GOOGLE-DAGI runs on the user's own machine and acts with the user's own Google session. These
are the boundaries it defends:

| Boundary | Defence |
|---|---|
| Other processes and web pages talking to the cockpit | The IPC hub binds `127.0.0.1` only and requires a per-session token (`.factory/hub.token`) as the first line of every connection. A browser's cross-origin POST cannot get past it. |
| Model output writing outside the workspace | Every file write goes through anchored canonicalisation, so `..`, symlinks and junctions cannot escape. |
| Other extensions or sites talking to the native host | Chrome's `allowed_origins` names only this extension's ID, which comes from a per-machine key. No key is committed. |
| The extension reaching beyond its purpose | Host permissions are `google.com` only, enforced in CI. |
| Supply chain | Locked dependencies, cargo-deny (advisories, licences, crates.io only), Actions pinned to SHAs, Dependabot. |
| The AI agent loop | Agents work on `claude/` branches through PRs gated by `ci-gate` and spec-guard. Spec changes are never auto-merged. Workflow tokens are read-only by default. |

## Out of scope

- A compromised user account or machine: anything running as the user can read
  `.factory/hub.token`, just as it can read the browser profile.
- Google's handling of prompts and attachments sent to AI Mode. Do not attach secrets: the
  context packs contain the workspace files they name.
