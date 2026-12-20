use dagi_core::{hub_auth, swarm_ext};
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
    collections::{BTreeMap, HashMap, VecDeque},
    fmt, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use swarm_ext::{
    lessons::{self as df_lessons, LessonBook},
    notebooks::NotebookManifest,
    packs, recon,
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

struct SharedBus {
    workspace: PathBuf,
    worker_tab_count: usize,
    bridge_connected: bool,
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
    recon_requested: bool,
    dag_intent: String,
    dag_graph: StableDiGraph<DagNode, &'static str>,
    node_lookup: HashMap<String, NodeIndex>,
    topo_order: Vec<NodeIndex>,
    dot_snapshot: String,
    logs: Vec<TelemetryLine>,
    status: String,
    last_checkpoint: Option<String>,
}

impl SharedBus {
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
        compact_prompt: &str,
        fresh_thread: bool,
        files: Vec<(String, String)>,
    ) {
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
        let mut idle_workers: Vec<String> = self
            .workers
            .values()
            .filter(|w| w.role != "architect" && w.busy_node.is_none())
            .map(|w| w.worker_id.clone())
            .collect();

        if idle_workers.is_empty() {
            return;
        }

        let mut scheduled_events = Vec::new();
        let mut staged_packs: Vec<(String, String, String, String)> = Vec::new();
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
                staged_packs.push((msg_id.clone(), compact, pack_name, pack));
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
        for (msg_id, compact, pack_name, pack) in staged_packs {
            self.stage_attachments(&msg_id, &compact, true, vec![(pack_name, pack)]);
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
        "You are the ARCHITECT PLANNER NODE in a Zero-CDP Google AI Mode + Canvas Multi-Chat DAG Swarm ({} parallel Canvas workers online).\nWORKSPACE: {} | EXISTING_FILES: {:?}\n\nDecompose the user intent below into an acyclic Directed Acyclic Graph (DAG) of file-level tasks.\nEmit ONLY a single fenced {}json block conforming strictly to this JSON Schema:\n{}json\n{}\n{}\n\nRULES:\n- Graph MUST be strictly acyclic (validated by petgraph::algo::is_cyclic_directed).\n- Maximize parallelism by keeping independent modules with depends_on: [].\n- Downstream nodes automatically receive verified public symbol signatures extracted via tree-sitter from their depends_on files.\n\nUSER INTENT: {}",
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
            b.status = "Chrome Native Extension Connected — Ready to Prime Tabs".into();
            b.push_handshake_frames();
            b.log(
                "OK",
                "Chrome Native Messaging Extension handshake established",
            );
        }
        "TAB_PRIMED" => {
            let mut b = bus.lock().unwrap();
            b.bridge_connected = true;
            if let Some(w) = b.workers.get_mut(&msg.role) {
                w.primed = true;
                w.canvas_armed = msg.canvas_armed;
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
                            if selected {
                                "selected"
                            } else {
                                "NOT found (create it once in AI Mode; see .factory/notebooks/)"
                            }
                        ),
                    );
                }
            }
            if !b.recon_requested && recon::load_capabilities(&b.workspace).is_none() {
                b.recon_requested = true;
                b.outbound_frames
                    .push_back(serde_json::json!({ "type": "RECON_REQUEST", "role": msg.role }));
                b.log(
                    "INFO",
                    format!(
                        "No AI Mode capabilities recorded yet; requested DOM recon from [{}]",
                        msg.role
                    ),
                );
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
            if primed_count == total_slots {
                b.pending_toast = Some(format!(
                    "All {} Google AI Mode + Canvas tabs are primed and ready!",
                    total_slots
                ));
            }
            b.schedule_ready_dag_nodes();
        }
        "TAB_CLOSED" => {
            let mut b = bus.lock().unwrap();
            if let Some(w) = b.workers.get_mut(&msg.role) {
                w.primed = false;
                w.canvas_armed = false;
                w.busy_node = None;
            }
            b.log(
                "WARN",
                format!(
                    "Tab [{}] was closed in Chrome; re-priming replacement tab...",
                    msg.role
                ),
            );
            b.enqueue_prime_swarm();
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
            if let Some(w) = b.workers.get_mut(&msg.role) {
                w.busy_node = None;
                w.primed = false;
            }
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
                    "Tab [{}] could not submit {} ({}); re-priming",
                    msg.role, msg.msg_id, msg.content
                ),
            );
            b.enqueue_prime_swarm();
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
                let _ = reader.get_ref().set_read_timeout(None);
                let mut write_stream = stream;
                {
                    let mut b = bus_conn.lock().unwrap();
                    b.bridge_connected = true;
                }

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
                        b.outbound_queue.pop_front()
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
            });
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
                "Declare high-level system intent (Zero-CDP Google AI Mode + Auto-Primed Canvas Swarm)...",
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
        let any_primed = b.workers.values().any(|w| w.primed);
        if !any_primed {
            b.enqueue_prime_swarm();
        }
        let worker_count = b
            .workers
            .values()
            .filter(|w| w.role != "architect")
            .count()
            .max(1);
        let prompt = compile_architect_prompt(&b.workspace, worker_count, &raw);
        b.dag_intent = raw.clone();
        b.dag_graph.clear();
        b.node_lookup.clear();
        b.topo_order.clear();
        let arch_msg_id = clock::now_millis().to_string();
        let repo_map = build_repo_map_pack(&b.workspace);
        let arch_compact = packs::compact_architect_prompt(worker_count, &raw, "REPO_MAP.md");
        b.stage_attachments(
            &arch_msg_id,
            &arch_compact,
            true,
            vec![("REPO_MAP.md".into(), repo_map)],
        );
        b.outbound_queue.push_back(OutboundBridgeMsg {
            msg_type: "DISPATCH_PROMPT".into(),
            msg_id: arch_msg_id,
            role: "architect".into(),
            node_id: String::new(),
            prompt,
            use_canvas: false,
            worker_count: 0,
        });
        b.status = format!("AI Mode Architect decomposing DAG for: {}", raw);
        b.log(
            "INFO",
            format!("Queued intent for Google AI Mode Architect: \"{}\"", raw),
        );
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
                                    .label("Prime AI Mode + Canvas Tabs")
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
                                    .label("Mark Notebooks Synced")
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
                        let status_tag = if w.primed {
                            if w.role == "architect" {
                                "PRIMED | ARCHITECT READY"
                            } else if w.canvas_armed {
                                "PRIMED | CANVAS AUTO-ARMED"
                            } else {
                                "PRIMED | CANVAS ON-DEMAND"
                            }
                        } else {
                            "UNPRIMED — CLICK 'PRIME AI MODE + CANVAS TABS'"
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
                                        None => "Zero-CDP Duplex Native Proxy - Idle".into(),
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

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let is_native_host = raw_args.iter().any(|a| a == "--native-host")
        || raw_args
            .iter()
            .any(|a| a.starts_with("chrome-extension://"));

    let positional: Vec<String> = raw_args
        .into_iter()
        .filter(|a| !a.starts_with("--") && !a.starts_with("chrome-extension://"))
        .collect();

    let ws = positional
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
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
            },
        );
    }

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
    if let (Some(st), Some(caps)) = (attachments.as_mut(), recon::load_capabilities(&ws)) {
        st.accept = caps.file_input_accept;
    }
    let lessons = LessonBook::load(&ws);

    let mut initial_bus = SharedBus {
        workspace: ws,
        worker_tab_count: worker_tabs,
        bridge_connected: false,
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
        recon_requested: false,
        dag_intent: String::new(),
        dag_graph: StableDiGraph::new(),
        node_lookup: HashMap::new(),
        topo_order: Vec::new(),
        dot_snapshot: String::new(),
        logs: vec![TelemetryLine {
            ts: clock::now_fmt("%H:%M:%S"),
            level: "OK".into(),
            text: "Zero-CDP Google AI Mode + Canvas Orchestrator v14.0 starting...".into(),
        }],
        status: "Click 'Prime AI Mode + Canvas Tabs' (Ctrl+P) to spawn & auto-arm Chrome tabs"
            .into(),
        last_checkpoint: None,
    };

    initial_bus.restore_from_sqlite_journal();
    let drift = initial_bus.notebooks.drift_summary();
    if drift.is_empty() {
        initial_bus.log("OK", "AI Mode notebooks in sync with .factory/notebooks/");
    } else {
        initial_bus.log(
            "WARN",
            format!(
                "Notebook drift in {} role(s): {:?}. Paste INSTRUCTIONS.md + sources/ into each AI Mode notebook, then click 'Mark Notebooks Synced'.",
                drift.len(),
                drift.keys().collect::<Vec<_>>()
            ),
        );
    }
    let bus = Arc::new(Mutex::new(initial_bus));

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
mod v14_wiring_tests {
    use super::*;

    fn bus_for(tag: &str) -> SharedBus {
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
            shadow_git: false,
            pending_toast: None,
            current_run_id: String::new(),
            recovered_node_count: 0,
            workers,
            outbound_queue: VecDeque::new(),
            outbound_frames: VecDeque::new(),
            recon_requested: false,
            dag_intent: String::new(),
            dag_graph: StableDiGraph::new(),
            node_lookup: HashMap::new(),
            topo_order: Vec::new(),
            dot_snapshot: String::new(),
            logs: Vec::new(),
            status: String::new(),
            last_checkpoint: None,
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
