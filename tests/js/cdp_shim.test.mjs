// Runs extension/cdp_shim.js in a vm the way the cockpit's isolated "dagi" world runs it (E3):
// content.js sees chrome.runtime, the cockpit delivers through __dfDeliver and drains page
// messages through __dfPump. No binding and no page-visible global is involved.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const shimSource = readFileSync(new URL("../../extension/cdp_shim.js", import.meta.url), "utf8");

function makeWorld(readyState = "complete") {
  const domListeners = {};
  const document = {
    readyState,
    addEventListener(name, fn) { (domListeners[name] ||= []).push(fn); }
  };
  const debug = [];
  const world = vm.createContext({
    document,
    console: { debug: (...a) => debug.push(a.join(" ")) },
    setTimeout,
    Promise,
    JSON,
    Date,
    Math
  });
  vm.runInContext(shimSource, world);
  const fire = (name) => (domListeners[name] || []).forEach((fn) => fn());
  return { world, document, fire, debug, run: (code) => vm.runInContext(code, world) };
}

// Plain copies: values from the vm realm do not deepEqual host-realm literals.
const plain = (v) => JSON.parse(JSON.stringify(v));

test("messages wait in the outbox until the cockpit drains them", () => {
  const { run } = makeWorld();
  run("chrome.runtime.sendMessage({ source: 'aimode_content', type: 'AUTH_STATE', content: '{}' })");
  run("chrome.runtime.sendMessage({ source: 'aimode_content', type: 'RECON_DUMP' })");
  const first = plain(run("__dfPump()"));
  assert.equal(first.ready, false, "content.js has not started yet");
  assert.match(first.doc, /^[a-z0-9]+-[a-z0-9]+$/);
  assert.deepEqual(first.msgs.map((m) => JSON.parse(m).type), ["AUTH_STATE", "RECON_DUMP"]);
  const second = plain(run("__dfPump()"));
  assert.deepEqual(second.msgs, [], "a message is handed out once");
  assert.equal(second.doc, first.doc, "the document id is stable within a page");
});

test("each document draws its own id", () => {
  const a = plain(makeWorld().run("__dfPump()"));
  const b = plain(makeWorld().run("__dfPump()"));
  assert.notEqual(a.doc, b.doc);
});

test("the outbox is bounded when nobody drains it", () => {
  const { run } = makeWorld();
  run("for (let i = 0; i < 600; i++) chrome.runtime.sendMessage({ source: 'aimode_content', type: 'T', n: i })");
  const msgs = plain(run("__dfPump()")).msgs.map((m) => JSON.parse(m).n);
  assert.equal(msgs.length, 500);
  assert.equal(msgs[0], 100, "the oldest messages are dropped first");
  assert.equal(msgs[499], 599);
});

test("content.js starts once the DOM exists, and only then is the tab ready", () => {
  const { run, fire } = makeWorld("loading");
  run("globalThis.started = 0; __dfBoot(() => { globalThis.started += 1; })");
  assert.equal(run("started"), 0, "no body yet");
  assert.equal(plain(run("__dfPump()")).ready, false);
  fire("DOMContentLoaded");
  assert.equal(run("started"), 1);
  assert.equal(plain(run("__dfPump()")).ready, true);
});

test("a loaded document starts content.js at once", () => {
  const { run } = makeWorld("interactive");
  run("globalThis.started = 0; __dfBoot(() => { globalThis.started += 1; })");
  assert.equal(run("started"), 1);
});

test("each pump runs one capture check once content.js is running", () => {
  const { run } = makeWorld();
  assert.equal(run("__dfExternalTick"), true, "content.js leaves captures to the cockpit");
  run("globalThis.ticks = 0; globalThis.__dfTick = () => { globalThis.ticks += 1; }");
  run("__dfPump()");
  assert.equal(run("ticks"), 0, "no capture check before content.js started");
  run("__dfBoot(() => {})");
  run("__dfPump(); __dfPump()");
  assert.equal(run("ticks"), 2);
  run("globalThis.__dfTick = () => { throw new Error('page changed'); }");
  assert.equal(plain(run("__dfPump()")).ready, true, "a failing capture check does not break draining");
});

test("delivery reaches every listener and resolves with sendResponse", async () => {
  const { run, debug } = makeWorld();
  run(`
    globalThis.seen = [];
    chrome.runtime.onMessage.addListener((msg, sender) => { seen.push([msg.type, sender.id]); });
    chrome.runtime.onMessage.addListener(() => { throw new Error("broken listener"); });
    chrome.runtime.onMessage.addListener((msg, _s, sendResponse) => {
      if (msg.type !== "NEW_THREAD") return undefined;
      setTimeout(() => sendResponse(true), 10);
      return true;
    });
  `);
  assert.equal(await run("__dfDeliver({ type: 'PRIME_TAB' })"), null, "no response for fire-and-forget messages");
  assert.equal(await run("__dfDeliver({ type: 'NEW_THREAD' })"), true, "async sendResponse is awaited");
  assert.deepEqual(plain(run("seen")), [["PRIME_TAB", "dagi-cockpit"], ["NEW_THREAD", "dagi-cockpit"]]);
  assert.ok(debug.some((d) => d.includes("broken listener")), "a throwing listener is logged, not swallowed");
});

test("sendResponse settles once, and undefined becomes null", async () => {
  const { run } = makeWorld();
  run(`chrome.runtime.onMessage.addListener((m, s, respond) => { respond(undefined); respond("late"); return true; });`);
  assert.equal(await run("__dfDeliver({ type: 'X' })"), null);
});

test("loading the shim twice keeps the first outbox", () => {
  const { run, world } = makeWorld();
  run("chrome.runtime.sendMessage({ source: 'aimode_content', type: 'KEEP' })");
  vm.runInContext(shimSource, world);
  assert.deepEqual(plain(run("__dfPump()")).msgs.map((m) => JSON.parse(m).type), ["KEEP"]);
});
