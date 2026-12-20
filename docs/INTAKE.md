# Work intake (E6)

The cockpit no longer needs a typed intent. **Pull next work** takes the top item of one ranked
queue and sends it to the architect exactly as if it had been typed. Typing an intent still works
and always wins.

## Sources and order

| Order | Source | Where it comes from |
|---|---|---|
| 1 | Supervisor findings, severity `critical` or `high` | `.factory/FINDINGS.jsonl` (E8 `file_finding`, or by hand) |
| 2 | Open GitHub issues labelled `agent-ready`, oldest first | `GET /repos/{owner}/{repo}/issues` |
| 3 | Roadmap milestones with status `planned` whose `depends_on` are all `done`, in file order | `.factory/ROADMAP.json` |
| 4 | Supervisor findings, severity `medium` or `low` | `.factory/FINDINGS.jsonl` |

Issues labelled `needs-human` or `spec-change` and pull requests are skipped. Items whose titles
match after lower-casing and dropping punctuation are one item; the higher one in the table stays
(pre-mortem F7). A source that cannot be read (no network, bad token, malformed line) is logged
and skipped; the others still feed the queue.

A finding is one JSON object per line:

```json
{"kind": "bug", "title": "Save button does nothing", "evidence": [".factory/attachments/<sha>.png"], "repro": "click Save", "severity": "high"}
```

## Configuration and ledger: `.factory/INTAKE.json`

```json
{
  "repo": "owner/name",
  "token_env": "GITHUB_TOKEN",
  "api_base": "https://api.github.com",
  "roadmap": true,
  "findings": true,
  "items": {}
}
```

Every field is optional; without the file, intake reads the roadmap and findings only. The token
never lives in the file, only the name of the variable that holds it (a fine-grained token with
read access to Issues is enough). `api_base` takes `https`, or `http` for a loopback test server.

`items` is the ledger the cockpit writes:

| State | Meaning |
|---|---|
| `claimed` | Being built now. Only one item at a time. |
| `done` | Every node of its run was verified. Never picked again. |
| `open` | Its run failed once; it is back in the queue. |
| `escalated` | Its run failed twice (`AGENTS.md` section 6). Never picked again until a human edits the entry. |

A typed intent releases a claimed item without counting a failure, and so does a restart that
did not recover the item's run from the journal.

## Limits

- One item per press. Chaining runs automatically would change how often the tabs are driven,
  which is a Terms-of-Service posture decision (`AGENTS.md` section 6), so it is left to a human.
- Intake reads issues; it does not comment on them, label them or close them.
