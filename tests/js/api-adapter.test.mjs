// E5 end to end: runs the Rust `api_dispatch` example (the cockpit's request building, transport
// and outcome policy) against recorded-response mock servers for both wire protocols, with no
// key and no network. Asserts what reaches the wire and what the scheduler is told to do.
//
// Binary: argv[2] or DF_API_DISPATCH (built with
//   cargo build --locked -p dagi-api --example api_dispatch);
// without either, the test builds and runs it through cargo.
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { execFile } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const [, , binArg = process.env.DF_API_DISPATCH] = process.argv;
const repoRoot = fileURLToPath(new URL("../../", import.meta.url));
const FENCE = "\x60\x60\x60";

// Recorded responses, keyed by scenario; each server answers its list in order.
const anthropicReply = (content, stop = "end_turn") => ({
  id: "msg_rec", type: "message", role: "assistant", model: "claude-opus-5-5",
  content, stop_reason: stop, stop_sequence: null,
  usage: { input_tokens: 120, output_tokens: 30 }
});
const openaiReply = (text, finish = "stop") => ({
  id: "chatcmpl-rec", object: "chat.completion",
  choices: [{ index: 0, message: { role: "assistant", content: text }, finish_reason: finish }],
  usage: { prompt_tokens: 80, completion_tokens: 20 }
});

function mockServer(replies) {
  const seen = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (c) => { body += c; });
    req.on("end", () => {
      seen.push({ method: req.method, url: req.url, headers: req.headers, body: body ? JSON.parse(body) : null });
      const [status, payload, headers = {}] = replies.shift() ?? [500, { error: { message: "no recorded reply" } }];
      res.writeHead(status, { "content-type": "application/json", ...headers });
      res.end(JSON.stringify(payload));
    });
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      resolve({ base: `http://127.0.0.1:${server.address().port}`, seen, close: () => server.close() });
    });
  });
}

function workspace() {
  const ws = mkdtempSync(join(tmpdir(), "dagi-api-e2e-"));
  const src = join(ws, ".factory", "notebooks", "worker", "sources");
  mkdirSync(src, { recursive: true });
  writeFileSync(join(ws, ".factory", "notebooks", "worker", "INSTRUCTIONS.md"), "ROLE: WORKER.\nReply with one fenced block.\n");
  writeFileSync(join(src, "LESSONS.md"), "# Lessons\n- close every parenthesis\n");
  return ws;
}

function runDispatch(job) {
  const dir = mkdtempSync(join(tmpdir(), "dagi-api-job-"));
  const jobPath = join(dir, "job.json");
  writeFileSync(jobPath, JSON.stringify(job));
  const [cmd, args] = binArg
    ? [binArg, [jobPath]]
    : ["cargo", ["run", "-q", "--locked", "-p", "dagi-api", "--example", "api_dispatch", "--", jobPath]];
  return new Promise((resolve, reject) => {
    execFile(cmd, args, { cwd: repoRoot, env: { ...process.env, DAGI_E2E_KEY: "sk-e2e-test" }, maxBuffer: 16 << 20 },
      (err, stdout, stderr) => (err ? reject(new Error(`${err.message}\n${stderr}`)) : resolve(JSON.parse(stdout))));
  });
}

const pack = `# CONTEXT util\nTarget: app/util.py\n${FENCE}gherkin\nThen double(2) is 4\n${FENCE}\n`;
const nodeDispatch = { fresh: true, compact: "Write app/util.py from CONTEXT_util.md.", inline: "FULL INLINE PROMPT", files: [["CONTEXT_util.md", pack]] };
const healDispatch = { fresh: false, compact: "Repair app/util.py with HEAL_util_1.md.", inline: "FULL HEAL PROMPT", files: [["HEAL_util_1.md", "SyntaxError line 1"]] };

test("anthropic: a node and its heal go through the SDK with notebook system prompt and inlined packs", async () => {
  const broken = `${FENCE}python\ndef double(x:\n${FENCE}`;
  const fixed = `${FENCE}python\ndef double(x):\n    return 2 * x\n${FENCE}`;
  const srv = await mockServer([
    [200, anthropicReply([{ type: "text", text: broken }])],
    [200, anthropicReply([{ type: "text", text: fixed }])]
  ]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "anthropic", base_url: srv.base, model: "claude-opus-5-5", api_key_env: "DAGI_E2E_KEY", max_tokens: 4096, max_retries: 0 },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch, healDispatch]
    });
    assert.equal(out.length, 2);
    assert.deepEqual(out.map((r) => r.outcome.kind), ["deliver", "deliver"]);
    assert.equal(out[1].outcome.text, fixed);
    assert.deepEqual([out[0].completion.input_tokens, out[0].completion.output_tokens], [120, 30]);

    const [first, heal] = srv.seen;
    assert.equal(first.method, "POST");
    assert.equal(first.url, "/v1/messages");
    assert.equal(first.headers.authorization, "Bearer sk-e2e-test");
    assert.ok(first.headers["anthropic-version"], "SDK sets the API version");
    assert.match(first.headers["anthropic-beta"] ?? "", /server-side-fallback-2026-07-01/);
    assert.equal(first.body.fallbacks, "default");
    assert.equal(first.body.model, "claude-opus-5-5");
    assert.equal(first.body.max_tokens, 4096);
    const system = first.body.system[0];
    assert.deepEqual(system.cache_control, { type: "ephemeral" });
    assert.match(system.text, /^ROLE: WORKER\./);
    assert.match(system.text, /## Source `LESSONS\.md`[\s\S]*close every parenthesis/);
    assert.equal(first.body.messages.length, 1);
    const user = first.body.messages[0].content;
    const userText = typeof user === "string" ? user : user.map((b) => b.text).join("");
    assert.match(userText, /^Write app\/util\.py from CONTEXT_util\.md\./);
    assert.match(userText, /## Attachment `CONTEXT_util\.md`\n````\n# CONTEXT util[\s\S]*Then double\(2\) is 4/);
    assert.doesNotMatch(userText, /FULL INLINE PROMPT/);

    assert.deepEqual(heal.body.messages.map((m) => m.role), ["user", "assistant", "user"]);
    const healTurn = heal.body.messages[2].content;
    assert.match(typeof healTurn === "string" ? healTurn : healTurn.map((b) => b.text).join(""), /HEAL_util_1\.md[\s\S]*SyntaxError line 1/);
  } finally {
    srv.close();
  }
});

test("anthropic: refusal fails the node; text after a fallback block is the answer", async () => {
  const srv = await mockServer([
    [200, anthropicReply([], "refusal")],
    [200, anthropicReply([
      { type: "text", text: "partial" },
      { type: "fallback", from: { model: "claude-opus-5-5" }, to: { model: "claude-opus-4-8" }, trigger: { type: "refusal" } },
      { type: "text", text: "fallback answer" }
    ])]
  ]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "anthropic", base_url: srv.base, model: "claude-opus-5-5", api_key_env: "DAGI_E2E_KEY", max_retries: 0 },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch, nodeDispatch]
    });
    assert.equal(out[0].outcome.kind, "fail_node");
    assert.match(out[0].outcome.reason, /refused/);
    assert.equal(out[1].outcome.kind, "deliver");
    assert.equal(out[1].outcome.text, "fallback answer");
  } finally {
    srv.close();
  }
});

test("anthropic: 401 disables the worker after a single request", async () => {
  const srv = await mockServer([
    [401, { type: "error", error: { type: "authentication_error", message: "invalid x-api-key" } }]
  ]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "anthropic", base_url: srv.base, model: "claude-opus-5-5", api_key_env: "DAGI_E2E_KEY", max_retries: 2 },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch]
    });
    assert.equal(out[0].outcome.kind, "disable_worker");
    assert.equal(out[0].error.status, 401);
    assert.equal(srv.seen.length, 1, "a fatal status is never retried");
  } finally {
    srv.close();
  }
});

test("openai-compatible: retries 429 honouring Retry-After, bearer key, max_completion_tokens", async () => {
  const srv = await mockServer([
    [429, { error: { message: "rate limited" } }, { "retry-after": "0" }],
    [200, openaiReply(`${FENCE}python\nprint(1)\n${FENCE}`)]
  ]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "openai", base_url: `${srv.base}/v1`, model: "qwen3-coder", api_key_env: "DAGI_E2E_KEY", max_tokens: 2048, max_tokens_field: "max_completion_tokens", max_retries: 1 },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch]
    });
    assert.equal(out[0].outcome.kind, "deliver");
    assert.equal(srv.seen.length, 2);
    const req = srv.seen[1];
    assert.equal(req.url, "/v1/chat/completions");
    assert.equal(req.headers.authorization, "Bearer sk-e2e-test");
    assert.equal(req.body.model, "qwen3-coder");
    assert.equal(req.body.max_completion_tokens, 2048);
    assert.equal(req.body.max_tokens, undefined);
    assert.equal(req.body.stream, false);
    assert.deepEqual(req.body.messages.map((m) => m.role), ["system", "user"]);
    assert.match(req.body.messages[0].content, /^ROLE: WORKER\./);
    assert.match(req.body.messages[1].content, /## Attachment `CONTEXT_util\.md`/);
  } finally {
    srv.close();
  }
});

test("openai-compatible: persistent 5xx requeues with a cool-down; 400 fails the node; no key means no header", async () => {
  const srv = await mockServer([
    [503, { error: { message: "overloaded" } }],
    [400, { error: { message: "context length exceeded" } }]
  ]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "openai", base_url: `${srv.base}/v1`, model: "m", max_retries: 0 },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch, nodeDispatch]
    });
    assert.deepEqual(out[0].outcome, { kind: "requeue", cooldownMs: 5000 });
    assert.equal(out[1].outcome.kind, "fail_node");
    assert.match(out[1].outcome.reason, /context length exceeded/);
    assert.equal(srv.seen[0].headers.authorization, undefined);
    assert.equal(srv.seen[0].body.max_tokens, 16000, "default max_tokens");
  } finally {
    srv.close();
  }
});

test("a missing key variable disables the worker without sending anything", async () => {
  const srv = await mockServer([]);
  try {
    const out = await runDispatch({
      endpoint: { protocol: "openai", base_url: `${srv.base}/v1`, model: "m", api_key_env: "DAGI_E2E_UNSET_KEY" },
      workspace: workspace(), tab_role: "canvas-worker-1", dispatches: [nodeDispatch]
    });
    assert.equal(out[0].outcome.kind, "disable_worker");
    assert.match(out[0].outcome.reason, /DAGI_E2E_UNSET_KEY/);
    assert.equal(srv.seen.length, 0);
  } finally {
    srv.close();
  }
});
