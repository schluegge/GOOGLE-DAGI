# Architecture

## One sentence

The cockpit is the control plane and the AI Mode tabs are stateless compute: notebooks hold
long-term memory, attachments carry the exact context for each task, and Rust is the only
judge of truth (schema, AST, compiler, holdouts, reviewer).

## Components

```mermaid
flowchart LR
  subgraph Host["Windows host (user volume)"]
    C["dagi-cockpit (GPUI)\nDAG · scheduler · journal\ncdp_bridge"]
    P["dagi-cockpit --native-host\nstdio ⇄ TCP proxy (fallback)"]
    F[".factory/\nSELECTORS · NOTEBOOKS · LESSONS\nattachments · DOM_RECON · journal"]
    C <-.->|"127.0.0.1 + HUB_AUTH token"| P
    C --- F
  end
  subgraph Chrome["Your signed-in Chrome"]
    B["background.js (fallback)\nframe reassembly · routing"]
    T1["content.js: architect"]
    T2["content.js: worker-n"]
    T3["content.js: reviewer"]
    B -.-> T1 & T2 & T3
  end
  C <-->|"CDP over ws://127.0.0.1 (E3)\nisolated world 'dagi', polled outbox"| T1 & T2 & T3
  P <-.->|native messaging| B
```

The primary bridge (E3) is the cockpit attached to your own Chrome over the DevTools protocol,
after the one-time switch at `chrome://inspect/#remote-debugging`. It opens and drives only its
own tabs. The extension path (dotted) stays as a fallback until the attach path is proven on the
PC (E3b removes it). Only one bridge owns the outbound queues at a time.

## The core is hexagonal

`crates/dagi-core` holds every rule that can be decided without a UI or a browser:

| Module | Responsibility |
|---|---|
| `wire` | Splits files into frames under 1 MB and reassembles them, with SHA-256 verification. |
| `store` | Content-addressed attachment store under `.factory/attachments/`; MIME and accept-list matching; 8 MiB per-file cap. |
| `packs` | Deterministic context, heal and repo-map packs, plus the one-line "compact" prompts that point at them. |
| `roles` | `NodeKind` (code, test, research, review, visual), which tab roles may take which kind, and reviewer verdict parsing. |
| `notebooks` | Per-role instructions and sources, the `NOTEBOOKS.json` manifest, and drift detection by hash. |
| `selectors` | The versioned DOM selector registry and its defaults. |
| `lessons` | Error-class normalisation, deduplicated lessons and their Markdown rendering. |
| `recon` | Turns a DOM dump into capabilities (file input, accept list, notebook picker, new-thread control, Canvas). |
| `hub_auth` | Session token for the loopback IPC hub. |
| `telemetry` | Appends events to `TELEMETRY.jsonl`. |

The cockpit (`cockpit/src/main.rs`) is the adapter. It owns the GPUI window, the petgraph DAG,
the SQLite WAL journal (crash recovery re-runs interrupted nodes), tree-sitter parsing, the
compiler gate, the shadow-git checkpoints and the IPC hub.

## One node's life

1. **Plan.** The architect tab receives `REPO_MAP.md` as an attachment and returns a DAG as JSON,
   validated against the schemars-generated schema.
2. **Schedule.** Each ready node goes to an idle tab whose role accepts the node's kind.
3. **Dispatch.** The cockpit writes `CONTEXT_<node>.md` (full dependency files, signatures,
   spec, relevant holdouts), streams it as `ATTACH_*` frames and sends a one-line compact
   prompt. A new node starts in a fresh thread inside the role's notebook.
4. **Gate.** The captured code must parse (tree-sitter) and compile. On failure the cockpit
   builds `HEAL_<node>.md` (full log, current file, diff, known lessons for this error class)
   and retries in the same thread, up to the attempt limit.
5. **Review.** A reviewer tab gets the diff, the test output and the holdouts, and answers
   `APPROVE` or `REJECT <reasons>`. A rejection sends the node back to healing.
6. **Learn.** A node that needed healing records a lesson keyed by its normalised error class.
   `LESSONS.md` and `REUSE_LEDGER.json` become notebook sources, so the next run starts out
   knowing the fix.

## Degradation ladder

Each rung falls back to the one below, never to a failure:

1. Notebook, fresh thread and attachments, with a compact prompt.
2. No notebook picker: a plain fresh thread with attachments.
3. No upload surface, or an upload failed: the full inline prompt (v13 behaviour).
4. No in-page "new chat" control: reload the tab and re-prime it.

## Repository as a machine

The repository runs its own maintenance loop. Section C of [PRE_MORTEM.md](PRE_MORTEM.md) lists
the guards on it.

```mermaid
flowchart LR
  N["nightly.yml\nmutation · toolchain · deps"] -->|file-issue.sh| I["issue\nagent-ready"]
  H["human or template"] --> I
  I --> A["agent.yml\nclaude/ branch"]
  A --> PR["pull request"]
  PR --> G{"ci-gate\n+ spec-guard"}
  G -->|green, impl only| M["automerge.yml\nsquash"]
  G -->|spec-change or needs-human| X["human review"]
  M --> N
```
