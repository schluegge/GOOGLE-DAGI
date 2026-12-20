// Runs first in the cockpit's isolated "dagi" world when it drives Chrome over the DevTools
// protocol (E3). It gives content.js the two chrome.runtime calls it uses. Messages wait in an
// outbox that the cockpit drains through __dfPump; nothing is exposed to the page's own
// scripts, which run in another world. (No binding: bindings need Runtime.enable, a known
// automation fingerprint.)
(() => {
  if (globalThis.__dfBoot) return;
  const MAX_OUTBOX = 500;
  const doc = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  const listeners = [];
  const outbox = [];
  let ready = false;

  function noteIgnored(where) {
    return (err) => console.debug(`[GOOGLE-DAGI] ${where}:`, (err && err.message) || err);
  }

  const runtime = {
    sendMessage(msg) {
      // A cockpit that stopped draining must not grow the page's memory without bound.
      if (outbox.length >= MAX_OUTBOX) outbox.shift();
      outbox.push(JSON.stringify(msg));
      return Promise.resolve();
    },
    onMessage: { addListener(fn) { listeners.push(fn); } }
  };
  try {
    Object.defineProperty(globalThis, "chrome", { value: { runtime }, configurable: true, writable: true });
  } catch (err) {
    noteIgnored("replace chrome object")(err);
    globalThis.chrome.runtime = runtime;
  }

  // Cockpit -> content.js. Resolves with what a listener passed to sendResponse, or null.
  globalThis.__dfDeliver = (msg) => new Promise((resolve) => {
    let settled = false;
    let pending = false;
    const respond = (value) => {
      if (settled) return;
      settled = true;
      resolve(value === undefined ? null : value);
    };
    for (const fn of listeners) {
      try {
        if (fn(msg, { id: "dagi-cockpit" }, respond) === true) pending = true;
      } catch (err) {
        noteIgnored(`listener for ${msg && msg.type}`)(err);
      }
    }
    if (!pending) respond(null);
  });

  // The cockpit polls this a few times a second: one capture check (hidden tabs throttle
  // timers, the cockpit's calls are not throttled), then everything posted since last time.
  globalThis.__dfExternalTick = true;
  globalThis.__dfPump = () => {
    if (ready && typeof globalThis.__dfTick === "function") {
      try {
        globalThis.__dfTick();
      } catch (err) {
        noteIgnored("capture check")(err);
      }
    }
    return { doc, ready, msgs: outbox.splice(0) };
  };

  // content.js needs a body: start it once the DOM exists.
  globalThis.__dfBoot = (start) => {
    const run = () => {
      start();
      ready = true;
    };
    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", run, { once: true });
    else run();
  };
})();
