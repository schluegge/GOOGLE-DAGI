// Cross-file contract checks that no single compiler or test suite sees.
// Usage: node tools/ci/check-consistency.mjs <rust-defaults.json>
// (produce the JSON with: cargo run -q -p dagi-core --example dump_defaults)
import { readFileSync } from "node:fs";
import vm from "node:vm";

const root = new URL("../../", import.meta.url);
const read = (p) => readFileSync(new URL(p, root), "utf8");
const failures = [];
const check = (ok, msg) => { if (!ok) failures.push(msg); };

const background = read("extension/background.js");
const content = read("extension/content.js");
const shim = read("extension/cdp_shim.js");
const cdpBridge = read("cockpit/src/cdp_bridge.rs");
const cdpCore = read("crates/dagi-core/src/cdp.rs");
const installer = read("bootstrap/Install-GoogleDagi.ps1");
const manifest = JSON.parse(read("extension/manifest.json"));
const cargo = read("Cargo.toml");

// 1. Native host name must match between the extension and the installer.
const jsHost = /const HOST_NAME = "([^"]+)"/.exec(background)?.[1];
const psHost = /\$HostName = '([^']+)'/.exec(installer)?.[1];
check(jsHost && jsHost === psHost, `native host name mismatch: background.js=${jsHost} installer=${psHost}`);

// 2. One version everywhere.
const cargoVersion = /\[workspace\.package\][^[]*?version = "([^"]+)"/s.exec(cargo)?.[1];
check(manifest.version === cargoVersion, `manifest.json version ${manifest.version} != workspace version ${cargoVersion}`);

// 3. Manifest wires the files that exist and nothing broader than google.com.
check(manifest.background?.service_worker === "background.js", "manifest service_worker must be background.js");
check(manifest.content_scripts?.[0]?.js?.includes("content.js"), "manifest content_scripts must include content.js");
check(!("key" in manifest), "manifest.json in git must not carry a key (the installer injects a per-machine key)");
for (const hp of manifest.host_permissions ?? []) {
  check(/^https:\/\/(www\.)?google\.com\/\*$/.test(hp), `unexpected host permission: ${hp}`);
}

// 4. Selector defaults: JS mirror must equal the Rust registry (JS may add runtime-only keys).
const defaultsPath = process.argv[2];
if (!defaultsPath) {
  failures.push("pass the dump_defaults JSON path as the first argument");
} else {
  const rust = JSON.parse(readFileSync(defaultsPath, "utf8")).selectorRegistry;
  const literal = /const DEFAULT_REGISTRY = (\{[\s\S]*?\n {2}\});/.exec(content)?.[1];
  check(Boolean(literal), "DEFAULT_REGISTRY literal not found in content.js");
  if (literal) {
    const js = vm.runInNewContext(`(${literal})`);
    for (const [k, v] of Object.entries(rust)) {
      check(JSON.stringify(js[k]) === JSON.stringify(v), `selector default '${k}' differs between Rust and content.js`);
    }
    const jsOnly = Object.keys(js).filter((k) => !(k in rust));
    check(jsOnly.every((k) => k === "uploadTimeoutMs"), `content.js has keys unknown to Rust: ${jsOnly.join(", ")}`);
  }
}

// 5. No swallowed errors in the extension: every catch must log or handle (see noteIgnored).
const emptyCatch = /catch\s*\(\s*\(?\s*\w*\s*\)?\s*=>\s*\{\s*\}\s*\)|catch\s*(\(\s*\w+\s*\))?\s*\{\s*\}/;
for (const [name, src] of [["background.js", background], ["content.js", content], ["cdp_shim.js", shim]]) {
  const hit = src.split("\n").findIndex((line) => emptyCatch.test(line));
  check(hit === -1, `empty catch in extension/${name}:${hit + 1}`);
}

// 6. The attach bridge never enables Runtime and never installs bindings: both are automation
//    fingerprints, and the bridge runs in the user's own Google profile (AGENTS.md invariant 6).
for (const [name, src] of [["cockpit/src/cdp_bridge.rs", cdpBridge], ["crates/dagi-core/src/cdp.rs", cdpCore]]) {
  for (const method of ["Runtime.enable", "Runtime.addBinding", "Runtime.runIfWaitingForDebugger"]) {
    check(!src.includes(`"${method}"`), `${name} sends ${method}`);
  }
}
// The page script must reach content.js through the shim, not through bindings.
check(!shim.includes("__dfPost"), "cdp_shim.js uses a binding");

if (failures.length) {
  console.error("Consistency check FAILED:\n- " + failures.join("\n- "));
  process.exit(1);
}
console.log("Consistency check passed.");
