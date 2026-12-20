# Cockpit MCP server (E8)

The cockpit exposes one MCP server over stdio so that any MCP client (Claude Code, Codex CLI,
ChatGPT with local connectors, an `@openai/agents` or `@modelcontextprotocol/sdk` script) can act
as the optional supervisor described in [SUPERVISED_FACTORY.md](SUPERVISED_FACTORY.md). It is
built on [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) 3.16, the official Rust SDK,
and lives in `crates/dagi-mcp`.

## Running it

```text
dagi-cockpit --mcp <workspace> [--evidence-dir <dir>]...
dagi-mcp <workspace> [--evidence-dir <dir>]...
```

Both run the same server. `--mcp` is the installed path; it branches before the cockpit opens a
window, issues a hub token or opens the journal for writing, so it is safe to run next to a live
cockpit. The client launches the process and owns its stdin and stdout.

Evidence files for `file_finding` are read only from the workspace and from directories named with
`--evidence-dir` or in `DAGI_MCP_EVIDENCE_DIRS` (a platform path list). Point it at your browser
tool's output folder, for example Playwright MCP's `--output-dir`.

Claude Code (`.mcp.json` in the project, or `claude mcp add`):

```json
{
  "mcpServers": {
    "dagi": {
      "command": "dagi-cockpit",
      "args": ["--mcp", "E:/DarkFactoryBuild/my-project", "--evidence-dir", "E:/DarkFactoryBuild/pw-out"]
    }
  }
}
```

Codex CLI (`~/.codex/config.toml`):

```toml
[mcp_servers.dagi]
command = "dagi-cockpit"
args = ["--mcp", "E:/DarkFactoryBuild/my-project", "--evidence-dir", "E:/DarkFactoryBuild/pw-out"]
```

The full supervisor wiring (Playwright MCP next to this server, findings flowing into intake) is
E9.

## Tools

| Tool | Kind | Reads or writes |
|---|---|---|
| `dag_status {run_id?}` | read | `dag_runs`, `dag_nodes`: intent, status, per-node state, counts, `all_completed` |
| `node_get {node_id, run_id?, max_content_bytes?}` | read | One node in full; `last_good_content` cut at a UTF-8 boundary (default 64 KiB) |
| `journal_tail {limit?, run_id?, node_id?}` | read | Newest `journal_events`, oldest first (default 50, max 500) |
| `lessons_get {error?}` | read | `.factory/LESSONS.json`, all or only the entry for an error's class |
| `telemetry_query {level?, contains?, limit?}` | read | Newest matching lines of `.factory/TELEMETRY.jsonl` |
| `artifact_path` | read | Workspace path and the absolute target path of every Completed node of the latest run |
| `file_finding {kind, title, evidence[], repro, severity}` | write | Appends to `.factory/FINDINGS.jsonl` (E6 intake shape); evidence goes to `.factory/attachments/` |
| `add_sealed_test {path, body}` | write | `.factory/sealed/<path>`; plain relative paths only, resolved with `anchored_canonicalize` |
| `propose_instruction {role, text}` | write | Appends a candidate to `.factory/INSTRUCTION_PROPOSALS.jsonl`; identical proposals stored once |

Read tools carry `readOnlyHint`. The journal is opened read-only and never created. Tool failures
come back as `isError` results with a one-line reason, not protocol errors.

### Findings

Each call appends one line:

```json
{"id":"…","ts":"…","source":"mcp","kind":"ui","title":"Login button does nothing",
 "evidence":[".factory/attachments/<sha256>.png"],"repro":"…","severity":"high"}
```

`severity` is `critical`, `high`, `medium` or `low`. Repeated titles are appended as well, so
intake can count reopenings (pre-mortem F7); the reply's `previous_reports` says how many earlier
lines share the normalised (case- and whitespace-folded) title. An evidence item is either
`{"path": "<absolute path>"}` or `{"name": "console.log", "text": "…"}`, at most 10 per finding
and 8 MiB each (the attachment store cap).

## What it cannot do

There is no tool that writes a product file, changes a gate, edits `SELECTORS.json`, dispatches a
prompt or reaches the network. A prompt-injected supervisor can at worst add findings, sealed
tests and proposals, all of which go through the gates and human-visible files (pre-mortem F8).
Evidence paths are canonicalised before the allow-list check, so `..` and links cannot pull in a
file from elsewhere on the machine.
