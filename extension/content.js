(() => {
  if (window.__dfAiModeCanvasBridgeLoaded) return;
  window.__dfAiModeCanvasBridgeLoaded = true;

  // Defaults mirror swarm_ext::selectors::default_registry(); the cockpit can override every key.
  const DEFAULT_REGISTRY = {
    version: 2,
    promptInput: ["textarea[aria-label*='Ask']", "textarea[placeholder*='Ask']", "textarea", "[contenteditable='true'][role='textbox']", "[contenteditable='true']"],
    sendButton: ["button[aria-label*='Send']", "button[aria-label*='Submit']", "button[type='submit']"],
    stopButton: ["button[aria-label*='Stop']", "button[aria-label*='Cancel']"],
    toolsButtonText: ["add", "more", "tools", "+"],
    canvasMenuText: ["canvas"],
    fileInput: ["input[type='file']"],
    uploadMenuText: ["upload", "add file", "files"],
    attachmentChip: ["[data-attachment-id]", "[aria-label*='Remove file']", "[aria-label*='Remove attachment']", "[aria-label*='remove file']", "[data-filename]"],
    uploadBusy: ["[role='progressbar']", "[aria-busy='true']", "circle-progress", "[data-uploading='true']"],
    newThreadText: ["new chat", "new thread", "new search", "start new"],
    notebookPickerText: ["notebook", "notebooks"],
    canvasPane: ["[data-canvas-content]", "[aria-label*='Canvas'] pre code", "[aria-label*='Canvas'] [contenteditable='true']"],
    responseCode: ["[role='region'] pre code", "pre code"],
    reconRoots: ["form", "[role='search']", "[role='dialog']", "[role='menu']", "[role='listbox']", "nav", "aside"],
    notebooksNavText: ["notebooks"],
    newNotebookText: ["new notebook", "create notebook", "create a notebook"],
    notebookTitleInput: ["[role='dialog'] input[type='text']", "input[aria-label*='name' i]", "input[aria-label*='title' i]", "input[placeholder*='name' i]", "input[placeholder*='title' i]"],
    notebookMoreText: ["more options", "more actions", "more"],
    editInstructionsText: ["edit instructions", "instructions"],
    instructionsInput: ["[role='dialog'] textarea", "textarea[aria-label*='instruction' i]", "[role='dialog'] [contenteditable='true']"],
    saveText: ["save", "done", "create"],
    addSourcesText: ["add sources", "add source"],
    sourceItem: ["[data-source-name]", "[data-source-id]", "[aria-label*='sources' i] [role='listitem']"],
    removeSourceText: ["remove source", "delete source", "remove", "delete"],
    confirmText: ["delete", "remove", "confirm"],
    signInLink: ["a[href*='accounts.google.com/ServiceLogin']", "a[href*='accounts.google.com/signin']", "a[aria-label='Sign in']"],
    accountMarker: ["a[href*='accounts.google.com/SignOutOptions']", "[aria-label*='Google Account']"],
    humanGateMarkers: ["iframe[src*='recaptcha']", "#captcha-form", "form[action*='/sorry/']"],
    humanGateText: ["unusual traffic", "not a robot"],
    uploadTimeoutMs: 30000
  };
  let REG = { ...DEFAULT_REGISTRY };

  let assignedRole = "unassigned";
  let assignedNotebook = "";
  let activeJob = null;
  let lastHash = "";
  let stableTicks = 0;
  let baselineBlocks = new WeakSet();
  let baselineCanvasText = "";

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  // Expected, recoverable failures (extension context invalidated after an update, a selector
  // from a newer registry this page rejects) are logged with their call site, never swallowed.
  function noteIgnored(where) {
    return (err) => console.debug(`[GOOGLE-DAGI] ${where}:`, (err && err.message) || err);
  }

  function applyRegistry(reg) {
    if (reg && typeof reg === "object" && reg.version) REG = { ...DEFAULT_REGISTRY, ...reg };
  }

  try {
    chrome.storage?.local?.get(["dfSelectorRegistry"]).then((s) => applyRegistry(s && s.dfSelectorRegistry)).catch(noteIgnored("restore cached registry"));
  } catch (err) {
    noteIgnored("storage unavailable")(err);
  }

  function post(payload) {
    try {
      chrome.runtime.sendMessage({ source: "aimode_content", role: assignedRole, ...payload });
    } catch (err) {
      noteIgnored(`post ${payload && payload.type}`)(err);
    }
  }

  function stampHud(label, state = "idle") {
    let badge = document.getElementById("df-aimode-hud");
    if (!badge) {
      badge = document.createElement("div");
      badge.id = "df-aimode-hud";
      document.body.appendChild(badge);
    }
    const palette = {
      primed:    { bg: "#052e16", fg: "#4ade80", border: "#22c55e" },
      streaming: { bg: "#1e1b4b", fg: "#c084fc", border: "#a855f7" },
      warn:      { bg: "#451a03", fg: "#fbbf24", border: "#f59e0b" },
      idle:      { bg: "#090d16", fg: "#38bdf8", border: "#38bdf8" }
    }[state] || { bg: "#090d16", fg: "#38bdf8", border: "#38bdf8" };
    badge.style.cssText = `position:fixed;bottom:14px;right:14px;z-index:2147483647;background:${palette.bg};color:${palette.fg};border:1px solid ${palette.border};border-radius:8px;padding:6px 12px;font:600 11px monospace;box-shadow:0 6px 18px rgba(0,0,0,0.45);transition:all 0.2s ease;`;
    badge.textContent = label;
  }

  // ---------- DOM helpers (pierce open shadow roots) ----------
  function* walkRoots(root) {
    yield root;
    const all = root.querySelectorAll("*");
    for (const el of all) {
      if (el.shadowRoot) yield* walkRoots(el.shadowRoot);
    }
  }

  function qsAllDeep(selector, root = document) {
    const out = [];
    for (const r of walkRoots(root)) {
      try { out.push(...r.querySelectorAll(selector)); } catch (err) { noteIgnored(`invalid selector ${selector}`)(err); }
    }
    return out;
  }

  function firstDeep(selectors, { visible = true, root = document } = {}) {
    for (const sel of selectors) {
      for (const el of qsAllDeep(sel, root)) {
        if (!visible || isVisible(el)) return el;
      }
    }
    return null;
  }

  function isVisible(el) {
    if (!el || !el.isConnected) return false;
    if (el.offsetParent !== null) return true;
    const st = getComputedStyle(el);
    return st.position === "fixed" && st.display !== "none" && st.visibility !== "hidden";
  }

  function labelOf(el) {
    return [el.getAttribute("aria-label"), el.getAttribute("title"), (el.innerText || el.textContent || "").trim().split("\n")[0]]
      .filter(Boolean).join(" ").toLowerCase();
  }

  function findClickableByText(texts, { exact = false, root = document } = {}) {
    const candidates = qsAllDeep("button, [role='button'], [role='menuitem'], [role='menuitemradio'], [role='option'], [role='tab'], a, div[tabindex]", root);
    for (const t of texts) {
      const needle = String(t).toLowerCase();
      const hit = candidates.find((el) => {
        if (!isVisible(el)) return false;
        const lab = labelOf(el);
        if (exact) {
          const first = (el.innerText || "").trim().split("\n")[0].trim().toLowerCase();
          return first === needle || (el.getAttribute("aria-label") || "").toLowerCase() === needle;
        }
        return needle === "+" ? (el.innerText || "").trim() === "+" : lab.includes(needle);
      });
      if (hit) return hit;
    }
    return null;
  }

  function findPromptInput() {
    return firstDeep(REG.promptInput);
  }

  function promptContainer() {
    const input = findPromptInput();
    return (input && (input.closest("form, [role='search'], [data-prompt-bar]") || input.parentElement)) || document.body;
  }

  async function waitFor(predicate, timeoutMs, intervalMs = 150) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const v = predicate();
      if (v) return v;
      await sleep(intervalMs);
    }
    return predicate();
  }

  async function waitForPromptHydration(timeoutMs = 12000) {
    const existing = findPromptInput();
    if (existing) return existing;
    return new Promise((resolve) => {
      let done = false;
      const timer = setTimeout(() => {
        if (!done) {
          done = true;
          observer.disconnect();
          resolve(findPromptInput());
        }
      }, timeoutMs);
      const observer = new MutationObserver(() => {
        const found = findPromptInput();
        if (found && !done) {
          done = true;
          clearTimeout(timer);
          observer.disconnect();
          resolve(found);
        }
      });
      observer.observe(document.body || document.documentElement, { childList: true, subtree: true });
    });
  }

  // ---------- Canvas ----------
  function isCanvasModeAlreadyArmed() {
    const chips = qsAllDeep("button, [role='button'], [aria-pressed='true'], [data-selected='true']");
    return chips.some((el) => {
      if (!isVisible(el)) return false;
      const txt = (el.innerText || "").trim().toLowerCase();
      const aria = (el.getAttribute("aria-label") || "").toLowerCase();
      const pressed = el.getAttribute("aria-pressed") === "true" || el.getAttribute("data-selected") === "true";
      const isCloseChip = (REG.canvasMenuText.includes(txt) || aria.includes("remove canvas") || aria.includes("deselect canvas")) &&
        (pressed || aria.includes("remove") || el.closest("form, [role='search'], [data-prompt-bar]"));
      return Boolean(isCloseChip);
    });
  }

  async function ensureCanvasActivated() {
    if (isCanvasModeAlreadyArmed()) return true;
    const plusBtn = findClickableByText(REG.toolsButtonText);
    if (!plusBtn) return false;
    plusBtn.click();
    for (let i = 0; i < 15; i++) {
      await sleep(100);
      const canvasItem = findClickableByText(REG.canvasMenuText, { exact: true });
      if (canvasItem) {
        canvasItem.click();
        await sleep(250);
        return true;
      }
    }
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    return false;
  }

  // ---------- Notebooks & threads ----------
  function isSelectedState(el) {
    const on = (a) => el.getAttribute(a) === "true";
    return on("aria-pressed") || on("aria-selected") || on("aria-checked") || on("data-selected") ||
      Boolean(el.closest("form, [role='search'], [data-prompt-bar]"));
  }

  async function selectNotebook(name) {
    if (!name) return false;
    const exactName = [name];
    let target = findClickableByText(exactName, { exact: true });
    // Idempotent: a chip in the prompt bar or a pressed/selected item means it is already active;
    // clicking it again could toggle it off.
    if (target && isSelectedState(target)) return true;
    if (!target) {
      const picker = findClickableByText(REG.notebookPickerText);
      if (!picker) return false;
      picker.click();
      target = await waitFor(() => findClickableByText(exactName, { exact: true }), 3000);
    }
    if (!target) {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      return false;
    }
    target.click();
    await sleep(600);
    return true;
  }

  async function startNewThread(notebook) {
    const ctl = findClickableByText(REG.newThreadText);
    if (!ctl) return false;
    ctl.click();
    const input = await waitForPromptHydration(8000);
    if (!input) return false;
    if (notebook) await selectNotebook(notebook);
    return true;
  }

  // ---------- Attachments ----------
  function b64ToBytes(b64) {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function toFiles(specs) {
    return specs.map((f) => new File(f.chunks.map(b64ToBytes), f.name, { type: f.mime || "application/octet-stream", lastModified: Date.now() }));
  }

  function makeDataTransfer(files) {
    const dt = new DataTransfer();
    for (const f of files) dt.items.add(f);
    return dt;
  }

  function chipCount() {
    const root = promptContainer();
    const scope = root === document.body ? document : root;
    const seen = new Set();
    for (const sel of REG.attachmentChip) for (const el of qsAllDeep(sel, scope)) if (isVisible(el)) seen.add(el);
    return seen.size;
  }

  function uploadBusy() {
    const root = promptContainer();
    const scope = root === document.body ? document : root;
    return REG.uploadBusy.some((sel) => qsAllDeep(sel, scope).some(isVisible));
  }

  async function waitForUploads(expectedChips, timeoutMs) {
    const deadline = Date.now() + timeoutMs;
    let calm = 0;
    while (Date.now() < deadline) {
      if (chipCount() >= expectedChips && !uploadBusy()) {
        calm += 1;
        if (calm >= 2) return true;
      } else {
        calm = 0;
      }
      await sleep(250);
    }
    return false;
  }

  function viaFileInput(files) {
    const input = firstDeep(REG.fileInput, { visible: false });
    if (!input) return false;
    const accepted = files.length > 1 && !input.multiple ? files.slice(0, 1) : files;
    input.files = makeDataTransfer(accepted).files; // never input.click(): that would open the OS picker
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
    return accepted.length === files.length;
  }

  function viaDrop(files) {
    const target = promptContainer();
    if (!target) return false;
    const dt = makeDataTransfer(files);
    for (const type of ["dragenter", "dragover", "drop"]) {
      target.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: dt }));
    }
    target.dispatchEvent(new DragEvent("dragleave", { bubbles: true, cancelable: true, dataTransfer: dt }));
    return true;
  }

  function viaPaste(files) {
    const input = findPromptInput();
    if (!input) return false;
    input.focus();
    const dt = makeDataTransfer(files);
    input.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData: dt }));
    return true;
  }

  async function attachFiles(specs) {
    const files = toFiles(specs);
    const timeout = Number(REG.uploadTimeoutMs) || 30000;
    const perMethod = Math.max(1500, Math.floor(timeout / 3));
    const before = chipCount();
    for (const [method, fn] of [["file-input", viaFileInput], ["drop", viaDrop], ["paste", viaPaste]]) {
      let fired = false;
      try { fired = fn(files); } catch (_) { fired = false; }
      if (!fired) continue;
      if (await waitForUploads(before + files.length, perMethod)) {
        return { ok: true, method, chips: chipCount() - before };
      }
      if (chipCount() > before) {
        // Partial: the page took some files; do not re-send through another method (duplicates).
        return { ok: false, method, chips: chipCount() - before, reason: "partial-or-still-uploading" };
      }
    }
    return { ok: false, method: "none", chips: chipCount() - before, reason: "no-method-produced-chips" };
  }

  // ---------- Prompt submit ----------
  function setPromptText(inputEl, text) {
    inputEl.focus();
    if (typeof inputEl.value === "string") {
      const proto = inputEl instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
      if (setter) setter.call(inputEl, text);
      else inputEl.value = text;
      inputEl.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: text }));
      return;
    }
    const sel = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(inputEl);
    sel.removeAllRanges();
    sel.addRange(range);
    const inserted = document.execCommand && document.execCommand("insertText", false, text);
    if (!inserted || (inputEl.textContent || "") !== text) {
      inputEl.textContent = text;
      inputEl.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: text }));
    }
  }

  function snapshotBaselineBlocks() {
    baselineBlocks = new WeakSet();
    for (const sel of REG.responseCode) for (const el of qsAllDeep(sel)) baselineBlocks.add(el);
    const pane = firstDeep(REG.canvasPane);
    baselineCanvasText = pane ? (pane.innerText || "").trim() : "";
  }

  async function injectAndSubmit(job) {
    const inputEl = await waitForPromptHydration(10000);
    if (!inputEl) return false;
    if (job.useCanvas) await ensureCanvasActivated();

    let text = job.prompt;
    if (Array.isArray(job.attachments) && job.attachments.length) {
      stampHud(`ATTACHING ${job.attachments.length} FILE(S) [${assignedRole.toUpperCase()}]`, "streaming");
      const res = await attachFiles(job.attachments);
      post({ type: "ATTACH_RESULT", msgId: job.msgId, nodeId: job.nodeId || "", content: JSON.stringify({ ...res, files: job.attachments.map((f) => f.name) }) });
      if (res.ok && job.compactPrompt) text = job.compactPrompt;
    }

    snapshotBaselineBlocks();
    setPromptText(findPromptInput() || inputEl, text);
    await sleep(250);
    const sendBtn = firstDeep(REG.sendButton);
    if (sendBtn && !sendBtn.disabled) {
      sendBtn.click();
    } else {
      (findPromptInput() || inputEl).dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true }));
    }
    // Arm capture only after submit, so nothing on the page during upload can be mistaken for the answer.
    lastHash = "";
    stableTicks = 0;
    activeJob = job;
    return true;
  }

  function extractCanvasOrCodePayload() {
    const canvasPane = firstDeep(REG.canvasPane);
    if (canvasPane) {
      const txt = (canvasPane.innerText || "").trim();
      if (txt.length >= 16 && txt !== baselineCanvasText) return { text: txt, el: canvasPane };
    }
    const blocks = [];
    for (const sel of REG.responseCode) for (const el of qsAllDeep(sel)) if (!blocks.includes(el)) blocks.push(el);
    for (let i = blocks.length - 1; i >= 0; i--) {
      const el = blocks[i];
      if (baselineBlocks.has(el)) continue; // produced before this job: stale
      if (el.dataset.dfClaimed) continue;
      let raw = (el.innerText || "").trim();
      raw = raw.replace(/^(rust|python|typescript|javascript|html|json|toml|bash|sh)\s*\nCopy code\s*\n/i, "");
      if (raw.length < 16) continue;
      if (raw.includes("DAG_NODE_ASSIGNMENT::") || raw.includes("SELF_HEAL_REPAIR::")) continue;
      return { text: raw, el };
    }
    return null;
  }

  // ---------- Recon ----------
  function describe(el) {
    const data = {};
    for (const a of el.attributes) if (a.name.startsWith("data-") && a.value.length <= 80) data[a.name] = a.value;
    return {
      tag: el.tagName,
      role: el.getAttribute("role") || "",
      aria: el.getAttribute("aria-label") || "",
      title: el.getAttribute("title") || "",
      text: (el.innerText || "").trim().split("\n")[0].slice(0, 80),
      type: el.getAttribute("type") || "",
      accept: el.getAttribute("accept") || "",
      multiple: Boolean(el.multiple),
      visible: isVisible(el),
      inShadow: el.getRootNode() !== document,
      data
    };
  }

  function collectRecon(phase) {
    const sel = "button, [role='button'], [role='menuitem'], [role='menuitemradio'], [role='option'], [role='tab'], input, textarea, [contenteditable='true'], a[href*='notebook']";
    const els = new Set();
    for (const rootSel of REG.reconRoots) for (const root of qsAllDeep(rootSel)) for (const el of qsAllDeep(sel, root)) els.add(el);
    for (const el of qsAllDeep("input[type='file']")) els.add(el);
    return Array.from(els).slice(0, 400).map((el) => ({ phase, ...describe(el) }));
  }

  async function runRecon() {
    await waitForPromptHydration(8000);
    const elements = collectRecon("idle");
    const tools = findClickableByText(REG.toolsButtonText);
    if (tools) {
      tools.click();
      await sleep(600);
      elements.push(...collectRecon("tools-menu-open"));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      tools.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      await sleep(200);
    }
    post({ type: "RECON_DUMP", content: JSON.stringify({ url: location.href, registryVersion: REG.version, elements }) });
    stampHud(`RECON SENT [${assignedRole.toUpperCase()}] ${elements.length} EL`, "idle");
  }

  // ---------- Auth and human gates ----------
  // signedIn: true (account marker), false (sign-in link), null (neither: selectors unverified).
  // A gate is a captcha or unusual-traffic page; its text is only trusted when the AI Mode prompt
  // is absent, so an answer that merely mentions "unusual traffic" never pauses the swarm.
  function probeAuth() {
    let humanGate = "";
    if (location.pathname.startsWith("/sorry")) {
      humanGate = "unusual-traffic page";
    } else if (REG.humanGateMarkers.some((sel) => qsAllDeep(sel).length > 0)) {
      humanGate = "captcha";
    } else if (!findPromptInput()) {
      const body = (document.body && (document.body.innerText || document.body.textContent) || "").toLowerCase();
      humanGate = REG.humanGateText.find((t) => body.includes(String(t).toLowerCase())) || "";
    }
    let signedIn = null;
    if (firstDeep(REG.accountMarker, { visible: false })) signedIn = true;
    else if (firstDeep(REG.signInLink, { visible: false })) signedIn = false;
    return { signedIn, humanGate };
  }

  let lastReportedGate = "";
  function reportAuth(state) {
    lastReportedGate = state.humanGate;
    post({ type: "AUTH_STATE", content: JSON.stringify(state) });
  }

  // ---------- Notebook provisioning ----------
  class StepError extends Error {
    constructor(step, message) {
      super(message);
      this.step = step;
    }
  }

  function need(value, step, message) {
    if (!value) throw new StepError(step, message);
    return value;
  }

  function dialogRoot() {
    const dialogs = qsAllDeep("[role='dialog'], dialog[open]").filter(isVisible);
    return dialogs.length ? dialogs[dialogs.length - 1] : document;
  }

  function valueOf(el) {
    return typeof el.value === "string" ? el.value : (el.innerText || el.textContent || "");
  }

  function normalizeInstructions(text) {
    return String(text || "").replace(/\r\n/g, "\n").replace(/\s+$/, "");
  }

  async function sha256Text(text) {
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
    return Array.from(new Uint8Array(digest)).map((b) => b.toString(16).padStart(2, "0")).join("");
  }

  // Mirrors provision::source_matches in dagi-core.
  function sourceMatches(local, seen) {
    const a = String(local).toLowerCase();
    const b = String(seen).trim().toLowerCase();
    const dot = a.lastIndexOf(".");
    return a === b || (dot > 0 && a.slice(0, dot) === b);
  }

  function sourceItems() {
    const seen = new Set();
    const out = [];
    for (const sel of REG.sourceItem) {
      for (const el of qsAllDeep(sel)) {
        if (seen.has(el) || !isVisible(el)) continue;
        seen.add(el);
        const name = el.getAttribute("data-source-name") || (el.innerText || "").trim().split("\n")[0].trim();
        if (name) out.push({ el, name });
      }
    }
    return out;
  }

  function listedSources() {
    return sourceItems().map((s) => s.name);
  }

  function escapeKey() {
    const target = dialogRoot();
    for (const t of target === document ? [document] : [target, document]) {
      t.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true }));
    }
  }

  async function openOrCreateNotebook(name) {
    const nav = findClickableByText(REG.notebooksNavText);
    if (nav) {
      nav.click();
      await sleep(400);
    }
    const existing = await waitFor(() => findClickableByText([name], { exact: true }), 2500);
    if (existing) {
      existing.click();
      await sleep(600);
      return false;
    }
    need(findClickableByText(REG.newNotebookText), "create-notebook", "no new-notebook control").click();
    const title = need(await waitFor(() => firstDeep(REG.notebookTitleInput), 4000), "notebook-title", "no notebook title input");
    setPromptText(title, name);
    await sleep(200);
    const confirm = findClickableByText(REG.saveText, { exact: true, root: dialogRoot() });
    if (confirm) confirm.click();
    else title.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true }));
    await sleep(800);
    return true;
  }

  async function openInstructionsEditor() {
    need(findClickableByText(REG.notebookMoreText), "notebook-more", "no notebook menu").click();
    const edit = need(await waitFor(() => findClickableByText(REG.editInstructionsText), 2500), "edit-instructions", "no edit-instructions item");
    edit.click();
    return need(await waitFor(() => firstDeep(REG.instructionsInput), 4000), "instructions-input", "no instructions editor");
  }

  async function writeInstructions(text) {
    const box = await openInstructionsEditor();
    if (normalizeInstructions(valueOf(box)) !== normalizeInstructions(text)) setPromptText(box, text);
    await sleep(150);
    need(findClickableByText(REG.saveText, { exact: true, root: dialogRoot() }), "save-instructions", "no save button").click();
    await waitFor(() => !isVisible(box), 3000);
  }

  async function readInstructions() {
    const box = await openInstructionsEditor();
    const text = valueOf(box);
    escapeKey();
    await waitFor(() => !isVisible(box), 2000);
    return text;
  }

  async function removeSource(name) {
    const item = sourceItems().find((s) => sourceMatches(name, s.name));
    if (!item) return;
    const btn = need(findClickableByText(REG.removeSourceText, { root: item.el }), "remove-source", `no remove control for ${name}`);
    btn.click();
    await sleep(250);
    const dialog = dialogRoot();
    if (dialog !== document) {
      const confirm = findClickableByText(REG.confirmText, { exact: true, root: dialog });
      if (confirm) confirm.click();
    }
    need(await waitFor(() => !listedSources().some((s) => sourceMatches(name, s)), 4000), "remove-source", `${name} is still listed`);
  }

  async function uploadSources(specs) {
    const missing = specs.filter((f) => !listedSources().some((s) => sourceMatches(f.name, s)));
    if (!missing.length) return;
    need(findClickableByText(REG.addSourcesText), "add-sources", "no add-sources control").click();
    await sleep(400);
    const scope = dialogRoot();
    const input = firstDeep(REG.fileInput, { visible: false, root: scope }) || firstDeep(REG.fileInput, { visible: false });
    // A single-file input takes one source per round; the rest follow in the next round.
    const batch = input && !input.multiple ? missing.slice(0, 1) : missing;
    const files = toFiles(batch);
    if (input) {
      input.files = makeDataTransfer(files).files; // never input.click(): it opens the OS picker
      input.dispatchEvent(new Event("input", { bubbles: true }));
      input.dispatchEvent(new Event("change", { bubbles: true }));
    } else {
      const target = scope === document ? document.body : scope;
      const dt = makeDataTransfer(files);
      for (const type of ["dragenter", "dragover", "drop"]) {
        target.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer: dt }));
      }
    }
    const timeout = Number(REG.uploadTimeoutMs) || 30000;
    const done = await waitFor(() => batch.every((f) => listedSources().some((s) => sourceMatches(f.name, s))), timeout, 250);
    need(done, "upload-sources", "uploaded sources did not appear");
    if (batch.length < missing.length) await uploadSources(specs);
  }

  const runningProvisions = new Set();

  async function provisionNotebook(job) {
    const result = { ok: false, step: "start", created: false, instructionsSha: "", sources: [], error: "" };
    try {
      const auth = probeAuth();
      if (auth.humanGate) {
        reportAuth(auth);
        throw new StepError("human-gate", auth.humanGate);
      }
      result.step = "open-notebook";
      stampHud(`PROVISIONING ${job.notebook}`, "warn");
      result.created = await openOrCreateNotebook(need(job.notebook, "open-notebook", "job has no notebook name"));
      if (job.setInstructions !== false && job.instructions) {
        result.step = "write-instructions";
        await writeInstructions(job.instructions);
      }
      result.step = "remove-sources";
      for (const name of job.removeSources || []) await removeSource(name);
      result.step = "upload-sources";
      await uploadSources(job.files || []);
      result.step = "read-back";
      result.instructionsSha = await sha256Text(normalizeInstructions(await readInstructions()));
      result.sources = listedSources();
      result.ok = true;
      result.step = "done";
      stampHud(`PROVISIONED ${job.notebook}`, "primed");
    } catch (err) {
      if (err instanceof StepError) result.step = err.step;
      result.error = (err && err.message) || String(err);
      result.sources = listedSources();
      stampHud(`PROVISION FAIL ${result.step}`, "warn");
    }
    post({ type: "NOTEBOOK_PROVISIONED", msgId: job.msgId, nodeId: job.role || "", content: JSON.stringify(result) });
  }

  // ---------- Priming ----------
  async function primeTabSequence(role, armCanvas, notebook) {
    assignedRole = role || assignedRole;
    assignedNotebook = notebook || "";
    stampHud(`PRIMING [${assignedRole.toUpperCase()}]...`, "warn");
    const inputEl = await waitForPromptHydration(12000);
    if (!inputEl) {
      stampHud(`PRIMED FAIL [${assignedRole.toUpperCase()}]: NO INPUT`, "warn");
      return;
    }
    const notebookSelected = assignedNotebook ? await selectNotebook(assignedNotebook) : false;
    let canvasArmed = false;
    if (armCanvas) canvasArmed = await ensureCanvasActivated();
    (findPromptInput() || inputEl).focus();
    const nb = assignedNotebook ? ` | NB ${notebookSelected ? "ON" : "MISS"}` : "";
    const label = armCanvas
      ? `PRIMED [${assignedRole.toUpperCase()}] | CANVAS ${canvasArmed ? "ARMED" : "STANDBY"}${nb}`
      : `PRIMED [${assignedRole.toUpperCase()}] | ARCHITECT READY${nb}`;
    stampHud(label, "primed");
    post({ type: "TAB_PRIMED", canvasArmed, content: JSON.stringify({ notebook: assignedNotebook, notebookSelected }) });
  }

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || !msg.type) return;
    if (msg.type === "SELECTOR_REGISTRY") {
      applyRegistry(msg.registry);
      return;
    }
    if (msg.type === "PRIME_TAB") {
      applyRegistry(msg.registry);
      primeTabSequence(msg.role, Boolean(msg.armCanvas), msg.notebook || "");
      return;
    }
    if (msg.type === "ASSIGN_ROLE") {
      assignedRole = msg.role || assignedRole;
      applyRegistry(msg.registry);
      stampHud(`UTILITY TAB [${assignedRole.toUpperCase()}]`, "idle");
      return;
    }
    if (msg.type === "AUTH_PROBE") {
      waitForPromptHydration(6000).then(() => reportAuth(probeAuth()));
      return;
    }
    if (msg.type === "PROVISION_NOTEBOOK") {
      // A re-delivery while the same job is still running (background resumes after a page
      // load) must not start a second, concurrent run.
      if (runningProvisions.has(msg.msgId)) return;
      runningProvisions.add(msg.msgId);
      provisionNotebook(msg).finally(() => runningProvisions.delete(msg.msgId));
      return;
    }
    if (msg.type === "RECON_DUMP") {
      assignedRole = msg.role || assignedRole;
      runRecon();
      return;
    }
    if (msg.type === "NEW_THREAD") {
      startNewThread(msg.notebook || assignedNotebook).then((ok) => sendResponse(Boolean(ok)));
      return true; // async response
    }
    if (msg.type === "DISPATCH_PROMPT") {
      assignedRole = msg.role || assignedRole;
      activeJob = null;
      stampHud(`STREAMING [${assignedRole.toUpperCase()}]: ${msg.nodeId || "ARCHITECT"}`, "streaming");
      injectAndSubmit(msg).then((ok) => {
        if (!ok) {
          stampHud(`DISPATCH FAIL [${assignedRole.toUpperCase()}]: NO INPUT`, "warn");
          post({ type: "DISPATCH_FAILED", msgId: msg.msgId, nodeId: msg.nodeId || "", content: "prompt input not found" });
        }
      });
    }
  });

  // One capture check. Under the CDP bridge the cockpit calls it through __dfTick (hidden tabs
  // throttle timers); the extension path keeps the timer.
  function captureTick() {
    if (!activeJob) return;
    const stopBtn = firstDeep(REG.stopButton);
    if (stopBtn) {
      stableTicks = 0;
      return;
    }
    const candidate = extractCanvasOrCodePayload();
    if (!candidate) return;
    const text = candidate.text;
    const sig = `${text.length}:${text.slice(0, 64)}:${text.slice(-64)}`;
    if (sig === lastHash) {
      stableTicks += 1;
    } else {
      lastHash = sig;
      stableTicks = 0;
    }
    if (stableTicks >= 3) {
      const completed = activeJob;
      activeJob = null;
      if (candidate.el && candidate.el.dataset) candidate.el.dataset.dfClaimed = completed.msgId || "1";
      stampHud(`PRIMED [${(completed.role || assignedRole).toUpperCase()}] | IDLE`, "primed");
      post({ type: "RESPONSE_CAPTURED", msgId: completed.msgId, role: completed.role || assignedRole, nodeId: completed.nodeId || "", content: text });
    }
  }
  window.__dfTick = captureTick;
  setInterval(() => {
    if (!window.__dfExternalTick) captureTick();
  }, 400);

  // A gate can appear mid-run (captcha after many prompts): report changes from any assigned tab.
  setInterval(() => {
    if (assignedRole === "unassigned") return;
    const state = probeAuth();
    if (state.humanGate !== lastReportedGate) reportAuth(state);
  }, 5000);

  stampHud("AI MODE + CANVAS BRIDGE STANDBY (v14)", "idle");
})();
