// Runs extension/content.js in real Chromium against fixture pages that imitate the three
// upload surfaces (hidden file input, drop zone, paste target) plus a page with none, and
// checks notebook selection, fresh threads, DOM recon and stale-response protection.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const contentJs = readFileSync(new URL("../../extension/content.js", import.meta.url), "utf8");

let browser;
before(async () => { browser = await chromium.launch(); });
after(async () => { await browser?.close(); });

// mode: "input" | "drop" | "paste" | "none"
function fixture(mode) {
  return `<!doctype html><html><body>
  <nav><button aria-label="Notebooks" id="nbpicker">Notebooks</button><button id="newchat">New chat</button></nav>
  <div id="menu" role="menu" hidden><div role="menuitem" id="nbitem">DF demo - worker</div></div>
  <main id="answers"><pre><code>// stale code block from an earlier answer that must never be captured</code></pre></main>
  <form id="bar" data-prompt-bar>
    ${mode === "input" ? '<input type="file" id="fi" multiple accept=".md,.txt,image/*" style="display:none">' : ""}
    <div id="chips"></div>
    <textarea aria-label="Ask anything" id="ta"></textarea>
    <button type="button" aria-label="Send" id="send">Send</button>
  </form>
  <script>
    window.__received = []; window.__submitted = []; window.__notebook = ""; window.__threads = 0;
    const chips = document.getElementById("chips");
    function accept(files) {
      for (const f of files) {
        f.text().then((t) => window.__received.push({ name: f.name, size: f.size, head: t.slice(0, 20), type: f.type }));
        const chip = document.createElement("span");
        chip.setAttribute("data-attachment-id", f.name);
        chip.textContent = f.name;
        const spin = document.createElement("i");
        spin.setAttribute("role", "progressbar");
        spin.textContent = "...";
        chip.appendChild(spin);
        chips.appendChild(chip);
        setTimeout(() => spin.remove(), 400);
      }
    }
    const mode = ${JSON.stringify(mode)};
    if (mode === "input") document.getElementById("fi").addEventListener("change", (e) => accept(e.target.files));
    if (mode === "drop") {
      const bar = document.getElementById("bar");
      bar.addEventListener("dragover", (e) => e.preventDefault());
      bar.addEventListener("drop", (e) => { e.preventDefault(); accept(e.dataTransfer.files); });
    }
    if (mode === "paste") document.getElementById("ta").addEventListener("paste", (e) => {
      if (e.clipboardData && e.clipboardData.files.length) { e.preventDefault(); accept(e.clipboardData.files); }
    });
    document.getElementById("send").addEventListener("click", () => {
      const text = document.getElementById("ta").value;
      window.__submitted.push(text);
      setTimeout(() => {
        const pre = document.createElement("pre");
        const code = document.createElement("code");
        code.textContent = "pub fn answer() -> u32 { 42 } // generated for: " + text.slice(0, 30);
        pre.appendChild(code);
        document.getElementById("answers").appendChild(pre);
      }, 300);
    });
    document.getElementById("nbpicker").addEventListener("click", () => { document.getElementById("menu").hidden = false; });
    document.getElementById("nbitem").addEventListener("click", (e) => { window.__notebook = e.target.textContent; document.getElementById("menu").hidden = true; });
    document.getElementById("newchat").addEventListener("click", () => { window.__threads += 1; document.getElementById("answers").innerHTML = ""; chips.innerHTML = ""; });
  </script></body></html>`;
}

async function openWith(mode) {
  const page = await browser.newPage();
  await page.setContent(fixture(mode));
  await page.evaluate(() => {
    window.__posted = [];
    const stub = {
      runtime: {
        sendMessage: (m) => window.__posted.push(JSON.parse(JSON.stringify(m))),
        onMessage: { addListener: (fn) => { window.__listener = fn; } }
      }
    };
    Object.defineProperty(window, "chrome", { value: stub, configurable: true, writable: true });
  });
  await page.addScriptTag({ content: contentJs });
  return page;
}

function b64(s) { return Buffer.from(s).toString("base64"); }

function attachmentSpecs() {
  const ctx = "# CONTEXT PACK - node n1\n" + "x".repeat(5000);
  // Split at a non-multiple-of-3 boundary like the Rust chunker does for large files.
  const buf = Buffer.from(ctx);
  return [
    { name: "CONTEXT_n1.md", mime: "text/markdown", size: buf.length, chunks: [buf.subarray(0, 1001).toString("base64"), buf.subarray(1001).toString("base64")] },
    { name: "HEAL_n1.md", mime: "text/markdown", size: 9, chunks: [b64("heal pack")] }
  ];
}

async function send(page, msg) {
  await page.evaluate((m) => new Promise((resolve) => {
    const ret = window.__listener(m, {}, (r) => resolve(r));
    if (ret !== true) resolve(undefined);
  }), msg);
}

async function dispatchAndWait(page, extra = {}) {
  await send(page, {
    type: "DISPATCH_PROMPT", msgId: "n1-1", role: "worker-1", nodeId: "n1", useCanvas: false,
    prompt: "FULL INLINE PROMPT WITH EVERYTHING", compactPrompt: "COMPACT: see attached CONTEXT_n1.md",
    attachments: attachmentSpecs(), ...extra
  });
  await page.waitForFunction(() => window.__posted.some((m) => m.type === "RESPONSE_CAPTURED"), null, { timeout: 20000 });
  return page.evaluate(() => ({ posted: window.__posted, received: window.__received, submitted: window.__submitted }));
}

for (const mode of ["input", "drop", "paste"]) {
  test(`attachments upload via ${mode} and the compact prompt is submitted`, async () => {
    const page = await openWith(mode);
    const { posted, received, submitted } = await dispatchAndWait(page);
    const result = JSON.parse(posted.find((m) => m.type === "ATTACH_RESULT").content);
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.equal(result.method, mode === "input" ? "file-input" : mode);
    assert.equal(result.chips, 2);
    assert.deepEqual(received.map((r) => r.name).sort(), ["CONTEXT_n1.md", "HEAL_n1.md"]);
    const ctx = received.find((r) => r.name === "CONTEXT_n1.md");
    assert.equal(ctx.size, attachmentSpecs()[0].size, "chunked bytes must reassemble exactly");
    assert.equal(ctx.head, "# CONTEXT PACK - nod");
    assert.equal(ctx.type, "text/markdown");
    assert.deepEqual(submitted, ["COMPACT: see attached CONTEXT_n1.md"]);
    const cap = posted.find((m) => m.type === "RESPONSE_CAPTURED");
    assert.match(cap.content, /pub fn answer/);
    assert.doesNotMatch(cap.content, /stale code block/);
    await page.close();
  });
}

test("no upload surface: reports failure and submits the full inline prompt", async () => {
  const page = await openWith("none");
  await send(page, { type: "SELECTOR_REGISTRY", registry: { version: 2, uploadTimeoutMs: 4500 } });
  const { posted, submitted } = await dispatchAndWait(page);
  const result = JSON.parse(posted.find((m) => m.type === "ATTACH_RESULT").content);
  assert.equal(result.ok, false);
  assert.deepEqual(submitted, ["FULL INLINE PROMPT WITH EVERYTHING"]);
  await page.close();
});

test("priming selects the role notebook; NEW_THREAD uses the in-page control", async () => {
  const page = await openWith("input");
  await send(page, { type: "PRIME_TAB", role: "worker-1", armCanvas: false, notebook: "DF demo - worker" });
  await page.waitForFunction(() => window.__posted.some((m) => m.type === "TAB_PRIMED"), null, { timeout: 10000 });
  const primed = await page.evaluate(() => window.__posted.find((m) => m.type === "TAB_PRIMED"));
  assert.deepEqual(JSON.parse(primed.content), { notebook: "DF demo - worker", notebookSelected: true });
  assert.equal(await page.evaluate(() => window.__notebook), "DF demo - worker");
  const ok = await page.evaluate(() => new Promise((resolve) => {
    const ret = window.__listener({ type: "NEW_THREAD", notebook: "DF demo - worker" }, {}, resolve);
    if (ret !== true) resolve("no-async");
  }));
  assert.equal(ok, true);
  assert.equal(await page.evaluate(() => window.__threads), 1);
  await page.close();
});

test("RECON_DUMP reports the file input accept list and notebook/new-thread controls", async () => {
  const page = await openWith("input");
  await send(page, { type: "RECON_DUMP", role: "worker-1" });
  await page.waitForFunction(() => window.__posted.some((m) => m.type === "RECON_DUMP"), null, { timeout: 15000 });
  const dump = JSON.parse(await page.evaluate(() => window.__posted.find((m) => m.type === "RECON_DUMP").content));
  const fi = dump.elements.find((e) => e.tag === "INPUT" && e.type === "file");
  assert.equal(fi.accept, ".md,.txt,image/*");
  assert.equal(fi.multiple, true);
  assert.ok(dump.elements.some((e) => /new chat/i.test(e.text)));
  assert.ok(dump.elements.some((e) => /notebooks/i.test(e.aria)));
  await page.close();
});

test("an already-active notebook chip in the prompt bar is not clicked again", async () => {
  const page = await openWith("input");
  await page.evaluate(() => {
    window.__chipClicks = 0;
    const chip = document.createElement("button");
    chip.type = "button";
    chip.textContent = "DF demo - worker";
    chip.addEventListener("click", () => { window.__chipClicks += 1; });
    document.getElementById("bar").prepend(chip);
  });
  await send(page, { type: "PRIME_TAB", role: "worker-1", armCanvas: false, notebook: "DF demo - worker" });
  await page.waitForFunction(() => window.__posted.some((m) => m.type === "TAB_PRIMED"), null, { timeout: 10000 });
  const primed = await page.evaluate(() => window.__posted.find((m) => m.type === "TAB_PRIMED"));
  assert.equal(JSON.parse(primed.content).notebookSelected, true);
  assert.equal(await page.evaluate(() => window.__chipClicks), 0, "toggling an active notebook chip would deselect it");
  await page.close();
});
