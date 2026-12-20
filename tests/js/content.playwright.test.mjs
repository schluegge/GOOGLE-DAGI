// Runs extension/content.js in real Chromium against fixture pages that imitate the three
// upload surfaces (hidden file input, drop zone, paste target) plus a page with none, and
// checks notebook selection, fresh threads, DOM recon and stale-response protection.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { createHash } from "node:crypto";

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

// ---------- E1/E2: auth probe, human gates and notebook provisioning ----------

// auth: "in" | "out" | "unknown"; gate: "" | "captcha" | "text"; notebooks: { name: { instructions, sources: { name: text } } }
function notebookFixture({ auth = "in", gate = "", notebooks = {}, canCreate = true, prompt = true } = {}) {
  return `<!doctype html><html><body>
  <nav>
    <button id="navnb">Notebooks</button>
    ${auth === "in" ? '<a href="https://accounts.google.com/SignOutOptions?hl=en" aria-label="Google Account: Demo">D</a>' : ""}
    ${auth === "out" ? '<a href="https://accounts.google.com/ServiceLogin?continue=x">Sign in</a>' : ""}
  </nav>
  ${gate === "captcha" ? '<iframe src="https://www.google.com/recaptcha/api2/anchor"></iframe>' : ""}
  ${gate === "text" ? "<p>Our systems have detected unusual traffic from your computer network.</p>" : ""}
  <aside id="panel" hidden><div id="list"></div>${canCreate ? '<button id="new">New notebook</button>' : ""}</aside>
  <section id="nb" hidden>
    <h2 id="title"></h2>
    <button aria-label="More options" id="more">&#8942;</button>
    <div role="menu" id="moremenu" hidden><div role="menuitem" id="edit">Edit instructions</div></div>
    <ul aria-label="Sources" id="sources"></ul>
    <button id="add">Add sources</button>
  </section>
  ${prompt ? '<form data-prompt-bar><textarea aria-label="Ask anything"></textarea></form>' : ""}
  <script>
    window.__nb = { notebooks: ${JSON.stringify(notebooks)}, open: "", creates: 0, uploads: [], removed: [] };
    const $ = (id) => document.getElementById(id);
    function el(tag, attrs = {}, text = "") { const e = document.createElement(tag); for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v); e.textContent = text; return e; }
    function renderList() {
      $("list").innerHTML = "";
      for (const name of Object.keys(window.__nb.notebooks)) {
        const b = el("button", {}, name);
        b.addEventListener("click", () => openNotebook(name));
        $("list").appendChild(b);
      }
    }
    function renderSources() {
      $("sources").innerHTML = "";
      const nb = window.__nb.notebooks[window.__nb.open];
      for (const name of Object.keys(nb.sources)) {
        const li = el("li", { "data-source-name": name });
        li.appendChild(el("span", {}, name));
        const rm = el("button", { "aria-label": "Remove source" }, "Remove");
        rm.addEventListener("click", () => {
          const dlg = el("div", { role: "dialog" });
          dlg.appendChild(el("p", {}, "Delete this source?"));
          const yes = el("button", {}, "Delete");
          yes.addEventListener("click", () => { delete nb.sources[name]; window.__nb.removed.push(name); dlg.remove(); renderSources(); });
          dlg.appendChild(yes);
          document.body.appendChild(dlg);
        });
        li.appendChild(rm);
        $("sources").appendChild(li);
      }
    }
    function openNotebook(name) {
      window.__nb.open = name;
      $("title").textContent = name;
      $("panel").hidden = true;
      $("nb").hidden = false;
      renderSources();
    }
    $("navnb").addEventListener("click", () => { $("panel").hidden = false; $("nb").hidden = true; renderList(); });
    if ($("new")) $("new").addEventListener("click", () => {
      const dlg = el("div", { role: "dialog" });
      const input = el("input", { type: "text", placeholder: "Notebook name" });
      const create = el("button", {}, "Create");
      create.addEventListener("click", () => {
        window.__nb.creates += 1;
        window.__nb.notebooks[input.value] = { instructions: "", sources: {} };
        dlg.remove();
        openNotebook(input.value);
      });
      dlg.append(input, create);
      document.body.appendChild(dlg);
    });
    $("more").addEventListener("click", () => { $("moremenu").hidden = false; });
    $("edit").addEventListener("click", () => {
      $("moremenu").hidden = true;
      const nb = window.__nb.notebooks[window.__nb.open];
      const dlg = el("div", { role: "dialog" });
      const ta = el("textarea", { "aria-label": "Instructions" });
      ta.value = nb.instructions;
      const save = el("button", {}, "Save");
      // Like many editors, the page trims trailing whitespace on save.
      save.addEventListener("click", () => { nb.instructions = ta.value.replace(/\\s+$/, ""); dlg.remove(); });
      dlg.append(ta, save);
      document.body.appendChild(dlg);
    });
    $("add").addEventListener("click", () => {
      const dlg = el("div", { role: "dialog" });
      const input = el("input", { type: "file", multiple: "" });
      input.style.display = "none";
      input.addEventListener("change", () => {
        const nb = window.__nb.notebooks[window.__nb.open];
        const files = Array.from(input.files);
        Promise.all(files.map((f) => f.text().then((t) => { nb.sources[f.name] = t; window.__nb.uploads.push(f.name); })))
          .then(() => setTimeout(() => { dlg.remove(); renderSources(); }, 200));
      });
      dlg.appendChild(input);
      document.body.appendChild(dlg);
    });
    document.addEventListener("keydown", (e) => {
      if (e.key !== "Escape") return;
      const dialogs = document.querySelectorAll("[role='dialog']");
      if (dialogs.length) dialogs[dialogs.length - 1].remove();
    });
  </script></body></html>`;
}

// Served from an intercepted https://www.google.com URL (never fetched): a secure context, as in
// production, so crypto.subtle is available for the instructions read-back hash.
async function openFixture(html) {
  const page = await browser.newPage();
  await page.route("https://www.google.com/**", (route) => route.request().url().includes("/search")
    ? route.fulfill({ status: 200, contentType: "text/html", body: html })
    : route.fulfill({ status: 204, body: "" }));
  await page.goto("https://www.google.com/search?udm=50");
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

async function waitPosted(page, type, count = 1, timeout = 20000) {
  await page.waitForFunction(([t, n]) => window.__posted.filter((m) => m.type === t).length >= n, [type, count], { timeout });
  const all = await page.evaluate((t) => window.__posted.filter((m) => m.type === t), type);
  return all[count - 1];
}

const sha256 = (s) => createHash("sha256").update(s).digest("hex");
const fileSpec = (name, text) => ({ name, mime: "text/markdown", size: Buffer.byteLength(text), chunks: [b64(text)] });

function provisionJob(extra = {}) {
  return {
    type: "PROVISION_NOTEBOOK", msgId: "prov-worker-1", role: "worker", notebook: "DF demo - worker",
    setInstructions: true, instructions: "ROLE: WORKER.\nBe exact.\n", removeSources: [],
    files: [fileSpec("VISION.md", "# Vision\n"), fileSpec("LESSONS.md", "# Lessons\n")], ...extra
  };
}

test("provisioning creates the notebook, writes instructions, uploads sources and reads them back", async () => {
  const page = await openFixture(notebookFixture());
  await send(page, { type: "ASSIGN_ROLE", role: "provisioner" });
  await send(page, provisionJob());
  const reply = await waitPosted(page, "NOTEBOOK_PROVISIONED");
  const r = JSON.parse(reply.content);
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.equal(r.step, "done");
  assert.equal(r.created, true);
  assert.equal(r.instructionsSha, sha256("ROLE: WORKER.\nBe exact."), "read back, normalised like provision::normalized_instructions");
  assert.deepEqual([...r.sources].sort(), ["LESSONS.md", "VISION.md"]);
  assert.equal(reply.msgId, "prov-worker-1");
  assert.equal(reply.nodeId, "worker");
  assert.equal(reply.role, "provisioner");
  const nb = await page.evaluate(() => window.__nb);
  assert.equal(nb.creates, 1);
  assert.equal(nb.notebooks["DF demo - worker"].instructions, "ROLE: WORKER.\nBe exact.");
  assert.deepEqual(nb.notebooks["DF demo - worker"].sources, { "VISION.md": "# Vision\n", "LESSONS.md": "# Lessons\n" });
  assert.equal(await page.evaluate(() => document.querySelectorAll("[role='dialog']").length), 0, "no dialog left open");

  // A re-delivery of the same work (resume after a page load) creates and uploads nothing new.
  await send(page, provisionJob({ msgId: "prov-worker-2", resume: true }));
  const again = JSON.parse((await waitPosted(page, "NOTEBOOK_PROVISIONED", 2)).content);
  assert.equal(again.ok, true, JSON.stringify(again));
  assert.equal(again.created, false);
  const after = await page.evaluate(() => window.__nb);
  assert.equal(after.creates, 1);
  assert.deepEqual(after.uploads.sort(), ["LESSONS.md", "VISION.md"]);
  await page.close();
});

test("provisioning an existing notebook replaces changed sources and removes stale ones", async () => {
  const page = await openFixture(notebookFixture({
    notebooks: { "DF demo - worker": { instructions: "old", sources: { "VISION.md": "# Old vision\n", "OLD.md": "gone" } } }
  }));
  await send(page, provisionJob({ removeSources: ["OLD.md", "VISION.md"], files: [fileSpec("VISION.md", "# Vision v2\n")] }));
  const r = JSON.parse((await waitPosted(page, "NOTEBOOK_PROVISIONED")).content);
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.equal(r.created, false);
  assert.deepEqual(r.sources, ["VISION.md"]);
  const nb = await page.evaluate(() => window.__nb);
  assert.equal(nb.creates, 0);
  assert.deepEqual(nb.removed.sort(), ["OLD.md", "VISION.md"]);
  assert.deepEqual(nb.notebooks["DF demo - worker"].sources, { "VISION.md": "# Vision v2\n" });
  assert.equal(nb.notebooks["DF demo - worker"].instructions, "ROLE: WORKER.\nBe exact.");
  await page.close();
});

test("a missing control fails provisioning at a named step", async () => {
  const page = await openFixture(notebookFixture({ canCreate: false }));
  await send(page, provisionJob());
  const r = JSON.parse((await waitPosted(page, "NOTEBOOK_PROVISIONED")).content);
  assert.equal(r.ok, false);
  assert.equal(r.step, "create-notebook");
  assert.match(r.error, /new-notebook/);
  await page.close();
});

test("auth probe reports signed in, signed out and unknown", async () => {
  for (const [auth, expected] of [["in", true], ["out", false], ["unknown", null]]) {
    const page = await openFixture(notebookFixture({ auth }));
    await send(page, { type: "ASSIGN_ROLE", role: "provisioner" });
    await send(page, { type: "AUTH_PROBE" });
    const state = await waitPosted(page, "AUTH_STATE");
    assert.equal(state.role, "provisioner");
    assert.deepEqual(JSON.parse(state.content), { signedIn: expected, humanGate: "" }, auth);
    await page.close();
  }
});

test("human gates: captcha markers always count, gate text only without the AI Mode prompt", async () => {
  for (const [opts, expected] of [
    [{ gate: "captcha" }, "captcha"],
    [{ gate: "text", prompt: false }, "unusual traffic"],
    [{ gate: "text", prompt: true }, ""]
  ]) {
    const page = await openFixture(notebookFixture(opts));
    await send(page, { type: "AUTH_PROBE" });
    const state = JSON.parse((await waitPosted(page, "AUTH_STATE")).content);
    assert.equal(state.humanGate, expected, JSON.stringify(opts));
    await page.close();
  }
});

test("provisioning on a gated page stops before touching it and reports the gate", async () => {
  const page = await openFixture(notebookFixture({ gate: "captcha" }));
  await send(page, provisionJob());
  const r = JSON.parse((await waitPosted(page, "NOTEBOOK_PROVISIONED")).content);
  assert.equal(r.ok, false);
  assert.equal(r.step, "human-gate");
  const state = JSON.parse((await waitPosted(page, "AUTH_STATE")).content);
  assert.equal(state.humanGate, "captcha");
  assert.equal(await page.evaluate(() => window.__nb.creates), 0);
  await page.close();
});

test("a captcha appearing mid-run is reported by an assigned tab", async () => {
  const page = await openFixture(notebookFixture());
  await send(page, { type: "ASSIGN_ROLE", role: "worker-1" });
  await page.evaluate(() => {
    const f = document.createElement("iframe");
    f.src = "about:blank#recaptcha";
    f.setAttribute("src", "https://www.google.com/recaptcha/api2/bframe");
    document.body.appendChild(f);
  });
  const state = await waitPosted(page, "AUTH_STATE", 1, 12000);
  assert.equal(state.role, "worker-1");
  assert.equal(JSON.parse(state.content).humanGate, "captcha");
  await page.close();
});
