//! Attaching to the user's own signed-in Chrome over the DevTools protocol (E3).
//!
//! Since Chrome 144, enabling "Allow remote debugging for this browser instance" at
//! `chrome://inspect/#remote-debugging` makes Chrome write `<user-data-dir>/DevToolsActivePort`
//! (line 1: port, line 2: `/devtools/browser/<id>`). A local client connects to
//! `ws://127.0.0.1:<port><path>` and Chrome asks the user to allow it.
//!
//! Page -> cockpit messages are polled, not pushed: the shim queues them in the isolated world
//! and the cockpit drains the queue with `Runtime.evaluate`. Bindings would need
//! `Runtime.enable`, a well-known automation fingerprint, and these tabs run in the user's
//! own Google profile; only `Page.enable` is used (document-start scripts need it).
//!
//! Everything here is pure: parsing, command shapes, event classification, the tab registry,
//! attachment staging and provisioning resume rules. The cockpit's `cdp_bridge` does the I/O.

use crate::swarm_ext::{wire, CHUNK_RAW_BYTES};
use base64::Engine as _;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Name of the isolated world the content script runs in. Page scripts cannot reach it.
pub const WORLD: &str = "dagi";
/// File Chrome writes into its user-data directory while remote debugging is allowed.
pub const ACTIVE_PORT_FILE: &str = "DevToolsActivePort";
/// Oldest Chrome with the `chrome://inspect` switch for the everyday browser.
pub const MIN_CHROME_MAJOR: u32 = 144;
pub const BACKOFF_BASE_MS: u64 = 2_000;
pub const BACKOFF_CAP_MS: u64 = 60_000;
/// Full page loads tolerated while one notebook provisioning job runs.
pub const MAX_PROVISION_RESUMES: u32 = 3;
/// Evaluated in [`WORLD`] every pump round: runs one capture check (hidden tabs throttle
/// timers) and drains the shim's outbox. `null` until the shim has started `content.js`.
pub const PUMP_EXPRESSION: &str = "globalThis.__dfPump ? globalThis.__dfPump() : null";

/// Parses `DevToolsActivePort`: a port and a `/devtools/browser/<id>` path.
pub fn parse_active_port(text: &str) -> Result<(u16, String), String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let port_line = lines.next().ok_or("DevToolsActivePort is empty")?;
    let port: u16 = port_line
        .parse()
        .map_err(|_| format!("DevToolsActivePort has no valid port: {port_line:?}"))?;
    if port == 0 {
        return Err("DevToolsActivePort names port 0".into());
    }
    let path = lines
        .next()
        .ok_or("DevToolsActivePort has no browser path (Chrome older than 144?)")?;
    let id = path
        .strip_prefix("/devtools/browser/")
        .ok_or_else(|| format!("unexpected browser path {path:?}"))?;
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("unexpected browser id in {path:?}"));
    }
    Ok((port, path.to_string()))
}

/// The browser endpoint, always on the IPv4 loopback address.
pub fn ws_url(port: u16, path: &str) -> String {
    format!("ws://127.0.0.1:{port}{path}")
}

/// Accepts only plain `ws://` URLs on a loopback host (invariant 6: loopback only).
pub fn is_loopback_ws(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("ws://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, tail)) if tail.is_empty() || tail.starts_with(':') => h,
            _ => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Chrome's default user-data directory for `os` (`std::env::consts::OS`).
pub fn default_user_data_dir(os: &str, env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let non_empty = |k: &str| env(k).filter(|v| !v.is_empty());
    match os {
        "windows" => non_empty("LOCALAPPDATA").map(|base| {
            Path::new(&base)
                .join("Google")
                .join("Chrome")
                .join("User Data")
        }),
        "macos" => non_empty("HOME").map(|h| {
            Path::new(&h)
                .join("Library")
                .join("Application Support")
                .join("Google")
                .join("Chrome")
        }),
        _ => non_empty("HOME").map(|h| Path::new(&h).join(".config").join("google-chrome")),
    }
}

/// Major version from a Chrome version string such as `146.0.7680.31`.
pub fn chrome_major(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

/// Whether a tab still shows the start page. For AI Mode that means `udm=50` is in the URL
/// (as `background.js` checks); for any other start URL, the same address before `?`/`#`.
pub fn is_home(url: &str, start_url: &str) -> bool {
    if start_url.contains("udm=50") {
        return url.contains("udm=50");
    }
    let base = start_url.split(['?', '#']).next().unwrap_or("");
    !base.is_empty() && url.starts_with(base)
}

/// Reconnect delay after `attempt` failed attempts: 2 s doubling, capped at 60 s.
pub fn reconnect_backoff_ms(attempt: u32) -> u64 {
    BACKOFF_BASE_MS
        .saturating_mul(1u64 << attempt.min(16))
        .min(BACKOFF_CAP_MS)
}

/// One CDP method call: its name and parameters.
pub type Call = (&'static str, Value);

/// Serializes a call; `session` routes it to an attached tab (flat session mode).
pub fn encode(id: u64, session: Option<&str>, call: &Call) -> String {
    let mut msg = json!({ "id": id, "method": call.0, "params": call.1 });
    if let Some(s) = session {
        msg["sessionId"] = Value::String(s.to_string());
    }
    msg.to_string()
}

pub fn browser_version() -> Call {
    ("Browser.getVersion", json!({}))
}

/// Opens a tab. The first one gets its own window; the rest open without stealing focus.
pub fn create_target(url: &str, new_window: bool, background: bool) -> Call {
    (
        "Target.createTarget",
        json!({ "url": url, "newWindow": new_window, "background": background }),
    )
}

pub fn attach(target_id: &str) -> Call {
    (
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
    )
}

pub fn activate(target_id: &str) -> Call {
    ("Target.activateTarget", json!({ "targetId": target_id }))
}

pub fn close_target(target_id: &str) -> Call {
    ("Target.closeTarget", json!({ "targetId": target_id }))
}

/// Needed for document-start scripts to run; `Runtime` is never enabled.
pub fn page_enable() -> Call {
    ("Page.enable", json!({}))
}

/// The [`WORLD`] context of the frame's current document (the same world the document-start
/// script runs in: Chrome keys isolated worlds by name).
pub fn isolated_world(frame_id: &str) -> Call {
    (
        "Page.createIsolatedWorld",
        json!({ "frameId": frame_id, "worldName": WORLD }),
    )
}

/// Runs `source` in the isolated [`WORLD`] of every new document, like a content script.
pub fn add_script(source: &str) -> Call {
    (
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": source, "worldName": WORLD }),
    )
}

pub fn navigate(url: &str) -> Call {
    ("Page.navigate", json!({ "url": url }))
}

pub fn evaluate(context_id: i64, expression: &str, await_promise: bool) -> Call {
    (
        "Runtime.evaluate",
        json!({
            "expression": expression,
            "contextId": context_id,
            "awaitPromise": await_promise,
            "returnByValue": true,
        }),
    )
}

/// Hands `msg` to the content script's `chrome.runtime.onMessage` listeners; resolves with
/// what a listener passed to `sendResponse`, or `null`.
pub fn deliver_expression(msg: &Value) -> String {
    format!("globalThis.__dfDeliver({msg})")
}

/// The value of a `Runtime.evaluate` reply, or the page exception it reports.
pub fn evaluation_value(result: &Value) -> Result<Value, String> {
    if let Some(ex) = result.get("exceptionDetails") {
        let text = ex
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| ex.get("text").and_then(Value::as_str))
            .unwrap_or("page exception");
        return Err(text.to_string());
    }
    Ok(result
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

/// The document-start script: the shim, then `content.js` started once the DOM exists.
pub fn page_source(shim: &str, content_js: &str) -> String {
    format!("{shim}\n;globalThis.__dfBoot(() => {{\n{content_js}\n}});\n")
}

/// What arrived on the browser connection.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    Reply {
        id: u64,
        result: Result<Value, String>,
    },
    /// A tab we attached to is gone (closed by the user or by us).
    Detached {
        session: String,
    },
    Ignored,
}

pub fn classify(text: &str) -> Incoming {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Incoming::Ignored;
    };
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let result = match v.get("error") {
            Some(e) => Err(e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("CDP error")
                .to_string()),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        };
        return Incoming::Reply { id, result };
    }
    match v.get("method").and_then(Value::as_str).unwrap_or("") {
        "Target.detachedFromTarget" => match v.pointer("/params/sessionId").and_then(Value::as_str)
        {
            Some(session) => Incoming::Detached {
                session: session.to_string(),
            },
            None => Incoming::Ignored,
        },
        _ => Incoming::Ignored,
    }
}

/// One pump round's answer from a tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pump {
    /// Random id the shim draws per document: a new id means a new page load.
    pub doc: String,
    /// `content.js` is running in this document.
    pub ready: bool,
    /// Messages `content.js` posted since the last round, oldest first.
    pub messages: Vec<Value>,
}

/// Reads a [`PUMP_EXPRESSION`] value. Only messages from the content script are kept: JSON
/// objects with a string `type` and `source == "aimode_content"`.
pub fn parse_pump(value: &Value) -> Option<Pump> {
    let doc = value.get("doc").and_then(Value::as_str)?.to_string();
    if doc.is_empty() {
        return None;
    }
    let messages = value
        .get("msgs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter_map(|t| serde_json::from_str::<Value>(t).ok())
                .filter(|m| {
                    m.get("type").and_then(Value::as_str).is_some()
                        && m.get("source").and_then(Value::as_str) == Some("aimode_content")
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Pump {
        doc,
        ready: value.get("ready").and_then(Value::as_bool).unwrap_or(false),
        messages,
    })
}

/// One tab the cockpit created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub role: String,
    pub target_id: String,
    pub session_id: String,
    /// The isolated world of the current document, once resolved.
    pub context_id: Option<i64>,
    /// The current document's id, set once `content.js` runs in it ("ready").
    pub doc: String,
    /// The document the driver just navigated away from: ignored if still seen.
    pub stale_doc: String,
    /// Documents that became ready in this tab so far.
    pub loads: u32,
}

impl Tab {
    pub fn ready(&self) -> bool {
        self.context_id.is_some() && !self.doc.is_empty()
    }
}

/// Roles, targets, sessions and contexts of the tabs the cockpit created. Nothing else in the
/// browser is ever looked at.
#[derive(Clone, Debug, Default)]
pub struct Tabs {
    by_role: BTreeMap<String, Tab>,
}

impl Tabs {
    pub fn insert(&mut self, role: &str, target_id: &str, session_id: &str) {
        self.by_role.insert(
            role.to_string(),
            Tab {
                role: role.to_string(),
                target_id: target_id.to_string(),
                session_id: session_id.to_string(),
                context_id: None,
                doc: String::new(),
                stale_doc: String::new(),
                loads: 0,
            },
        );
    }

    pub fn get(&self, role: &str) -> Option<&Tab> {
        self.by_role.get(role)
    }

    pub fn is_empty(&self) -> bool {
        self.by_role.is_empty()
    }

    pub fn role_of_session(&self, session: &str) -> Option<&str> {
        self.by_role
            .values()
            .find(|t| t.session_id == session)
            .map(|t| t.role.as_str())
    }

    /// Records the resolved world context of `role`'s document, or forgets it (`None`) after
    /// an evaluation failed. The document id stays: a transient failure is not a page load.
    pub fn set_context(&mut self, role: &str, context_id: Option<i64>) {
        if let Some(t) = self.by_role.get_mut(role) {
            t.context_id = context_id;
        }
    }

    /// A pump round in `role` read document `doc`. Returns the new load count when this is a
    /// document that just became ready (a page load), `None` otherwise.
    pub fn on_pump(&mut self, role: &str, doc: &str, ready: bool) -> Option<u32> {
        let tab = self.by_role.get_mut(role)?;
        if !ready || doc == tab.doc || doc == tab.stale_doc {
            return None;
        }
        tab.doc = doc.to_string();
        tab.stale_doc.clear();
        tab.loads += 1;
        Some(tab.loads)
    }

    /// Forgets the current document of `role` before the driver navigates it, so readiness
    /// waits for the next document even if the old one is still answering for a moment.
    pub fn expect_load(&mut self, role: &str) {
        if let Some(t) = self.by_role.get_mut(role) {
            t.stale_doc = std::mem::take(&mut t.doc);
            t.context_id = None;
        }
    }

    /// The tab of `session` is gone; returns its role.
    pub fn on_detached(&mut self, session: &str) -> Option<String> {
        let role = self.role_of_session(session)?.to_string();
        self.by_role.remove(&role);
        Some(role)
    }

    pub fn remove(&mut self, role: &str) -> Option<Tab> {
        self.by_role.remove(role)
    }

    /// Role tabs that can take a message now, the utility tab excluded.
    pub fn ready_roles(&self, utility: &str) -> Vec<String> {
        self.by_role
            .values()
            .filter(|t| t.role != utility && t.ready())
            .map(|t| t.role.clone())
            .collect()
    }

    pub fn roles(&self) -> Vec<String> {
        self.by_role.keys().cloned().collect()
    }

    pub fn target_ids(&self) -> Vec<String> {
        self.by_role.values().map(|t| t.target_id.clone()).collect()
    }
}

/// Files and manifest staged for one `DISPATCH_PROMPT` or `PROVISION_NOTEBOOK`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bundle {
    pub compact_prompt: String,
    pub fresh_thread: bool,
    /// `{name, mime, size, chunks: [base64]}` in manifest order, as `content.js` expects.
    pub files: Vec<Value>,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct Staging {
    manifest: Option<Value>,
    reassembler: wire::Reassembler,
    names: BTreeMap<String, String>,
    files: BTreeMap<String, Value>,
    errors: BTreeMap<String, String>,
}

/// Collects `ATTACH_*` frames per `forMsgId`. Inside the cockpit the frames arrive in order
/// ahead of their job, so a bundle is complete by the time the job is handled.
#[derive(Default)]
pub struct Stager {
    pending: BTreeMap<String, Staging>,
}

/// `ATTACH_STAGED` facts: message id, file name and `ok` or the error.
pub type Staged = (String, String, String);

pub fn file_entry(blob: &wire::AttachmentBlob) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD;
    let chunks: Vec<String> = if blob.bytes.is_empty() {
        vec![String::new()]
    } else {
        blob.bytes
            .chunks(CHUNK_RAW_BYTES)
            .map(|c| b64.encode(c))
            .collect()
    };
    json!({
        "name": blob.reference.name,
        "mime": blob.reference.mime,
        "size": blob.reference.size,
        "chunks": chunks,
    })
}

impl Stager {
    pub fn feed(&mut self, frame: &Value) -> Option<Staged> {
        let field = |k: &str| frame.get(k).and_then(Value::as_str).unwrap_or("");
        let msg_id = field("forMsgId").to_string();
        let att_id = field("attId").to_string();
        let kind = field("type");
        let s = self.pending.entry(msg_id.clone()).or_default();
        if kind == "ATTACH_MANIFEST" {
            s.manifest = Some(frame.clone());
            return None;
        }
        if kind == "ATTACH_BEGIN" {
            s.names.insert(att_id.clone(), field("name").to_string());
        }
        let name = s
            .names
            .get(&att_id)
            .cloned()
            .unwrap_or_else(|| att_id.clone());
        match s.reassembler.feed(frame) {
            Ok(Some(blob)) => {
                s.files.insert(att_id, file_entry(&blob));
                Some((msg_id, name, "ok".into()))
            }
            Ok(None) => None,
            Err(e) => {
                s.errors.insert(att_id, e.clone());
                (kind == "ATTACH_END").then_some((msg_id, name, e))
            }
        }
    }

    /// The bundle for `msg_id`, or `None` when no manifest was staged for it.
    pub fn take(&mut self, msg_id: &str) -> Option<Bundle> {
        let s = self.pending.remove(msg_id)?;
        let manifest = s.manifest?;
        let mut bundle = Bundle {
            compact_prompt: manifest
                .get("compactPrompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            fresh_thread: manifest
                .get("freshThread")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ..Bundle::default()
        };
        let expected = manifest
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for a in expected {
            let id = a.get("id").and_then(Value::as_str).unwrap_or("");
            let name = a.get("name").and_then(Value::as_str).unwrap_or(id);
            if let Some(f) = s.files.get(id) {
                bundle.files.push(f.clone());
            } else if let Some(e) = s.errors.get(id) {
                bundle.errors.push(format!("{name}: {e}"));
            } else {
                bundle.errors.push(format!("{id}: not received"));
            }
        }
        Some(bundle)
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

/// The notebook job running in the utility tab, kept until the tab answers so a full page
/// load mid-run (opening a notebook) re-delivers it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProvisionSlot {
    pub job: Value,
    pub resumes: u32,
    pub delivered: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reload {
    /// The tab's first load, before the job reached it: nothing to do.
    Ignore,
    /// Deliver the job again with `resume: true`.
    Redeliver,
    /// Too many reloads: report this failure and drop the job.
    Fail(Value),
}

impl ProvisionSlot {
    pub fn new(job: Value) -> Self {
        Self {
            job,
            resumes: 0,
            delivered: false,
        }
    }

    pub fn msg_id(&self) -> &str {
        self.job.get("msgId").and_then(Value::as_str).unwrap_or("")
    }

    /// The job as delivered now: `resume` is set once the tab reloaded under it.
    pub fn delivery(&self) -> Value {
        let mut job = self.job.clone();
        job["type"] = Value::String("PROVISION_NOTEBOOK".into());
        job["resume"] = Value::Bool(self.resumes > 0);
        job
    }

    pub fn on_reload(&mut self) -> Reload {
        if !self.delivered {
            return Reload::Ignore;
        }
        self.resumes += 1;
        if self.resumes > MAX_PROVISION_RESUMES {
            return Reload::Fail(provision_failure(
                &self.job,
                "resume",
                "page reloaded too often during provisioning",
            ));
        }
        Reload::Redeliver
    }
}

/// A `NOTEBOOK_PROVISIONED` failure report for `job`, as the content script would send it.
pub fn provision_failure(job: &Value, step: &str, error: &str) -> Value {
    json!({
        "type": "NOTEBOOK_PROVISIONED",
        "msgId": job.get("msgId").and_then(Value::as_str).unwrap_or(""),
        "role": "provisioner",
        "nodeId": job.get("role").and_then(Value::as_str).unwrap_or(""),
        "content": json!({ "ok": false, "step": step, "error": error }).to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm_ext::{sha256_hex, wire::AttachmentRef};

    #[test]
    fn active_port_parses_lf_and_crlf_and_rejects_garbage() {
        let id = "/devtools/browser/0b1c2d3e-4f50-6789-abcd-ef0123456789";
        assert_eq!(
            parse_active_port(&format!("9222\n{id}\n")).unwrap(),
            (9222, id.to_string())
        );
        assert_eq!(
            parse_active_port(&format!("\r\n 51234 \r\n{id}\r\n")).unwrap(),
            (51234, id.to_string())
        );
        for bad in [
            "",
            "abc\n/devtools/browser/x",
            "0\n/devtools/browser/x",
            "70000\n/devtools/browser/x",
            "9222",
            "9222\n/devtools/page/abc",
            "9222\n/devtools/browser/",
            "9222\n/devtools/browser/a b",
            "9222\n/devtools/browser/../../x",
        ] {
            assert!(parse_active_port(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn urls_are_loopback_only() {
        let url = ws_url(9222, "/devtools/browser/abc");
        assert_eq!(url, "ws://127.0.0.1:9222/devtools/browser/abc");
        assert!(is_loopback_ws(&url));
        assert!(is_loopback_ws("ws://localhost:1/x"));
        assert!(is_loopback_ws("ws://[::1]:9222/x"));
        assert!(is_loopback_ws("ws://[::1]/x"));
        for bad in [
            "ws://0.0.0.0:9222/x",
            "ws://192.168.1.5:9222/x",
            "wss://127.0.0.1:9222/x",
            "http://127.0.0.1:9222/x",
            "ws://127.0.0.1.evil.com/x",
            "ws://evil@127.0.0.1/x",
            "ws://[::2]:1/x",
            "ws://[::1]x/x",
            "ws://[::1/x",
        ] {
            assert!(!is_loopback_ws(bad), "{bad}");
        }
    }

    #[test]
    fn user_data_dir_defaults_per_os() {
        let env = |k: &str| match k {
            "LOCALAPPDATA" => Some("C:/Users/u/AppData/Local".to_string()),
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        assert_eq!(
            default_user_data_dir("windows", env).unwrap(),
            Path::new("C:/Users/u/AppData/Local/Google/Chrome/User Data")
        );
        assert_eq!(
            default_user_data_dir("linux", env).unwrap(),
            Path::new("/home/u/.config/google-chrome")
        );
        assert_eq!(
            default_user_data_dir("macos", env).unwrap(),
            Path::new("/home/u/Library/Application Support/Google/Chrome")
        );
        assert_eq!(default_user_data_dir("windows", |_| None), None);
        assert_eq!(
            default_user_data_dir("linux", |_| Some(String::new())),
            None
        );
    }

    #[test]
    fn chrome_major_and_backoff() {
        assert_eq!(chrome_major("146.0.7680.31"), Some(146));
        assert_eq!(chrome_major(" 144 "), Some(144));
        assert_eq!(chrome_major("x.1"), None);
        assert_eq!(reconnect_backoff_ms(0), 2_000);
        assert_eq!(reconnect_backoff_ms(1), 4_000);
        assert_eq!(reconnect_backoff_ms(4), 32_000);
        assert_eq!(reconnect_backoff_ms(5), 60_000);
        assert_eq!(reconnect_backoff_ms(u32::MAX), 60_000);
    }

    #[test]
    fn home_page_detection() {
        let ai = "https://www.google.com/search?udm=50&hl=en";
        assert!(is_home("https://www.google.com/search?q=x&udm=50", ai));
        assert!(!is_home("https://www.google.com/search?q=x", ai));
        assert!(!is_home("about:blank", ai));
        let local = "http://127.0.0.1:4000/aimode?x=1";
        assert!(is_home("http://127.0.0.1:4000/aimode", local));
        assert!(is_home("http://127.0.0.1:4000/aimode?y#z", local));
        assert!(!is_home("http://127.0.0.1:4000/other", local));
        assert!(!is_home("anything", ""));
        assert!(!is_home("anything", "?q"));
    }

    #[test]
    fn commands_have_the_cdp_shape() {
        let v: Value = serde_json::from_str(&encode(7, None, &browser_version())).unwrap();
        assert_eq!(
            v,
            json!({"id": 7, "method": "Browser.getVersion", "params": {}})
        );
        let v: Value =
            serde_json::from_str(&encode(8, Some("S1"), &navigate("https://x/"))).unwrap();
        assert_eq!(v["sessionId"], "S1");
        assert_eq!(v["params"]["url"], "https://x/");
        assert_eq!(
            create_target("about:blank", true, false).1,
            json!({"url": "about:blank", "newWindow": true, "background": false})
        );
        assert_eq!(attach("T").1, json!({"targetId": "T", "flatten": true}));
        assert_eq!(activate("T").0, "Target.activateTarget");
        assert_eq!(
            close_target("T"),
            ("Target.closeTarget", json!({"targetId": "T"}))
        );
        assert_eq!(page_enable(), ("Page.enable", json!({})));
        assert_eq!(
            isolated_world("F"),
            (
                "Page.createIsolatedWorld",
                json!({"frameId": "F", "worldName": "dagi"})
            )
        );
        assert_eq!(
            add_script("s").1,
            json!({"source": "s", "worldName": "dagi"})
        );
        assert_eq!(
            evaluate(3, "1+1", true).1,
            json!({"expression": "1+1", "contextId": 3, "awaitPromise": true, "returnByValue": true})
        );
        assert_eq!(
            deliver_expression(&json!({"type": "X"})),
            r#"globalThis.__dfDeliver({"type":"X"})"#
        );
        assert_eq!(
            page_source("S", "C"),
            "S\n;globalThis.__dfBoot(() => {\nC\n});\n"
        );
    }

    #[test]
    fn evaluation_values_and_exceptions() {
        assert_eq!(
            evaluation_value(&json!({"result": {"type": "boolean", "value": true}})),
            Ok(json!(true))
        );
        assert_eq!(
            evaluation_value(&json!({"result": {"type": "undefined"}})),
            Ok(Value::Null)
        );
        assert_eq!(
            evaluation_value(
                &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "ReferenceError: x"}}})
            ),
            Err("ReferenceError: x".into())
        );
        assert_eq!(
            evaluation_value(&json!({"exceptionDetails": {"text": "Uncaught"}})),
            Err("Uncaught".into())
        );
        assert_eq!(
            evaluation_value(&json!({"exceptionDetails": {}})),
            Err("page exception".into())
        );
    }

    #[test]
    fn events_are_classified() {
        assert_eq!(
            classify(r#"{"id":4,"result":{"targetId":"T"}}"#),
            Incoming::Reply {
                id: 4,
                result: Ok(json!({"targetId": "T"}))
            }
        );
        assert_eq!(
            classify(r#"{"id":5,"error":{"code":-32000,"message":"No target"}}"#),
            Incoming::Reply {
                id: 5,
                result: Err("No target".into())
            }
        );
        assert_eq!(
            classify(r#"{"id":6,"error":{}}"#),
            Incoming::Reply {
                id: 6,
                result: Err("CDP error".into())
            }
        );
        assert_eq!(
            classify(r#"{"id":9}"#),
            Incoming::Reply {
                id: 9,
                result: Ok(Value::Null)
            }
        );
        // Bindings are never used; a page cannot inject events this way.
        assert_eq!(
            classify(
                r#"{"method":"Runtime.bindingCalled","sessionId":"S","params":{"name":"__dfPost","payload":"{}","executionContextId":12}}"#
            ),
            Incoming::Ignored
        );
        assert_eq!(
            classify(
                r#"{"method":"Target.detachedFromTarget","params":{"sessionId":"S","targetId":"T"}}"#
            ),
            Incoming::Detached {
                session: "S".into()
            }
        );
        assert_eq!(
            classify(r#"{"method":"Target.detachedFromTarget","params":{}}"#),
            Incoming::Ignored
        );
        assert_eq!(
            classify(r#"{"method":"Page.loadEventFired","params":{}}"#),
            Incoming::Ignored
        );
        assert_eq!(classify("not json"), Incoming::Ignored);
    }

    #[test]
    fn pump_answers_keep_only_content_script_messages() {
        let p = parse_pump(&json!({
            "doc": "d1",
            "ready": true,
            "msgs": [
                r#"{"source":"aimode_content","type":"TAB_PRIMED","role":"worker-1"}"#,
                r#"{"source":"page","type":"TAB_PRIMED"}"#,
                r#"{"source":"aimode_content","type":3}"#,
                r#"{"source":"aimode_content"}"#,
                "not json",
                7
            ]
        }))
        .unwrap();
        assert_eq!(p.doc, "d1");
        assert!(p.ready);
        assert_eq!(
            p.messages,
            vec![json!({"source": "aimode_content", "type": "TAB_PRIMED", "role": "worker-1"})]
        );
        let idle = parse_pump(&json!({"doc": "d2"})).unwrap();
        assert!(!idle.ready);
        assert!(idle.messages.is_empty());
        assert_eq!(parse_pump(&Value::Null), None);
        assert_eq!(parse_pump(&json!({"doc": ""})), None);
        assert_eq!(parse_pump(&json!({"doc": 5})), None);
    }

    #[test]
    fn tabs_track_sessions_contexts_and_loads() {
        let mut t = Tabs::default();
        assert!(t.is_empty());
        t.insert("worker-1", "T1", "S1");
        t.insert("provisioner", "T0", "S0");
        assert!(!t.is_empty());
        assert_eq!(t.role_of_session("S1"), Some("worker-1"));
        assert_eq!(t.role_of_session("S9"), None);
        assert!(t.ready_roles("provisioner").is_empty());

        // Not ready until a context is resolved and content.js runs in the document.
        t.set_context("worker-1", Some(5));
        assert!(!t.get("worker-1").unwrap().ready());
        assert_eq!(t.on_pump("worker-1", "d1", false), None);
        assert!(!t.get("worker-1").unwrap().ready());
        assert_eq!(t.on_pump("worker-1", "d1", true), Some(1));
        assert!(t.get("worker-1").unwrap().ready());
        assert_eq!(
            t.on_pump("worker-1", "d1", true),
            None,
            "same document, no new load"
        );
        t.set_context("provisioner", Some(6));
        assert_eq!(t.on_pump("provisioner", "u1", true), Some(1));
        assert_eq!(t.ready_roles("provisioner"), vec!["worker-1".to_string()]);

        // The driver navigates: the old document no longer counts, even if it still answers.
        t.expect_load("worker-1");
        let tab = t.get("worker-1").unwrap();
        assert!(!tab.ready());
        assert_eq!(tab.stale_doc, "d1");
        assert!(t.ready_roles("provisioner").is_empty());
        t.set_context("worker-1", Some(7));
        assert_eq!(
            t.on_pump("worker-1", "d1", true),
            None,
            "stale document ignored"
        );
        assert_eq!(t.on_pump("worker-1", "d2", true), Some(2));
        assert_eq!(t.get("worker-1").unwrap().stale_doc, "");

        // A failed evaluation forgets the context only; the same document is no new load.
        t.set_context("worker-1", None);
        assert!(!t.get("worker-1").unwrap().ready());
        assert_eq!(t.get("worker-1").unwrap().doc, "d2");
        t.set_context("worker-1", Some(8));
        assert_eq!(t.on_pump("worker-1", "d2", true), None);
        assert!(t.get("worker-1").unwrap().ready());
        assert_eq!(t.on_pump("worker-1", "d3", true), Some(3));
        assert_eq!(t.on_pump("nobody", "x", true), None);
        t.set_context("nobody", Some(1));
        t.expect_load("nobody");

        assert_eq!(
            t.roles(),
            vec!["provisioner".to_string(), "worker-1".to_string()]
        );
        assert_eq!(t.target_ids(), vec!["T0".to_string(), "T1".to_string()]);
        assert_eq!(t.on_detached("S1"), Some("worker-1".into()));
        assert_eq!(t.on_detached("S1"), None);
        assert_eq!(t.remove("provisioner").unwrap().target_id, "T0");
        assert!(t.is_empty());
    }

    fn blob(id: &str, name: &str, bytes: &[u8]) -> wire::AttachmentBlob {
        wire::AttachmentBlob {
            reference: AttachmentRef {
                id: id.into(),
                name: name.into(),
                mime: "text/markdown".into(),
                size: bytes.len(),
                sha256: sha256_hex(bytes),
            },
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn stager_rebuilds_files_in_manifest_order() {
        let big = vec![b'x'; CHUNK_RAW_BYTES + 10];
        let blobs = [
            blob("b", "B.md", &big),
            blob("a", "A.md", b""),
            blob("c", "C.md", b"hi"),
        ];
        let frames = wire::build_dispatch_frames("m1", "COMPACT", true, &blobs);
        let mut s = Stager::default();
        let staged: Vec<Staged> = frames.iter().filter_map(|f| s.feed(f)).collect();
        assert_eq!(
            staged,
            vec![
                ("m1".into(), "B.md".into(), "ok".into()),
                ("m1".into(), "A.md".into(), "ok".into()),
                ("m1".into(), "C.md".into(), "ok".into())
            ]
        );
        let b = s.take("m1").unwrap();
        assert_eq!(b.compact_prompt, "COMPACT");
        assert!(b.fresh_thread);
        assert!(b.errors.is_empty());
        let names: Vec<&str> = b
            .files
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["B.md", "A.md", "C.md"]);
        assert_eq!(b.files[0]["chunks"].as_array().unwrap().len(), 2);
        assert_eq!(b.files[0]["size"], CHUNK_RAW_BYTES + 10);
        assert_eq!(b.files[1]["chunks"], json!([""]));
        assert_eq!(b.files[2]["chunks"], json!(["aGk="]));
        assert_eq!(b.files[2]["mime"], "text/markdown");
        assert!(s.take("m1").is_none(), "a bundle is handed out once");
    }

    #[test]
    fn stager_reports_corrupt_and_missing_files() {
        let blobs = [blob("a", "A.md", b"alpha"), blob("b", "B.md", b"beta")];
        let mut frames = wire::build_dispatch_frames("m2", "", false, &blobs);
        // Corrupt A's only chunk and drop B entirely.
        frames[2]["data"] = json!("YmFk");
        frames.truncate(4);
        let mut s = Stager::default();
        let staged: Vec<Staged> = frames.iter().filter_map(|f| s.feed(f)).collect();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].1, "A.md");
        assert!(staged[0].2.contains("size mismatch"), "{}", staged[0].2);
        let b = s.take("m2").unwrap();
        assert!(!b.fresh_thread);
        assert!(b.files.is_empty());
        assert_eq!(b.errors.len(), 2);
        assert!(b.errors[0].starts_with("A.md: "), "{:?}", b.errors);
        assert_eq!(b.errors[1], "b: not received");
    }

    #[test]
    fn stager_needs_a_manifest_and_ignores_chunk_errors_until_the_end() {
        let mut s = Stager::default();
        assert!(s.feed(&json!({"type": "ATTACH_CHUNK", "forMsgId": "m3", "attId": "z", "seq": 0, "data": "AA=="})).is_none());
        assert!(s.take("m3").is_none(), "no manifest, no bundle");
        assert!(s.take("never").is_none());
        s.feed(&json!({"type": "ATTACH_MANIFEST", "forMsgId": "m4", "attachments": []}));
        s.clear();
        assert!(s.take("m4").is_none());
    }

    #[test]
    fn provisioning_survives_three_reloads_then_fails() {
        let mut slot = ProvisionSlot::new(
            json!({"type": "PROVISION_NOTEBOOK", "msgId": "p1", "role": "worker"}),
        );
        assert_eq!(slot.msg_id(), "p1");
        assert_eq!(
            slot.on_reload(),
            Reload::Ignore,
            "first load before delivery"
        );
        assert_eq!(slot.resumes, 0);
        assert_eq!(slot.delivery()["resume"], false);
        slot.delivered = true;
        for n in 1..=MAX_PROVISION_RESUMES {
            assert_eq!(slot.on_reload(), Reload::Redeliver);
            assert_eq!(slot.resumes, n);
            assert_eq!(slot.delivery()["resume"], true);
        }
        let Reload::Fail(report) = slot.on_reload() else {
            panic!("fourth reload must fail");
        };
        assert_eq!(report["type"], "NOTEBOOK_PROVISIONED");
        assert_eq!(report["msgId"], "p1");
        assert_eq!(report["nodeId"], "worker");
        let content: Value = serde_json::from_str(report["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            content,
            json!({"ok": false, "step": "resume", "error": "page reloaded too often during provisioning"})
        );
        assert_eq!(ProvisionSlot::new(json!({})).msg_id(), "");
        assert_eq!(provision_failure(&json!({}), "s", "e")["msgId"], "");
    }
}
