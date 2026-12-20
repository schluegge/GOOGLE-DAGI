// Drives extension/background.js inside a vm with a fake `chrome` API and feeds it the exact
// frames produced by the Rust chunker (examples/emit_frames.rs). Verifies reassembly, SHA-256
// checking, fresh-thread handling and the shape of the DISPATCH_PROMPT forwarded to the tab.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createHash, webcrypto } from "node:crypto";
import vm from "node:vm";

const [, , framesPath = process.env.DF_FRAMES] = process.argv;
const here = new URL(".", import.meta.url);
const bgSource = readFileSync(new URL("../../extension/background.js", here), "utf8");

function makeChrome() {
  const sentToRust = [];
  const sentToTabs = [];
  let nativeListener = null;
  let nextTabId = 100;
  const tabs = new Map();
  const listeners = {};
  const ev = (name) => ({ addListener(fn) { (listeners[name] ||= []).push(fn); }, removeListener() {} });
  const chrome = {
    storage: { local: { get: async () => ({}), set: async () => {} } },
    runtime: {
      connectNative: () => ({
        onMessage: { addListener: (fn) => { nativeListener = fn; } },
        onDisconnect: { addListener() {} },
        postMessage: (m) => sentToRust.push(m)
      }),
      onMessage: ev("runtimeMessage"), onStartup: ev("startup"), onInstalled: ev("installed")
    },
    action: { onClicked: ev("action") },
    scripting: { executeScript: async () => [] },
    tabs: {
      onRemoved: ev("removed"), onUpdated: ev("updated"),
      create: async ({ url }) => { const id = nextTabId++; tabs.set(id, { id, url, status: "complete" }); return { id }; },
      update: async (id, props) => { Object.assign(tabs.get(id), props); return tabs.get(id); },
      get: (id, cb) => {
        const t = tabs.get(id);
        if (cb) { cb(t); return undefined; }
        return t ? Promise.resolve(t) : Promise.reject(new Error("no tab"));
      },
      sendMessage: async (tabId, msg) => {
        sentToTabs.push({ tabId, msg });
        if (msg.type === "NEW_THREAD") return true;
        return undefined;
      }
    }
  };
  const fire = (name, ...args) => (listeners[name] || []).forEach((fn) => fn(...args));
  return { chrome, sentToRust, sentToTabs, tabs, fire, feed: (m) => nativeListener(m) };
}

function loadBackground() {
  const env = makeChrome();
  const ctx = vm.createContext({
    chrome: env.chrome, crypto: webcrypto, atob, setTimeout, clearTimeout, setInterval: () => 0, console
  });
  vm.runInContext(bgSource, ctx, { filename: "background.js" });
  return env;
}

const settle = (ms = 50) => new Promise((r) => setTimeout(r, ms));

function bytesOf(file) {
  return Buffer.concat(file.chunks.map((c) => Buffer.from(c, "base64")));
}

test("Rust frames reassemble in background.js and reach the tab intact", async () => {
  assert.ok(framesPath, "pass the frames.json path as argv[2] or DF_FRAMES");
  const frames = JSON.parse(readFileSync(framesPath, "utf8"));
  const manifest = frames[0];
  const env = loadBackground();
  for (const f of frames) env.feed(f);
  await settle(200);
  const staged = env.sentToRust.filter((m) => m.type === "ATTACH_STAGED");
  assert.deepEqual(staged.map((m) => m.content), ["ok", "ok"]);

  env.feed({ type: "DISPATCH_PROMPT", msgId: manifest.forMsgId, role: "worker-1", nodeId: "n1", prompt: "FULL INLINE PROMPT", useCanvas: true });
  await settle(1500);

  const kinds = env.sentToTabs.map((s) => s.msg.type);
  assert.ok(kinds.includes("NEW_THREAD"), "freshThread=true must request NEW_THREAD before dispatch");
  const dispatch = env.sentToTabs.find((s) => s.msg.type === "DISPATCH_PROMPT").msg;
  assert.ok(kinds.indexOf("NEW_THREAD") < kinds.indexOf("DISPATCH_PROMPT"));
  assert.equal(dispatch.prompt, "FULL INLINE PROMPT", "full prompt kept as fallback");
  assert.equal(dispatch.compactPrompt, manifest.compactPrompt);
  assert.equal(dispatch.attachments.length, 2);
  for (const [i, ref] of manifest.attachments.entries()) {
    const file = dispatch.attachments[i];
    const bytes = bytesOf(file);
    assert.equal(file.name, ref.name);
    assert.equal(bytes.length, ref.size);
    assert.equal(createHash("sha256").update(bytes).digest("hex"), ref.sha256);
  }
  assert.ok(env.sentToRust.some((m) => m.type === "THREAD_RESET" && m.content === "in-page"));
});

test("a corrupted chunk is reported and the dispatch falls back to the inline prompt", async () => {
  const frames = JSON.parse(readFileSync(framesPath, "utf8"));
  const bad = frames.map((f) => ({ ...f }));
  const idx = bad.findIndex((f) => f.type === "ATTACH_CHUNK");
  bad[idx].data = Buffer.from("tampered").toString("base64");
  const env = loadBackground();
  for (const f of bad) env.feed(f);
  await settle(200);
  env.feed({ type: "DISPATCH_PROMPT", msgId: bad[0].forMsgId, role: "worker-2", nodeId: "n1", prompt: "FULL", useCanvas: false });
  await settle(1500);
  const res = env.sentToRust.find((m) => m.type === "ATTACH_RESULT");
  assert.ok(res, "transport failure must be reported to the cockpit");
  assert.equal(JSON.parse(res.content).ok, false);
  const dispatch = env.sentToTabs.find((s) => s.msg.type === "DISPATCH_PROMPT").msg;
  assert.equal(dispatch.attachments.length, 0);
  assert.equal(dispatch.compactPrompt, "");
});

test("selector registry and notebook map are applied to priming", async () => {
  const env = loadBackground();
  env.feed({ type: "NOTEBOOK_MAP", notebooks: { architect: "DF demo - architect", worker: "DF demo - worker" } });
  env.feed({ type: "SELECTOR_REGISTRY", registry: { version: 7, promptInput: ["textarea"] } });
  await settle();
  env.feed({ type: "PRIME_SWARM_TABS", workerCount: 1, useCanvas: true });
  await settle(400);
  const primes = env.sentToTabs.filter((s) => s.msg.type === "PRIME_TAB").map((s) => s.msg);
  assert.deepEqual(primes.map((p) => [p.role, p.notebook, p.registry.version]), [
    ["architect", "DF demo - architect", 7],
    ["worker-1", "DF demo - worker", 7]
  ]);
});

// ---------- E1/E2: per-role priming, utility tab, notebook provisioning ----------

function attachFrames(forMsgId, files) {
  const frames = [{ type: "ATTACH_MANIFEST", forMsgId, compactPrompt: "", freshThread: false,
    attachments: files.map((f, i) => ({ id: `a${i}`, name: f.name, mime: "text/markdown", size: Buffer.byteLength(f.text), sha256: createHash("sha256").update(f.text).digest("hex") })) }];
  files.forEach((f, i) => {
    const m = frames[0].attachments[i];
    frames.push({ type: "ATTACH_BEGIN", forMsgId, attId: m.id, name: m.name, mime: m.mime, size: m.size, sha256: m.sha256, chunks: 1 });
    frames.push({ type: "ATTACH_CHUNK", forMsgId, attId: m.id, seq: 0, data: Buffer.from(f.text).toString("base64") });
    frames.push({ type: "ATTACH_END", forMsgId, attId: m.id });
  });
  return frames;
}

test("PRIME_ROLES primes only the listed roles and never the utility tab", async () => {
  const env = loadBackground();
  env.feed({ type: "NOTEBOOK_MAP", notebooks: { worker: "DF demo - worker" } });
  await settle();
  env.feed({ type: "PRIME_ROLES", roles: ["worker-2", "provisioner"], useCanvas: true });
  await settle(300);
  const primes = env.sentToTabs.filter((s) => s.msg.type === "PRIME_TAB").map((s) => s.msg);
  assert.deepEqual(primes.map((p) => [p.role, p.notebook, p.armCanvas]), [["worker-2", "DF demo - worker", true]]);
  assert.equal(env.tabs.size, 1);
});

test("auth probe and recon share one utility tab, opened once even when asked concurrently", async () => {
  const env = loadBackground();
  env.feed({ type: "AUTH_PROBE" });
  env.feed({ type: "RECON_REQUEST", role: "provisioner" });
  await settle(400);
  assert.equal(env.tabs.size, 1, "one utility tab");
  const sent = env.sentToTabs.map((s) => [s.msg.type, s.msg.role || ""]);
  assert.deepEqual(sent.filter(([t]) => t === "ASSIGN_ROLE"), [["ASSIGN_ROLE", "provisioner"]]);
  assert.ok(sent.some(([t]) => t === "AUTH_PROBE"));
  assert.ok(sent.some(([t, r]) => t === "RECON_DUMP" && r === "provisioner"));
  const tabIds = new Set(env.sentToTabs.map((s) => s.tabId));
  assert.equal(tabIds.size, 1);
});

test("a system recon with no role tabs falls back to the utility tab", async () => {
  const env = loadBackground();
  env.feed({ type: "RECON_REQUEST", role: "system" });
  await settle(300);
  assert.ok(env.sentToTabs.some((s) => s.msg.type === "RECON_DUMP" && s.msg.role === "provisioner"));
});

test("PROVISION_NOTEBOOK reaches the utility tab with its staged sources", async () => {
  const env = loadBackground();
  for (const f of attachFrames("prov-worker-1", [{ name: "VISION.md", text: "# Vision\n" }, { name: "LESSONS.md", text: "# Lessons\n" }])) env.feed(f);
  await settle(100);
  env.feed({ type: "PROVISION_NOTEBOOK", msgId: "prov-worker-1", role: "worker", notebook: "DF demo - worker", setInstructions: true, instructions: "Be exact.\n", removeSources: ["OLD.md"] });
  await settle(400);
  const job = env.sentToTabs.find((s) => s.msg.type === "PROVISION_NOTEBOOK").msg;
  assert.equal(job.notebook, "DF demo - worker");
  assert.equal(job.resume, false);
  assert.deepEqual(job.removeSources, ["OLD.md"]);
  assert.deepEqual(JSON.parse(JSON.stringify(job.files.map((f) => [f.name, bytesOf(f).toString()]))), [["VISION.md", "# Vision\n"], ["LESSONS.md", "# Lessons\n"]]);
});

test("a corrupted source fails provisioning at the transport step without touching the page", async () => {
  const env = loadBackground();
  const frames = attachFrames("prov-architect-2", [{ name: "VISION.md", text: "# Vision\n" }]);
  frames.find((f) => f.type === "ATTACH_CHUNK").data = Buffer.from("tampered").toString("base64");
  for (const f of frames) env.feed(f);
  await settle(100);
  env.feed({ type: "PROVISION_NOTEBOOK", msgId: "prov-architect-2", role: "architect", notebook: "DF demo - architect", instructions: "x", removeSources: [] });
  await settle(300);
  const reply = env.sentToRust.find((m) => m.type === "NOTEBOOK_PROVISIONED");
  assert.equal(reply.msgId, "prov-architect-2");
  assert.equal(reply.nodeId, "architect");
  const content = JSON.parse(reply.content);
  assert.equal(content.ok, false);
  assert.equal(content.step, "transport");
  assert.ok(!env.sentToTabs.some((s) => s.msg.type === "PROVISION_NOTEBOOK"));
});

test("a page load mid-provisioning re-delivers the job until the tab answers", async () => {
  const env = loadBackground();
  for (const f of attachFrames("prov-worker-3", [])) env.feed(f);
  env.feed({ type: "PROVISION_NOTEBOOK", msgId: "prov-worker-3", role: "worker", notebook: "DF demo - worker", instructions: "x", removeSources: [] });
  await settle(300);
  const tabId = env.sentToTabs.find((s) => s.msg.type === "PROVISION_NOTEBOOK").tabId;
  env.fire("updated", tabId, { status: "complete" });
  await settle(300);
  const jobs = env.sentToTabs.filter((s) => s.msg.type === "PROVISION_NOTEBOOK").map((s) => s.msg.resume);
  assert.deepEqual(jobs, [false, true]);
  env.fire("runtimeMessage", { source: "aimode_content", type: "NOTEBOOK_PROVISIONED", msgId: "prov-worker-3", role: "provisioner", content: "{\"ok\":true}" }, { tab: { id: tabId } });
  env.fire("updated", tabId, { status: "complete" });
  await settle(300);
  assert.equal(env.sentToTabs.filter((s) => s.msg.type === "PROVISION_NOTEBOOK").length, 2, "answered jobs are not re-sent");
  assert.ok(env.sentToRust.some((m) => m.type === "NOTEBOOK_PROVISIONED" && m.msgId === "prov-worker-3"));
});

test("closing the utility tab fails a running job and never reports TAB_CLOSED", async () => {
  const env = loadBackground();
  for (const f of attachFrames("prov-worker-4", [])) env.feed(f);
  env.feed({ type: "PROVISION_NOTEBOOK", msgId: "prov-worker-4", role: "worker", notebook: "DF demo - worker", instructions: "x", removeSources: [] });
  await settle(300);
  const tabId = env.sentToTabs.find((s) => s.msg.type === "PROVISION_NOTEBOOK").tabId;
  env.fire("removed", tabId);
  await settle();
  assert.ok(!env.sentToRust.some((m) => m.type === "TAB_CLOSED"));
  const reply = env.sentToRust.find((m) => m.type === "NOTEBOOK_PROVISIONED");
  assert.equal(JSON.parse(reply.content).step, "utility-tab-closed");
});
