# The supervised factory: the 2029 endgame

`ENDGAME.md` gets the factory to run with one human act (a Google sign-in). This document is the
step after that: a closed loop in which free AI Mode tabs do most of the building, and a frontier
agent (Claude, ChatGPT/Codex, or any other MCP client) is an **optional supervisor** that sees what
tabs cannot. Without a supervisor the factory still runs, only slower and with fewer catches.

## 1. Roles

| Layer | Who | Owns | Never does |
|---|---|---|---|
| **Factory floor** | AI Mode tabs (browser adapter) | One-shot generation: Canvas for whole stacks, notebooks as long-term project memory, attachments for one task's specs, logs and screenshots | Decide what is accepted |
| **Truth** | The cockpit | DAG, SQLite journal, gates (schema, tree-sitter, compiler, holdouts, reviewer), lessons, telemetry, intake | Generate code itself |
| **Supervisor** (optional) | Any MCP client: Claude Code, Codex CLI, ChatGPT with MCP connectors, an OpenAI Agents SDK script | Runs and observes the built product, files findings, writes sealed tests, tunes prompts, ranks work | Write product files directly or bypass a gate |
| **Local tier** (optional) | An OpenAI-compatible local server (Ollama, llama.cpp, vLLM) through the E5 adapter | Cheap triage, log summarising, first-pass review | Replace the gates |

The rule that holds it together: **every path into the repository goes through the same gates.**
A supervisor that finds a bug files a finding. The finding becomes a node. A tab fixes it. The
gates and a sealed test decide whether the fix is real.

## 2. The closed loop

```mermaid
flowchart LR
  Intake["Intake: ROADMAP, agent-ready issues, findings"] --> DAG
  DAG --> Tabs["AI Mode tabs: Canvas, notebooks, attachments"]
  Tabs --> Gates{"Gates + holdouts + sealed tests"}
  Gates -- reject --> Heal["Heal pack: errors, screenshots, logs"] --> Tabs
  Gates -- accept --> Build["Built product"]
  Build --> Sup["Supervisor via MCP: Playwright, logs, perf, visual diff"]
  Sup -- file_finding --> Intake
  Sup -- sealed test --> Gates
  Build --> Tel["TELEMETRY + LESSONS"] --> Tabs
```

## 3. What only a supervisor can see

Tabs see text in and text out. They never run the product. A supervisor closes that gap:

1. **UI behaviour.** Drives the built app through Playwright MCP, records failing flows, attaches
   screenshots and the accessibility snapshot to the finding, so the next Canvas prompt sees what
   the user would see.
2. **Runtime evidence.** Crashes, panics, console errors, unhandled rejections and slow spans from
   tracing/OpenTelemetry output, condensed into a heal pack instead of a wall of logs.
3. **Performance and visual regressions.** Lighthouse budgets for web output; pixel diffs against
   the last accepted screenshot (pixelmatch or image-compare).
4. **Sealed tests.** Tests the supervisor writes from the spec that are never placed in a pack or a
   notebook, so a tab cannot overfit to them. This is the defence against "Canvas looked right".
5. **Prompt and notebook tuning.** Reads `TELEMETRY.jsonl` and proposes instruction versions for the
   M18 A/B loop: which phrasing passes the gates on the first try.
6. **Page drift.** Notices AI Mode layout changes in recon dumps before selectors fail and feeds
   E4 self-heal.
7. **Spend routing.** Ranks work, so frontier tokens go only to nodes that tabs and the local tier
   keep failing.
8. **Security and dependency review.** Runs `cargo deny`, `npm audit` and reads advisories; files
   findings rather than editing manifests.

## 4. The supervisor contract (MCP)

The cockpit exposes one MCP server (stdio, built with `rmcp`, the official Rust SDK). The tool set
is deliberately small and one-directional:

| Tool | Kind | What it does |
|---|---|---|
| `dag_status`, `node_get`, `journal_tail`, `lessons_get`, `telemetry_query` | read | Inspect the run |
| `artifact_path` | read | Where the last accepted build lives, so Playwright MCP can open it |
| `file_finding {kind, title, evidence[], repro, severity}` | write | Queue a finding for E6 intake; evidence files go through the attachment store |
| `add_sealed_test {path, body}` | write | Store a test under `.factory/sealed/`, which packs and notebook sync exclude |
| `propose_instruction {role, text}` | write | Candidate instruction version for M18 |

There is no tool that writes a product file, changes a gate, or edits `SELECTORS.json` directly.
Supervisors bring their own tools for the product side (Playwright MCP, a shell in their own
sandbox). Reference configs are shipped for Claude Code (`.mcp.json`) and Codex
(`~/.codex/config.toml`), not custom agent code.

## 5. Milestones

| ID | Deliverable | Reuses | Needs |
|---|---|---|---|
| E6 | Work intake from ROADMAP and issues (already planned) | `octocrab` or `gh api` | nothing |
| E7 | Canvas adapter: a `stack` node kind that opens Canvas, captures the generated files from the Canvas panel and splits them for the gates | existing capture path, selector registry, tree-sitter gates | M15 (INFRA-001) |
| E8 | Cockpit MCP server with the contract above (done: [MCP.md](MCP.md)) | `rmcp` 3.16 (Apache-2.0) | nothing, verifiable here |
| E9 | Supervisor loop: reference configs, findings to intake, sealed tests excluded from packs | `@playwright/mcp`, Claude Code, Codex CLI, `@openai/agents` | E6, E8 |
| E10 | Runtime observability fed into heal packs and telemetry | `tracing-opentelemetry`, `opentelemetry`, `lighthouse`, `pixelmatch` / `image-compare`, `xcap` (M17) | M17 |
| E11 | Cost router: tab first, local tier second, frontier API only after repeated failures, quota-aware | E5 adapter, TELEMETRY, M18 | E5, M18 |

Order: E8 and E6 now (no Google session needed), M15 as soon as the Windows PC is available, then
E7, E9, E10, E11.

## 6. Pre-mortem: December 2029, the factory is dead. Why?

| # | Cause | Early warning | Guard (milestone) |
|---|---|---|---|
| F1 | Google changed the page or the terms; selectors broke weekly or accounts were flagged | Rising `SELECTOR_MISS` rate; HumanGate hits | E4 self-heal, human pacing (`ENDGAME.md` section 6), E5/E11 fallback to API and local tiers. Any change to pacing or scope is `needs-human` |
| F2 | Canvas output was trusted too early and hid subtle bugs | Supervisor findings on code that passed every gate | Sealed tests (E9), holdouts stay non-negotiable, mutation gate |
| F3 | Lock-in to one supervisor vendor | Configs or prompts mention one vendor's tool names | Only the MCP contract (E8) and the OpenAI-compatible/Anthropic port (E5); two reference supervisors kept working |
| F4 | Free quotas tightened or Canvas moved behind a paywall | Quota walls in telemetry | E11 router, local tier, browser adapter stays optional |
| F5 | Nobody could tell why it worked, so model swaps broke it | First-try pass rate drops after a model change with no explanation | TELEMETRY and LESSONS survive swaps; M18 A/B records which instruction version was live |
| F6 | The supervisor became the bottleneck or the bill | Supervisor tokens per accepted node rising | Supervisor is read-mostly and event-driven, E11 caps spend per node |
| F7 | A finding loop amplified itself (supervisor files, tab "fixes", supervisor files again) | Same finding title reopened more than twice | Findings deduplicate by title like `file-issue.sh`; escalate after two failed heals (`AGENTS.md` section 6) |
| F8 | A supervisor with a shell got prompt-injected by page or model output | Unexpected tool calls in the supervisor log | MCP tools cannot write product files; supervisor shells run in their own sandbox; loopback only |
| F9 | Canvas changed its output shape (single file to project, or lost code view) | E7 capture failures | E7 falls back to a plain AI Mode thread with the inline prompt (Principle 3, never worse than v13) |

Facts and versions behind this plan are in `.factory/REUSE_LEDGER.json` under `planned`;
unverified assumptions are A14 to A16 in `.factory/ASSUMPTIONS.md`.
