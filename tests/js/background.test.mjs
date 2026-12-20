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
  const ev = () => ({ addListener() {}, removeListener() {} });
  const chrome = {
    storage: { local: { get: async () => ({}), set: async () => {} } },
    runtime: {
      connectNative: () => ({
        onMessage: { addListener: (fn) => { nativeListener = fn; } },
        onDisconnect: { addListener() {} },
        postMessage: (m) => sentToRust.push(m)
      }),
      onMessage: ev(), onStartup: ev(), onInstalled: ev()
    },
    action: { onClicked: ev() },
    scripting: { executeScript: async () => [] },
    tabs: {
      onRemoved: ev(), onUpdated: ev(),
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
  return { chrome, sentToRust, sentToTabs, feed: (m) => nativeListener(m) };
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
