const HOST_NAME = "com.googledagi.cockpit";
const AI_MODE_URL = "https://www.google.com/search?udm=50&hl=en&sourceid=chrome&ie=UTF-8";
const ATTACH_WAIT_MS = 20000;
let nativePort = null;
let roleTabMap = {}; // roleKey -> tabId
let tabRoleMap = {}; // tabId -> roleKey
let primedRoles = new Set();
let selectorRegistry = null; // pushed by the cockpit (SELECTOR_REGISTRY), cached in storage
let notebookMap = {}; // notebook role slug -> notebook name (NOTEBOOK_MAP)
const staged = new Map(); // forMsgId -> { manifest, files: Map(attId -> entry) }

// Failures that are expected and safe to continue past (tab closed mid-send, cockpit not running,
// content script already injected) are logged with their call site instead of being swallowed.
function noteIgnored(where) {
  return (err) => console.debug(`[GOOGLE-DAGI] ${where}:`, (err && err.message) || err);
}

chrome.storage.local.get(["dfSelectorRegistry", "dfNotebookMap"]).then((saved) => {
  if (saved && saved.dfSelectorRegistry) selectorRegistry = saved.dfSelectorRegistry;
  if (saved && saved.dfNotebookMap) notebookMap = saved.dfNotebookMap;
}).catch(noteIgnored("restore cached registry"));

function notebookRoleFor(role) {
  const r = String(role || "").toLowerCase();
  if (r === "architect") return "architect";
  if (r.startsWith("reviewer")) return "reviewer";
  if (r.startsWith("researcher")) return "researcher";
  if (r.startsWith("visual-qa")) return "visual-qa";
  if (r.startsWith("healer")) return "healer";
  return "worker";
}

function notebookFor(role) {
  return notebookMap[notebookRoleFor(role)] || "";
}

function b64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

async function sha256Hex(chunksB64) {
  const parts = chunksB64.map(b64ToBytes);
  const total = parts.reduce((n, p) => n + p.length, 0);
  const all = new Uint8Array(total);
  let off = 0;
  for (const p of parts) { all.set(p, off); off += p.length; }
  const digest = await crypto.subtle.digest("SHA-256", all);
  return { size: total, hex: Array.from(new Uint8Array(digest)).map((b) => b.toString(16).padStart(2, "0")).join("") };
}

function stagedFor(forMsgId) {
  let s = staged.get(forMsgId);
  if (!s) {
    s = { manifest: null, files: new Map(), createdAt: Date.now() };
    staged.set(forMsgId, s);
  }
  return s;
}

async function handleAttachFrame(msg) {
  const s = stagedFor(msg.forMsgId);
  if (msg.type === "ATTACH_MANIFEST") {
    s.manifest = msg;
    return;
  }
  if (msg.type === "ATTACH_BEGIN") {
    s.files.set(msg.attId, { meta: msg, chunks: new Array(msg.chunks), done: false, error: "" });
    return;
  }
  const entry = s.files.get(msg.attId);
  if (!entry) return;
  if (msg.type === "ATTACH_CHUNK") {
    if (msg.seq >= 0 && msg.seq < entry.chunks.length) entry.chunks[msg.seq] = msg.data;
    return;
  }
  if (msg.type === "ATTACH_END") {
    const missing = entry.chunks.findIndex((c) => typeof c !== "string");
    if (missing !== -1) {
      entry.error = `missing chunk ${missing}`;
    } else {
      const { size, hex } = await sha256Hex(entry.chunks);
      if (size !== entry.meta.size) entry.error = `size ${size} != ${entry.meta.size}`;
      else if (hex !== entry.meta.sha256) entry.error = "sha256 mismatch";
    }
    entry.done = true;
    sendToRust({ type: "ATTACH_STAGED", msgId: msg.forMsgId, content: entry.error || "ok", nodeId: entry.meta.name });
  }
}

async function collectStaged(msgId) {
  const s = staged.get(msgId);
  if (!s || !s.manifest) return null;
  const expected = (s.manifest.attachments || []).map((a) => a.id);
  const deadline = Date.now() + ATTACH_WAIT_MS;
  while (Date.now() < deadline) {
    if (expected.every((id) => s.files.get(id)?.done)) break;
    await new Promise((r) => setTimeout(r, 100));
  }
  const files = [];
  const errors = [];
  for (const id of expected) {
    const e = s.files.get(id);
    if (!e || !e.done) errors.push(`${id}: not received`);
    else if (e.error) errors.push(`${e.meta.name}: ${e.error}`);
    else files.push({ name: e.meta.name, mime: e.meta.mime, size: e.meta.size, chunks: e.chunks });
  }
  staged.delete(msgId);
  return { manifest: s.manifest, files, errors };
}

// Drop staging older than 5 minutes (cockpit restarted mid-dispatch, etc.).
setInterval(() => {
  const cutoff = Date.now() - 5 * 60 * 1000;
  for (const [k, v] of staged) if (v.createdAt < cutoff) staged.delete(k);
}, 60000);

function connectNativeHost() {
  if (nativePort) return;
  try {
    nativePort = chrome.runtime.connectNative(HOST_NAME);
    nativePort.onMessage.addListener((msg) => { handleNativeMessage(msg).catch(noteIgnored(`native message ${msg && msg.type}`)); });
    nativePort.onDisconnect.addListener(() => {
      nativePort = null;
      setTimeout(connectNativeHost, 1500);
    });
    sendToRust({ type: "BRIDGE_HANDSHAKE", roles: Array.from(primedRoles) });
  } catch (err) {
    nativePort = null;
    setTimeout(connectNativeHost, 2500);
  }
}

async function handleNativeMessage(msg) {
  if (!msg || !msg.type) return;
  if (msg.type.startsWith("ATTACH_")) {
    await handleAttachFrame(msg);
  } else if (msg.type === "SELECTOR_REGISTRY") {
    selectorRegistry = msg.registry || null;
    await chrome.storage.local.set({ dfSelectorRegistry: selectorRegistry });
    for (const tabId of Object.values(roleTabMap)) {
      chrome.tabs.sendMessage(tabId, { type: "SELECTOR_REGISTRY", registry: selectorRegistry }).catch(noteIgnored("push registry to tab"));
    }
  } else if (msg.type === "NOTEBOOK_MAP") {
    notebookMap = msg.notebooks || {};
    await chrome.storage.local.set({ dfNotebookMap: notebookMap });
  } else if (msg.type === "RECON_REQUEST") {
    const roles = msg.role && msg.role !== "system" ? [msg.role] : Object.keys(roleTabMap);
    for (const role of roles) {
      const tabId = roleTabMap[role];
      if (tabId) chrome.tabs.sendMessage(tabId, { type: "RECON_DUMP", role }).catch(noteIgnored(`recon ${role}`));
    }
  } else if (msg.type === "PRIME_SWARM_TABS" || msg.type === "ENSURE_SWARM_TABS") {
    await primeSwarmTabs(msg.workerCount || 3, msg.useCanvas !== false);
  } else if (msg.type === "DISPATCH_PROMPT") {
    await dispatchToRoleTab(msg);
  }
}

function sendToRust(payload) {
  if (!nativePort) connectNativeHost();
  if (nativePort) {
    try { nativePort.postMessage(payload); } catch (err) { noteIgnored("post to cockpit")(err); }
  }
}

function waitForTabComplete(tabId, timeoutMs = 15000) {
  return new Promise((resolve) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        chrome.tabs.onUpdated.removeListener(listener);
        resolve(false);
      }
    }, timeoutMs);

    function listener(updatedId, info) {
      if (updatedId === tabId && info.status === "complete" && !settled) {
        settled = true;
        clearTimeout(timer);
        chrome.tabs.onUpdated.removeListener(listener);
        resolve(true);
      }
    }

    chrome.tabs.get(tabId, (tab) => {
      if (tab && tab.status === "complete" && !settled) {
        settled = true;
        clearTimeout(timer);
        resolve(true);
      } else {
        chrome.tabs.onUpdated.addListener(listener);
      }
    });
  });
}

async function ensureAndPrimeSingleRole(role, armCanvas, makeActive, forceReload = false) {
  let tabId = roleTabMap[role];
  let exists = false;
  if (tabId) {
    try {
      const t = await chrome.tabs.get(tabId);
      if (t && t.id) {
        exists = true;
        if (forceReload || !t.url || !t.url.includes("udm=50")) {
          await chrome.tabs.update(tabId, { url: AI_MODE_URL });
        }
      }
    } catch (err) {
      noteIgnored(`tab ${tabId} for ${role} is gone; opening a new one`)(err);
    }
  }

  if (!exists) {
    const created = await chrome.tabs.create({ url: AI_MODE_URL, active: makeActive });
    tabId = created.id;
    roleTabMap[role] = tabId;
    tabRoleMap[tabId] = role;
  } else if (makeActive) {
    await chrome.tabs.update(tabId, { active: true });
  }

  await waitForTabComplete(tabId);
  try {
    await chrome.scripting.executeScript({ target: { tabId }, files: ["content.js"] });
  } catch (err) {
    noteIgnored(`inject content.js into ${role}`)(err);
  }

  for (let attempt = 0; attempt < 6; attempt++) {
    try {
      await chrome.tabs.sendMessage(tabId, {
        type: "PRIME_TAB",
        role,
        armCanvas: armCanvas && role !== "architect",
        notebook: notebookFor(role),
        registry: selectorRegistry
      });
      return tabId;
    } catch (_) {
      await new Promise((r) => setTimeout(r, 400));
    }
  }
  return tabId;
}

async function primeSwarmTabs(workerCount, armCanvas) {
  primedRoles.clear();
  const roles = ["architect"];
  for (let i = 1; i <= workerCount; i++) {
    roles.push(`worker-${i}`);
  }
  for (let idx = 0; idx < roles.length; idx++) {
    await ensureAndPrimeSingleRole(roles[idx], armCanvas, idx === 0);
  }
}

async function tabAlive(tabId) {
  if (!tabId) return false;
  try {
    const t = await chrome.tabs.get(tabId);
    return Boolean(t && t.id);
  } catch (_) {
    return false;
  }
}

async function requestFreshThread(role, useCanvas) {
  const tabId = roleTabMap[role];
  let ok = false;
  try {
    ok = await chrome.tabs.sendMessage(tabId, { type: "NEW_THREAD", notebook: notebookFor(role) });
  } catch (_) {
    ok = false;
  }
  if (!ok) {
    // No in-page "new thread" control: reload AI Mode and re-prime (re-selects the notebook).
    await ensureAndPrimeSingleRole(role, useCanvas, false, true);
    await new Promise((r) => setTimeout(r, 800));
  }
  sendToRust({ type: "THREAD_RESET", role, content: ok ? "in-page" : "reload" });
}

async function dispatchToRoleTab(msg) {
  const role = msg.role || "architect";
  if (!(await tabAlive(roleTabMap[role]))) {
    await ensureAndPrimeSingleRole(role, Boolean(msg.useCanvas), false);
    await new Promise((r) => setTimeout(r, 800));
  }

  const bundle = msg.msgId ? await collectStaged(msg.msgId) : null;
  const outgoing = { ...msg, attachments: [], compactPrompt: "" };
  if (bundle) {
    if (bundle.manifest.freshThread) await requestFreshThread(role, Boolean(msg.useCanvas));
    if (bundle.errors.length) {
      sendToRust({ type: "ATTACH_RESULT", msgId: msg.msgId, role, nodeId: msg.nodeId || "", content: JSON.stringify({ ok: false, stage: "transport", errors: bundle.errors }) });
    } else {
      outgoing.attachments = bundle.files;
      outgoing.compactPrompt = bundle.manifest.compactPrompt || "";
    }
  }

  try {
    await chrome.tabs.sendMessage(roleTabMap[role], outgoing);
  } catch (_) {
    await ensureAndPrimeSingleRole(role, Boolean(msg.useCanvas), false);
    await new Promise((r) => setTimeout(r, 800));
    chrome.tabs.sendMessage(roleTabMap[role], outgoing).catch(noteIgnored(`dispatch to ${role}`));
  }
}

chrome.tabs.onRemoved.addListener((closedTabId) => {
  const role = tabRoleMap[closedTabId];
  if (role) {
    delete roleTabMap[role];
    delete tabRoleMap[closedTabId];
    primedRoles.delete(role);
    sendToRust({ type: "TAB_CLOSED", role });
  }
});

chrome.runtime.onMessage.addListener((msg, sender) => {
  if (!msg || msg.source !== "aimode_content") return;
  const senderTabId = sender?.tab?.id || null;
  if (senderTabId && tabRoleMap[senderTabId] && !msg.role) {
    msg.role = tabRoleMap[senderTabId];
  }
  msg.tabId = senderTabId;
  if (msg.type === "TAB_PRIMED" && msg.role) {
    primedRoles.add(msg.role);
  }
  sendToRust(msg);
});

chrome.action.onClicked.addListener(() => {
  connectNativeHost();
  primeSwarmTabs(3, true);
});

chrome.runtime.onStartup.addListener(connectNativeHost);
chrome.runtime.onInstalled.addListener(connectNativeHost);
connectNativeHost();
