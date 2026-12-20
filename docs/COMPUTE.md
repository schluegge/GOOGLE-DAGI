# API compute adapter (E5)

The cockpit can run DAG nodes, and the architect, on an API endpoint instead of an AI Mode tab.
It is configuration only: add `.factory/COMPUTE.json` to the workspace and restart the cockpit.
Without the file the swarm is browser-only. An invalid file is reported in the log and ignored.

```json
{
  "schema_version": 1,
  "endpoints": {
    "claude": { "protocol": "anthropic", "model": "claude-opus-5-5", "api_key_env": "ANTHROPIC_API_KEY" },
    "local":  { "protocol": "openai", "base_url": "http://127.0.0.1:11434/v1", "model": "qwen3-coder", "min_interval_ms": 1000 }
  },
  "workers": [
    { "id": "api-reviewer-1", "role": "reviewer-1", "endpoint": "claude" },
    { "id": "api-worker-1", "role": "canvas-worker-9", "endpoint": "local" }
  ],
  "architect": "claude"
}
```

| Field | Meaning | Default |
|---|---|---|
| `protocol` | `anthropic` (Messages API through the official SDK) or `openai` (Chat Completions) | required |
| `base_url` | Required for `openai`, including the version path. `https`, or `http` to a loopback host only | SDK default for `anthropic` |
| `model` | Model id sent as is | required |
| `api_key_env` | Name of the variable holding the key. Empty: `anthropic` uses the SDK's own chain (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ant auth login`); `openai` sends no key | empty |
| `max_tokens` | Output cap, 1 to 128000 | 16000 |
| `max_tokens_field` | `max_tokens` or `max_completion_tokens` (OpenAI reasoning models) | `max_tokens` |
| `timeout_ms` | Per attempt, 1000 to 3600000 | 600000 |
| `max_retries` | In-call retries for 408/409/429/5xx and timeouts, 0 to 10 | 2 |
| `min_interval_ms` | Minimum gap between two request starts on this endpoint | 0 |

Worker ids start with `api-`. `role` decides which node kinds a worker takes and which notebook
instructions it gets (`canvas-worker-N` takes every kind; `reviewer-N`, `researcher-N` and
`visual-qa-N` take their own). `architect` moves the architect to an endpoint.

## What happens per dispatch

- System prompt: `.factory/notebooks/<role>/INSTRUCTIONS.md` plus that notebook's sources, in name
  order (byte-stable, so Anthropic prompt caching applies; the block carries `cache_control`).
- User turn: the compact prompt followed by each pack (`CONTEXT_*.md`, `HEAL_*.md`, `REPO_MAP.md`)
  inline. A heal continues the worker's conversation, like the same-thread heal in a tab.
- The reply goes through `RESPONSE_CAPTURED`: tree-sitter, the compiler gate, the journal, heals and
  lessons, exactly as for a tab. Each call is logged as `API_CALL` in `TELEMETRY.jsonl` (tokens,
  latency, status; never the key).
- 429, 5xx, 529, timeouts: the same dispatch is queued again after a cool-down (5 s doubling to
  5 min, or `Retry-After`). 400/413/422 or a refusal: that node fails. 401/403/404 or an unset key
  variable: the worker is disabled and its node goes back to pending.
- API workers ignore browser human gates and are never primed, probed or provisioned.
