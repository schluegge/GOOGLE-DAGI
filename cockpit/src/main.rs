mod api_route;
mod cdp_bridge;
mod intake_route;

use dagi_core::{cdp, compute::ComputeConfig, hub_auth, swarm_ext};
use gpui_kit::component::{
    badge::Badge,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    notification::Notification,
    progress::Progress,
    scroll::ScrollableElement as _,
    tab::{Tab, TabBar},
    ActiveTheme as _, IconName, Sizable as _, Theme, ThemeMode, WindowExt as _,
};
use gpui_kit::{
    actions, div, prelude::*, px, size, App, Bounds, Context, Entity, FocusHandle, Focusable,
    FontWeight, KeyBinding, Subscription, Window, WindowBounds, WindowOptions,
};
use petgraph::{
    algo::{is_cyclic_directed, toposort},
    dot::{Config as DotConfig, Dot},
    stable_graph::{NodeIndex, StableDiGraph},
    Direction,
};
use rusqlite::{params, Connection};
use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use soft_canonicalize::anchored_canonicalize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use swarm_ext::{
    lessons::{self as df_lessons, LessonBook},
    lifecycle::{self, Action, Auth, Phase, Snapshot, Track},
    notebooks::{NotebookEntry, NotebookManifest},
    packs,
    provision::{self, NotebookPlan, ProvisionReport},
    recon::{self, AiModeCapabilities},
    roles::{self, NodeKind},
    selectors,
    store::{self as df_store, AttachmentStore},
    wire,
};
use tracing::{error, info, warn};
use tracing_subscriber::prelude::*;
use tree_sitter::{Language, Node as TsNode, Parser};
use tree_sitter_md::MarkdownParser;
use walkdir::WalkDir;

actions!(
    cockpit,
    [
        SubmitIntent,
        ClearTelemetry,
        ToggleThemeMode,
        PrimeSwarmShortcut
    ]
);

const MD_FENCE: &str = swarm_ext::FENCE;

/// Wall-clock helpers (jiff; chrono is unmaintained per RUSTSEC-2026-0543).
mod clock {
    /// Local time as RFC 3339 with offset, e.g. `2026-12-20T11:10:25.123+01:00`. Matches the
    /// format v13 journals stored, so `ORDER BY created_at` keeps working across the upgrade.
    pub fn now_rfc3339() -> String {
        jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
            .to_string()
    }

    pub fn now_millis() -> i64 {
        jiff::Timestamp::now().as_millisecond()
    }

    pub fn now_fmt(fmt: &str) -> String {
        jiff::ZonedDateTime::now().strftime(fmt).to_string()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn formats_are_stable() {
            let r = super::now_rfc3339();
            assert_eq!(&r[4..5], "-");
            assert_eq!(&r[10..11], "T");
            assert!(r[r.len() - 6..].starts_with(['+', '-']), "{r}");
            assert!(super::now_millis() > 1_700_000_000_000);
            assert_eq!(super::now_fmt("%H:%M:%S").len(), 8);
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
struct OutboundBridgeMsg {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(rename = "msgId", default)]
    msg_id: String,
    #[serde(default)]
    role: String,
    #[serde(rename = "nodeId", default)]
    node_id: String,
    #[serde(default)]
    prompt: String,
    #[serde(rename = "useCanvas", default)]
    use_canvas: bool,
    #[serde(rename = "workerCount", default)]
    worker_count: usize,
}

#[derive(Clone, Deserialize, Serialize, Debug)]
struct InboundBridgeMsg {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(rename = "msgId", default)]
    msg_id: String,
    #[serde(default)]
    role: String,
    #[serde(rename = "nodeId", default)]
    node_id: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(rename = "canvasArmed", default)]
    canvas_armed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum DagNodeState {
    Pending,
    Running,
    Healing,
    Completed,
    Failed,
}

impl DagNodeState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Healing => "Healing",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "Completed" => Self::Completed,
            "Failed" => Self::Failed,
            // Running/Healing nodes were interrupted by a crash: re-run them.
            _ => Self::Pending,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
struct IncomingDagNode {
    id: String,
    #[serde(default)]
    depends_on: Vec<String>,
    target_file: String,
    prompt: String,
    #[serde(default)]
    kind: NodeKind,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
struct IncomingDagGraph {
    #[serde(default)]
    intent: Option<String>,
    nodes: Vec<IncomingDagNode>,
}

fn validate_dag_json_schema(raw_json: &str) -> Result<IncomingDagGraph, String> {
    let root_schema = schema_for!(IncomingDagGraph);
    let schema_val = serde_json::to_value(&root_schema).map_err(|e| e.to_string())?;
    let validator = jsonschema::validator_for(&schema_val)
        .map_err(|e| format!("Schema compiler error: {}", e))?;
    let instance: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|e| format!("JSON syntax error: {}", e))?;

    let mut errors = Vec::new();
    for err in validator.iter_errors(&instance) {
        errors.push(format!("Path `{}`: {}", err.instance_path(), err));
    }
    if !errors.is_empty() {
        return Err(format!(
            "JSON Schema validation failed:\n{}",
            errors.join("\n")
        ));
    }

    let parsed: IncomingDagGraph =
        serde_json::from_value(instance).map_err(|e| format!("Deserialization error: {}", e))?;
    if parsed.nodes.is_empty() {
        return Err("Schema rule failed: `nodes` array must contain at least 1 task.".into());
    }
    Ok(parsed)
}

#[derive(Clone, Debug)]
struct DagNode {
    id: String,
    depends_on: Vec<String>,
    target_file: String,
    prompt: String,
    state: DagNodeState,
    assigned_worker: Option<String>,
    retry_count: u8,
    last_good_content: String,
    extracted_signatures: Vec<String>,
    injected_context_count: usize,
    last_error: String,
    kind: NodeKind,
    last_failed_content: String,
}

impl fmt::Display for DagNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}] ({:?})", self.id, self.target_file, self.state)
    }
}

#[derive(Clone)]
struct CanvasTabSlot {
    worker_id: String,
    role: String,
    primed: bool,
    canvas_armed: bool,
    busy_node: Option<String>,
    /// E5: endpoint name when this slot is an API worker (no tab, no priming).
    api: Option<String>,
}

#[derive(Clone)]
struct TelemetryLine {
    ts: String,
    level: String,
    text: String,
}

struct DurableSqliteJournal {
    db_path: PathBuf,
}

impl DurableSqliteJournal {
    fn open(workspace: &Path) -> Result<Self, String> {
        let factory_dir = workspace.join(".factory");
        fs::create_dir_all(&factory_dir).map_err(|e| e.to_string())?;
        let db_path = factory_dir.join("DAG_JOURNAL.sqlite");
        let conn = Connection::open(&db_path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS dag_runs (
                 run_id TEXT PRIMARY KEY,
                 intent TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 status TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS dag_nodes (
                 run_id TEXT NOT NULL,
                 node_order INTEGER NOT NULL,
                 node_id TEXT NOT NULL,
                 depends_on_json TEXT NOT NULL,
                 target_file TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 state TEXT NOT NULL,
                 retry_count INTEGER NOT NULL,
                 last_good_content TEXT NOT NULL,
                 extracted_signatures_json TEXT NOT NULL,
                 injected_context_count INTEGER NOT NULL,
                 last_error TEXT NOT NULL,
                 PRIMARY KEY (run_id, node_id)
             );
             CREATE TABLE IF NOT EXISTS journal_events (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 run_id TEXT NOT NULL,
                 ts TEXT NOT NULL,
                 node_id TEXT NOT NULL,
                 event_type TEXT NOT NULL,
                 detail TEXT NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;
        // v14 migration: ignore the error when the column already exists.
        let _ = conn.execute(
            "ALTER TABLE dag_nodes ADD COLUMN kind TEXT NOT NULL DEFAULT 'code'",
            [],
        );
        Ok(Self { db_path })
    }

    fn persist_full_dag(
        &self,
        run_id: &str,
        intent: &str,
        nodes: &[DagNode],
    ) -> Result<(), String> {
        let mut conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let now = clock::now_rfc3339();
        tx.execute(
            "INSERT OR REPLACE INTO dag_runs (run_id, intent, created_at, status) VALUES (?1, ?2, ?3, ?4)",
            params![run_id, intent, now, "ACTIVE"],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM dag_nodes WHERE run_id = ?1", params![run_id])
            .map_err(|e| e.to_string())?;

        for (idx, n) in nodes.iter().enumerate() {
            let deps_json = serde_json::to_string(&n.depends_on).unwrap_or_else(|_| "[]".into());
            let sigs_json =
                serde_json::to_string(&n.extracted_signatures).unwrap_or_else(|_| "[]".into());
            tx.execute(
                "INSERT INTO dag_nodes (run_id, node_order, node_id, depends_on_json, target_file, prompt, state, retry_count, last_good_content, extracted_signatures_json, injected_context_count, last_error, kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    run_id,
                    idx as i64,
                    n.id,
                    deps_json,
                    n.target_file,
                    n.prompt,
                    n.state.as_str(),
                    n.retry_count as i64,
                    n.last_good_content,
                    sigs_json,
                    n.injected_context_count as i64,
                    n.last_error,
                    n.kind.as_str()
                ],
            )
            .map_err(|e| e.to_string())?;
        }

        tx.execute(
            "INSERT INTO journal_events (run_id, ts, node_id, event_type, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                run_id,
                now,
                "GRAPH",
                "DAG_COMMITTED",
                format!("Persisted {} topological nodes", nodes.len())
            ],
        )
        .map_err(|e| e.to_string())?;

        tx.commit().map_err(|e| e.to_string())
    }

    fn checkpoint_node(
        &self,
        run_id: &str,
        node: &DagNode,
        event_type: &str,
        detail: &str,
    ) -> Result<(), String> {
        let mut conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let now = clock::now_rfc3339();
        let sigs_json =
            serde_json::to_string(&node.extracted_signatures).unwrap_or_else(|_| "[]".into());

        tx.execute(
            "UPDATE dag_nodes SET state = ?1, retry_count = ?2, last_good_content = ?3, extracted_signatures_json = ?4, injected_context_count = ?5, last_error = ?6 WHERE run_id = ?7 AND node_id = ?8",
            params![
                node.state.as_str(),
                node.retry_count as i64,
                node.last_good_content,
                sigs_json,
                node.injected_context_count as i64,
                node.last_error,
                run_id,
                node.id
            ],
        )
        .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT INTO journal_events (run_id, ts, node_id, event_type, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![run_id, now, node.id, event_type, detail],
        )
        .map_err(|e| e.to_string())?;

        tx.commit().map_err(|e| e.to_string())
    }

    fn mark_run_completed(&self, run_id: &str) -> Result<(), String> {
        let conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE dag_runs SET status = 'COMPLETED' WHERE run_id = ?1",
            params![run_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn load_latest_incomplete_run(&self) -> Result<Option<(String, String, Vec<DagNode>)>, String> {
        let conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT run_id, intent FROM dag_runs WHERE status = 'ACTIVE' ORDER BY created_at DESC LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let Some(row) = rows.next().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let run_id: String = row.get(0).map_err(|e| e.to_string())?;
        let intent: String = row.get(1).map_err(|e| e.to_string())?;

        let mut node_stmt = conn
            .prepare("SELECT node_id, depends_on_json, target_file, prompt, state, retry_count, last_good_content, extracted_signatures_json, injected_context_count, last_error, kind FROM dag_nodes WHERE run_id = ?1 ORDER BY node_order ASC")
            .map_err(|e| e.to_string())?;
        let node_iter = node_stmt
            .query_map(params![&run_id], |r| {
                let deps_str: String = r.get(1)?;
                let state_str: String = r.get(4)?;
                let retry_i64: i64 = r.get(5)?;
                let sigs_str: String = r.get(7)?;
                let inj_i64: i64 = r.get(8)?;
                Ok(DagNode {
                    id: r.get(0)?,
                    depends_on: serde_json::from_str(&deps_str).unwrap_or_default(),
                    target_file: r.get(2)?,
                    prompt: r.get(3)?,
                    state: DagNodeState::from_str(&state_str),
                    assigned_worker: None,
                    retry_count: retry_i64.max(0) as u8,
                    last_good_content: r.get(6)?,
                    extracted_signatures: serde_json::from_str(&sigs_str).unwrap_or_default(),
                    injected_context_count: inj_i64.max(0) as usize,
                    last_error: r.get(9)?,
                    kind: NodeKind::parse(&r.get::<_, String>(10)?),
                    last_failed_content: String::new(),
                })
            })
            .map_err(|e| e.to_string())?;

        let mut restored = Vec::new();
        for n in node_iter.flatten() {
            restored.push(n);
        }
        if restored.is_empty() {
            Ok(None)
        } else {
            Ok(Some((run_id, intent, restored)))
        }
    }

    fn recent_events(&self, limit: usize) -> Vec<(String, String, String, String)> {
        let Ok(conn) = Connection::open(&self.db_path) else {
            return Vec::new();
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT ts, node_id, event_type, detail FROM journal_events ORDER BY seq DESC LIMIT ?1",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }
}

/// Tab role of the extension's utility tab (auth probes, recon, notebook provisioning).
const UTILITY_ROLE: &str = "provisioner";

/// A notebook provisioning run in flight: what was planned and sent, for the read-back check.
struct ProvisionJob {
    msg_id: String,
    slug: String,
    track: Track,
    /// The manifest entry as it was when the run started; only these hashes are marked synced.
    entry: NotebookEntry,
    plan: NotebookPlan,
    instructions: String,
}

/// E1 lifecycle state the cockpit keeps between `lifecycle::decide` calls.
struct LifeState {
    epoch: Instant,
    phase: Phase,
    auth: Auth,
    human_gate: String,
    auth_probe: Option<Track>,
    recon: Option<Track>,
    /// A `RECON_DUMP` arrived in this session (capabilities are re-read every boot).
    recon_done: bool,
    capabilities: Option<AiModeCapabilities>,
    provision: Option<ProvisionJob>,
    sync_failures: BTreeMap<String, u32>,
    /// Notebooks whose synced state was reset once because a tab could not select them.
    resynced: BTreeSet<String>,
    prime: BTreeMap<String, Track>,
    /// Increments on every authenticated hub connection; a closing connection only marks the
    /// bridge down if no newer one has replaced it.
    bridge_generation: u64,
}

impl LifeState {
    fn new(capabilities: Option<AiModeCapabilities>) -> Self {
        Self {
            epoch: Instant::now(),
            phase: Phase::Offline,
            auth: Auth::Unknown,
            human_gate: String::new(),
            auth_probe: None,
            recon: None,
            recon_done: false,
            capabilities,
            provision: None,
            sync_failures: BTreeMap::new(),
            resynced: BTreeSet::new(),
            prime: BTreeMap::new(),
            bridge_generation: 0,
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// A new extension session: everything it was asked before is void.
    fn reset_requests(&mut self) {
        self.auth = Auth::Unknown;
        self.human_gate.clear();
        self.auth_probe = None;
        self.recon = None;
        self.provision = None;
        self.prime.clear();
    }
}

/// Which bridge owns the outbound queues. Only one drives Chrome at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BridgeKind {
    /// The MV3 extension through the native-messaging host (fallback until E3b).
    Native,
    /// The cockpit attached to the user's own Chrome over the DevTools protocol (E3).
    Cdp,
}

impl BridgeKind {
    fn label(self) -> &'static str {
        match self {
            BridgeKind::Native => "extension",
            BridgeKind::Cdp => "attached to your Chrome",
        }
    }
}

struct SharedBus {
    workspace: PathBuf,
    worker_tab_count: usize,
    bridge_connected: bool,
    bridge_owner: Option<BridgeKind>,
    /// Why the attach bridge is not connected yet (shown while offline).
    bridge_hint: String,
    /// Chrome has remote debugging on and the attach bridge is trying: the extension waits.
    cdp_wanted: bool,
    shadow_git: bool,
    pending_toast: Option<String>,
    journal: DurableSqliteJournal,
    current_run_id: String,
    recovered_node_count: usize,
    workers: BTreeMap<String, CanvasTabSlot>,
    outbound_queue: VecDeque<OutboundBridgeMsg>,
    /// v14 frames (attachments, registry, notebook map, recon requests); drained before outbound_queue.
    outbound_frames: VecDeque<serde_json::Value>,
    attachments: Option<AttachmentStore>,
    notebooks: NotebookManifest,
    selector_registry: serde_json::Value,
    lessons: LessonBook,
    life: LifeState,
    dag_intent: String,
    dag_graph: StableDiGraph<DagNode, &'static str>,
    node_lookup: HashMap<String, NodeIndex>,
    topo_order: Vec<NodeIndex>,
    dot_snapshot: String,
    logs: Vec<TelemetryLine>,
    status: String,
    last_checkpoint: Option<String>,
    /// E5 API adapter state (`api_route`).
    api: api_route::ApiState,
}

impl SharedBus {
    /// Queues `raw` for the architect: the typed intent and the intake (E6) share this path.
    fn queue_architect_intent(&mut self, raw: &str) {
        self.reconcile();
        let worker_count = self
            .workers
            .values()
            .filter(|w| w.role != "architect")
            .count()
            .max(1);
        let prompt = compile_architect_prompt(&self.workspace, worker_count, raw);
        self.dag_intent = raw.to_string();
        self.dag_graph.clear();
        self.node_lookup.clear();
        self.topo_order.clear();
        let arch_msg_id = clock::now_millis().to_string();
        let repo_map = build_repo_map_pack(&self.workspace);
        let arch_compact = packs::compact_architect_prompt(worker_count, raw, "REPO_MAP.md");
        self.stage_attachments(
            &arch_msg_id,
            "architect",
            &arch_compact,
            true,
            vec![("REPO_MAP.md".into(), repo_map)],
        );
        self.outbound_queue.push_back(OutboundBridgeMsg {
            msg_type: "DISPATCH_PROMPT".into(),
            msg_id: arch_msg_id,
            role: "architect".into(),
            node_id: String::new(),
            prompt,
            use_canvas: false,
            worker_count: 0,
        });
        self.status = format!("AI Mode Architect decomposing DAG for: {}", raw);
        self.log(
            "INFO",
            format!("Queued intent for Google AI Mode Architect: \"{}\"", raw),
        );
    }

    fn log(&mut self, level: &str, msg: impl Into<String>) {
        let ts = clock::now_fmt("%H:%M:%S");
        let text = msg.into();
        match level {
            "ERR" => error!("{}", text),
            "WARN" => warn!("{}", text),
            _ => info!("{}", text),
        }
        self.logs.push(TelemetryLine {
            ts: ts.clone(),
            level: level.to_string(),
            text: text.clone(),
        });
        if self.logs.len() > 400 {
            self.logs.remove(0);
        }
        let tel_path = self.workspace.join(".factory").join("TELEMETRY.jsonl");
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(tel_path)
        {
            let entry = serde_json::json!({ "ts": ts, "level": level, "event": text });
            let _ = writeln!(f, "{}", entry);
        }
    }

    /// Stores `files` as attachments and queues the frames that must precede the
    /// DISPATCH_PROMPT `msg_id`. On any storage failure the manifest is still sent (so a fresh
    /// thread can be opened) but without attachments or compact prompt: the tab then submits
    /// the full inline prompt exactly as v13 did.
    fn stage_attachments(
        &mut self,
        msg_id: &str,
        role: &str,
        compact_prompt: &str,
        fresh_thread: bool,
        files: Vec<(String, String)>,
    ) {
        // An API worker gets the packs inline in its request instead of as attachment frames.
        if self.is_api_worker(role) {
            self.api_stage(msg_id, compact_prompt, fresh_thread, files);
            return;
        }
        let mut blobs = Vec::new();
        let mut failure: Option<String> = None;
        match self.attachments.as_ref() {
            Some(st) => {
                for (name, text) in files.iter().take(swarm_ext::MAX_ATTACHMENTS_PER_PROMPT) {
                    match st.put_text(name, text) {
                        Ok(b) => blobs.push(b),
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                }
            }
            None => failure = Some("attachment store unavailable".into()),
        }
        if let Some(err) = &failure {
            blobs.clear();
            self.log(
                "WARN",
                format!(
                    "Attachments for {} fell back to inline prompt: {}",
                    msg_id, err
                ),
            );
        }
        let compact = if blobs.is_empty() { "" } else { compact_prompt };
        let names: Vec<String> = blobs.iter().map(|b| b.reference.name.clone()).collect();
        let bytes: usize = blobs.iter().map(|b| b.reference.size).sum();
        self.outbound_frames.extend(wire::build_dispatch_frames(
            msg_id,
            compact,
            fresh_thread,
            &blobs,
        ));
        if !names.is_empty() {
            swarm_ext::telemetry(
                &self.workspace,
                "ATTACH_STAGED",
                serde_json::json!({ "msgId": msg_id, "files": names, "bytes": bytes, "freshThread": fresh_thread }),
            );
        }
    }

    fn push_handshake_frames(&mut self) {
        self.outbound_frames
            .push_back(selectors::registry_frame(&self.selector_registry));
        self.outbound_frames
            .push_back(self.notebooks.notebook_map_frame());
    }

    fn refresh_notebooks(&mut self) {
        let project = self.notebooks.project.clone();
        let schema = serde_json::to_string_pretty(&schema_for!(IncomingDagGraph))
            .unwrap_or_else(|_| "{}".to_string());
        match swarm_ext::notebooks::materialize(&self.workspace, &project, &schema) {
            Ok(m) => self.notebooks = m,
            Err(e) => self.log("WARN", format!("Notebook materialization failed: {}", e)),
        }
    }

    fn holdout_scenarios(&self) -> Vec<(String, String)> {
        let dir = self.workspace.join(".factory").join("holdout_scenarios");
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(&dir) else {
            return out;
        };
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("feature"))
            .collect();
        paths.sort();
        let mut budget = 64 * 1024usize;
        for p in paths {
            let Ok(body) = fs::read_to_string(&p) else {
                continue;
            };
            if body.len() > budget {
                break;
            }
            budget -= body.len();
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((name, body));
        }
        out
    }

    fn snapshot(&self, now_ms: u64) -> Snapshot {
        let life = &self.life;
        // API workers have no tab to open, prime or provision a notebook for.
        let pool: Vec<(String, bool)> = self
            .workers
            .iter()
            .filter(|(_, w)| w.api.is_none())
            .map(|(k, w)| (k.clone(), w.primed))
            .collect();
        let needs_sync = provision::needed_slugs(pool.iter().map(|(r, _)| r.as_str()))
            .into_iter()
            .filter(|slug| {
                life.sync_failures.get(slug).copied().unwrap_or(0)
                    < lifecycle::MAX_PROVISION_FAILURES
                    && self
                        .notebooks
                        .roles
                        .get(slug)
                        .is_some_and(|e| !e.drift().is_empty())
            })
            .collect();
        Snapshot {
            now_ms,
            bridge: self.bridge_connected,
            auth: life.auth,
            human_gate: life.human_gate.clone(),
            auth_probe: life.auth_probe,
            capabilities_known: life.recon_done,
            recon: life.recon,
            notebooks_supported: life
                .capabilities
                .as_ref()
                .is_some_and(|c| c.notebook_picker_present),
            needs_sync,
            provision: life.provision.as_ref().map(|j| (j.slug.clone(), j.track)),
            pool,
            prime: life.prime.clone(),
        }
    }

    fn reconcile(&mut self) {
        let now = self.life.now_ms();
        self.reconcile_at(now);
    }

    /// One lifecycle step: observe, decide, act. Called on every bridge event and by the
    /// cockpit's 2 s ticker, so timeouts and retries need no other timer.
    fn reconcile_at(&mut self, now_ms: u64) {
        let (phase, actions) = lifecycle::decide(&self.snapshot(now_ms));
        for action in actions {
            match action {
                Action::ProbeAuth => {
                    self.life.auth_probe =
                        Some(Track::start(self.life.auth_probe.as_ref(), now_ms));
                    self.outbound_frames
                        .push_back(serde_json::json!({ "type": "AUTH_PROBE" }));
                }
                Action::RequestRecon => {
                    let track = Track::start(self.life.recon.as_ref(), now_ms);
                    if track.attempts > 1 {
                        self.log("WARN", "DOM recon got no answer; asking again");
                    }
                    self.life.recon = Some(track);
                    self.outbound_frames.push_back(
                        serde_json::json!({ "type": "RECON_REQUEST", "role": UTILITY_ROLE }),
                    );
                }
                Action::Provision(slug) => self.start_provisioning(&slug, now_ms),
                Action::Prime(roles) => {
                    for r in &roles {
                        let track = Track::start(self.life.prime.get(r), now_ms);
                        self.life.prime.insert(r.clone(), track);
                    }
                    self.log("INFO", format!("Priming tab(s): {}", roles.join(", ")));
                    self.outbound_frames.push_back(serde_json::json!({
                        "type": "PRIME_ROLES",
                        "roles": roles,
                        "useCanvas": true
                    }));
                }
            }
        }
        if phase != self.life.phase {
            self.life.phase = phase;
            self.on_phase_change(phase);
        }
    }

    fn offline_text(&self) -> String {
        if self.bridge_hint.is_empty() {
            "Waiting for Chrome: turn on chrome://inspect/#remote-debugging once (or connect the extension)".into()
        } else {
            format!("Waiting for Chrome: {}", self.bridge_hint)
        }
    }

    /// Records why attaching to Chrome is not done yet; shown in the status while offline.
    fn set_bridge_hint(&mut self, hint: &str) {
        if self.bridge_hint == hint {
            return;
        }
        self.bridge_hint = hint.to_string();
        if !hint.is_empty() {
            self.log("INFO", format!("Chrome attach: {hint}"));
        }
        if self.life.phase == Phase::Offline {
            self.status = format!("[{}] {}", Phase::Offline.as_str(), self.offline_text());
        }
    }

    /// The extension may take the queues only when no bridge owns them and the attach bridge
    /// is not trying (attach is the primary path; the extension is the fallback).
    fn native_may_claim(&self) -> bool {
        self.bridge_owner.is_none() && !self.cdp_wanted
    }

    fn on_phase_change(&mut self, phase: Phase) {
        let primed = self.workers.values().filter(|w| w.primed).count();
        let total = self.workers.len();
        let (level, text) = match phase {
            Phase::Offline => ("WARN", self.offline_text()),
            Phase::HumanGate => (
                "WARN",
                format!(
                    "Paused: Google shows a check that needs a person ({}). Solve it in Chrome; the swarm resumes by itself.",
                    self.life.human_gate
                ),
            ),
            Phase::AuthRequired => (
                "WARN",
                "Paused: Chrome is signed out of Google. Sign in once; the swarm resumes by itself."
                    .to_string(),
            ),
            Phase::Calibrating => ("INFO", "Checking sign-in and reading the AI Mode page".into()),
            Phase::Provisioning => ("INFO", "Creating and syncing AI Mode notebooks".into()),
            Phase::Priming => ("INFO", format!("Priming tabs ({primed}/{total} ready)")),
            Phase::Degraded => (
                "WARN",
                format!("Running degraded: {primed}/{total} tabs primed, retrying the rest"),
            ),
            Phase::Ready => ("OK", format!("All {total} tabs primed and ready")),
        };
        self.status = format!("[{}] {}", phase.as_str(), text);
        self.log(level, format!("Lifecycle -> {}: {}", phase.as_str(), text));
        if phase == Phase::Ready {
            self.pending_toast = Some(text);
        }
    }

    /// Queues the source files (ATTACH_* frames) and the PROVISION_NOTEBOOK job for one notebook.
    fn start_provisioning(&mut self, slug: &str, now_ms: u64) {
        let prev = self.life.provision.take();
        if let Some(p) = prev.as_ref().filter(|p| p.slug == slug && p.track.open) {
            self.log(
                "WARN",
                format!(
                    "Notebook `{}` provisioning timed out",
                    p.entry.notebook_name
                ),
            );
            if self.note_sync_failure(slug) {
                return;
            }
        }
        let Some(entry) = self.notebooks.roles.get(slug).cloned() else {
            return;
        };
        let plan = provision::plan(slug, &entry);
        let dir = self.workspace.join(".factory").join("notebooks").join(slug);
        let prepared = fs::read_to_string(dir.join("INSTRUCTIONS.md"))
            .map_err(|e| format!("INSTRUCTIONS.md: {e}"))
            .and_then(|instructions| {
                // Notebook sources skip the prompt file-input accept list: the notebook's own
                // "Add sources" input decides what it takes.
                let store = AttachmentStore::open(&self.workspace)?;
                let mut blobs = Vec::new();
                for name in &plan.add {
                    let bytes = fs::read(dir.join("sources").join(name))
                        .map_err(|e| format!("{name}: {e}"))?;
                    blobs.push(store.put_bytes(name, df_store::mime_for(name), bytes)?);
                }
                Ok((instructions, blobs))
            });
        let (instructions, blobs) = match prepared {
            Ok(v) => v,
            Err(e) => {
                self.log(
                    "ERR",
                    format!("Notebook `{}` cannot be provisioned: {}", slug, e),
                );
                self.note_sync_failure(slug);
                return;
            }
        };
        let track = Track::start(prev.as_ref().map(|p| &p.track), now_ms);
        let msg_id = format!("prov-{}-{}-{}", slug, clock::now_millis(), track.attempts);
        self.outbound_frames
            .extend(wire::build_dispatch_frames(&msg_id, "", false, &blobs));
        self.outbound_frames
            .push_back(provision::request_frame(&msg_id, &plan, &instructions));
        self.log(
            "INFO",
            format!(
                "Provisioning notebook `{}` (instructions: {}, upload: {:?}, remove: {:?})",
                plan.notebook_name,
                if plan.set_instructions {
                    "update"
                } else {
                    "keep"
                },
                plan.add,
                plan.remove
            ),
        );
        self.life.provision = Some(ProvisionJob {
            msg_id,
            slug: slug.to_string(),
            track,
            entry,
            plan,
            instructions,
        });
    }

    /// Counts a failed sync; returns true once the notebook is given up for this session.
    fn note_sync_failure(&mut self, slug: &str) -> bool {
        let n = {
            let f = self.life.sync_failures.entry(slug.to_string()).or_insert(0);
            *f += 1;
            *f
        };
        let gave_up = n >= lifecycle::MAX_PROVISION_FAILURES;
        if gave_up {
            self.log(
                "WARN",
                format!(
                    "Notebook `{}` failed to sync {} times; its tabs prime without it (instructions still go inline)",
                    slug, n
                ),
            );
        }
        gave_up
    }

    fn on_notebook_provisioned(&mut self, msg_id: &str, content: &str) {
        let Some(job) = self.life.provision.take_if(|j| j.msg_id == msg_id) else {
            self.log(
                "WARN",
                format!("Ignored a provisioning report for unknown job {}", msg_id),
            );
            return;
        };
        let report: ProvisionReport =
            serde_json::from_str(content).unwrap_or_else(|e| ProvisionReport {
                step: "report".into(),
                error: format!("unreadable report: {e}"),
                ..Default::default()
            });
        match provision::verify(&job.entry, &job.plan, &job.instructions, &report) {
            Ok(()) => {
                let when = clock::now_rfc3339();
                if let Some(e) = self.notebooks.roles.get_mut(&job.slug) {
                    e.synced_instructions_sha256 = job.entry.instructions_sha256.clone();
                    e.synced_sources = job.entry.sources.clone();
                    e.last_synced = when;
                }
                self.life.sync_failures.remove(&job.slug);
                let ws = self.workspace.clone();
                if let Err(e) = self.notebooks.save(&ws) {
                    self.log("ERR", format!("NOTEBOOKS.json save failed: {}", e));
                }
                self.outbound_frames
                    .push_back(self.notebooks.notebook_map_frame());
                self.log(
                    "OK",
                    format!(
                        "Notebook `{}` {} and verified ({} sources)",
                        job.plan.notebook_name,
                        if report.created { "created" } else { "synced" },
                        report.sources.len()
                    ),
                );
            }
            Err(e) => {
                self.log(
                    "WARN",
                    format!("Notebook `{}` not synced: {}", job.plan.notebook_name, e),
                );
                self.note_sync_failure(&job.slug);
            }
        }
    }

    /// A tab could not select its notebook although it is recorded as synced (deleted or renamed
    /// in AI Mode): forget the synced state once so the next reconcile provisions it again.
    fn on_notebook_missing(&mut self, tab_role: &str) {
        let supported = self
            .life
            .capabilities
            .as_ref()
            .is_some_and(|c| c.notebook_picker_present);
        let slug = roles::NotebookRole::for_tab_role(tab_role)
            .slug()
            .to_string();
        if !supported || self.life.resynced.contains(&slug) {
            return;
        }
        let Some(e) = self.notebooks.roles.get_mut(&slug) else {
            return;
        };
        if !e.drift().is_empty() {
            return;
        }
        e.synced_instructions_sha256.clear();
        e.synced_sources.clear();
        let name = e.notebook_name.clone();
        self.life.resynced.insert(slug);
        self.log(
            "WARN",
            format!(
                "Notebook `{}` is missing in AI Mode; provisioning it again",
                name
            ),
        );
    }

    /// The tab of `role` is gone or broken: requeue its node and let reconcile re-prime it alone.
    fn release_tab(&mut self, role: &str) {
        let node = self.workers.get_mut(role).and_then(|w| {
            w.primed = false;
            w.canvas_armed = false;
            w.busy_node.take()
        });
        if let Some(nid) = node {
            if let Some(&idx) = self.node_lookup.get(&nid) {
                if let Some(n) = self.dag_graph.node_weight_mut(idx) {
                    if n.state == DagNodeState::Running {
                        n.state = DagNodeState::Pending;
                        n.assigned_worker = None;
                    }
                }
            }
        }
        self.life.prime.remove(role);
    }

    /// Manual override (Ctrl+P): re-primes every role tab at once.
    fn enqueue_prime_swarm(&mut self) {
        let wc = self.worker_tab_count;
        self.outbound_queue.push_back(OutboundBridgeMsg {
            msg_type: "PRIME_SWARM_TABS".into(),
            msg_id: clock::now_millis().to_string(),
            role: "system".into(),
            node_id: String::new(),
            prompt: String::new(),
            use_canvas: true,
            worker_count: wc,
        });
        self.status = format!(
            "Priming 1 Architect + {} Worker tabs with auto-Canvas...",
            wc
        );
        self.log(
            "INFO",
            format!(
                "Dispatched PRIME_SWARM_TABS (1 Architect + {} Canvas Workers)",
                wc
            ),
        );
    }

    fn refresh_dot_export(&mut self) {
        let dot_renderer = Dot::with_attr_getters(
            &self.dag_graph,
            &[DotConfig::EdgeNoLabel, DotConfig::NodeNoLabel],
            &|_, _| String::new(),
            &|_, (_, node)| format!("label = {:?}", node.to_string()),
        );
        let dot = format!("{}", dot_renderer);
        self.dot_snapshot = dot.clone();
        let dot_path = self.workspace.join(".factory").join("GRAPH.dot");
        let _ = fs::write(dot_path, dot);
    }

    fn hydrate_graph_from_nodes(&mut self, nodes: Vec<DagNode>) -> Result<usize, String> {
        let mut graph = StableDiGraph::<DagNode, &'static str>::new();
        let mut lookup = HashMap::<String, NodeIndex>::new();

        for n in nodes {
            if lookup.contains_key(&n.id) {
                return Err(format!("Duplicate DAG node id `{}`", n.id));
            }
            let id = n.id.clone();
            let idx = graph.add_node(n);
            lookup.insert(id, idx);
        }

        let edges: Vec<(NodeIndex, NodeIndex)> = {
            let mut list = Vec::new();
            for idx in graph.node_indices() {
                let n = &graph[idx];
                for dep in &n.depends_on {
                    let Some(&from_idx) = lookup.get(dep) else {
                        return Err(format!("Node `{}` depends on unknown node `{}`", n.id, dep));
                    };
                    list.push((from_idx, idx));
                }
            }
            list
        };

        for (from_idx, to_idx) in edges {
            graph.add_edge(from_idx, to_idx, "");
        }

        if is_cyclic_directed(&graph) {
            return Err("petgraph cycle check rejected DAG: circular dependency detected!".into());
        }

        let order = toposort(&graph, None).map_err(|cycle| {
            format!(
                "petgraph topological sort failed at node {:?}",
                cycle.node_id()
            )
        })?;

        let count = order.len();
        self.dag_graph = graph;
        self.node_lookup = lookup;
        self.topo_order = order;
        self.refresh_dot_export();
        Ok(count)
    }

    fn load_petgraph_dag(&mut self, incoming: IncomingDagGraph) -> Result<usize, String> {
        let intent = incoming.intent.clone().unwrap_or_else(|| "dag_run".into());
        let run_id = format!("run-{}", clock::now_millis());
        let mut dag_nodes = Vec::new();

        for n in &incoming.nodes {
            let existing_file = resolve_safe_path(&self.workspace, &n.target_file)
                .ok()
                .and_then(|p| fs::read_to_string(p).ok())
                .unwrap_or_default();
            let existing_sigs = if existing_file.is_empty() {
                Vec::new()
            } else {
                extract_public_symbols(&n.target_file, &existing_file)
            };
            dag_nodes.push(DagNode {
                id: n.id.clone(),
                depends_on: n.depends_on.clone(),
                target_file: n.target_file.clone(),
                prompt: n.prompt.clone(),
                state: DagNodeState::Pending,
                assigned_worker: None,
                retry_count: 0,
                last_good_content: existing_file,
                extracted_signatures: existing_sigs,
                injected_context_count: 0,
                last_error: String::new(),
                kind: n.kind,
                last_failed_content: String::new(),
            });
        }

        let count = self.hydrate_graph_from_nodes(dag_nodes)?;
        let ordered_nodes: Vec<DagNode> = self
            .topo_order
            .iter()
            .filter_map(|idx| self.dag_graph.node_weight(*idx).cloned())
            .collect();
        self.current_run_id = run_id.clone();
        self.dag_intent = intent.clone();
        self.recovered_node_count = 0;
        let _ = self
            .journal
            .persist_full_dag(&run_id, &intent, &ordered_nodes);
        Ok(count)
    }

    fn restore_from_sqlite_journal(&mut self) {
        if let Ok(Some((run_id, intent, nodes))) = self.journal.load_latest_incomplete_run() {
            let completed_before_crash = nodes
                .iter()
                .filter(|n| n.state == DagNodeState::Completed)
                .count();
            for n in &nodes {
                if n.state == DagNodeState::Completed && !n.last_good_content.is_empty() {
                    if let Ok(p) = resolve_safe_path(&self.workspace, &n.target_file) {
                        if let Some(parent) = p.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(p, &n.last_good_content);
                    }
                }
            }
            if let Ok(total) = self.hydrate_graph_from_nodes(nodes) {
                self.current_run_id = run_id.clone();
                self.dag_intent = intent.clone();
                self.recovered_node_count = completed_before_crash;
                self.status = format!(
                    "Crash Recovery: Resumed `{}` ({}/{} nodes restored from SQLite WAL)",
                    intent, completed_before_crash, total
                );
                self.log(
                    "OK",
                    format!(
                        "SQLite WAL Crash Recovery hydrated `{}` ({}/{} completed nodes preserved)",
                        run_id, completed_before_crash, total
                    ),
                );
            }
        }
    }

    fn schedule_ready_dag_nodes(&mut self) {
        // A human gate or a sign-out pauses the tabs; API workers are outside the browser.
        let tabs_paused = matches!(self.life.phase, Phase::HumanGate | Phase::AuthRequired);
        let mut idle_workers: Vec<String> = self
            .workers
            .values()
            // Only primed tabs take work: the lifecycle primes the rest, and a node sent to an
            // unprimed tab would race that prime. A disabled API worker is unprimed.
            .filter(|w| {
                w.role != "architect"
                    && w.primed
                    && w.busy_node.is_none()
                    && (!tabs_paused || w.api.is_some())
            })
            .map(|w| w.worker_id.clone())
            .collect();

        if idle_workers.is_empty() {
            return;
        }

        let mut scheduled_events = Vec::new();
        let mut staged_packs: Vec<(String, String, String, String, String)> = Vec::new();
        let holdouts = self.holdout_scenarios();
        let topo = self.topo_order.clone();
        let run_id = self.current_run_id.clone();

        for idx in topo {
            if idle_workers.is_empty() {
                break;
            }
            let (is_ready, upstream_contract_block, injected_sig_count, upstream_files, node_kind) = {
                let Some(node) = self.dag_graph.node_weight(idx) else {
                    continue;
                };
                if node.state != DagNodeState::Pending {
                    (false, String::new(), 0, Vec::new(), node.kind)
                } else {
                    let mut all_completed = true;
                    let mut contract_sections = Vec::new();
                    let mut upstream: Vec<(String, String, String, Vec<String>)> = Vec::new();
                    let mut sig_total = 0usize;
                    for pred_idx in self.dag_graph.neighbors_directed(idx, Direction::Incoming) {
                        let Some(pred) = self.dag_graph.node_weight(pred_idx) else {
                            all_completed = false;
                            break;
                        };
                        if pred.state != DagNodeState::Completed {
                            all_completed = false;
                            break;
                        }
                        upstream.push((
                            pred.id.clone(),
                            pred.target_file.clone(),
                            pred.last_good_content.clone(),
                            pred.extracted_signatures.clone(),
                        ));
                        if !pred.extracted_signatures.is_empty() {
                            sig_total += pred.extracted_signatures.len();
                            contract_sections.push(format!(
                                "### Upstream `{}` (from `{}`)\n{}\n{}\n{}",
                                pred.target_file,
                                pred.id,
                                MD_FENCE,
                                pred.extracted_signatures.join("\n"),
                                MD_FENCE
                            ));
                        }
                    }
                    (
                        all_completed,
                        contract_sections.join("\n\n"),
                        sig_total,
                        upstream,
                        node.kind,
                    )
                }
            };

            if !is_ready {
                continue;
            }

            let Some(pos) = idle_workers.iter().position(|wid| {
                self.workers
                    .get(wid)
                    .map(|w| roles::role_accepts(&w.role, node_kind))
                    .unwrap_or(false)
            }) else {
                continue;
            };
            let wid = idle_workers.remove(pos);

            if let Some(node) = self.dag_graph.node_weight_mut(idx) {
                node.state = DagNodeState::Running;
                node.assigned_worker = Some(wid.clone());
                node.injected_context_count = injected_sig_count;
                if let Some(w) = self.workers.get_mut(&wid) {
                    w.busy_node = Some(node.id.clone());
                }
                let _ = self.journal.checkpoint_node(
                    &run_id,
                    node,
                    "DISPATCHED_AIMODE_CANVAS",
                    &format!(
                        "Assigned to {} in Google AI Mode Canvas ({} upstream signatures)",
                        wid, injected_sig_count
                    ),
                );
                let contract_addendum = if upstream_contract_block.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\n\nVERIFIED_UPSTREAM_SYMBOL_SIGNATURES (MUST MATCH EXACTLY):\n{}\n",
                        upstream_contract_block
                    )
                };
                let wrapped_prompt = format!(
                    "DAG_NODE_ASSIGNMENT::{} | TARGET_FILE: {}\nWrite the COMPLETE, production-ready contents of `{}` inside Canvas with zero placeholders or `todo!()` macros:\n### {}\n{}\n<complete file content>\n{}\n\nTASK SPECIFICATION:\n{}{}",
                    node.id,
                    node.target_file,
                    node.target_file,
                    node.target_file,
                    MD_FENCE,
                    MD_FENCE,
                    node.prompt,
                    contract_addendum
                );
                let msg_id = format!("{}-{}", node.id, clock::now_millis());
                let ups: Vec<packs::UpstreamFile<'_>> = upstream_files
                    .iter()
                    .map(|(id, tf, content, sigs)| packs::UpstreamFile {
                        node_id: id,
                        target_file: tf,
                        content,
                        signatures: sigs,
                    })
                    .collect();
                let pack_name = format!("CONTEXT_{}.md", df_store::safe_stem(&node.id));
                let pack = packs::build_context_pack(
                    &node.id,
                    &node.target_file,
                    &node.prompt,
                    &ups,
                    &holdouts,
                );
                let compact = packs::compact_node_prompt(&node.id, &node.target_file, &pack_name);
                staged_packs.push((msg_id.clone(), wid.clone(), compact, pack_name, pack));
                self.outbound_queue.push_back(OutboundBridgeMsg {
                    msg_type: "DISPATCH_PROMPT".into(),
                    msg_id,
                    role: wid.clone(),
                    node_id: node.id.clone(),
                    prompt: wrapped_prompt,
                    use_canvas: true,
                    worker_count: 0,
                });
                scheduled_events.push(format!(
                    "AI Mode Canvas scheduled node [{}] (`{}`) -> {} (injected {} upstream signatures)",
                    node.id, node.target_file, wid, injected_sig_count
                ));
            }
        }

        // Same lock scope as the DISPATCH_PROMPTs above, and frames drain first, so every
        // attachment reaches the extension before its dispatch.
        for (msg_id, wid, compact, pack_name, pack) in staged_packs {
            self.stage_attachments(&msg_id, &wid, &compact, true, vec![(pack_name, pack)]);
        }

        if !scheduled_events.is_empty() {
            self.refresh_dot_export();
            for ev in scheduled_events {
                self.log("INFO", ev);
            }
        }
    }
}

fn extract_node_header_signature(node: TsNode, src: &str) -> String {
    let start = node.start_byte();
    let end = node.end_byte().min(src.len());
    let slice = &src[start..end];
    let cutoff = slice
        .find('{')
        .or_else(|| slice.find(';'))
        .unwrap_or_else(|| slice.lines().next().map(|l| l.len()).unwrap_or(slice.len()));
    slice[..cutoff]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_ts_public_symbols(node: TsNode, ext: &str, src: &str, out: &mut Vec<String>) {
    let kind = node.kind();
    let text = node.utf8_text(src.as_bytes()).unwrap_or("");
    let is_exported_symbol = match ext {
        "rs" => {
            matches!(
                kind,
                "function_item" | "struct_item" | "enum_item" | "trait_item" | "type_item"
            ) && text.trim_start().starts_with("pub")
        }
        "ts" | "tsx" | "js" | "jsx" => {
            kind == "export_statement"
                || (matches!(
                    kind,
                    "function_declaration"
                        | "class_declaration"
                        | "interface_declaration"
                        | "type_alias_declaration"
                ) && text.trim_start().starts_with("export"))
        }
        "py" => {
            matches!(kind, "function_definition" | "class_definition")
                && !text.trim_start().starts_with("def _")
        }
        _ => false,
    };

    if is_exported_symbol {
        let sig = extract_node_header_signature(node, src);
        if !sig.is_empty() && !out.contains(&sig) {
            out.push(sig);
        }
        return;
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_ts_public_symbols(child, ext, src, out);
    }
}

fn extract_public_symbols(rel_path: &str, code: &str) -> Vec<String> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let lang: Option<Language> = match ext.as_str() {
        "rs" => Some(tree_sitter_rust::LANGUAGE.into()),
        "py" => Some(tree_sitter_python::LANGUAGE.into()),
        "ts" | "tsx" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "js" | "jsx" => Some(tree_sitter_javascript::LANGUAGE.into()),
        _ => None,
    };
    let mut symbols = Vec::new();
    if let Some(ts_lang) = lang {
        let mut parser = Parser::new();
        if parser.set_language(&ts_lang).is_ok() {
            if let Some(tree) = parser.parse(code, None) {
                collect_ts_public_symbols(tree.root_node(), &ext, code, &mut symbols);
            }
        }
    }
    symbols
}

fn extract_code_from_markdown_cst(raw_text: &str) -> String {
    let mut md_parser = MarkdownParser::default();
    if let Some(tree) = md_parser.parse(raw_text.as_bytes(), None) {
        let root = tree.block_tree().root_node();
        let mut stack = vec![root];
        let mut best_block: Option<String> = None;

        while let Some(node) = stack.pop() {
            if node.kind() == "fenced_code_block" {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if child.kind() == "code_fence_content" {
                        if let Ok(content) = child.utf8_text(raw_text.as_bytes()) {
                            let trimmed = content.trim().to_string();
                            if trimmed.len() > best_block.as_ref().map(|b| b.len()).unwrap_or(0) {
                                best_block = Some(trimmed);
                            }
                        }
                    }
                }
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }

        if let Some(extracted) = best_block {
            return extracted;
        }
    }
    raw_text.trim().to_string()
}

fn build_unified_diff(rel_path: &str, old_src: &str, new_src: &str) -> String {
    let diff = TextDiff::from_lines(old_src, new_src);
    diff.unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", rel_path), &format!("b/{}", rel_path))
        .to_string()
}

fn tree_sitter_verify(rel_path: &str, code: &str) -> Result<(), String> {
    if code.contains("todo!()") || code.contains("unimplemented!()") {
        return Err(format!(
            "AST Completeness Gate rejected `{}`: contains `todo!()` or `unimplemented!()` stub macro.",
            rel_path
        ));
    }
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let lang: Option<Language> = match ext.as_str() {
        "rs" => Some(tree_sitter_rust::LANGUAGE.into()),
        "py" => Some(tree_sitter_python::LANGUAGE.into()),
        "ts" | "tsx" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "js" | "jsx" => Some(tree_sitter_javascript::LANGUAGE.into()),
        "html" | "htm" => Some(tree_sitter_html::LANGUAGE.into()),
        _ => None,
    };
    if let Some(ts_lang) = lang {
        let mut parser = Parser::new();
        if parser.set_language(&ts_lang).is_ok() {
            if let Some(tree) = parser.parse(code, None) {
                if tree.root_node().has_error() {
                    return Err(format!(
                        "Tree-sitter CST syntax error in `{}` near line {}",
                        rel_path,
                        tree.root_node().end_position().row + 1
                    ));
                }
            }
        }
    }
    Ok(())
}

fn run_compiler_gate_sync(workspace: &Path, rel_path: &str) -> Result<(), String> {
    if rel_path.ends_with(".rs") && workspace.join("Cargo.toml").exists() {
        let out = Command::new("cargo")
            .args(["check", "--message-format=short"])
            .current_dir(workspace)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
    } else if rel_path.ends_with(".py") {
        let full = workspace.join(rel_path);
        if let Ok(out) = Command::new("python")
            .args(["-m", "py_compile", &full.to_string_lossy()])
            .current_dir(workspace)
            .output()
        {
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        }
    }
    Ok(())
}

fn resolve_safe_path(workspace: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel.trim().is_empty() || rel_path.is_absolute() {
        return Err(format!("Invalid or absolute path blocked: {}", rel));
    }
    let clamped = anchored_canonicalize(workspace, rel_path)
        .map_err(|e| format!("Canonicalization rejected {}: {}", rel, e))?;
    let canon_ws = anchored_canonicalize(workspace, ".")
        .map_err(|e| format!("Workspace canonicalization failed: {}", e))?;
    if !clamped.starts_with(&canon_ws) {
        return Err(format!("Path escapes canonical workspace: {}", rel));
    }
    Ok(clamped)
}

fn create_shadow_checkpoint(workspace: &Path, label: &str) -> Option<String> {
    if !workspace.join(".git").exists() {
        return None;
    }
    let msg = format!("dag-checkpoint-{}", label);
    let out = Command::new("git")
        .args(["stash", "create", &msg])
        .current_dir(workspace)
        .output()
        .ok()?;
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if hash.is_empty() {
        return None;
    }
    let _ = Command::new("git")
        .args(["stash", "store", "-m", &msg, &hash])
        .current_dir(workspace)
        .output();
    Some(hash.chars().take(8).collect())
}

fn scan_workspace_tree(workspace: &Path) -> Vec<String> {
    let ignore = [".git", ".factory", "node_modules", "target"];
    let mut items = Vec::new();
    for entry in WalkDir::new(workspace)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| {
            !ignore
                .iter()
                .any(|ig| *ig == e.file_name().to_string_lossy())
        })
        .flatten()
    {
        if entry.file_type().is_file() {
            if let Ok(rel) = entry.path().strip_prefix(workspace) {
                items.push(
                    rel.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                );
            }
        }
    }
    items
}

fn compile_architect_prompt(workspace: &Path, worker_count: usize, intent: &str) -> String {
    let files = scan_workspace_tree(workspace);
    let schema_json = serde_json::to_string_pretty(&schema_for!(IncomingDagGraph))
        .unwrap_or_else(|_| "{}".to_string());
    format!(
        "You are the ARCHITECT PLANNER NODE in a Google AI Mode + Canvas Multi-Chat DAG Swarm ({} parallel Canvas workers online).\nWORKSPACE: {} | EXISTING_FILES: {:?}\n\nDecompose the user intent below into an acyclic Directed Acyclic Graph (DAG) of file-level tasks.\nEmit ONLY a single fenced {}json block conforming strictly to this JSON Schema:\n{}json\n{}\n{}\n\nRULES:\n- Graph MUST be strictly acyclic (validated by petgraph::algo::is_cyclic_directed).\n- Maximize parallelism by keeping independent modules with depends_on: [].\n- Downstream nodes automatically receive verified public symbol signatures extracted via tree-sitter from their depends_on files.\n\nUSER INTENT: {}",
        worker_count,
        workspace.display(),
        files,
        MD_FENCE,
        MD_FENCE,
        schema_json,
        MD_FENCE,
        intent
    )
}

fn build_repo_map_pack(workspace: &Path) -> String {
    let files = scan_workspace_tree(workspace);
    let mut symbols = BTreeMap::new();
    for rel in files.iter().take(400) {
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !matches!(ext, "rs" | "py" | "ts" | "tsx" | "js" | "jsx") {
            continue;
        }
        let Ok(p) = resolve_safe_path(workspace, rel) else {
            continue;
        };
        let Ok(meta) = fs::metadata(&p) else { continue };
        if meta.len() > 256 * 1024 {
            continue;
        }
        if let Ok(code) = fs::read_to_string(&p) {
            symbols.insert(rel.clone(), extract_public_symbols(rel, &code));
        }
    }
    packs::build_repo_map(&files, &symbols)
}

fn handle_inbound_bridge_message(bus: &Arc<Mutex<SharedBus>>, msg: InboundBridgeMsg) {
    match msg.msg_type.as_str() {
        "BRIDGE_HANDSHAKE" => {
            let mut b = bus.lock().unwrap();
            b.bridge_connected = true;
            let via = b.bridge_owner.map_or("bridge", BridgeKind::label);
            b.status = format!("Chrome connected ({via}) — starting up");
            // The extension reports the roles it still holds primed tabs for; after a service
            // worker restart that list is empty and every tab is re-primed.
            for (role, w) in b.workers.iter_mut() {
                if w.api.is_none() && !msg.roles.contains(role) {
                    w.primed = false;
                    w.canvas_armed = false;
                }
            }
            b.life.reset_requests();
            b.push_handshake_frames();
            b.log("OK", format!("Chrome bridge handshake established ({via})"));
            b.reconcile();
        }
        "AUTH_STATE" => {
            let mut b = bus.lock().unwrap();
            let state: serde_json::Value =
                serde_json::from_str(&msg.content).unwrap_or(serde_json::Value::Null);
            let auth = Auth::from_report(state.get("signedIn").and_then(|v| v.as_bool()));
            let gate = state
                .get("humanGate")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(t) = b.life.auth_probe.as_mut() {
                t.answered();
            }
            if auth != b.life.auth {
                let text = match auth {
                    Auth::SignedIn => "Chrome is signed in to Google",
                    Auth::SignedOut => "Chrome is signed out of Google",
                    _ => "Sign-in state could not be read (selectors unverified); continuing",
                };
                b.log(
                    if auth == Auth::SignedOut {
                        "WARN"
                    } else {
                        "INFO"
                    },
                    text,
                );
            }
            if gate != b.life.human_gate && !gate.is_empty() {
                b.log(
                    "WARN",
                    format!("Tab [{}] reports a human check: {}", msg.role, gate),
                );
            }
            b.life.auth = auth;
            b.life.human_gate = gate;
            b.reconcile();
        }
        "NOTEBOOK_PROVISIONED" => {
            let mut b = bus.lock().unwrap();
            b.on_notebook_provisioned(&msg.msg_id, &msg.content);
            b.reconcile();
        }
        "TAB_PRIMED" => {
            let mut b = bus.lock().unwrap();
            b.bridge_connected = true;
            if let Some(w) = b.workers.get_mut(&msg.role) {
                w.primed = true;
                w.canvas_armed = msg.canvas_armed;
            }
            if let Some(t) = b.life.prime.get_mut(&msg.role) {
                t.answered();
            }
            if let Ok(nb) = serde_json::from_str::<serde_json::Value>(&msg.content) {
                let name = nb
                    .get("notebook")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let selected = nb
                    .get("notebookSelected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !name.is_empty() {
                    b.log(
                        if selected { "OK" } else { "WARN" },
                        format!(
                            "Tab [{}] notebook `{}` {}",
                            msg.role,
                            name,
                            if selected { "selected" } else { "NOT found" }
                        ),
                    );
                    if !selected {
                        b.on_notebook_missing(&msg.role);
                    }
                }
            }
            let primed_count = b.workers.values().filter(|w| w.primed).count();
            let total_slots = b.workers.len();
            b.status = format!(
                "AI Mode + Canvas Swarm Primed ({}/{} tabs armed)",
                primed_count, total_slots
            );
            b.log(
                "OK",
                format!(
                    "Tab [{}] hydrated & primed (Canvas auto-activated: {})",
                    msg.role, msg.canvas_armed
                ),
            );
            b.reconcile();
            b.schedule_ready_dag_nodes();
        }
        "TAB_CLOSED" => {
            let mut b = bus.lock().unwrap();
            b.release_tab(&msg.role);
            b.log(
                "WARN",
                format!(
                    "Tab [{}] was closed in Chrome; re-priming that role only",
                    msg.role
                ),
            );
            b.reconcile();
        }
        "RESPONSE_CAPTURED" => {
            if msg.role == "architect" {
                let clean_json = extract_code_from_markdown_cst(&msg.content);
                match validate_dag_json_schema(&clean_json) {
                    Ok(graph) => {
                        let mut b = bus.lock().unwrap();
                        if b.shadow_git {
                            b.last_checkpoint =
                                create_shadow_checkpoint(&b.workspace, "aimode-canvas-dag");
                        }
                        let intent_name = graph.intent.clone().unwrap_or_default();
                        match b.load_petgraph_dag(graph) {
                            Ok(count) => {
                                b.status = format!(
                                    "Executing {}-node Google AI Mode Canvas Topological DAG",
                                    count
                                );
                                b.log(
                                    "OK",
                                    format!(
                                        "jsonschema + petgraph verified acyclic {}-node DAG (`{}`) - committed to SQLite WAL",
                                        count, intent_name
                                    ),
                                );
                                b.schedule_ready_dag_nodes();
                            }
                            Err(err) => {
                                b.status = "DAG Rejected by petgraph Cycle Check".into();
                                b.log("ERR", err.clone());
                                b.outbound_queue.push_back(OutboundBridgeMsg {
                                    msg_type: "DISPATCH_PROMPT".into(),
                                    msg_id: clock::now_millis().to_string(),
                                    role: "architect".into(),
                                    node_id: String::new(),
                                    prompt: format!(
                                        "Your previous DAG was rejected: {}. Re-emit a strictly acyclic {}json DAG.",
                                        err, MD_FENCE
                                    ),
                                    use_canvas: false,
                                    worker_count: 0,
                                });
                            }
                        }
                    }
                    Err(schema_err) => {
                        let mut b = bus.lock().unwrap();
                        b.log(
                            "WARN",
                            format!("Architect JSON failed schema gate: {}", schema_err),
                        );
                        b.outbound_queue.push_back(OutboundBridgeMsg {
                            msg_type: "DISPATCH_PROMPT".into(),
                            msg_id: clock::now_millis().to_string(),
                            role: "architect".into(),
                            node_id: String::new(),
                            prompt: format!(
                                "Schema validation failed:\n{}\nRe-emit ONLY a valid {}json block.",
                                schema_err, MD_FENCE
                            ),
                            use_canvas: false,
                            worker_count: 0,
                        });
                    }
                }
            } else {
                let nid = msg.node_id.clone();
                let wid = msg.role.clone();
                let extracted = extract_code_from_markdown_cst(&msg.content);
                let clean_output = extracted.replace("\r\n", "\n");

                let (ws, run_id, target_file, old_src, retries) = {
                    let mut b = bus.lock().unwrap();
                    if let Some(w) = b.workers.get_mut(&wid) {
                        w.busy_node = None;
                    }
                    let Some(&node_idx) = b.node_lookup.get(&nid) else {
                        return;
                    };
                    let n = &b.dag_graph[node_idx];
                    (
                        b.workspace.clone(),
                        b.current_run_id.clone(),
                        n.target_file.clone(),
                        n.last_good_content.clone(),
                        n.retry_count,
                    )
                };

                let verify_res = resolve_safe_path(&ws, &target_file).and_then(|p| {
                    tree_sitter_verify(&target_file, &clean_output)?;
                    if let Some(parent) = p.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    fs::write(&p, &clean_output).map_err(|e| e.to_string())?;
                    run_compiler_gate_sync(&ws, &target_file)
                });

                let mut b = bus.lock().unwrap();
                let Some(&node_idx) = b.node_lookup.get(&nid) else {
                    return;
                };

                match verify_res {
                    Ok(_) => {
                        let sigs = extract_public_symbols(&target_file, &clean_output);
                        let sig_count = sigs.len();
                        let fixed_output = clean_output.clone();
                        let mut healed: Option<(String, String, u8)> = None;
                        let snapshot_node = if let Some(n) = b.dag_graph.node_weight_mut(node_idx) {
                            if n.retry_count > 0 && !n.last_error.is_empty() {
                                healed = Some((
                                    n.last_error.clone(),
                                    n.last_failed_content.clone(),
                                    n.retry_count,
                                ));
                            }
                            n.state = DagNodeState::Completed;
                            n.last_good_content = clean_output;
                            n.extracted_signatures = sigs;
                            n.last_error.clear();
                            Some(n.clone())
                        } else {
                            None
                        };
                        if let Some(sn) = snapshot_node {
                            let _ = b.journal.checkpoint_node(
                                &run_id,
                                &sn,
                                "VERIFIED_COMPLETED",
                                &format!(
                                    "Verified `{}` ({} public symbols)",
                                    target_file, sig_count
                                ),
                            );
                        }
                        if let Some((prev_err, failed_src, heals)) = healed {
                            let diff = build_unified_diff(&target_file, &failed_src, &fixed_output);
                            let summary = df_lessons::summarize_fix(&diff);
                            let when = clock::now_rfc3339();
                            let is_new =
                                b.lessons
                                    .record(&prev_err, &target_file, heals, &summary, &when);
                            let saved = b.lessons.save(&ws);
                            match saved {
                                Ok(()) => {
                                    b.refresh_notebooks();
                                    b.log(
                                        "OK",
                                        format!(
                                            "Lesson {} from healed node [{}] -> .factory/LESSONS.md (re-upload to notebooks)",
                                            if is_new { "recorded" } else { "reinforced" },
                                            nid
                                        ),
                                    );
                                }
                                Err(e) => {
                                    b.log("WARN", format!("Lesson could not be saved: {}", e))
                                }
                            }
                        }
                        b.refresh_dot_export();
                        b.log(
                            "OK",
                            format!(
                                "AI Mode Canvas Node [{}] verified (`{}`) - {} symbols journaled to SQLite",
                                nid, target_file, sig_count
                            ),
                        );
                        b.schedule_ready_dag_nodes();
                        let all_done = b
                            .dag_graph
                            .node_weights()
                            .all(|n| n.state == DagNodeState::Completed);
                        if all_done {
                            let _ = b.journal.mark_run_completed(&run_id);
                            b.intake_run_finished(Ok(()));
                            b.status =
                                "All Google AI Mode Canvas DAG Nodes Completed & Journaled!".into();
                            b.pending_toast =
                                Some("All Canvas DAG nodes verified and written to disk!".into());
                        }
                    }
                    Err(err) => {
                        let unified_diff =
                            build_unified_diff(&target_file, &old_src, &clean_output);
                        if retries < 2 {
                            let snapshot_node =
                                if let Some(n) = b.dag_graph.node_weight_mut(node_idx) {
                                    n.state = DagNodeState::Healing;
                                    n.retry_count += 1;
                                    n.last_error = err.clone();
                                    n.last_failed_content = clean_output.clone();
                                    Some(n.clone())
                                } else {
                                    None
                                };
                            if let Some(sn) = snapshot_node {
                                let _ = b.journal.checkpoint_node(
                                    &run_id,
                                    &sn,
                                    "SELF_HEAL_TRIGGERED",
                                    &format!("Retry {}/2: {}", sn.retry_count, err),
                                );
                            }
                            if let Some(w) = b.workers.get_mut(&wid) {
                                w.busy_node = Some(nid.clone());
                            }
                            let heal_prompt = format!(
                                "SELF_HEAL_REPAIR::{} | TARGET_FILE: {} (Attempt {}/2)\nVerification failed with error:\n{}text\n{}\n{}\n\nUnified diff of your attempted change:\n{}diff\n{}\n{}\n\nMANDATORY ROOT-CAUSE REPAIR PROTOCOL:\n1. Do NOT apply a shallow single-line band-aid.\n2. Audit the ENTIRE Canvas artifact `{}` for the underlying bug class.\n3. Update the Canvas with the COMPLETE, audited contents of `{}`:\n### {}\n{}\n<complete file content>\n{}",
                                nid,
                                target_file,
                                retries + 1,
                                MD_FENCE,
                                err,
                                MD_FENCE,
                                MD_FENCE,
                                unified_diff,
                                MD_FENCE,
                                target_file,
                                target_file,
                                target_file,
                                MD_FENCE,
                                MD_FENCE
                            );
                            let heal_msg_id = format!("{}-heal-{}", nid, clock::now_millis());
                            let lessons_hint = b.lessons.relevant(&err);
                            let heal_pack = packs::build_heal_pack(&packs::HealInput {
                                node_id: &nid,
                                target_file: &target_file,
                                attempt: retries + 1,
                                max_attempts: 2,
                                error: &err,
                                current_source: &clean_output,
                                unified_diff: &unified_diff,
                                lessons: &lessons_hint,
                            });
                            let heal_name =
                                format!("HEAL_{}_{}.md", df_store::safe_stem(&nid), retries + 1);
                            let heal_compact = packs::compact_heal_prompt(
                                &nid,
                                &target_file,
                                &heal_name,
                                retries + 1,
                                2,
                            );
                            // Heals stay in the same thread (fresh_thread = false) so the model sees its own attempt.
                            b.stage_attachments(
                                &heal_msg_id,
                                &wid,
                                &heal_compact,
                                false,
                                vec![(heal_name, heal_pack)],
                            );
                            b.outbound_queue.push_back(OutboundBridgeMsg {
                                msg_type: "DISPATCH_PROMPT".into(),
                                msg_id: heal_msg_id,
                                role: wid.clone(),
                                node_id: nid.clone(),
                                prompt: heal_prompt,
                                use_canvas: true,
                                worker_count: 0,
                            });
                            b.refresh_dot_export();
                            b.log(
                                "WARN",
                                format!(
                                    "Node [{}] failed gate ({}); dispatched Canvas follow-up repair to {}",
                                    nid, err, wid
                                ),
                            );
                        } else {
                            let snapshot_node =
                                if let Some(n) = b.dag_graph.node_weight_mut(node_idx) {
                                    n.state = DagNodeState::Failed;
                                    n.last_error = err.clone();
                                    Some(n.clone())
                                } else {
                                    None
                                };
                            if let Some(sn) = snapshot_node {
                                let _ = b.journal.checkpoint_node(
                                    &run_id,
                                    &sn,
                                    "FAILED_EXHAUSTED",
                                    &err,
                                );
                            }
                            b.refresh_dot_export();
                            b.log("ERR", format!("Node [{}] exhausted retries: {}", nid, err));
                            b.intake_run_finished(Err(&err));
                        }
                    }
                }
            }
        }
        "RECON_DUMP" => {
            let mut b = bus.lock().unwrap();
            match serde_json::from_str::<serde_json::Value>(&msg.content) {
                Ok(dump) => {
                    let stamp = clock::now_fmt("%Y%m%dT%H%M%S");
                    let ws = b.workspace.clone();
                    match recon::persist(&ws, &msg.role, &stamp, &dump) {
                        Ok(caps) => {
                            if let Some(st) = b.attachments.as_mut() {
                                st.accept = caps.file_input_accept.clone();
                            }
                            b.life.capabilities = Some(caps.clone());
                            b.log(
                                "OK",
                                format!(
                                    "DOM recon from [{}]: file input {} (accept `{}`), notebook picker {}, new-thread control {}",
                                    msg.role,
                                    caps.file_input_present,
                                    caps.file_input_accept,
                                    caps.notebook_picker_present,
                                    caps.new_thread_control_present
                                ),
                            );
                        }
                        Err(e) => b.log("WARN", format!("DOM recon could not be saved: {}", e)),
                    }
                }
                Err(e) => b.log("WARN", format!("DOM recon payload was not JSON: {}", e)),
            }
            // Any answer settles recon for this session (an unusable one falls back to the
            // capabilities recorded earlier), so a broken page never loops recon requests.
            if let Some(t) = b.life.recon.as_mut() {
                t.answered();
            }
            b.life.recon_done = true;
            b.reconcile();
        }
        "ATTACH_RESULT" => {
            let mut b = bus.lock().unwrap();
            let res: serde_json::Value =
                serde_json::from_str(&msg.content).unwrap_or(serde_json::Value::Null);
            let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let ws = b.workspace.clone();
            swarm_ext::telemetry(
                &ws,
                "ATTACH_RESULT",
                serde_json::json!({ "msgId": msg.msg_id, "role": msg.role, "node": msg.node_id, "result": res }),
            );
            b.log(
                if ok { "OK" } else { "WARN" },
                if ok {
                    format!(
                        "Tab [{}] uploaded attachments for {} via {}",
                        msg.role,
                        msg.msg_id,
                        res.get("method").and_then(|v| v.as_str()).unwrap_or("?")
                    )
                } else {
                    format!(
                        "Tab [{}] attachment upload failed for {} ({}); full inline prompt submitted instead",
                        msg.role, msg.msg_id, msg.content
                    )
                },
            );
        }
        "ATTACH_STAGED" => {
            if msg.content != "ok" {
                let mut b = bus.lock().unwrap();
                b.log(
                    "WARN",
                    format!(
                        "Extension rejected attachment `{}` for {}: {}",
                        msg.node_id, msg.msg_id, msg.content
                    ),
                );
            }
        }
        "THREAD_RESET" => {
            let mut b = bus.lock().unwrap();
            b.log(
                "INFO",
                format!(
                    "Tab [{}] started a fresh thread ({})",
                    msg.role, msg.content
                ),
            );
        }
        "DISPATCH_FAILED" => {
            let mut b = bus.lock().unwrap();
            b.release_tab(&msg.role);
            if let Some(&idx) = b.node_lookup.get(&msg.node_id) {
                if let Some(n) = b.dag_graph.node_weight_mut(idx) {
                    if n.state == DagNodeState::Running {
                        n.state = DagNodeState::Pending;
                        n.assigned_worker = None;
                    }
                }
            }
            b.log(
                "WARN",
                format!(
                    "Tab [{}] could not submit {} ({}); re-priming that role",
                    msg.role, msg.msg_id, msg.content
                ),
            );
            b.reconcile();
        }
        _ => {}
    }
}

/// Headless stdio <-> TCP duplex proxy executed when Chrome spawns `--native-host`.
/// Eliminates split-brain state by streaming Chrome's 32-bit length-prefixed Native Messaging
/// frames directly into the standalone GPUI Cockpit's TCP IPC hub on 127.0.0.1:bridge_port.
/// The first line it sends is the `HUB_AUTH` frame carrying the token the cockpit wrote to
/// `<workspace>/.factory/hub.token` (see `dagi_core::hub_auth`).
fn run_headless_native_host_proxy(workspace: &Path, bridge_port: u16) {
    let addr = format!("127.0.0.1:{}", bridge_port);
    let stream = loop {
        // Re-read the token on every attempt: a restarted cockpit issues a new one.
        let Some(token) = hub_auth::read_token(workspace) else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        match TcpStream::connect(&addr) {
            Ok(mut s) => {
                let line = hub_auth::auth_line(&token);
                if s.write_all(line.as_bytes()).is_ok()
                    && s.write_all(b"\n").is_ok()
                    && s.flush().is_ok()
                {
                    break s;
                }
            }
            Err(_) => thread::sleep(Duration::from_millis(500)),
        }
    };
    let mut read_stream = stream.try_clone().expect("Failed to clone IPC TCP stream");
    let mut write_stream = stream;

    // Thread 1: Chrome stdin (32-bit native-endian length + JSON) -> Cockpit TCP (newline JSON)
    let t_in = thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut len_buf = [0u8; 4];
            if stdin.read_exact(&mut len_buf).is_err() {
                break;
            }
            let len = u32::from_ne_bytes(len_buf) as usize;
            if len == 0 || len > 16 * 1024 * 1024 {
                break;
            }
            let mut payload = vec![0u8; len];
            if stdin.read_exact(&mut payload).is_err() {
                break;
            }
            if write_stream.write_all(&payload).is_err()
                || write_stream.write_all(b"\n").is_err()
                || write_stream.flush().is_err()
            {
                break;
            }
        }
    });

    // Thread 2: Cockpit TCP (newline JSON) -> Chrome stdout (32-bit native-endian length + JSON)
    let t_out = thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        let reader = BufReader::new(&mut read_stream);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bytes = trimmed.as_bytes();
            let len_bytes = (bytes.len() as u32).to_ne_bytes();
            if stdout.write_all(&len_bytes).is_err()
                || stdout.write_all(bytes).is_err()
                || stdout.flush().is_err()
            {
                break;
            }
        }
    });

    let _ = t_in.join();
    let _ = t_out.join();
}

fn start_cockpit_ipc_hub(bus: Arc<Mutex<SharedBus>>, bridge_port: u16, token: Arc<String>) {
    let addr = format!("127.0.0.1:{}", bridge_port);
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(&addr) else {
            error!("IPC hub could not bind {addr}; the extension bridge is offline");
            return;
        };
        for stream in listener.incoming().flatten() {
            let bus_conn = bus.clone();
            let token = token.clone();
            thread::spawn(move || {
                let Ok(read_stream) = stream.try_clone() else {
                    return;
                };
                // Authenticate before anything from this connection touches the bus.
                let _ = read_stream
                    .set_read_timeout(Some(Duration::from_millis(hub_auth::AUTH_TIMEOUT_MS)));
                let mut reader = BufReader::new(read_stream);
                let mut first = String::new();
                let limit = hub_auth::MAX_AUTH_LINE as u64 + 1;
                let read_ok = (&mut reader).take(limit).read_line(&mut first).is_ok();
                if !read_ok || !hub_auth::verify_auth_line(&first, &token) {
                    warn!("IPC hub rejected an unauthenticated connection");
                    return;
                }
                // Park while the attach bridge owns Chrome or is trying to: nothing is read, so
                // the extension's handshake waits in the socket until this connection may claim.
                let _ = reader
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_millis(250)));
                let generation = loop {
                    {
                        let mut b = bus_conn.lock().unwrap();
                        if b.native_may_claim() {
                            b.bridge_owner = Some(BridgeKind::Native);
                            b.bridge_connected = true;
                            b.life.bridge_generation += 1;
                            break b.life.bridge_generation;
                        }
                    }
                    let mut probe = [0u8; 1];
                    match reader.get_ref().peek(&mut probe) {
                        Ok(0) => return,
                        Ok(_) => thread::sleep(Duration::from_millis(250)),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => return,
                    }
                };
                let _ = reader.get_ref().set_read_timeout(None);
                let mut write_stream = stream;

                // Reader loop: Native Host proxy -> SharedBus
                let bus_reader = bus_conn.clone();
                let reader_handle = thread::spawn(move || {
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<InboundBridgeMsg>(trimmed) {
                            handle_inbound_bridge_message(&bus_reader, msg);
                        }
                    }
                });

                // Writer loop: SharedBus outbound_queue -> Native Host proxy -> Chrome Extension
                loop {
                    let next_frame = {
                        let mut b = bus_conn.lock().unwrap();
                        b.outbound_frames.pop_front()
                    };
                    if let Some(frame) = next_frame {
                        let line = frame.to_string();
                        if write_stream.write_all(line.as_bytes()).is_err()
                            || write_stream.write_all(b"\n").is_err()
                            || write_stream.flush().is_err()
                        {
                            let mut b = bus_conn.lock().unwrap();
                            b.outbound_frames.push_front(frame);
                            b.bridge_connected = false;
                            break;
                        }
                        if reader_handle.is_finished() {
                            break;
                        }
                        continue;
                    }
                    thread::sleep(Duration::from_millis(60));
                    let next_msg = {
                        let mut b = bus_conn.lock().unwrap();
                        b.pop_bridge_msg()
                    };
                    if let Some(msg) = next_msg {
                        if let Ok(json_line) = serde_json::to_string(&msg) {
                            if write_stream.write_all(json_line.as_bytes()).is_err()
                                || write_stream.write_all(b"\n").is_err()
                                || write_stream.flush().is_err()
                            {
                                // Re-queue on transient disconnect
                                let mut b = bus_conn.lock().unwrap();
                                b.outbound_queue.push_front(msg);
                                b.bridge_connected = false;
                                break;
                            }
                        }
                    }
                    if reader_handle.is_finished() {
                        break;
                    }
                }
                let mut b = bus_conn.lock().unwrap();
                if b.life.bridge_generation == generation {
                    b.bridge_connected = false;
                    b.bridge_owner = None;
                    b.reconcile();
                }
            });
        }
    });
}

/// Drives `SharedBus::reconcile` every 2 s, so request timeouts, retries and back-off advance
/// even when the extension is silent.
fn start_lifecycle_ticker(bus: Arc<Mutex<SharedBus>>) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(2));
        match bus.lock() {
            Ok(mut b) => b.reconcile(),
            Err(_) => {
                error!("lifecycle ticker stopped: the shared bus lock is poisoned");
                return;
            }
        }
    });
}

struct CockpitView {
    bus: Arc<Mutex<SharedBus>>,
    intent_input: Entity<InputState>,
    active_tab: usize,
    focus_handle: FocusHandle,
    _sub: Subscription,
}

impl CockpitView {
    fn new(bus: Arc<Mutex<SharedBus>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let intent_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "Declare high-level system intent (Google AI Mode + Auto-Primed Canvas Swarm)...",
            )
        });
        let _sub = cx.subscribe_in(&intent_input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.dispatch_intent(window, cx);
            }
        });
        let bus_poll = bus.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let toast = if let Ok(mut b) = bus_poll.lock() {
                b.schedule_ready_dag_nodes();
                b.pending_toast.take()
            } else {
                None
            };
            let _ = this.update(cx, |_, cx| {
                if let Some(msg) = toast {
                    cx.defer(move |cx| {
                        if let Some(win) = cx.active_window() {
                            let _ = win.update(cx, |_, window, cx| {
                                window.push_notification(Notification::info(msg), cx);
                            });
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            bus,
            intent_input,
            active_tab: 0,
            focus_handle: cx.focus_handle(),
            _sub,
        }
    }

    fn trigger_prime_swarm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = {
            let mut b = self.bus.lock().unwrap();
            b.enqueue_prime_swarm();
            b.worker_tab_count
        };
        window.push_notification(
            Notification::info(format!(
                "Priming 1 Architect + {} Worker tabs in Chrome and auto-activating Canvas...",
                count
            )),
            cx,
        );
        cx.notify();
    }

    fn trigger_recon(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let mut b = self.bus.lock().unwrap();
        b.outbound_frames
            .push_back(serde_json::json!({ "type": "RECON_REQUEST", "role": "system" }));
        b.log("INFO", "Requested DOM recon from every primed tab");
        cx.notify();
    }

    fn mark_notebooks_synced(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let mut b = self.bus.lock().unwrap();
        b.refresh_notebooks();
        let when = clock::now_rfc3339();
        let slugs: Vec<String> = b.notebooks.roles.keys().cloned().collect();
        for slug in &slugs {
            b.notebooks.mark_synced(slug, &when);
        }
        let ws = b.workspace.clone();
        match b.notebooks.save(&ws) {
            Ok(()) => {
                b.push_handshake_frames();
                b.log(
                    "OK",
                    format!(
                        "Marked {} notebooks as synced with .factory/notebooks/ (instructions + sources)",
                        slugs.len()
                    ),
                );
            }
            Err(e) => b.log("ERR", format!("NOTEBOOKS.json save failed: {}", e)),
        }
        cx.notify();
    }

    fn dispatch_intent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.intent_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        self.intent_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        let mut b = self.bus.lock().unwrap();
        b.intake_release("typed intent");
        b.queue_architect_intent(&raw);
        cx.notify();
    }
}

impl Focusable for CockpitView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CockpitView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (
            status,
            bridge_connected,
            workers,
            nodes,
            dot_text,
            logs,
            ws_str,
            journal_events,
            run_id,
            recovered,
        ) = {
            let b = self.bus.lock().unwrap();
            let active_w: Vec<CanvasTabSlot> = b.workers.values().cloned().collect();
            let ordered_nodes: Vec<DagNode> = b
                .topo_order
                .iter()
                .filter_map(|idx| b.dag_graph.node_weight(*idx).cloned())
                .collect();
            let events = b.journal.recent_events(80);
            (
                b.status.clone(),
                b.bridge_connected,
                active_w,
                ordered_nodes,
                b.dot_snapshot.clone(),
                b.logs.clone(),
                b.workspace.display().to_string(),
                events,
                b.current_run_id.clone(),
                b.recovered_node_count,
            )
        };

        let (nb_drift, recon_known) = {
            let b = self.bus.lock().unwrap();
            (
                b.notebooks.drift_summary().len(),
                b.attachments
                    .as_ref()
                    .map(|s| !s.accept.is_empty())
                    .unwrap_or(false),
            )
        };
        let primed_tabs = workers.iter().filter(|w| w.primed).count();
        let total = nodes.len().max(1) as f32;
        let done = nodes
            .iter()
            .filter(|n| n.state == DagNodeState::Completed)
            .count() as f32;
        let pct = if nodes.is_empty() {
            0.0
        } else {
            (done / total) * 100.0
        };

        div()
            .id("multi-chat-cockpit-v13-0")
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|this, _: &SubmitIntent, window, cx| this.dispatch_intent(window, cx)),
            )
            .on_action(cx.listener(|this, _: &PrimeSwarmShortcut, window, cx| {
                this.trigger_prime_swarm(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClearTelemetry, _, cx| {
                if let Ok(mut b) = this.bus.lock() {
                    b.logs.clear();
                }
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &ToggleThemeMode, window, cx| {
                let next = if cx.theme().mode.is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                Theme::change(next, Some(window), cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .p(px(16.0))
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .pb(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.primary)
                                    .child("ZERO-CDP GOOGLE AI MODE + CANVAS ORCHESTRATOR v14.0"),
                            )
                            .child(
                                Badge::new()
                                    .icon(IconName::CircleCheck)
                                    .color(if primed_tabs == workers.len() && !workers.is_empty() {
                                        theme.success
                                    } else if bridge_connected {
                                        theme.primary
                                    } else {
                                        theme.warning
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(theme.secondary)
                                            .child(if bridge_connected {
                                                format!(
                                                    "NATIVE PROXY ONLINE ({}/{} CANVAS TABS PRIMED)",
                                                    primed_tabs,
                                                    workers.len()
                                                )
                                            } else {
                                                "ENABLE EXTENSION IN CHROME TO CONNECT PROXY".into()
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("btn-prime-swarm-tabs")
                                    .primary()
                                    .small()
                                    .icon(IconName::Play)
                                    .label("Re-prime All Tabs (manual)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_prime_swarm(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if nb_drift == 0 { theme.success } else { theme.warning })
                                    .child(if nb_drift == 0 {
                                        "NOTEBOOKS IN SYNC".to_string()
                                    } else {
                                        format!("NOTEBOOK DRIFT: {} ROLE(S)", nb_drift)
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if recon_known { theme.success } else { theme.muted_foreground })
                                    .child(if recon_known { "RECON OK" } else { "RECON PENDING" }),
                            )
                            .child(
                                Button::new("btn-dom-recon")
                                    .small()
                                    .icon(IconName::Search)
                                    .label("DOM Recon")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_recon(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-notebooks-synced")
                                    .small()
                                    .icon(IconName::Check)
                                    .label("Mark Notebooks Synced (manual)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.mark_notebooks_synced(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(ws_str),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.intent_input).cleanable(true)),
                    )
                    .child(
                        Button::new("btn-launch-dag")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .label("Run AI Mode Canvas DAG")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.dispatch_intent(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("btn-pull-intake")
                            .small()
                            .icon(IconName::Inbox)
                            .label("Pull next work")
                            .tooltip("Findings, agent-ready issues and ready roadmap milestones")
                            .on_click(cx.listener(|this, _, _, cx| {
                                intake_route::pull_next_work(this.bus.clone());
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!(
                                "STATUS: {} ({}/{} Nodes Verified)",
                                status, done as usize, nodes.len()
                            ))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(if recovered > 0 {
                                        format!("Run: {} (Recovered {} nodes)", run_id, recovered)
                                    } else if !run_id.is_empty() {
                                        format!("Journaled Run: {}", run_id)
                                    } else {
                                        "SQLite Journal Ready".into()
                                    }),
                            ),
                    )
                    .child(Progress::new("swarm-progress").value(pct).small()),
            )
            .child(
                TabBar::new("swarm-tabs")
                    .selected_index(self.active_tab)
                    .on_click(cx.listener(|this, idx, _, cx| {
                        this.active_tab = *idx;
                        cx.notify();
                    }))
                    .child(Tab::new().label(format!("Topological DAG ({})", nodes.len())))
                    .child(Tab::new().label(format!(
                        "AI Mode Tabs ({}/{})",
                        primed_tabs,
                        workers.len()
                    )))
                    .child(Tab::new().label("Symbol Contracts"))
                    .child(Tab::new().label(format!("SQLite Journal ({})", journal_events.len())))
                    .child(Tab::new().label("Graphviz DOT"))
                    .child(Tab::new().label("Live Telemetry")),
            )
            .child(match self.active_tab {
                1 => div()
                    .id("workers-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .gap(px(8.0))
                    .children(workers.iter().map(|w| {
                        let status_tag = if let Some(ep) = &w.api {
                            if w.primed {
                                format!("API | {ep}")
                            } else {
                                format!("API DISABLED | {ep} (see log)")
                            }
                        } else if w.primed {
                            if w.role == "architect" {
                                "PRIMED | ARCHITECT READY".to_string()
                            } else if w.canvas_armed {
                                "PRIMED | CANVAS AUTO-ARMED".to_string()
                            } else {
                                "PRIMED | CANVAS ON-DEMAND".to_string()
                            }
                        } else {
                            "UNPRIMED — CLICK 'PRIME AI MODE + CANVAS TABS'".to_string()
                        };
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(theme.background)
                            .border_1()
                            .border_color(if w.primed { theme.success } else { theme.border })
                            .child(
                                div().text_sm().font_weight(FontWeight::BOLD).child(format!(
                                    "{} [{} | {}]",
                                    w.worker_id,
                                    w.role.to_uppercase(),
                                    status_tag
                                )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(match &w.busy_node {
                                        Some(nid) => format!("Executing AI Mode Canvas Node: {}", nid),
                                        None => "Chrome bridge idle".into(),
                                    }),
                            )
                    })),
                2 => div()
                    .id("symbols-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .gap(px(8.0))
                    .children(nodes.iter().map(|n| {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                div().text_xs().font_weight(FontWeight::BOLD).child(format!(
                                    "Node [{}] `{}` - {} Exported Signatures (Injected {} Upstream)",
                                    n.id,
                                    n.target_file,
                                    n.extracted_signatures.len(),
                                    n.injected_context_count
                                )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if n.extracted_signatures.is_empty() {
                                        "Pending completion or no public AST symbols exported.".to_string()
                                    } else {
                                        n.extracted_signatures.join("\n")
                                    }),
                            )
                    })),
                3 => div()
                    .id("journal-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .gap(px(6.0))
                    .children(journal_events.iter().map(|(ts, nid, ev, detail)| {
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .p(px(8.0))
                            .rounded(px(6.0))
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .child(format!("[{}] {} - {}", nid, ev, detail)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(ts.clone()),
                            )
                    })),
                4 => div()
                    .id("dot-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .child(div().text_xs().child(if dot_text.is_empty() {
                        "No active petgraph DAG loaded yet.".to_string()
                    } else {
                        dot_text
                    })),
                5 => div()
                    .id("logs-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .gap(px(4.0))
                    .children(logs.iter().rev().take(120).rev().map(|l| {
                        let col = match l.level.as_str() {
                            "ERR" => theme.danger,
                            "WARN" => theme.warning,
                            "OK" => theme.success,
                            _ => theme.foreground,
                        };
                        div()
                            .text_xs()
                            .text_color(col)
                            .child(format!("[{}] [{}] {}", l.ts, l.level, l.text))
                    })),
                _ => div()
                    .id("dag-nodes-pane")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scrollbar()
                    .gap(px(8.0))
                    .children(nodes.iter().map(|n| {
                        let (state_lbl, b_col) = match n.state {
                            DagNodeState::Pending => ("PENDING DEPS", theme.muted_foreground),
                            DagNodeState::Running => ("AI MODE CANVAS STREAMING", theme.warning),
                            DagNodeState::Healing => ("CANVAS FOLLOW-UP REPAIR", theme.warning),
                            DagNodeState::Completed => ("VERIFIED", theme.success),
                            DagNodeState::Failed => ("FAILED GATE", theme.danger),
                        };
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(theme.background)
                            .border_1()
                            .border_color(b_col)
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .child(format!(
                                        "Node [{}] -> `{}` (deps: {:?} | sigs injected: {} | retries: {})",
                                        n.id,
                                        n.target_file,
                                        n.depends_on,
                                        n.injected_context_count,
                                        n.retry_count
                                    ))
                                    .child(div().text_color(b_col).child(format!(
                                        "{} | Tab: {}",
                                        state_lbl,
                                        n.assigned_worker.as_deref().unwrap_or("unassigned")
                                    ))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(if n.last_error.is_empty() {
                                        n.prompt.chars().take(180).collect::<String>()
                                    } else {
                                        format!(
                                            "Last Error: {}",
                                            n.last_error.chars().take(180).collect::<String>()
                                        )
                                    }),
                            )
                    })),
            })
    }
}

/// The workspace folder from the first positional argument. On Windows a quoted path that ends in
/// a backslash (`"C:\ws\"`, as a shortcut or MSI writes `"[DIR]"`) reaches us as `C:\ws"`: the
/// `\"` escapes the closing quote. A path never contains `"` on Windows, so stray quotes and
/// surrounding whitespace are trimmed instead of failing later with "invalid filename".
fn workspace_from_arg(arg: Option<&str>) -> PathBuf {
    let cleaned = arg
        .map(|a| a.trim().trim_matches('"').trim())
        .filter(|a| !a.is_empty())
        .unwrap_or(".");
    PathBuf::from(cleaned)
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let is_mcp = raw_args.iter().any(|a| a == "--mcp");
    let is_native_host = raw_args.iter().any(|a| a == "--native-host")
        || raw_args
            .iter()
            .any(|a| a.starts_with("chrome-extension://"));

    let flag = |name: &str| {
        raw_args
            .iter()
            .find_map(|a| a.strip_prefix(name))
            .map(str::to_string)
    };
    // E3: the Chrome whose DevToolsActivePort is read (default: the everyday profile root).
    let chrome_user_data_dir = flag("--chrome-user-data-dir=")
        .map(PathBuf::from)
        .or_else(|| cdp::default_user_data_dir(std::env::consts::OS, |k| std::env::var(k).ok()));
    // Test hook: tabs open this URL instead of AI Mode.
    let aimode_url = flag("--aimode-url=")
        .or_else(|| std::env::var("DAGI_AIMODE_URL").ok())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| cdp_bridge::AI_MODE_URL.to_string());
    let attach_enabled = !raw_args.iter().any(|a| a == "--no-cdp");

    let positional: Vec<String> = raw_args
        .into_iter()
        .filter(|a| !a.starts_with("--") && !a.starts_with("chrome-extension://"))
        .collect();

    let ws = workspace_from_arg(positional.first().map(String::as_str));
    let shadow_git = positional.get(1).map(|v| v != "no-git").unwrap_or(true);
    let worker_tabs = positional
        .get(2)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3);
    let bridge_port = positional
        .get(3)
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(49222);

    // When Chrome spawns this executable as a Native Messaging Host, run headless as a
    // pure stdio <-> TCP duplex proxy into the standalone GPUI Cockpit window.
    if is_native_host {
        run_headless_native_host_proxy(&ws, bridge_port);
        return;
    }

    // E8: a supervisor launched us as its MCP server. Stdout belongs to the protocol, and the
    // hub token, journal and window stay with the running cockpit, so branch before any of them.
    if is_mcp {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let (mcp_ws, evidence_dirs) = dagi_mcp::parse_args(&args);
        if let Err(e) = dagi_mcp::run_stdio(&mcp_ws, &evidence_dirs) {
            eprintln!("dagi-cockpit --mcp: {e}");
            std::process::exit(1);
        }
        return;
    }

    let factory_dir = ws.join(".factory");
    let _ = fs::create_dir_all(&factory_dir);
    let file_appender = tracing_appender::rolling::never(&factory_dir, "cockpit.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false),
        )
        .try_init();

    let hub_token = hub_auth::issue_token(&ws);

    let panic_dir = factory_dir.clone();
    std::panic::set_hook(Box::new(move |info| {
        let _ = fs::write(panic_dir.join("cockpit_panic.txt"), format!("{}", info));
    }));

    let journal =
        DurableSqliteJournal::open(&ws).expect("Failed to open durable SQLite WAL journal");

    let mut workers = BTreeMap::new();
    workers.insert(
        "architect".into(),
        CanvasTabSlot {
            worker_id: "architect".into(),
            role: "architect".into(),
            primed: false,
            canvas_armed: false,
            busy_node: None,
            api: None,
        },
    );
    for idx in 1..=worker_tabs.max(1) {
        let wid = format!("worker-{}", idx);
        workers.insert(
            wid.clone(),
            CanvasTabSlot {
                worker_id: wid,
                role: format!("canvas-worker-{}", idx),
                primed: false,
                canvas_armed: false,
                busy_node: None,
                api: None,
            },
        );
    }

    // E5: optional API workers from .factory/COMPUTE.json. A broken file is reported and ignored,
    // so the browser swarm still starts.
    let (compute_config, compute_note) =
        match ComputeConfig::load(&ws) {
            Ok(Some(cfg)) => {
                api_route::install_api_workers(&mut workers, &cfg);
                let note =
                    (
                        "OK",
                        format!(
                    "API adapter: {} worker(s){} on {} endpoint(s) from .factory/COMPUTE.json",
                    cfg.workers.len(),
                    if cfg.architect.is_some() { " + architect" } else { "" },
                    cfg.endpoints.len()
                ),
                    );
                (Some(cfg), Some(note))
            }
            Ok(None) => (None, None),
            Err(e) => (None, Some(("ERR", format!("API adapter off: {e}")))),
        };

    let project_name = ws
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "workspace".into());
    let dag_schema_json = serde_json::to_string_pretty(&schema_for!(IncomingDagGraph))
        .unwrap_or_else(|_| "{}".to_string());
    let notebooks =
        swarm_ext::notebooks::materialize(&ws, &project_name, &dag_schema_json).unwrap_or_default();
    let selector_registry = selectors::load_or_init(&ws);
    let mut attachments = AttachmentStore::open(&ws).ok();
    let known_caps = recon::load_capabilities(&ws);
    if let (Some(st), Some(caps)) = (attachments.as_mut(), known_caps.as_ref()) {
        st.accept = caps.file_input_accept.clone();
    }
    let lessons = LessonBook::load(&ws);

    let mut initial_bus = SharedBus {
        workspace: ws,
        worker_tab_count: worker_tabs,
        bridge_connected: false,
        bridge_owner: None,
        bridge_hint: String::new(),
        cdp_wanted: false,
        shadow_git,
        pending_toast: None,
        journal,
        current_run_id: String::new(),
        recovered_node_count: 0,
        workers,
        outbound_queue: VecDeque::new(),
        outbound_frames: VecDeque::new(),
        attachments,
        notebooks,
        selector_registry,
        lessons,
        life: LifeState::new(known_caps),
        dag_intent: String::new(),
        dag_graph: StableDiGraph::new(),
        node_lookup: HashMap::new(),
        topo_order: Vec::new(),
        dot_snapshot: String::new(),
        logs: vec![TelemetryLine {
            ts: clock::now_fmt("%H:%M:%S"),
            level: "OK".into(),
            text: "Google AI Mode + Canvas Orchestrator v14.0 starting...".into(),
        }],
        status: "[offline] Waiting for Chrome; tabs open and prime by themselves".into(),
        last_checkpoint: None,
        api: api_route::ApiState::new(compute_config),
    };
    if let Some((level, text)) = compute_note {
        initial_bus.log(level, text);
    }

    initial_bus.restore_from_sqlite_journal();
    if initial_bus.current_run_id.is_empty() {
        initial_bus.intake_release("no run survived the restart");
    }
    let drift = initial_bus.notebooks.drift_summary();
    if drift.is_empty() {
        initial_bus.log("OK", "AI Mode notebooks in sync with .factory/notebooks/");
    } else {
        initial_bus.log(
            "WARN",
            format!(
                "Notebook drift in {} role(s): {:?}. Notebooks the swarm uses are provisioned automatically once Chrome connects.",
                drift.len(),
                drift.keys().collect::<Vec<_>>()
            ),
        );
    }
    let bus = Arc::new(Mutex::new(initial_bus));

    start_lifecycle_ticker(bus.clone());
    api_route::start_api_pump(bus.clone());
    match chrome_user_data_dir.filter(|_| attach_enabled) {
        Some(dir) => {
            let cfg = cdp_bridge::CdpConfig {
                user_data_dir: dir,
                start_url: aimode_url,
                factory_dir: factory_dir.clone(),
            };
            cdp_bridge::prepare(&bus, &cfg);
            cdp_bridge::start(bus.clone(), cfg);
        }
        None => info!("Chrome attach disabled; only the extension bridge can connect"),
    }
    match hub_token {
        Ok(token) => start_cockpit_ipc_hub(bus.clone(), bridge_port, Arc::new(token)),
        // Without a token the hub would accept anyone on this machine, so it stays off.
        Err(e) => error!("IPC hub disabled: could not issue session token: {e}"),
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.bind_keys([
                KeyBinding::new("ctrl-l", ClearTelemetry, None),
                KeyBinding::new("ctrl-t", ToggleThemeMode, None),
                KeyBinding::new("ctrl-p", PrimeSwarmShortcut, None),
            ]);
            let bounds = Bounds::centered(None, size(px(1260.0), px(760.0)), cx);
            let bus_ui = bus.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| CockpitView::new(bus_ui, window, cx)),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

#[cfg(test)]
mod workspace_arg_tests {
    use super::*;

    #[test]
    fn msi_shortcut_argument_with_escaped_closing_quote_is_cleaned() {
        // What CommandLineToArgvW yields for `"C:\Users\a b\AppData\Local\GOOGLE-DAGI\workspace\"`
        // (the v14.0.0 shortcut): the trailing backslash escaped the quote. Regression for the
        // "failed to create log directory ... InvalidFilename" panic on first start.
        let ws = workspace_from_arg(Some(r#"C:\Users\a b\AppData\Local\GOOGLE-DAGI\workspace""#));
        assert_eq!(
            ws,
            PathBuf::from(r"C:\Users\a b\AppData\Local\GOOGLE-DAGI\workspace")
        );
    }

    #[test]
    fn plain_and_quoted_paths_pass_through() {
        assert_eq!(
            workspace_from_arg(Some("/tmp/ws")),
            PathBuf::from("/tmp/ws")
        );
        assert_eq!(
            workspace_from_arg(Some("  \"/tmp/ws\" ")),
            PathBuf::from("/tmp/ws")
        );
    }

    #[test]
    fn missing_or_empty_argument_means_current_directory() {
        assert_eq!(workspace_from_arg(None), PathBuf::from("."));
        assert_eq!(workspace_from_arg(Some("")), PathBuf::from("."));
        assert_eq!(workspace_from_arg(Some("\"\"")), PathBuf::from("."));
    }
}

#[cfg(test)]
mod v14_wiring_tests {
    use super::*;

    pub(crate) fn bus_for(tag: &str) -> SharedBus {
        let ws = std::env::temp_dir().join(format!("df-v14-wiring-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join(".factory").join("holdout_scenarios")).unwrap();
        fs::write(
            ws.join(".factory/holdout_scenarios/util.feature"),
            "Feature: util\n  Scenario: doubles\n    Then double(2) is 4\n",
        )
        .unwrap();
        let mut workers = BTreeMap::new();
        for (id, role) in [
            ("architect", "architect"),
            ("worker-1", "canvas-worker-1"),
            ("reviewer-1", "reviewer-1"),
        ] {
            workers.insert(
                id.to_string(),
                CanvasTabSlot {
                    worker_id: id.into(),
                    role: role.into(),
                    primed: true,
                    canvas_armed: true,
                    busy_node: None,
                    api: None,
                },
            );
        }
        let schema = serde_json::to_string_pretty(&schema_for!(IncomingDagGraph)).unwrap();
        SharedBus {
            journal: DurableSqliteJournal::open(&ws).unwrap(),
            notebooks: swarm_ext::notebooks::materialize(&ws, "demo", &schema).unwrap(),
            selector_registry: selectors::load_or_init(&ws),
            attachments: AttachmentStore::open(&ws).ok(),
            lessons: LessonBook::default(),
            workspace: ws,
            worker_tab_count: 1,
            bridge_connected: true,
            bridge_owner: None,
            bridge_hint: String::new(),
            cdp_wanted: false,
            shadow_git: false,
            pending_toast: None,
            current_run_id: String::new(),
            recovered_node_count: 0,
            workers,
            outbound_queue: VecDeque::new(),
            outbound_frames: VecDeque::new(),
            life: LifeState::new(None),
            dag_intent: String::new(),
            dag_graph: StableDiGraph::new(),
            node_lookup: HashMap::new(),
            topo_order: Vec::new(),
            dot_snapshot: String::new(),
            logs: Vec::new(),
            status: String::new(),
            last_checkpoint: None,
            api: api_route::ApiState::default(),
        }
    }

    fn inbound(
        msg_type: &str,
        role: &str,
        node_id: &str,
        msg_id: &str,
        content: &str,
    ) -> InboundBridgeMsg {
        InboundBridgeMsg {
            msg_type: msg_type.into(),
            msg_id: msg_id.into(),
            role: role.into(),
            node_id: node_id.into(),
            content: content.into(),
            roles: Vec::new(),
            canvas_armed: false,
        }
    }

    fn reassemble(
        frames: &[serde_json::Value],
        for_msg_id: &str,
    ) -> (serde_json::Value, Vec<wire::AttachmentBlob>) {
        let mine: Vec<&serde_json::Value> = frames
            .iter()
            .filter(|f| f["forMsgId"] == for_msg_id)
            .collect();
        let manifest = mine
            .iter()
            .find(|f| f["type"] == "ATTACH_MANIFEST")
            .expect("manifest")
            .to_owned()
            .clone();
        let mut r = wire::Reassembler::default();
        let blobs = mine.iter().filter_map(|f| r.feed(f).unwrap()).collect();
        (manifest, blobs)
    }

    #[test]
    fn dispatch_heal_lesson_and_recon_flow() {
        let mut bus = bus_for("flow");
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "intent": "demo",
            "nodes": [
                { "id": "util", "depends_on": [], "target_file": "app/util.py", "prompt": "double(x) returns 2x", "kind": "code" },
                { "id": "review-util", "depends_on": ["util"], "target_file": ".factory/reviews/util.md", "prompt": "review util", "kind": "review" }
            ]
        }))
        .unwrap();
        assert_eq!(bus.load_petgraph_dag(graph).unwrap(), 2);

        // Handshake pushes the registry + notebook map.
        bus.push_handshake_frames();
        let hs: Vec<String> = bus
            .outbound_frames
            .iter()
            .map(|f| f["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(hs, vec!["SELECTOR_REGISTRY", "NOTEBOOK_MAP"]);
        bus.outbound_frames.clear();

        // Only `util` is ready; it goes to a worker that accepts `code`, never the reviewer tab.
        bus.schedule_ready_dag_nodes();
        assert_eq!(bus.outbound_queue.len(), 1);
        let dispatch = bus.outbound_queue.pop_front().unwrap();
        assert_eq!(
            (dispatch.role.as_str(), dispatch.node_id.as_str()),
            ("worker-1", "util")
        );
        assert!(
            dispatch.prompt.contains("\x60\x60\x60"),
            "MD_FENCE must be a real fence"
        );
        assert!(!dispatch.prompt.contains("__MD_FENCE__"));
        let frames: Vec<serde_json::Value> = bus.outbound_frames.drain(..).collect();
        let (manifest, blobs) = reassemble(&frames, &dispatch.msg_id);
        assert_eq!(manifest["freshThread"], true);
        assert!(manifest["compactPrompt"]
            .as_str()
            .unwrap()
            .contains("CONTEXT_util.md"));
        let pack = String::from_utf8(blobs[0].bytes.clone()).unwrap();
        assert!(pack.contains("double(x) returns 2x") && pack.contains("Then double(2) is 4"));

        // A syntactically broken answer triggers a heal with a HEAL pack in the same thread.
        let bus = Arc::new(Mutex::new(bus));
        handle_inbound_bridge_message(
            &bus,
            inbound(
                "RESPONSE_CAPTURED",
                "worker-1",
                "util",
                &dispatch.msg_id,
                "\x60\x60\x60python\ndef double(x:\n    return 2 * x\n\x60\x60\x60",
            ),
        );
        let (heal_msg, heal_frames) = {
            let mut b = bus.lock().unwrap();
            let m = b.outbound_queue.pop_front().expect("heal dispatch");
            (m, b.outbound_frames.drain(..).collect::<Vec<_>>())
        };
        assert!(heal_msg.msg_id.starts_with("util-heal-"));
        let (hm, hb) = reassemble(&heal_frames, &heal_msg.msg_id);
        assert_eq!(hm["freshThread"], false);
        let heal_pack = String::from_utf8(hb[0].bytes.clone()).unwrap();
        assert!(heal_pack.contains("attempt 1/2") && heal_pack.contains("def double(x:"));

        // The fixed answer completes the node, records a lesson and unblocks the review node,
        // which may run on the reviewer tab or the generic worker.
        handle_inbound_bridge_message(
            &bus,
            inbound(
                "RESPONSE_CAPTURED",
                "worker-1",
                "util",
                &heal_msg.msg_id,
                "\x60\x60\x60python\ndef double(x):\n    return 2 * x\n\x60\x60\x60",
            ),
        );
        {
            let mut b = bus.lock().unwrap();
            let ws = b.workspace.clone();
            assert_eq!(
                fs::read_to_string(ws.join("app/util.py")).unwrap().trim(),
                "def double(x):\n    return 2 * x"
            );
            assert_eq!(b.lessons.lessons.len(), 1);
            assert!(fs::read_to_string(ws.join(".factory/LESSONS.md"))
                .unwrap()
                .contains("Tree-sitter CST syntax error"));
            assert!(b.notebooks.roles["worker"]
                .sources
                .iter()
                .any(|s| s.name == "LESSONS.md"));
            let next = b.outbound_queue.pop_front().expect("review dispatch");
            assert_eq!(next.node_id, "review-util");
            let review_frames: Vec<serde_json::Value> = b.outbound_frames.drain(..).collect();
            let (_, rb) = reassemble(&review_frames, &next.msg_id);
            let review_pack = String::from_utf8(rb[0].bytes.clone()).unwrap();
            assert!(
                review_pack.contains("def double(x):"),
                "review pack carries the verified upstream source"
            );
        }

        // Recon from a tab records capabilities and tightens the attachment accept list.
        let dump = serde_json::json!({
            "url": "https://www.google.com/search?udm=50",
            "elements": [{ "tag": "INPUT", "type": "file", "accept": ".pdf,text/plain", "multiple": true }]
        });
        handle_inbound_bridge_message(
            &bus,
            inbound("RECON_DUMP", "worker-1", "", "", &dump.to_string()),
        );
        let b = bus.lock().unwrap();
        assert_eq!(b.attachments.as_ref().unwrap().accept, ".pdf,text/plain");
        assert!(
            recon::load_capabilities(&b.workspace)
                .unwrap()
                .file_input_present
        );
    }

    #[test]
    fn journal_round_trips_node_kind() {
        let mut bus = bus_for("journal");
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "nodes": [{ "id": "r", "target_file": ".factory/research/x.json", "prompt": "check crate", "kind": "research" }]
        }))
        .unwrap();
        bus.load_petgraph_dag(graph).unwrap();
        let (_, _, nodes) = bus.journal.load_latest_incomplete_run().unwrap().unwrap();
        assert_eq!(nodes[0].kind, NodeKind::Research);
    }

    // ---------- E1 lifecycle / E2 provisioning ----------

    fn frame_types(b: &mut SharedBus) -> Vec<String> {
        b.outbound_frames
            .drain(..)
            .map(|f| f["type"].as_str().unwrap_or("").to_string())
            .collect()
    }

    fn take_frames(b: &mut SharedBus) -> Vec<serde_json::Value> {
        b.outbound_frames.drain(..).collect()
    }

    fn notebook_caps() -> AiModeCapabilities {
        AiModeCapabilities {
            notebook_picker_present: true,
            ..Default::default()
        }
    }

    /// Bridge up, signed in, recon done, notebooks supported; nothing primed or synced.
    fn booted_bus(tag: &str) -> SharedBus {
        let mut b = bus_for(tag);
        fs::write(b.workspace.join(".factory/VISION.md"), "# Vision\n").unwrap();
        b.refresh_notebooks();
        for w in b.workers.values_mut() {
            w.primed = false;
        }
        b.life.auth = Auth::SignedIn;
        b.life.recon_done = true;
        b.life.capabilities = Some(notebook_caps());
        b
    }

    fn sync_all(b: &mut SharedBus) {
        let slugs: Vec<String> = b.notebooks.roles.keys().cloned().collect();
        for slug in slugs {
            b.notebooks.mark_synced(&slug, "t");
        }
    }

    fn good_report(b: &SharedBus, slug: &str) -> String {
        let text = fs::read_to_string(
            b.workspace
                .join(".factory/notebooks")
                .join(slug)
                .join("INSTRUCTIONS.md"),
        )
        .unwrap();
        let sources: Vec<String> = b.notebooks.roles[slug]
            .sources
            .iter()
            .map(|s| s.name.clone())
            .collect();
        serde_json::json!({
            "ok": true,
            "step": "done",
            "created": true,
            "instructionsSha": swarm_ext::sha256_hex(provision::normalized_instructions(&text).as_bytes()),
            "sources": sources
        })
        .to_string()
    }

    fn provision_job(frames: &[serde_json::Value]) -> serde_json::Value {
        frames
            .iter()
            .find(|f| f["type"] == "PROVISION_NOTEBOOK")
            .cloned()
            .expect("PROVISION_NOTEBOOK frame")
    }

    fn prime_roles(frames: &[serde_json::Value]) -> Vec<Vec<String>> {
        frames
            .iter()
            .filter(|f| f["type"] == "PRIME_ROLES")
            .map(|f| serde_json::from_value(f["roles"].clone()).unwrap())
            .collect()
    }

    #[test]
    fn boot_walks_probe_recon_provision_prime_to_ready_without_a_human() {
        let mut b = bus_for("boot");
        fs::write(b.workspace.join(".factory/VISION.md"), "# Vision\n").unwrap();
        b.refresh_notebooks();
        b.bridge_connected = false;
        for w in b.workers.values_mut() {
            w.primed = false;
        }
        let bus = Arc::new(Mutex::new(b));
        let send = |m: InboundBridgeMsg| handle_inbound_bridge_message(&bus, m);

        send(inbound("BRIDGE_HANDSHAKE", "", "", "", ""));
        {
            let mut b = bus.lock().unwrap();
            assert_eq!(
                frame_types(&mut b),
                vec!["SELECTOR_REGISTRY", "NOTEBOOK_MAP", "AUTH_PROBE"]
            );
            assert_eq!(b.life.phase, Phase::Calibrating);
            assert!(b.status.starts_with("[calibrating]"), "{}", b.status);
        }
        send(inbound(
            "AUTH_STATE",
            UTILITY_ROLE,
            "",
            "",
            r#"{"signedIn":true,"humanGate":""}"#,
        ));
        {
            let mut b = bus.lock().unwrap();
            let frames = take_frames(&mut b);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["type"], "RECON_REQUEST");
            assert_eq!(frames[0]["role"], UTILITY_ROLE);
        }
        let dump = serde_json::json!({ "url": "https://www.google.com/search?udm=50",
            "elements": [{ "tag": "BUTTON", "text": "Notebooks" }] });
        send(inbound(
            "RECON_DUMP",
            UTILITY_ROLE,
            "",
            "",
            &dump.to_string(),
        ));

        // Notebooks sync one at a time, in pool order; each tab primes once its notebook is in.
        let mut primed_batches = Vec::new();
        for slug in ["architect", "reviewer", "worker"] {
            let (msg_id, report) = {
                let mut b = bus.lock().unwrap();
                assert_eq!(b.life.phase, Phase::Provisioning);
                let frames = take_frames(&mut b);
                primed_batches.extend(prime_roles(&frames));
                let job = provision_job(&frames);
                assert_eq!(job["role"], slug);
                assert_eq!(job["notebook"], format!("DF demo - {slug}"));
                assert_eq!(job["setInstructions"], true);
                let msg_id = job["msgId"].as_str().unwrap().to_string();
                let (manifest, blobs) = reassemble(&frames, &msg_id);
                assert_eq!(manifest["compactPrompt"], "");
                assert_eq!(blobs.len(), 1);
                assert_eq!(blobs[0].reference.name, "VISION.md");
                assert_eq!(blobs[0].bytes, b"# Vision\n");
                (msg_id, good_report(&b, slug))
            };
            send(inbound(
                "NOTEBOOK_PROVISIONED",
                UTILITY_ROLE,
                slug,
                &msg_id,
                &report,
            ));
            let b = bus.lock().unwrap();
            assert!(b.notebooks.roles[slug].drift().is_empty(), "{slug} synced");
        }
        {
            let mut b = bus.lock().unwrap();
            let frames = take_frames(&mut b);
            assert!(frames.iter().any(|f| f["type"] == "NOTEBOOK_MAP"));
            primed_batches.extend(prime_roles(&frames));
            assert_eq!(
                primed_batches,
                vec![
                    vec!["architect".to_string()],
                    vec!["reviewer-1".to_string()],
                    vec!["worker-1".to_string()]
                ]
            );
            assert_eq!(b.life.phase, Phase::Priming);
            let saved = NotebookManifest::load(&b.workspace);
            for slug in ["architect", "reviewer", "worker"] {
                assert!(
                    saved.roles[slug].drift().is_empty(),
                    "{slug} synced state persisted"
                );
            }
            assert!(
                !saved.roles["healer"].drift().is_empty(),
                "unused notebooks are left alone"
            );
        }
        for role in ["architect", "reviewer-1", "worker-1"] {
            send(inbound("TAB_PRIMED", role, "", "", "{}"));
        }
        let mut b = bus.lock().unwrap();
        assert_eq!(b.life.phase, Phase::Ready);
        assert!(b.status.starts_with("[ready]"), "{}", b.status);
        assert!(b.pending_toast.is_some());
        assert!(prime_roles(&take_frames(&mut b)).is_empty());
        assert!(b
            .outbound_queue
            .iter()
            .all(|m| m.msg_type != "PRIME_SWARM_TABS"));
    }

    #[test]
    fn signed_out_pauses_priming_and_dispatch_and_reprobes() {
        let mut b = booted_bus("signedout");
        b.life.auth = Auth::Unknown;
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "nodes": [{ "id": "util", "target_file": "app/util.py", "prompt": "p" }]
        }))
        .unwrap();
        b.load_petgraph_dag(graph).unwrap();
        let bus = Arc::new(Mutex::new(b));
        let signed_out = r#"{"signedIn":false,"humanGate":""}"#;
        handle_inbound_bridge_message(
            &bus,
            inbound("AUTH_STATE", UTILITY_ROLE, "", "", signed_out),
        );
        {
            let mut b = bus.lock().unwrap();
            assert_eq!(b.life.phase, Phase::AuthRequired);
            assert!(b.status.contains("signed out"), "{}", b.status);
            assert_eq!(
                frame_types(&mut b),
                vec!["AUTH_PROBE"],
                "first probe goes out at once"
            );
        }
        // The answer to that probe: still signed out, so the next probe waits for REPROBE_MS.
        handle_inbound_bridge_message(
            &bus,
            inbound("AUTH_STATE", UTILITY_ROLE, "", "", signed_out),
        );
        let mut b = bus.lock().unwrap();
        let frames = take_frames(&mut b);
        assert!(frames.is_empty(), "{frames:?}");
        b.schedule_ready_dag_nodes();
        assert!(b.outbound_queue.is_empty(), "no DAG work while signed out");
        let now = b.life.now_ms();
        b.reconcile_at(now + lifecycle::REPROBE_MS + 1);
        assert_eq!(frame_types(&mut b), vec!["AUTH_PROBE"]);
    }

    #[test]
    fn a_human_gate_pauses_everything_until_a_probe_clears_it() {
        let b = booted_bus("gate");
        let bus = Arc::new(Mutex::new(b));
        handle_inbound_bridge_message(
            &bus,
            inbound(
                "AUTH_STATE",
                "worker-1",
                "",
                "",
                r#"{"signedIn":true,"humanGate":"captcha"}"#,
            ),
        );
        {
            let mut b = bus.lock().unwrap();
            assert_eq!(b.life.phase, Phase::HumanGate);
            assert!(b.status.contains("captcha"), "{}", b.status);
            assert!(b
                .logs
                .iter()
                .any(|l| l.text.contains("reports a human check: captcha")));
            assert!(prime_roles(&take_frames(&mut b)).is_empty());
        }
        handle_inbound_bridge_message(
            &bus,
            inbound(
                "AUTH_STATE",
                UTILITY_ROLE,
                "",
                "",
                r#"{"signedIn":true,"humanGate":""}"#,
            ),
        );
        let b = bus.lock().unwrap();
        assert_eq!(b.life.phase, Phase::Provisioning);
    }

    #[test]
    fn a_bad_read_back_is_not_marked_synced_and_three_failures_skip_the_notebook() {
        let mut b = booted_bus("failures");
        b.reconcile_at(1);
        let bus = Arc::new(Mutex::new(b));
        let wrong = serde_json::json!({ "ok": true, "instructionsSha": "0".repeat(64), "sources": ["VISION.md"] })
            .to_string();
        for attempt in 1..=lifecycle::MAX_PROVISION_FAILURES {
            let msg_id = {
                let mut b = bus.lock().unwrap();
                let frames = take_frames(&mut b);
                let job = provision_job(&frames);
                assert_eq!(job["role"], "architect", "attempt {attempt}");
                assert!(!prime_roles(&frames)
                    .iter()
                    .flatten()
                    .any(|r| r == "architect"));
                job["msgId"].as_str().unwrap().to_string()
            };
            handle_inbound_bridge_message(
                &bus,
                inbound(
                    "NOTEBOOK_PROVISIONED",
                    UTILITY_ROLE,
                    "architect",
                    &msg_id,
                    &wrong,
                ),
            );
            let b = bus.lock().unwrap();
            assert_eq!(b.life.sync_failures["architect"], attempt);
            assert!(!b.notebooks.roles["architect"].drift().is_empty());
        }
        let mut b = bus.lock().unwrap();
        assert!(b.logs.iter().any(|l| l
            .text
            .contains("instructions read back from the page do not match")));
        assert!(b
            .logs
            .iter()
            .any(|l| l.text.contains("its tabs prime without it")));
        let frames = take_frames(&mut b);
        assert_eq!(provision_job(&frames)["role"], "reviewer");
        assert_eq!(prime_roles(&frames), vec![vec!["architect".to_string()]]);
    }

    #[test]
    fn a_provision_timeout_counts_as_a_failure_and_is_retried() {
        let mut b = booted_bus("prov-timeout");
        b.reconcile_at(1);
        let first = provision_job(&take_frames(&mut b));
        b.reconcile_at(1 + lifecycle::PROVISION_TIMEOUT_MS);
        let second = provision_job(&take_frames(&mut b));
        assert_eq!(second["role"], "architect");
        assert_ne!(second["msgId"], first["msgId"]);
        assert_eq!(b.life.sync_failures["architect"], 1);
        assert_eq!(b.life.provision.as_ref().unwrap().track.attempts, 2);
        assert!(b
            .logs
            .iter()
            .any(|l| l.text.contains("provisioning timed out")));
    }

    #[test]
    fn a_lost_tab_is_re_primed_alone_and_its_node_requeued() {
        let mut b = booted_bus("lost-tab");
        sync_all(&mut b);
        for w in b.workers.values_mut() {
            w.primed = true;
        }
        b.reconcile_at(1);
        assert_eq!(b.life.phase, Phase::Ready);
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "nodes": [{ "id": "util", "target_file": "app/util.py", "prompt": "p" }]
        }))
        .unwrap();
        b.load_petgraph_dag(graph).unwrap();
        b.schedule_ready_dag_nodes();
        let running_on = b.outbound_queue.pop_front().unwrap().role;
        b.outbound_frames.clear();
        let bus = Arc::new(Mutex::new(b));
        handle_inbound_bridge_message(&bus, inbound("TAB_CLOSED", &running_on, "", "", ""));
        let mut b = bus.lock().unwrap();
        assert_eq!(
            prime_roles(&take_frames(&mut b)),
            vec![vec![running_on.clone()]]
        );
        assert!(b
            .outbound_queue
            .iter()
            .all(|m| m.msg_type != "PRIME_SWARM_TABS"));
        let idx = b.node_lookup["util"];
        assert_eq!(b.dag_graph[idx].state, DagNodeState::Pending);
        assert!(b.workers[&running_on].busy_node.is_none());
        assert_eq!(b.life.phase, Phase::Priming);
        drop(b);
        handle_inbound_bridge_message(
            &bus,
            inbound(
                "DISPATCH_FAILED",
                "architect",
                "",
                "m1",
                "prompt input not found",
            ),
        );
        let mut b = bus.lock().unwrap();
        assert_eq!(
            prime_roles(&take_frames(&mut b)),
            vec![vec!["architect".to_string()]]
        );
    }

    #[test]
    fn an_unanswered_prime_is_retried_after_back_off() {
        let mut b = booted_bus("prime-retry");
        sync_all(&mut b);
        b.reconcile_at(1);
        assert_eq!(
            prime_roles(&take_frames(&mut b)),
            vec![vec![
                "architect".to_string(),
                "reviewer-1".into(),
                "worker-1".into()
            ]]
        );
        b.reconcile_at(lifecycle::PRIME_TIMEOUT_MS);
        assert!(prime_roles(&take_frames(&mut b)).is_empty());
        b.reconcile_at(1 + lifecycle::PRIME_TIMEOUT_MS + lifecycle::prime_backoff_ms(1));
        assert_eq!(prime_roles(&take_frames(&mut b)).len(), 1);
        assert_eq!(b.life.prime["worker-1"].attempts, 2);
    }

    #[test]
    fn a_handshake_keeps_roles_the_extension_still_holds() {
        let mut b = booted_bus("handshake");
        for w in b.workers.values_mut() {
            w.primed = true;
        }
        b.life
            .prime
            .insert("worker-1".into(), Track::start(None, 0));
        let bus = Arc::new(Mutex::new(b));
        let mut hs = inbound("BRIDGE_HANDSHAKE", "", "", "", "");
        hs.roles = vec!["architect".into()];
        handle_inbound_bridge_message(&bus, hs);
        let b = bus.lock().unwrap();
        assert!(b.workers["architect"].primed);
        assert!(!b.workers["worker-1"].primed && !b.workers["reviewer-1"].primed);
        assert_eq!(
            b.life.auth,
            Auth::Unknown,
            "a new extension session re-probes auth"
        );
        assert!(b.life.recon_done, "capabilities survive a reconnect");
        assert!(b.life.prime.is_empty());
    }

    #[test]
    fn a_tab_missing_its_synced_notebook_triggers_one_re_provision() {
        let mut b = booted_bus("nb-missing");
        sync_all(&mut b);
        let bus = Arc::new(Mutex::new(b));
        let missing = r#"{"notebook":"DF demo - worker","notebookSelected":false}"#;
        handle_inbound_bridge_message(&bus, inbound("TAB_PRIMED", "worker-1", "", "", missing));
        {
            let mut b = bus.lock().unwrap();
            assert!(!b.notebooks.roles["worker"].drift().is_empty());
            assert_eq!(provision_job(&take_frames(&mut b))["role"], "worker");
            let slug = "worker".to_string();
            b.notebooks.mark_synced(&slug, "t");
            b.life.provision = None;
        }
        handle_inbound_bridge_message(&bus, inbound("TAB_PRIMED", "worker-1", "", "", missing));
        let b = bus.lock().unwrap();
        assert!(
            b.notebooks.roles["worker"].drift().is_empty(),
            "only once per session"
        );
    }

    #[test]
    fn reports_for_unknown_jobs_and_unreadable_reports_are_handled() {
        let mut b = booted_bus("unknown-report");
        b.on_notebook_provisioned("nope", "{}");
        assert!(b.logs.iter().any(|l| l.text.contains("unknown job nope")));
        b.reconcile_at(1);
        let id = provision_job(&take_frames(&mut b))["msgId"]
            .as_str()
            .unwrap()
            .to_string();
        b.on_notebook_provisioned(&id, "not json");
        assert!(b
            .logs
            .iter()
            .any(|l| l.text.contains("step `report` failed")));
        assert_eq!(b.life.sync_failures["architect"], 1);
    }

    #[test]
    fn unprimed_tabs_get_no_dag_work_until_they_are_primed() {
        let mut b = booted_bus("unprimed");
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "nodes": [{ "id": "util", "target_file": "app/util.py", "prompt": "p" }]
        }))
        .unwrap();
        b.load_petgraph_dag(graph).unwrap();
        b.schedule_ready_dag_nodes();
        assert!(b.outbound_queue.is_empty());
        b.workers.get_mut("worker-1").unwrap().primed = true;
        b.schedule_ready_dag_nodes();
        assert_eq!(b.outbound_queue.pop_front().unwrap().role, "worker-1");
    }

    #[test]
    fn without_notebook_support_tabs_prime_straight_away() {
        let mut b = booted_bus("no-notebooks");
        b.life.capabilities = Some(AiModeCapabilities::default());
        b.reconcile_at(1);
        let frames = take_frames(&mut b);
        assert!(!frames.iter().any(|f| f["type"] == "PROVISION_NOTEBOOK"));
        assert_eq!(prime_roles(&frames).len(), 1);
        assert_eq!(b.life.phase, Phase::Priming);
    }

    #[test]
    fn the_offline_status_names_the_attach_step() {
        let mut b = bus_for("hint");
        b.bridge_connected = false;
        b.life.phase = Phase::Ready;
        b.reconcile();
        assert!(b.status.starts_with("[offline]"), "{}", b.status);
        assert!(
            b.status.contains("chrome://inspect/#remote-debugging"),
            "{}",
            b.status
        );
        b.set_bridge_hint("click Allow in Chrome's remote debugging dialog");
        assert_eq!(
            b.status,
            "[offline] Waiting for Chrome: click Allow in Chrome's remote debugging dialog"
        );
        let logged = b.logs.len();
        b.set_bridge_hint("click Allow in Chrome's remote debugging dialog");
        assert_eq!(
            b.logs.len(),
            logged,
            "an unchanged hint is not logged again"
        );
        // Once connected, a hint never overwrites the lifecycle status.
        b.set_bridge_hint("");
        handle_handshake(&mut b, BridgeKind::Cdp);
        let status = b.status.clone();
        assert!(!status.starts_with("[offline]"), "{status}");
        b.set_bridge_hint("Chrome found");
        assert_eq!(b.status, status);
    }

    fn handle_handshake(b: &mut SharedBus, kind: BridgeKind) {
        b.bridge_owner = Some(kind);
        b.bridge_connected = true;
        b.life.reset_requests();
        b.reconcile();
    }

    #[test]
    fn the_extension_may_claim_only_when_attach_is_not_trying() {
        let mut b = bus_for("claim");
        b.bridge_owner = None;
        b.cdp_wanted = false;
        assert!(b.native_may_claim());
        b.cdp_wanted = true;
        assert!(!b.native_may_claim(), "attach is the primary path");
        b.cdp_wanted = false;
        b.bridge_owner = Some(BridgeKind::Cdp);
        assert!(!b.native_may_claim(), "never two bridges on one queue");
        b.bridge_owner = Some(BridgeKind::Native);
        assert!(!b.native_may_claim());
        assert_eq!(BridgeKind::Cdp.label(), "attached to your Chrome");
        assert_eq!(BridgeKind::Native.label(), "extension");
    }

    /// While the attach bridge owns Chrome, an authenticated extension connection is parked:
    /// nothing it sends reaches the bus and nothing is drained to it, until attach lets go.
    #[test]
    fn ipc_hub_parks_the_extension_while_attach_owns_chrome() {
        use std::net::{TcpListener, TcpStream};

        let mut b = bus_for("park");
        b.bridge_connected = false;
        b.bridge_owner = Some(BridgeKind::Cdp);
        b.outbound_frames
            .push_back(serde_json::json!({ "type": "AUTH_PROBE" }));
        let bus = Arc::new(Mutex::new(b));
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let token = hub_auth::generate_token().unwrap();
        start_cockpit_ipc_hub(bus.clone(), port, Arc::new(token.clone()));
        let mut s = (0..50)
            .find_map(|_| {
                TcpStream::connect(("127.0.0.1", port)).ok().or_else(|| {
                    thread::sleep(Duration::from_millis(20));
                    None
                })
            })
            .expect("hub did not start");
        s.write_all(
            format!(
                "{}\n{{\"type\":\"BRIDGE_HANDSHAKE\",\"roles\":[]}}\n",
                hub_auth::auth_line(&token)
            )
            .as_bytes(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(800));
        {
            let b = bus.lock().unwrap();
            assert_eq!(b.bridge_owner, Some(BridgeKind::Cdp));
            assert!(
                b.status.is_empty(),
                "parked handshake reached the bus: {}",
                b.status
            );
            assert_eq!(
                b.outbound_frames.len(),
                1,
                "frames were drained to a parked extension"
            );
        }
        bus.lock().unwrap().bridge_owner = None;
        let mut claimed = false;
        for _ in 0..100 {
            {
                let b = bus.lock().unwrap();
                if b.bridge_owner == Some(BridgeKind::Native)
                    && b.logs
                        .iter()
                        .any(|l| l.text.contains("handshake established (extension)"))
                {
                    claimed = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(claimed, "the parked extension never took over");
        assert!(bus.lock().unwrap().bridge_connected);
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        BufReader::new(&mut s).read_line(&mut line).unwrap();
        assert!(
            line.contains("AUTH_PROBE") || line.contains("SELECTOR_REGISTRY"),
            "{line}"
        );
        // The extension disconnects: ownership is released for the attach bridge.
        drop(s);
        let mut released = false;
        for _ in 0..150 {
            if bus.lock().unwrap().bridge_owner.is_none() {
                released = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(released, "a closed extension connection kept the queues");
    }

    /// The loopback hub must ignore anything that does not open with the session token:
    /// a browser's no-CORS POST (whose body is a valid JSON line) and a wrong token alike.
    #[test]
    fn ipc_hub_only_accepts_the_session_token() {
        use std::net::{Shutdown, TcpListener, TcpStream};

        let mut b = bus_for("hub");
        b.bridge_connected = false;
        let bus = Arc::new(Mutex::new(b));
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let token = hub_auth::generate_token().unwrap();
        start_cockpit_ipc_hub(bus.clone(), port, Arc::new(token.clone()));

        let connect = || {
            for _ in 0..50 {
                if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
                    return s;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("hub did not start on port {port}");
        };
        let handshake = "{\"type\":\"BRIDGE_HANDSHAKE\",\"roles\":[]}\n";
        let rejected = |payload: String| {
            let mut s = connect();
            s.write_all(payload.as_bytes()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut buf = [0u8; 16];
            // The hub closes a rejected connection without sending anything.
            assert_eq!(s.read(&mut buf).unwrap_or(0), 0);
            let _ = s.shutdown(Shutdown::Both);
            let b = bus.lock().unwrap();
            assert!(!b.bridge_connected, "unauthenticated input reached the bus");
            assert!(b.status.is_empty(), "status changed to {:?}", b.status);
        };

        rejected(format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\n\r\n{handshake}"
        ));
        rejected(format!(
            "{}\n{handshake}",
            hub_auth::auth_line(&"0".repeat(64))
        ));
        rejected(handshake.to_string());

        let mut s = connect();
        s.write_all(format!("{}\n{handshake}", hub_auth::auth_line(&token)).as_bytes())
            .unwrap();
        let mut ok = false;
        for _ in 0..100 {
            if !bus.lock().unwrap().status.is_empty() {
                ok = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ok, "authenticated handshake never reached the bus");
        assert!(bus.lock().unwrap().bridge_connected);
    }
}
