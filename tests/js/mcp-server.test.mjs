// E8 end to end: the official MCP TypeScript SDK client launches the cockpit MCP server over
// stdio, exactly as Claude Code, Codex CLI or an @openai/agents script would, and checks the
// supervisor contract in docs/SUPERVISED_FACTORY.md section 4 against a seeded workspace.
//
// Binary: argv[2] or DF_MCP_BIN (built with `cargo build --locked -p dagi-mcp`);
// without either, the test runs it through cargo.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, realpathSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

const [, , binArg = process.env.DF_MCP_BIN] = process.argv;
const repoRoot = fileURLToPath(new URL("../../", import.meta.url));

const CONTRACT = [
  "add_sealed_test", "artifact_path", "dag_status", "file_finding", "journal_tail",
  "lessons_get", "node_get", "propose_instruction", "telemetry_query"
];
const READ_TOOLS = ["artifact_path", "dag_status", "journal_tail", "lessons_get", "node_get", "telemetry_query"];

// A workspace as the cockpit leaves it: journal with one finished and one active run, telemetry,
// lessons and one accepted file on disk.
function seedWorkspace() {
  const ws = realpathSync(mkdtempSync(join(tmpdir(), "dagi-mcp-e2e-")));
  mkdirSync(join(ws, ".factory"), { recursive: true });
  const db = new DatabaseSync(join(ws, ".factory", "DAG_JOURNAL.sqlite"));
  db.exec(`
    CREATE TABLE dag_runs (run_id TEXT PRIMARY KEY, intent TEXT NOT NULL, created_at TEXT NOT NULL, status TEXT NOT NULL);
    CREATE TABLE dag_nodes (run_id TEXT NOT NULL, node_order INTEGER NOT NULL, node_id TEXT NOT NULL,
      depends_on_json TEXT NOT NULL, target_file TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL,
      retry_count INTEGER NOT NULL, last_good_content TEXT NOT NULL, extracted_signatures_json TEXT NOT NULL,
      injected_context_count INTEGER NOT NULL, last_error TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'code',
      PRIMARY KEY (run_id, node_id));
    CREATE TABLE journal_events (seq INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, ts TEXT NOT NULL,
      node_id TEXT NOT NULL, event_type TEXT NOT NULL, detail TEXT NOT NULL);
    INSERT INTO dag_runs VALUES ('run-old', 'old', '2026-12-01T09:00:00+00:00', 'DONE');
    INSERT INTO dag_runs VALUES ('run-new', 'todo app', '2026-12-20T09:00:00+00:00', 'ACTIVE');
  `);
  const node = db.prepare("INSERT INTO dag_nodes VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, '[]', 0, ?, ?)");
  node.run("run-new", 0, "page", "[]", "web/index.html", "write the page", "Completed", 0, "<html>ok</html>", "", "code");
  node.run("run-new", 1, "logic", "[\"page\"]", "web/app.js", "write the logic", "Failed", 2, "", "SyntaxError: Unexpected token", "code");
  node.run("run-new", 2, "review", "[\"logic\"]", ".factory/reviews/logic.md", "review", "Pending", 0, "", "", "review");
  node.run("run-old", 0, "old", "[]", "old.txt", "old", "Completed", 0, "", "", "code");
  const ev = db.prepare("INSERT INTO journal_events (run_id, ts, node_id, event_type, detail) VALUES (?, ?, ?, ?, ?)");
  for (let i = 0; i < 6; i++) ev.run("run-new", `t${i}`, i % 2 ? "logic" : "page", "VERIFY", `event ${i}`);
  db.close();

  writeFileSync(join(ws, ".factory", "TELEMETRY.jsonl"), [
    { ts: "t0", level: "OK", event: "Swarm ready" },
    { ts: "t1", level: "ERR", event: "SELECTOR_MISS composer" },
    { ts: "t2", level: "WARN", event: "Quota wall" },
    { ts: "t3", level: "ERR", event: "Compiler gate failed for logic" }
  ].map((l) => JSON.stringify(l)).join("\n") + "\n");
  writeFileSync(join(ws, ".factory", "LESSONS.json"), JSON.stringify({
    lessons: {
      abc123def456: {
        class_hash: "abc123def456", error_class: "SyntaxError: Unexpected token", target_file: "web/app.js",
        heals: 1, fix_summary: "close the object literal", first_seen: "t0", occurrences: 2
      }
    }
  }));
  mkdirSync(join(ws, "web"));
  writeFileSync(join(ws, "web", "index.html"), "<html>ok</html>");
  writeFileSync(join(ws, "web", "screenshot.png"), Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
  return ws;
}

async function connect(ws, extraArgs = []) {
  const [command, args] = binArg
    ? [binArg, [ws, ...extraArgs]]
    : ["cargo", ["run", "-q", "--locked", "-p", "dagi-mcp", "--", ws, ...extraArgs]];
  const transport = new StdioClientTransport({ command, args, cwd: repoRoot, stderr: "pipe" });
  const client = new Client({ name: "dagi-e2e-supervisor", version: "1.0.0" });
  await client.connect(transport);
  return client;
}

async function call(client, name, args = {}) {
  const res = await client.callTool({ name, arguments: args });
  return { error: res.isError === true, text: res.content?.[0]?.text ?? "", data: res.structuredContent };
}

const jsonl = (path) => readFileSync(path, "utf8").trim().split("\n").map((l) => JSON.parse(l));

let ws;
let outside;
let client;

before(async () => {
  ws = seedWorkspace();
  outside = realpathSync(mkdtempSync(join(tmpdir(), "dagi-mcp-outside-")));
  writeFileSync(join(outside, "secret.txt"), "do not read");
  client = await connect(ws);
});

after(async () => {
  await client?.close();
});

test("handshake: the server names itself, offers tools and says what it is for", () => {
  assert.equal(client.getServerVersion()?.name, "dagi-cockpit");
  assert.ok(client.getServerCapabilities()?.tools, "tools capability");
  assert.match(client.getInstructions() ?? "", /file_finding/);
});

test("contract: exactly the nine supervisor tools, read tools marked read-only, typed inputs", async () => {
  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((t) => t.name).sort(), CONTRACT);
  for (const t of tools) {
    assert.equal(t.inputSchema.type, "object", `${t.name} input schema`);
    assert.equal(t.annotations?.readOnlyHint === true, READ_TOOLS.includes(t.name), `${t.name} readOnlyHint`);
  }
  const finding = tools.find((t) => t.name === "file_finding").inputSchema;
  assert.deepEqual([...finding.required].sort(), ["kind", "severity", "title"]);
  assert.ok(JSON.stringify(finding).includes("critical"), "severity is an enum");
  const sealed = tools.find((t) => t.name === "add_sealed_test").inputSchema;
  assert.deepEqual([...sealed.required].sort(), ["body", "path"]);
  const names = tools.map((t) => t.name).join(" ");
  assert.doesNotMatch(names, /write_file|edit|selector|gate|dispatch|exec|shell/i, "no tool reaches product files or gates");
});

test("dag_status: latest run with node states and counts; a named run on request", async () => {
  const { data, error } = await call(client, "dag_status");
  assert.equal(error, false);
  assert.equal(data.run.run_id, "run-new");
  assert.equal(data.run.intent, "todo app");
  assert.deepEqual(data.nodes.map((n) => [n.id, n.state]), [["page", "Completed"], ["logic", "Failed"], ["review", "Pending"]]);
  assert.deepEqual(data.counts, { Completed: 1, Failed: 1, Pending: 1 });
  assert.equal(data.all_completed, false);
  const old = await call(client, "dag_status", { run_id: "run-old" });
  assert.equal(old.data.all_completed, true);
  const missing = await call(client, "dag_status", { run_id: "nope" });
  assert.equal(missing.error, true);
});

test("node_get: one node in full, content capped, unknown node is a tool error", async () => {
  const { data } = await call(client, "node_get", { node_id: "logic" });
  assert.equal(data.state, "Failed");
  assert.equal(data.retry_count, 2);
  assert.equal(data.prompt, "write the logic");
  assert.match(data.last_error, /SyntaxError/);
  const capped = await call(client, "node_get", { node_id: "page", max_content_bytes: 6 });
  assert.equal(capped.data.last_good_content, "<html>");
  assert.equal(capped.data.content_truncated, true);
  const unknown = await call(client, "node_get", { node_id: "ghost" });
  assert.equal(unknown.error, true);
  assert.match(unknown.text, /ghost/);
});

test("journal_tail: newest events oldest first, filterable by node", async () => {
  const tail = await call(client, "journal_tail", { limit: 2 });
  assert.deepEqual(tail.data.events.map((e) => e.detail), ["event 4", "event 5"]);
  const logic = await call(client, "journal_tail", { node_id: "logic" });
  assert.deepEqual(logic.data.events.map((e) => e.detail), ["event 1", "event 3", "event 5"]);
});

test("telemetry_query and lessons_get read the factory's memory", async () => {
  const errs = await call(client, "telemetry_query", { level: "err" });
  assert.deepEqual(errs.data.lines.map((l) => l.ts), ["t1", "t3"]);
  const quota = await call(client, "telemetry_query", { contains: "QUOTA" });
  assert.equal(quota.data.lines[0].level, "WARN");
  const lessons = await call(client, "lessons_get");
  assert.equal(lessons.data.lessons[0].fix_summary, "close the object literal");
});

test("artifact_path: absolute paths of accepted output for the supervisor's own browser", async () => {
  const { data } = await call(client, "artifact_path");
  assert.equal(data.workspace, ws);
  assert.equal(data.run_id, "run-new");
  assert.deepEqual(data.accepted.map((a) => [a.node_id, a.path, a.exists]), [["page", join(ws, "web", "index.html"), true]]);
});

test("file_finding: lands in FINDINGS.jsonl in the intake shape, evidence in the attachment store", async () => {
  const first = await call(client, "file_finding", {
    kind: "ui", title: "Add button does nothing", severity: "high", repro: "open index.html, click Add",
    evidence: [{ path: join(ws, "web", "screenshot.png") }, { name: "console.log", text: "TypeError: add is not a function" }]
  });
  assert.equal(first.error, false, first.text);
  assert.equal(first.data.previous_reports, 0);
  assert.equal(first.data.evidence.length, 2);
  for (const rel of first.data.evidence) {
    assert.match(rel, /^\.factory\/attachments\/[0-9a-f]{64}\.(png|log)$/);
    assert.ok(existsSync(join(ws, rel)), rel);
  }
  const again = await call(client, "file_finding", { kind: "ui", title: "  add BUTTON does nothing", severity: "medium" });
  assert.equal(again.data.previous_reports, 1, "repeated titles are counted, not hidden");

  const rows = jsonl(join(ws, ".factory", "FINDINGS.jsonl"));
  assert.equal(rows.length, 2);
  assert.deepEqual(
    { kind: rows[0].kind, title: rows[0].title, severity: rows[0].severity, repro: rows[0].repro, evidence: rows[0].evidence },
    { kind: "ui", title: "Add button does nothing", severity: "high", repro: "open index.html, click Add", evidence: first.data.evidence }
  );
  assert.equal(rows[0].source, "mcp");
});

test("file_finding: bad severity, empty title and evidence from outside the workspace are refused", async () => {
  const before = jsonl(join(ws, ".factory", "FINDINGS.jsonl")).length;
  const badSeverity = await client.callTool({ name: "file_finding", arguments: { kind: "ui", title: "x", severity: "urgent" } }).catch((e) => ({ isError: true, e }));
  assert.equal(badSeverity.isError, true);
  assert.equal((await call(client, "file_finding", { kind: "ui", title: "  ", severity: "low" })).error, true);
  const leak = await call(client, "file_finding", { kind: "ui", title: "x", severity: "low", evidence: [{ path: join(outside, "secret.txt") }] });
  assert.equal(leak.error, true);
  const sneaky = await call(client, "file_finding", { kind: "ui", title: "x", severity: "low", evidence: [{ path: join(ws, "..", outside.split(/[\\/]/).pop(), "secret.txt") }] });
  assert.equal(sneaky.error, true);
  assert.equal(jsonl(join(ws, ".factory", "FINDINGS.jsonl")).length, before);
});

test("file_finding: an --evidence-dir lets the supervisor attach its browser tool's output", async () => {
  const shots = realpathSync(mkdtempSync(join(tmpdir(), "dagi-mcp-shots-")));
  writeFileSync(join(shots, "flow.png"), Buffer.from([0x89, 0x50, 0x4e, 0x47]));
  const ws2 = seedWorkspace();
  const c2 = await connect(ws2, ["--evidence-dir", shots]);
  try {
    const ok = await call(c2, "file_finding", { kind: "visual", title: "Header overlaps", severity: "low", evidence: [{ path: join(shots, "flow.png") }] });
    assert.equal(ok.error, false, ok.text);
    const no = await call(c2, "file_finding", { kind: "visual", title: "y", severity: "low", evidence: [{ path: join(outside, "secret.txt") }] });
    assert.equal(no.error, true);
  } finally {
    await c2.close();
  }
});

test("add_sealed_test: writes only under .factory/sealed, never outside", async () => {
  const ok = await call(client, "add_sealed_test", { path: "ui/add.spec.ts", body: "test('add', () => {});\n" });
  assert.equal(ok.error, false, ok.text);
  assert.equal(ok.data.path, ".factory/sealed/ui/add.spec.ts");
  assert.equal(readFileSync(join(ws, ".factory", "sealed", "ui", "add.spec.ts"), "utf8"), "test('add', () => {});\n");
  for (const bad of ["../../escape.ts", "/tmp/abs.ts", "ui/../../x.ts", "C:/x.ts"]) {
    const r = await call(client, "add_sealed_test", { path: bad, body: "x" });
    assert.equal(r.error, true, `accepted ${bad}`);
  }
  assert.equal(existsSync(join(ws, "escape.ts")), false);
  if (process.platform !== "win32") {
    symlinkSync(outside, join(ws, ".factory", "sealed", "out"));
    await call(client, "add_sealed_test", { path: "out/pwn.ts", body: "x" });
    assert.equal(existsSync(join(outside, "pwn.ts")), false, "a link inside sealed/ cannot carry the write outside");
  }
});

test("propose_instruction: candidates per notebook role, stored once, unknown roles refused", async () => {
  const a = await call(client, "propose_instruction", { role: "worker", text: "Reply with exactly one fenced block." });
  assert.equal(a.data.duplicate, false);
  const b = await call(client, "propose_instruction", { role: "worker", text: "Reply with exactly one fenced block." });
  assert.equal(b.data.duplicate, true);
  assert.equal((await call(client, "propose_instruction", { role: "root", text: "x" })).error, true);
  const rows = jsonl(join(ws, ".factory", "INSTRUCTION_PROPOSALS.jsonl"));
  assert.equal(rows.length, 1);
  assert.deepEqual([rows[0].role, rows[0].status], ["worker", "candidate"]);
});

test("a workspace the cockpit never ran in answers empty and gets no journal", async () => {
  const fresh = realpathSync(mkdtempSync(join(tmpdir(), "dagi-mcp-fresh-")));
  const c3 = await connect(fresh);
  try {
    const s = await call(c3, "dag_status");
    assert.equal(s.error, false);
    assert.equal(s.data.run, null);
    assert.equal(existsSync(join(fresh, ".factory", "DAG_JOURNAL.sqlite")), false);
    assert.equal(existsSync(join(fresh, ".factory", "hub.token")), false, "the MCP server never issues a hub token");
  } finally {
    await c3.close();
  }
});
