//! E3: drives the user's own signed-in Chrome over the DevTools protocol, with no extension.
//!
//! A Rust port of `extension/background.js` on top of the pure pieces in `dagi_core::cdp`.
//! It consumes the same `outbound_frames` / `outbound_queue` the native-messaging hub drains
//! and feeds page messages to `handle_inbound_bridge_message`, so the lifecycle (E1) and
//! provisioning (E2) run unchanged.
//!
//! Safety posture: loopback only; only tabs this module created are touched; `content.js`
//! runs in an isolated world page scripts cannot reach; page messages are polled from that
//! world (no bindings, `Runtime` is never enabled); Chrome asks the user to allow the
//! connection.

use crate::{handle_inbound_bridge_message, BridgeKind, InboundBridgeMsg, SharedBus, UTILITY_ROLE};
use dagi_core::cdp::{self, Call, Incoming, ProvisionSlot, Reload, Stager, Tab, Tabs};
use dagi_core::swarm_ext::roles::NotebookRole;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tracing::{info, warn};
use tungstenite::{Message, WebSocket};

pub const AI_MODE_URL: &str = "https://www.google.com/search?udm=50&hl=en&sourceid=chrome&ie=UTF-8";
const SHIM_JS: &str = include_str!("../../extension/cdp_shim.js");
const CONTENT_JS: &str = include_str!("../../extension/content.js");
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const DELIVER_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long Chrome's "Allow remote debugging?" dialog may stay unanswered.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);
/// How often each tab's outbox is drained (and one capture check run).
const PUMP_EVERY: Duration = Duration::from_millis(150);
const PUMP_TIMEOUT: Duration = Duration::from_secs(5);
const IO_POLL: Duration = Duration::from_millis(20);
const TARGETS_FILE: &str = "cdp_targets.json";
/// Failed attempts after which the extension may take over while Chrome keeps refusing.
const ATTEMPTS_BEFORE_FALLBACK: u32 = 3;

pub struct CdpConfig {
    pub user_data_dir: PathBuf,
    pub start_url: String,
    /// `.factory/` of the workspace: tabs created here are recorded so a restart closes them.
    pub factory_dir: PathBuf,
}

impl CdpConfig {
    fn page_source(&self) -> String {
        cdp::page_source(SHIM_JS, CONTENT_JS)
    }

    fn port_file(&self) -> PathBuf {
        self.user_data_dir.join(cdp::ACTIVE_PORT_FILE)
    }
}

/// Marks whether the attach bridge should keep the extension waiting, before any bridge starts.
pub fn prepare(bus: &Arc<Mutex<SharedBus>>, cfg: &CdpConfig) {
    bus.lock().unwrap().cdp_wanted = cfg.port_file().is_file();
}

/// Starts the attach supervisor: discover, connect, drive, and reconnect with back-off.
pub fn start(bus: Arc<Mutex<SharedBus>>, cfg: CdpConfig) {
    thread::spawn(move || {
        let mut failures: u32 = 0;
        loop {
            match attempt(&bus, &cfg, failures) {
                Ok(()) => failures = 0,
                Err(hint) => {
                    failures = failures.saturating_add(1);
                    let mut b = bus.lock().unwrap();
                    b.cdp_wanted = cfg.port_file().is_file() && failures < ATTEMPTS_BEFORE_FALLBACK;
                    b.set_bridge_hint(&hint);
                }
            }
            thread::sleep(Duration::from_millis(cdp::reconnect_backoff_ms(
                failures.saturating_sub(1),
            )));
        }
    });
}

fn attempt(bus: &Arc<Mutex<SharedBus>>, cfg: &CdpConfig, failures: u32) -> Result<(), String> {
    if bus.lock().unwrap().bridge_owner == Some(BridgeKind::Native) {
        return Err("the extension is connected; attaching waits until it disconnects".into());
    }
    let port_file = cfg.port_file();
    let text = fs::read_to_string(&port_file).map_err(|_| {
        format!(
            "turn on chrome://inspect/#remote-debugging in Chrome once (no {} yet)",
            port_file.display()
        )
    })?;
    let (port, path) = cdp::parse_active_port(&text)?;
    let url = cdp::ws_url(port, &path);
    if !cdp::is_loopback_ws(&url) {
        return Err(format!("refusing a non-loopback DevTools address {url}"));
    }
    {
        let mut b = bus.lock().unwrap();
        b.cdp_wanted = failures < ATTEMPTS_BEFORE_FALLBACK;
        b.set_bridge_hint("Chrome found: click Allow in Chrome's remote debugging dialog");
    }
    let ws = connect(&url, port)?;
    {
        let mut b = bus.lock().unwrap();
        if b.bridge_owner.is_some() {
            return Err("another bridge took Chrome first".into());
        }
        b.bridge_owner = Some(BridgeKind::Cdp);
        b.cdp_wanted = true;
        b.set_bridge_hint("");
    }
    let outcome = run_session(ws, bus, cfg);
    let mut b = bus.lock().unwrap();
    if b.bridge_owner == Some(BridgeKind::Cdp) {
        b.bridge_owner = None;
    }
    b.bridge_connected = false;
    match &outcome {
        Ok(()) => b.log("WARN", "Chrome attach connection closed; reconnecting"),
        Err(e) => b.log("WARN", format!("Chrome attach session ended: {e}")),
    }
    b.reconcile();
    outcome
}

fn connect(url: &str, port: u16) -> Result<WebSocket<TcpStream>, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| {
        format!("Chrome is not listening on 127.0.0.1:{port} ({e}); is it running with remote debugging on?")
    })?;
    // The upgrade can wait on Chrome's approval dialog.
    stream
        .set_read_timeout(Some(APPROVAL_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    let (ws, _) = tungstenite::client(url, stream).map_err(|e| {
        format!("Chrome did not allow the connection ({e}); click Allow in Chrome's dialog")
    })?;
    ws.get_ref()
        .set_read_timeout(Some(IO_POLL))
        .map_err(|e| e.to_string())?;
    Ok(ws)
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>;

/// The browser connection as seen by the driver: blocking calls with timeouts.
struct Conn {
    out: mpsc::Sender<String>,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
}

impl Conn {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn call_for(
        &self,
        session: Option<&str>,
        call: Call,
        timeout: Duration,
    ) -> Result<Value, String> {
        if !self.alive() {
            return Err("the Chrome connection is closed".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let method = call.0;
        if self.out.send(cdp::encode(id, session, &call)).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("the Chrome connection is closed".into());
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result.map_err(|e| format!("{method}: {e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("{method} timed out"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("the Chrome connection is closed".into())
            }
        }
    }

    fn call(&self, session: Option<&str>, call: Call) -> Result<Value, String> {
        self.call_for(session, call, CALL_TIMEOUT)
    }

    /// Sends without waiting; the reply is dropped.
    fn fire(&self, session: Option<&str>, call: Call) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let _ = self.out.send(cdp::encode(id, session, &call));
    }
}

/// Tabs and the notebook job, shared by the I/O thread (hellos, closed tabs) and the driver.
#[derive(Default)]
struct State {
    tabs: Tabs,
    provision: Option<ProvisionSlot>,
}

enum Work {
    ResumeProvisioning,
}

fn run_session(
    ws: WebSocket<TcpStream>,
    bus: &Arc<Mutex<SharedBus>>,
    cfg: &CdpConfig,
) -> Result<(), String> {
    let (out_tx, out_rx) = mpsc::channel::<String>();
    let (page_tx, page_rx) = mpsc::channel::<Value>();
    let (work_tx, work_rx) = mpsc::channel::<Work>();
    let state = Arc::new(Mutex::new(State::default()));
    let conn = Arc::new(Conn {
        out: out_tx,
        pending: Arc::new(Mutex::new(HashMap::new())),
        next_id: AtomicU64::new(1),
        alive: Arc::new(AtomicBool::new(true)),
    });

    let io = {
        let pending = conn.pending.clone();
        let alive = conn.alive.clone();
        let state = state.clone();
        let page_tx = page_tx.clone();
        let factory = cfg.factory_dir.clone();
        thread::spawn(move || {
            io_loop(ws, out_rx, &pending, &state, &page_tx, &factory);
            alive.store(false, Ordering::SeqCst);
            pending.lock().unwrap().clear();
        })
    };
    let pump = {
        let conn = conn.clone();
        let state = state.clone();
        let page_tx = page_tx.clone();
        thread::spawn(move || pump_loop(&conn, &state, &page_tx, &work_tx))
    };
    // Page messages can run long handlers (compiler gate), so they get their own thread.
    let events = {
        let bus = bus.clone();
        thread::spawn(move || {
            for v in page_rx {
                match serde_json::from_value::<InboundBridgeMsg>(v) {
                    Ok(msg) => handle_inbound_bridge_message(&bus, msg),
                    Err(e) => warn!("unreadable message from an attached tab: {e}"),
                }
            }
        })
    };

    let version = conn.call_for(None, cdp::browser_version(), APPROVAL_TIMEOUT)?;
    let product = version
        .get("product")
        .and_then(Value::as_str)
        .unwrap_or("Chrome")
        .to_string();
    bus.lock().unwrap().log(
        "OK",
        format!("Attached to {product} over the DevTools protocol"),
    );
    close_stale_targets(&conn, cfg);

    let mut driver = Driver {
        conn: &conn,
        state: state.clone(),
        bus: bus.clone(),
        page_tx,
        start_url: cfg.start_url.clone(),
        page_source: cfg.page_source(),
        factory_dir: cfg.factory_dir.clone(),
        stager: Stager::default(),
        registry: Value::Null,
        notebook_map: Value::Null,
    };
    // A new attach session holds no primed tabs: the lifecycle re-primes every role.
    driver.to_bus(json!({ "type": "BRIDGE_HANDSHAKE", "roles": [] }));
    driver.run(&work_rx);
    drop(driver);
    // Closing the outgoing channel ends the I/O thread, which marks the connection dead and
    // stops the pump; the event thread ends once both have dropped their senders.
    conn.alive.store(false, Ordering::SeqCst);
    let _ = pump.join();
    drop(conn);
    let _ = io.join();
    let _ = events.join();
    Ok(())
}

fn io_loop(
    mut ws: WebSocket<TcpStream>,
    out_rx: mpsc::Receiver<String>,
    pending: &Pending,
    state: &Arc<Mutex<State>>,
    page_tx: &mpsc::Sender<Value>,
    factory: &std::path::Path,
) {
    loop {
        loop {
            match out_rx.try_recv() {
                Ok(text) => {
                    if let Err(e) = ws.send(Message::text(text)) {
                        warn!("Chrome attach write failed: {e}");
                        return;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    return;
                }
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => match cdp::classify(text.as_str()) {
                Incoming::Reply { id, result } => {
                    if let Some(tx) = pending.lock().unwrap().remove(&id) {
                        let _ = tx.send(result);
                    }
                }
                Incoming::Detached { session } => {
                    on_detached(state, page_tx, &session);
                    save_targets(factory, &state.lock().unwrap().tabs);
                }
                Incoming::Ignored => {}
            },
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                info!("Chrome attach connection ended: {e}");
                return;
            }
        }
    }
}

/// Drains every tab's outbox a few times a second and notices page loads (a new document id).
fn pump_loop(
    conn: &Conn,
    state: &Arc<Mutex<State>>,
    page_tx: &mpsc::Sender<Value>,
    work_tx: &mpsc::Sender<Work>,
) {
    while conn.alive() {
        let tabs: Vec<Tab> = {
            let st = state.lock().unwrap();
            st.tabs
                .roles()
                .iter()
                .filter_map(|r| st.tabs.get(r).cloned())
                .collect()
        };
        for tab in tabs {
            pump_tab(conn, state, page_tx, work_tx, &tab);
        }
        thread::sleep(PUMP_EVERY);
    }
}

fn pump_tab(
    conn: &Conn,
    state: &Arc<Mutex<State>>,
    page_tx: &mpsc::Sender<Value>,
    work_tx: &mpsc::Sender<Work>,
    tab: &Tab,
) {
    let session = Some(tab.session_id.as_str());
    let context_id = match tab.context_id {
        Some(c) => c,
        None => {
            // The world of the current document; the main frame's id is the target id.
            let Ok(world) =
                conn.call_for(session, cdp::isolated_world(&tab.target_id), PUMP_TIMEOUT)
            else {
                return;
            };
            let Some(c) = world.get("executionContextId").and_then(Value::as_i64) else {
                return;
            };
            state.lock().unwrap().tabs.set_context(&tab.role, Some(c));
            c
        }
    };
    let answer = conn
        .call_for(
            session,
            cdp::evaluate(context_id, cdp::PUMP_EXPRESSION, false),
            PUMP_TIMEOUT,
        )
        .and_then(|r| cdp::evaluation_value(&r));
    let value = match answer {
        Ok(v) => v,
        Err(_) => {
            // The document went away (navigation) or is busy: resolve the world again next round.
            state.lock().unwrap().tabs.set_context(&tab.role, None);
            return;
        }
    };
    let Some(pump) = cdp::parse_pump(&value) else {
        return;
    };
    let mut st = state.lock().unwrap();
    let new_load = st.tabs.on_pump(&tab.role, &pump.doc, pump.ready).is_some();
    if new_load && tab.role == UTILITY_ROLE {
        // A full page load in the utility tab under a delivered job: re-deliver it.
        match st.provision.as_mut().map(ProvisionSlot::on_reload) {
            Some(Reload::Redeliver) => {
                let _ = work_tx.send(Work::ResumeProvisioning);
            }
            Some(Reload::Fail(report)) => {
                st.provision = None;
                let _ = page_tx.send(report);
            }
            Some(Reload::Ignore) | None => {}
        }
    }
    for mut msg in pump.messages {
        if msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            msg["role"] = Value::String(tab.role.clone());
        }
        let finished = msg.get("type").and_then(Value::as_str) == Some("NOTEBOOK_PROVISIONED")
            && st
                .provision
                .as_ref()
                .is_some_and(|p| Some(p.msg_id()) == msg.get("msgId").and_then(Value::as_str));
        if finished {
            st.provision = None;
        }
        let _ = page_tx.send(msg);
    }
}

fn on_detached(state: &Arc<Mutex<State>>, page_tx: &mpsc::Sender<Value>, session: &str) {
    let mut st = state.lock().unwrap();
    let Some(role) = st.tabs.on_detached(session) else {
        return;
    };
    if role != UTILITY_ROLE {
        let _ = page_tx.send(json!({ "type": "TAB_CLOSED", "role": role }));
    } else if let Some(slot) = st.provision.take() {
        let _ = page_tx.send(cdp::provision_failure(
            &slot.job,
            "utility-tab-closed",
            "the utility tab was closed during provisioning",
        ));
    }
}

fn save_targets(factory: &std::path::Path, tabs: &Tabs) {
    let body = serde_json::to_string(&tabs.target_ids()).unwrap_or_else(|_| "[]".into());
    if let Err(e) = fs::write(factory.join(TARGETS_FILE), body) {
        warn!("could not record attached tabs: {e}");
    }
}

/// Closes the tabs an earlier cockpit run created (target ids stay valid while Chrome runs).
fn close_stale_targets(conn: &Conn, cfg: &CdpConfig) {
    let path = cfg.factory_dir.join(TARGETS_FILE);
    let ids: Vec<String> = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    for id in ids {
        if let Err(e) = conn.call(None, cdp::close_target(&id)) {
            info!("earlier tab {id} is already gone: {e}");
        }
    }
    save_targets(&cfg.factory_dir, &Tabs::default());
}

/// Executes bus messages against the attached Chrome, one at a time, like `background.js`.
struct Driver<'a> {
    conn: &'a Conn,
    state: Arc<Mutex<State>>,
    bus: Arc<Mutex<SharedBus>>,
    page_tx: mpsc::Sender<Value>,
    start_url: String,
    page_source: String,
    factory_dir: PathBuf,
    stager: Stager,
    registry: Value,
    notebook_map: Value,
}

impl Driver<'_> {
    fn to_bus(&self, msg: Value) {
        let _ = self.page_tx.send(msg);
    }

    fn run(&mut self, work_rx: &mpsc::Receiver<Work>) {
        while self.conn.alive() {
            while let Ok(Work::ResumeProvisioning) = work_rx.try_recv() {
                self.deliver_provisioning();
            }
            let next = {
                let mut b = self.bus.lock().unwrap();
                if b.bridge_owner != Some(BridgeKind::Cdp) {
                    return;
                }
                b.outbound_frames.pop_front().or_else(|| {
                    b.outbound_queue
                        .pop_front()
                        .and_then(|m| serde_json::to_value(m).ok())
                })
            };
            match next {
                Some(msg) => self.handle(msg),
                None => thread::sleep(Duration::from_millis(40)),
            }
        }
    }

    fn handle(&mut self, msg: Value) {
        let kind = msg
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match kind.as_str() {
            k if k.starts_with("ATTACH_") => {
                if let Some((msg_id, name, status)) = self.stager.feed(&msg) {
                    self.to_bus(json!({ "type": "ATTACH_STAGED", "msgId": msg_id, "content": status, "nodeId": name }));
                }
            }
            "SELECTOR_REGISTRY" => {
                self.registry = msg.get("registry").cloned().unwrap_or(Value::Null);
                let push = json!({ "type": "SELECTOR_REGISTRY", "registry": self.registry });
                for role in self.state.lock().unwrap().tabs.ready_roles(UTILITY_ROLE) {
                    if let Err(e) = self.deliver(&role, &push) {
                        info!("registry push to {role} skipped: {e}");
                    }
                }
            }
            "NOTEBOOK_MAP" => {
                self.notebook_map = msg.get("notebooks").cloned().unwrap_or(Value::Null);
            }
            "RECON_REQUEST" => self.recon(&msg),
            "AUTH_PROBE" => match self.ensure_utility() {
                Ok(()) => {
                    if let Err(e) = self.deliver(UTILITY_ROLE, &json!({ "type": "AUTH_PROBE" })) {
                        warn!("auth probe not delivered: {e}");
                    }
                }
                Err(e) => warn!("utility tab unavailable for the auth probe: {e}"),
            },
            "PROVISION_NOTEBOOK" => self.start_provisioning(msg),
            "PRIME_ROLES" => {
                let arm = msg.get("useCanvas").and_then(Value::as_bool) != Some(false);
                let roles: Vec<String> = msg
                    .get("roles")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                for role in roles.iter().filter(|r| !r.is_empty() && *r != UTILITY_ROLE) {
                    self.prime_logged(role, arm, false, false);
                }
            }
            "PRIME_SWARM_TABS" | "ENSURE_SWARM_TABS" => {
                let workers = msg
                    .get("workerCount")
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0)
                    .unwrap_or(3);
                let arm = msg.get("useCanvas").and_then(Value::as_bool) != Some(false);
                let mut roles = vec!["architect".to_string()];
                roles.extend((1..=workers).map(|i| format!("worker-{i}")));
                for (idx, role) in roles.iter().enumerate() {
                    self.prime_logged(role, arm, idx == 0, false);
                }
            }
            "DISPATCH_PROMPT" => self.dispatch(msg),
            other => info!("attached bridge ignores {other}"),
        }
    }

    fn notebook_for(&self, role: &str) -> String {
        self.notebook_map
            .get(NotebookRole::for_tab_role(role).slug())
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn tab(&self, role: &str) -> Option<Tab> {
        self.state.lock().unwrap().tabs.get(role).cloned()
    }

    fn open_tab(&mut self, role: &str, make_active: bool) -> Result<(), String> {
        let first = self.state.lock().unwrap().tabs.is_empty();
        let created = self
            .conn
            .call(None, cdp::create_target("about:blank", first, !make_active))?;
        let target = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or("Chrome returned no targetId")?
            .to_string();
        let setup = (|| {
            let attached = self.conn.call(None, cdp::attach(&target))?;
            let session = attached
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or("Chrome returned no sessionId")?
                .to_string();
            {
                let mut st = self.state.lock().unwrap();
                st.tabs.insert(role, &target, &session);
                save_targets(&self.factory_dir, &st.tabs);
            }
            self.conn.call(Some(&session), cdp::page_enable())?;
            self.conn
                .call(Some(&session), cdp::add_script(&self.page_source))?;
            self.conn
                .call(Some(&session), cdp::navigate(&self.start_url))?;
            Ok::<(), String>(())
        })();
        if let Err(e) = setup {
            self.state.lock().unwrap().tabs.remove(role);
            self.conn.fire(None, cdp::close_target(&target));
            return Err(e);
        }
        Ok(())
    }

    /// Waits until `content.js` runs in the tab's current document.
    fn wait_ready(&self, role: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.tab(role) {
                None => return Err(format!("the {role} tab is gone")),
                Some(t) if t.ready() => return Ok(()),
                Some(_) if !self.conn.alive() => {
                    return Err("the Chrome connection is closed".into())
                }
                Some(_) if Instant::now() >= deadline => {
                    return Err(format!("the {role} tab did not load in time"))
                }
                Some(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// Opens (or reuses) the AI Mode tab for `role` and waits for `content.js` to run in it.
    fn ensure_role_tab(
        &mut self,
        role: &str,
        make_active: bool,
        force_reload: bool,
    ) -> Result<(), String> {
        match self.tab(role) {
            Some(Tab {
                target_id: target,
                session_id: session,
                ..
            }) => {
                let url = self
                    .conn
                    .call(
                        None,
                        ("Target.getTargetInfo", json!({ "targetId": target })),
                    )?
                    .pointer("/targetInfo/url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if force_reload || !cdp::is_home(&url, &self.start_url) {
                    self.state.lock().unwrap().tabs.expect_load(role);
                    self.conn
                        .call(Some(&session), cdp::navigate(&self.start_url))?;
                }
                if make_active {
                    self.conn.call(None, cdp::activate(&target))?;
                }
            }
            None => self.open_tab(role, make_active)?,
        }
        self.wait_ready(role, READY_TIMEOUT)
    }

    fn deliver(&self, role: &str, msg: &Value) -> Result<Value, String> {
        let tab = self.tab(role).ok_or_else(|| format!("no {role} tab"))?;
        let ctx = tab
            .context_id
            .filter(|_| tab.ready())
            .ok_or_else(|| format!("the {role} tab is loading"))?;
        let reply = self.conn.call_for(
            Some(&tab.session_id),
            cdp::evaluate(ctx, &cdp::deliver_expression(msg), true),
            DELIVER_TIMEOUT,
        )?;
        cdp::evaluation_value(&reply)
    }

    /// The page may be between documents: retry delivery a few times.
    fn send_with_retry(&self, role: &str, msg: &Value) -> bool {
        for attempt in 1..=6 {
            match self.deliver(role, msg) {
                Ok(_) => return true,
                Err(e) => {
                    info!("deliver {} to {role} (attempt {attempt}): {e}", msg["type"]);
                    if self.wait_ready(role, Duration::from_secs(2)).is_err() {
                        thread::sleep(Duration::from_millis(400));
                    } else {
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
        false
    }

    fn ensure_and_prime(
        &mut self,
        role: &str,
        arm_canvas: bool,
        make_active: bool,
        force_reload: bool,
    ) -> Result<(), String> {
        self.ensure_role_tab(role, make_active, force_reload)?;
        let msg = json!({
            "type": "PRIME_TAB",
            "role": role,
            "armCanvas": arm_canvas && role != "architect",
            "notebook": self.notebook_for(role),
            "registry": self.registry,
        });
        if self.send_with_retry(role, &msg) {
            Ok(())
        } else {
            Err(format!("the {role} tab did not accept PRIME_TAB"))
        }
    }

    fn prime_logged(
        &mut self,
        role: &str,
        arm_canvas: bool,
        make_active: bool,
        force_reload: bool,
    ) {
        if let Err(e) = self.ensure_and_prime(role, arm_canvas, make_active, force_reload) {
            warn!("priming {role} failed: {e}");
        }
    }

    fn ensure_utility(&mut self) -> Result<(), String> {
        self.ensure_role_tab(UTILITY_ROLE, false, false)?;
        let assign =
            json!({ "type": "ASSIGN_ROLE", "role": UTILITY_ROLE, "registry": self.registry });
        if self.send_with_retry(UTILITY_ROLE, &assign) {
            Ok(())
        } else {
            Err("the utility tab did not accept ASSIGN_ROLE".into())
        }
    }

    fn recon(&mut self, msg: &Value) {
        let asked = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let mut roles = if !asked.is_empty() && asked != "system" {
            vec![asked.to_string()]
        } else {
            self.state
                .lock()
                .unwrap()
                .tabs
                .roles()
                .into_iter()
                .filter(|r| r != UTILITY_ROLE)
                .collect()
        };
        if roles.is_empty() {
            roles.push(UTILITY_ROLE.to_string());
        }
        for role in roles {
            if role == UTILITY_ROLE {
                if let Err(e) = self.ensure_utility() {
                    warn!("utility tab unavailable for recon: {e}");
                    continue;
                }
            }
            if let Err(e) = self.deliver(&role, &json!({ "type": "RECON_DUMP", "role": role })) {
                warn!("recon request to {role} not delivered: {e}");
            }
        }
    }

    fn start_provisioning(&mut self, msg: Value) {
        let msg_id = msg
            .get("msgId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bundle = self.stager.take(&msg_id).unwrap_or_default();
        if !bundle.errors.is_empty() {
            self.to_bus(cdp::provision_failure(
                &msg,
                "transport",
                &bundle.errors.join("; "),
            ));
            return;
        }
        let mut job = msg;
        job["files"] = Value::Array(bundle.files);
        self.state.lock().unwrap().provision = Some(ProvisionSlot::new(job));
        self.deliver_provisioning();
    }

    fn deliver_provisioning(&mut self) {
        let Some((msg_id, job)) = self
            .state
            .lock()
            .unwrap()
            .provision
            .as_ref()
            .map(|s| (s.msg_id().to_string(), s.delivery()))
        else {
            return;
        };
        let delivered = self.ensure_utility().is_ok() && self.send_with_retry(UTILITY_ROLE, &job);
        let mut st = self.state.lock().unwrap();
        if st.provision.as_ref().is_some_and(|s| s.msg_id() == msg_id) {
            if delivered {
                if let Some(slot) = st.provision.as_mut() {
                    slot.delivered = true;
                }
            } else {
                st.provision = None;
                drop(st);
                self.to_bus(cdp::provision_failure(
                    &job,
                    "deliver",
                    "utility tab did not accept the job",
                ));
            }
        }
    }

    fn request_fresh_thread(&mut self, role: &str, use_canvas: bool) {
        let asked = json!({ "type": "NEW_THREAD", "notebook": self.notebook_for(role) });
        let in_page = matches!(self.deliver(role, &asked), Ok(Value::Bool(true)));
        if !in_page {
            // No in-page "new thread" control: reload AI Mode and re-prime (re-selects the notebook).
            self.prime_logged(role, use_canvas, false, true);
            thread::sleep(Duration::from_millis(800));
        }
        self.to_bus(json!({
            "type": "THREAD_RESET",
            "role": role,
            "content": if in_page { "in-page" } else { "reload" },
        }));
    }

    fn dispatch(&mut self, msg: Value) {
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .unwrap_or("architect")
            .to_string();
        let use_canvas = msg
            .get("useCanvas")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if self.tab(&role).is_none() {
            self.prime_logged(&role, use_canvas, false, false);
            thread::sleep(Duration::from_millis(800));
        }
        let msg_id = msg
            .get("msgId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut outgoing = msg.clone();
        outgoing["attachments"] = json!([]);
        outgoing["compactPrompt"] = json!("");
        if let Some(bundle) = (!msg_id.is_empty())
            .then(|| self.stager.take(&msg_id))
            .flatten()
        {
            if bundle.fresh_thread {
                self.request_fresh_thread(&role, use_canvas);
            }
            if bundle.errors.is_empty() {
                outgoing["attachments"] = Value::Array(bundle.files);
                outgoing["compactPrompt"] = Value::String(bundle.compact_prompt);
            } else {
                self.to_bus(json!({
                    "type": "ATTACH_RESULT",
                    "msgId": msg_id,
                    "role": role,
                    "nodeId": msg.get("nodeId").and_then(Value::as_str).unwrap_or(""),
                    "content": json!({ "ok": false, "stage": "transport", "errors": bundle.errors }).to_string(),
                }));
            }
        }
        if let Err(first) = self.deliver(&role, &outgoing) {
            info!("dispatch to {role} failed ({first}); re-priming and retrying once");
            self.prime_logged(&role, use_canvas, false, false);
            thread::sleep(Duration::from_millis(800));
            if let Err(e) = self.deliver(&role, &outgoing) {
                warn!("dispatch to {role} failed again: {e}");
            }
        }
    }
}

/// Real-browser test of the attach path. Runs when `DF_CHROME` names a Chromium binary (CI
/// sets it to Playwright's): Chromium started with `--remote-debugging-port=0` writes the same
/// `DevToolsActivePort` file the everyday Chrome writes once remote debugging is allowed.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{start_lifecycle_ticker, v14_wiring_tests::bus_for, OutboundBridgeMsg, Phase};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        path::Path,
        process::{Child, Command, Stdio},
    };

    /// AI Mode and its notebook UI in one page. Notebooks live in localStorage, so the
    /// provisioner tab's work is visible in the role tabs (same origin), as in the real product.
    const FIXTURE: &str = r##"<!doctype html><html><head><title>AI Mode fixture</title></head><body>
<nav>
  <button id="navnb">Notebooks</button>
  <button id="newchat">New chat</button>
  <a href="https://accounts.google.com/SignOutOptions?hl=en" aria-label="Google Account: Demo">D</a>
</nav>
<aside id="panel" hidden><div id="list"></div><button id="new">New notebook</button></aside>
<section id="nb" hidden>
  <h2 id="title"></h2>
  <button aria-label="More options" id="more">&#8942;</button>
  <div role="menu" id="moremenu" hidden><div role="menuitem" id="edit">Edit instructions</div></div>
  <ul aria-label="Sources" id="sources"></ul>
  <button id="add">Add sources</button>
</section>
<main id="answers"></main>
<form id="bar" data-prompt-bar>
  <input type="file" id="fi" multiple style="display:none">
  <div id="chips"></div>
  <textarea aria-label="Ask anything" id="ta"></textarea>
  <button type="button" aria-label="Send" id="send">Send</button>
</form>
<script>
  const $ = (id) => document.getElementById(id);
  const load = () => JSON.parse(localStorage.getItem("dfnb") || "{}");
  const save = (all) => localStorage.setItem("dfnb", JSON.stringify(all));
  let open = "";
  function el(tag, attrs = {}, text = "") { const e = document.createElement(tag); for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v); e.textContent = text; return e; }
  function renderList() {
    $("list").innerHTML = "";
    for (const name of Object.keys(load())) {
      const b = el("button", {}, name);
      b.addEventListener("click", () => openNotebook(name));
      $("list").appendChild(b);
    }
  }
  function renderSources() {
    $("sources").innerHTML = "";
    for (const name of Object.keys(load()[open].sources)) {
      const li = el("li", { "data-source-name": name });
      li.appendChild(el("span", {}, name));
      const rm = el("button", { "aria-label": "Remove source" }, "Remove");
      rm.addEventListener("click", () => {
        const dlg = el("div", { role: "dialog" });
        const yes = el("button", {}, "Delete");
        yes.addEventListener("click", () => { const all = load(); delete all[open].sources[name]; save(all); dlg.remove(); renderSources(); });
        dlg.appendChild(yes);
        document.body.appendChild(dlg);
      });
      li.appendChild(rm);
      $("sources").appendChild(li);
    }
  }
  function openNotebook(name) {
    open = name;
    $("title").textContent = name;
    $("panel").hidden = true;
    $("nb").hidden = false;
    renderSources();
  }
  $("navnb").addEventListener("click", () => { $("panel").hidden = false; $("nb").hidden = true; renderList(); });
  $("new").addEventListener("click", () => {
    const dlg = el("div", { role: "dialog" });
    const input = el("input", { type: "text", placeholder: "Notebook name" });
    const create = el("button", {}, "Create");
    create.addEventListener("click", () => {
      const all = load();
      all[input.value] = { instructions: "", sources: {} };
      save(all);
      dlg.remove();
      openNotebook(input.value);
    });
    dlg.append(input, create);
    document.body.appendChild(dlg);
  });
  $("more").addEventListener("click", () => { $("moremenu").hidden = false; });
  $("edit").addEventListener("click", () => {
    $("moremenu").hidden = true;
    const dlg = el("div", { role: "dialog" });
    const ta = el("textarea", { "aria-label": "Instructions" });
    ta.value = load()[open].instructions;
    const saveBtn = el("button", {}, "Save");
    saveBtn.addEventListener("click", () => { const all = load(); all[open].instructions = ta.value.replace(/\s+$/, ""); save(all); dlg.remove(); });
    dlg.append(ta, saveBtn);
    document.body.appendChild(dlg);
  });
  $("add").addEventListener("click", () => {
    const dlg = el("div", { role: "dialog" });
    const input = el("input", { type: "file", multiple: "" });
    input.style.display = "none";
    input.addEventListener("change", () => {
      const files = Array.from(input.files);
      Promise.all(files.map((f) => f.text().then((t) => [f.name, t]))).then((pairs) => {
        const all = load();
        for (const [n, t] of pairs) all[open].sources[n] = t;
        save(all);
        setTimeout(() => { dlg.remove(); renderSources(); }, 200);
      });
    });
    dlg.appendChild(input);
    document.body.appendChild(dlg);
  });
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    const dialogs = document.querySelectorAll("[role='dialog']");
    if (dialogs.length) dialogs[dialogs.length - 1].remove();
  });
  $("fi").addEventListener("change", (e) => {
    for (const f of e.target.files) {
      const chip = el("span", { "data-attachment-id": f.name }, f.name);
      $("chips").appendChild(chip);
    }
  });
  $("newchat").addEventListener("click", () => { $("answers").innerHTML = ""; $("chips").innerHTML = ""; });
  $("send").addEventListener("click", () => {
    const hud = (document.getElementById("df-aimode-hud") || {}).textContent || "";
    const reply = hud.includes("[ARCHITECT]")
      ? JSON.stringify({ intent: "e2e", nodes: [{ id: "n1", depends_on: [], target_file: "notes/e2e.md", prompt: "write the note" }] })
      : "# E2E-WORKER-OK\nwritten by an attached tab\n";
    setTimeout(() => {
      const pre = el("pre");
      pre.appendChild(el("code", {}, reply));
      $("answers").appendChild(pre);
    }, 300);
  });
</script></body></html>"##;

    struct ChromeGuard(Child);

    impl Drop for ChromeGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn serve_fixture() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        return;
                    }
                    loop {
                        let mut header = String::new();
                        match reader.read_line(&mut header) {
                            Ok(n) if n > 2 => continue,
                            _ => break,
                        }
                    }
                    let (status, body) = if request.starts_with("GET /aimode") {
                        ("200 OK", FIXTURE)
                    } else {
                        ("404 Not Found", "")
                    };
                    let mut out = stream;
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        port
    }

    /// A second DevTools client, standing in for the user: it looks at and closes tabs.
    struct Probe {
        ws: WebSocket<TcpStream>,
        next: u64,
    }

    impl Probe {
        fn connect(profile: &Path) -> Self {
            let text = fs::read_to_string(profile.join(cdp::ACTIVE_PORT_FILE)).unwrap();
            let (port, path) = cdp::parse_active_port(&text).unwrap();
            let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let (ws, _) = tungstenite::client(cdp::ws_url(port, &path), stream).unwrap();
            Self { ws, next: 1 }
        }

        fn call(&mut self, session: Option<&str>, call: Call) -> Value {
            self.next += 1;
            let id = self.next;
            self.ws
                .send(Message::text(cdp::encode(id, session, &call)))
                .unwrap();
            loop {
                let Message::Text(t) = self.ws.read().unwrap() else {
                    continue;
                };
                if let Incoming::Reply { id: got, result } = cdp::classify(t.as_str()) {
                    if got == id {
                        return result.unwrap();
                    }
                }
            }
        }

        fn page_urls(&mut self) -> Vec<(String, String)> {
            self.call(None, ("Target.getTargets", json!({})))["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| t["type"] == "page")
                .map(|t| {
                    (
                        t["targetId"].as_str().unwrap().to_string(),
                        t["url"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        }

        /// Tabs showing the fixture, the user's own tab excluded.
        fn fixture_pages(&mut self) -> Vec<String> {
            self.page_urls()
                .into_iter()
                .filter(|(_, url)| url.contains("/aimode") && !url.contains("mine=1"))
                .map(|(id, _)| id)
                .collect()
        }

        fn open(&mut self, url: &str) -> String {
            self.call(None, cdp::create_target(url, false, true))["targetId"]
                .as_str()
                .unwrap()
                .to_string()
        }

        /// Evaluates in the page's main world, where the page's own scripts run.
        fn eval_main(&mut self, target: &str, expression: &str) -> Value {
            let session = self.call(None, cdp::attach(target))["sessionId"]
                .as_str()
                .unwrap()
                .to_string();
            let reply = self.call(
                Some(&session),
                (
                    "Runtime.evaluate",
                    json!({ "expression": expression, "returnByValue": true }),
                ),
            );
            self.call(
                None,
                ("Target.detachFromTarget", json!({ "sessionId": session })),
            );
            cdp::evaluation_value(&reply).unwrap()
        }

        fn hud_of(&mut self, target: &str) -> String {
            self.eval_main(
                target,
                "(document.getElementById('df-aimode-hud') || {}).textContent || ''",
            )
            .as_str()
            .unwrap_or("")
            .to_string()
        }
    }

    fn wait_until(
        bus: &Arc<Mutex<SharedBus>>,
        what: &str,
        secs: u64,
        mut done: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if done() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let b = bus.lock().unwrap();
        let tail: Vec<String> = b
            .logs
            .iter()
            .rev()
            .take(40)
            .rev()
            .map(|l| format!("{} {} {}", l.ts, l.level, l.text))
            .collect();
        panic!(
            "timed out waiting for {what}; status {:?}\n{}",
            b.status,
            tail.join("\n")
        );
    }

    #[test]
    fn cdp_attach_boots_dispatches_and_repairs_in_real_chromium() {
        let Ok(chrome) = std::env::var("DF_CHROME") else {
            eprintln!("DF_CHROME is not set; skipping the real-browser attach test");
            return;
        };
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::INFO)
            .try_init();
        let port = serve_fixture();
        let profile = std::env::temp_dir().join(format!("df-cdp-profile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&profile);
        fs::create_dir_all(&profile).unwrap();
        let child = Command::new(&chrome)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-gpu",
                "--remote-debugging-port=0",
                &format!("--user-data-dir={}", profile.display()),
                "about:blank",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("DF_CHROME does not start");
        let _chrome = ChromeGuard(child);

        let mut b = bus_for("cdp-e2e");
        b.bridge_connected = false;
        let ws = b.workspace.clone();
        let bus = Arc::new(Mutex::new(b));
        wait_until(&bus, "DevToolsActivePort", 30, || {
            profile.join(cdp::ACTIVE_PORT_FILE).is_file()
        });
        // The user's own tab, and a tab an earlier cockpit run left behind.
        let mut probe = Probe::connect(&profile);
        let users_tab = probe.open(&format!("http://127.0.0.1:{port}/aimode?mine=1"));
        let leftover = probe.open("about:blank#left-by-an-earlier-run");
        fs::write(
            ws.join(".factory").join(TARGETS_FILE),
            json!([leftover]).to_string(),
        )
        .unwrap();
        start_lifecycle_ticker(bus.clone());
        let cfg = CdpConfig {
            user_data_dir: profile.clone(),
            start_url: format!("http://127.0.0.1:{port}/aimode"),
            factory_dir: ws.join(".factory"),
        };
        prepare(&bus, &cfg);
        assert!(
            bus.lock().unwrap().cdp_wanted,
            "the extension must wait while Chrome can be attached"
        );
        start(bus.clone(), cfg);

        // 1. No human: attach, probe, recon, provision three notebooks, prime every role.
        wait_until(&bus, "the Ready phase", 240, || {
            bus.lock().unwrap().life.phase == Phase::Ready
        });
        {
            let b = bus.lock().unwrap();
            assert_eq!(b.bridge_owner, Some(BridgeKind::Cdp));
            assert!(b.workers.values().all(|w| w.primed));
            for slug in ["architect", "worker", "reviewer"] {
                assert!(
                    b.notebooks.roles[slug].drift().is_empty(),
                    "{slug} not synced"
                );
            }
            assert!(b
                .life
                .capabilities
                .as_ref()
                .is_some_and(|c| c.notebook_picker_present));
        }

        // 2. Our four tabs, the user's tab untouched, the leftover closed; page scripts cannot
        //    see the bridge.
        let pages = probe.fixture_pages();
        assert_eq!(
            pages.len(),
            4,
            "provisioner + architect + worker-1 + reviewer-1"
        );
        let all = probe.page_urls();
        assert!(
            all.iter().any(|(id, _)| *id == users_tab),
            "the user's tab was closed"
        );
        assert!(
            !all.iter().any(|(id, _)| *id == leftover),
            "the earlier run's tab is still open"
        );
        assert_eq!(
            probe.hud_of(&users_tab),
            "",
            "content.js was injected into a tab the cockpit did not create"
        );
        let recorded: Vec<String> = serde_json::from_str(
            &fs::read_to_string(ws.join(".factory").join(TARGETS_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(recorded.len(), 4, "the cockpit records the tabs it owns");
        for t in &pages {
            let seen = probe.eval_main(
                t,
                "[typeof window.__dfPump, typeof window.__dfDeliver, typeof window.__dfTick, typeof window.chrome?.runtime?.sendMessage]",
            );
            assert_eq!(seen[0], "undefined", "main world sees the outbox pump");
            assert_eq!(seen[1], "undefined");
            assert_eq!(seen[2], "undefined");
            assert_ne!(seen[3], "function", "main world sees the shimmed runtime");
        }
        let notebooks = probe.eval_main(
            &pages[0],
            "Object.keys(JSON.parse(localStorage.getItem('dfnb') || '{}')).sort()",
        );
        assert_eq!(
            notebooks,
            json!([
                "DF demo - architect",
                "DF demo - reviewer",
                "DF demo - worker"
            ])
        );

        // 3. An intent goes to the architect with an attachment; its DAG node lands on disk.
        {
            let mut b = bus.lock().unwrap();
            let id = "e2e-arch-1";
            let compact = dagi_core::swarm_ext::packs::compact_architect_prompt(
                1,
                "write a note",
                "REPO_MAP.md",
            );
            b.stage_attachments(
                id,
                "architect",
                &compact,
                true,
                vec![("REPO_MAP.md".into(), "# map\n".into())],
            );
            b.outbound_queue.push_back(OutboundBridgeMsg {
                msg_type: "DISPATCH_PROMPT".into(),
                msg_id: id.into(),
                role: "architect".into(),
                node_id: String::new(),
                prompt: "Plan a DAG for: write a note".into(),
                use_canvas: false,
                worker_count: 1,
            });
        }
        let note = ws.join("notes").join("e2e.md");
        wait_until(&bus, "the worker's file", 120, || note.is_file());
        assert!(fs::read_to_string(&note).unwrap().contains("E2E-WORKER-OK"));

        // 4. The user closes worker-1's tab: only that role is re-primed.
        let worker_tab = pages
            .iter()
            .find(|t| probe.hud_of(t).contains("[WORKER-1]"))
            .cloned()
            .expect("a tab primed as worker-1");
        let architect_prime = bus.lock().unwrap().life.prime.get("architect").copied();
        probe.call(None, cdp::close_target(&worker_tab));
        wait_until(&bus, "worker-1 released", 30, || {
            !bus.lock().unwrap().workers["worker-1"].primed
        });
        wait_until(&bus, "worker-1 re-primed", 90, || {
            let b = bus.lock().unwrap();
            b.workers["worker-1"].primed && b.life.phase == Phase::Ready
        });
        assert_eq!(
            bus.lock().unwrap().life.prime.get("architect").copied(),
            architect_prime
        );
        assert_eq!(probe.fixture_pages().len(), 4);
        let _ = fs::remove_dir_all(&profile);
    }
}
