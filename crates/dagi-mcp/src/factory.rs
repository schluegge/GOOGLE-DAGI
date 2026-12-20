//! Deterministic tool logic behind the MCP server: reads the cockpit's journal and `.factory/`
//! files, and writes only findings, sealed tests and instruction proposals. Every function here
//! is synchronous and takes plain values, so it is tested without a transport.

use dagi_core::swarm_ext::{
    lessons::{error_class, LessonBook},
    roles::NotebookRole,
    sha256_hex,
    store::{mime_for, safe_stem, AttachmentStore},
    MAX_ATTACHMENT_BYTES,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soft_canonicalize::anchored_canonicalize;
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
};

/// Findings land here, one JSON object per line; E6 intake reads and deduplicates them.
pub const FINDINGS_FILE: &str = "FINDINGS.jsonl";
/// Candidate instruction versions for the M18 A/B loop.
pub const PROPOSALS_FILE: &str = "INSTRUCTION_PROPOSALS.jsonl";
/// Sealed tests: never placed in a pack or a notebook, so tabs cannot overfit to them.
pub const SEALED_DIR: &str = "sealed";

pub const MAX_LIST: usize = 500;
pub const DEFAULT_LIST: usize = 50;
pub const DEFAULT_CONTENT_BYTES: usize = 64 * 1024;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_KIND_CHARS: usize = 64;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_SEALED_BYTES: usize = 256 * 1024;
pub const MAX_EVIDENCE: usize = 10;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

/// One piece of evidence: a file the supervisor produced (screenshot, trace, log) or inline text.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Evidence {
    /// Absolute path of a file inside the workspace or an allowed evidence directory.
    #[serde(default)]
    pub path: Option<String>,
    /// File name for inline text, e.g. `console.log` or `snapshot.md`.
    #[serde(default)]
    pub name: Option<String>,
    /// Inline text content (logs, accessibility snapshot, stack trace).
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct FindingInput {
    /// Short category, e.g. `ui`, `crash`, `perf`, `visual`, `security`.
    pub kind: String,
    /// One-line summary. Findings are deduplicated by normalised title.
    pub title: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// Steps that reproduce the problem.
    #[serde(default)]
    pub repro: String,
    pub severity: Severity,
}

/// The workspace a server instance serves, plus the extra directories evidence may come from.
pub struct Factory {
    workspace: PathBuf,
    evidence_roots: Vec<PathBuf>,
}

fn clamp(n: Option<usize>, default: usize, max: usize) -> usize {
    n.unwrap_or(default).clamp(1, max)
}

fn truncate_utf8(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// Lower-case, whitespace-collapsed title: the key E6 intake deduplicates on.
pub fn normalise_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

fn append_jsonl(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    writeln!(f, "{value}").map_err(|e| format!("append {}: {e}", path.display()))
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(f) = fs::File::open(path) else {
        return Vec::new();
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect()
}

/// Accepts only plain relative paths made of normal components (no root, drive, `.` or `..`).
fn plain_relative(rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("path is empty".into());
    }
    if trimmed.contains('\\') || trimmed.contains(':') {
        return Err(format!(
            "path `{rel}` must use `/` and no drive or stream prefix"
        ));
    }
    let p = PathBuf::from(trimmed);
    if p.components().all(|c| matches!(c, Component::Normal(_))) {
        Ok(p)
    } else {
        Err(format!("path `{rel}` must be relative without `.` or `..`"))
    }
}

impl Factory {
    pub fn new(workspace: &Path, evidence_roots: &[PathBuf]) -> Result<Self, String> {
        let workspace = fs::canonicalize(workspace)
            .map_err(|e| format!("workspace {}: {e}", workspace.display()))?;
        let mut roots = vec![workspace.clone()];
        for r in evidence_roots {
            match fs::canonicalize(r) {
                Ok(c) => roots.push(c),
                Err(e) => return Err(format!("evidence dir {}: {e}", r.display())),
            }
        }
        Ok(Self {
            workspace,
            evidence_roots: roots,
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    fn factory_dir(&self) -> PathBuf {
        self.workspace.join(".factory")
    }

    /// Opens the cockpit's journal read-only. `None` when the cockpit has never run here.
    fn journal(&self) -> Result<Option<Connection>, String> {
        let db = self.factory_dir().join("DAG_JOURNAL.sqlite");
        if !db.exists() {
            return Ok(None);
        }
        Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map(Some)
        .map_err(|e| format!("open journal: {e}"))
    }

    fn resolve_run(conn: &Connection, run_id: Option<&str>) -> Result<Option<Value>, String> {
        let row = match run_id {
            Some(id) => conn
                .query_row(
                    "SELECT run_id, intent, created_at, status FROM dag_runs WHERE run_id = ?1",
                    params![id],
                    run_row,
                )
                .optional(),
            None => conn
                .query_row(
                    "SELECT run_id, intent, created_at, status FROM dag_runs ORDER BY created_at DESC LIMIT 1",
                    [],
                    run_row,
                )
                .optional(),
        };
        row.map_err(|e| format!("read dag_runs: {e}"))
    }

    fn nodes(conn: &Connection, run_id: &str) -> Result<Vec<Value>, String> {
        let mut stmt = conn
            .prepare(
                "SELECT node_id, depends_on_json, target_file, state, retry_count, kind, last_error
                 FROM dag_nodes WHERE run_id = ?1 ORDER BY node_order ASC",
            )
            .map_err(|e| format!("read dag_nodes: {e}"))?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                let deps: String = r.get(1)?;
                let last_error: String = r.get(6)?;
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "depends_on": serde_json::from_str::<Value>(&deps).unwrap_or_else(|_| json!([])),
                    "target_file": r.get::<_, String>(2)?,
                    "state": r.get::<_, String>(3)?,
                    "retry_count": r.get::<_, i64>(4)?,
                    "kind": r.get::<_, String>(5)?,
                    "has_error": !last_error.is_empty(),
                }))
            })
            .map_err(|e| format!("read dag_nodes: {e}"))?;
        Ok(rows.flatten().collect())
    }

    /// Latest (or named) run: intent, status, node counts by state and a summary per node.
    pub fn dag_status(&self, run_id: Option<&str>) -> Result<Value, String> {
        let Some(conn) = self.journal()? else {
            return Ok(
                json!({ "run": null, "nodes": [], "counts": {}, "all_completed": false, "note": "no journal yet: the cockpit has not run in this workspace" }),
            );
        };
        let Some(run) = Self::resolve_run(&conn, run_id)? else {
            if let Some(id) = run_id {
                return Err(format!("unknown run `{id}`"));
            }
            return Ok(json!({ "run": null, "nodes": [], "counts": {}, "all_completed": false }));
        };
        let id = run["run_id"].as_str().unwrap_or_default().to_string();
        let nodes = Self::nodes(&conn, &id)?;
        let mut counts = serde_json::Map::new();
        for n in &nodes {
            let state = n["state"].as_str().unwrap_or("Pending").to_string();
            let c = counts.get(&state).and_then(Value::as_u64).unwrap_or(0);
            counts.insert(state, json!(c + 1));
        }
        let done = !nodes.is_empty() && nodes.iter().all(|n| n["state"] == "Completed");
        Ok(json!({ "run": run, "nodes": nodes, "counts": counts, "all_completed": done }))
    }

    /// Full record of one node, with `last_good_content` cut at `max_content_bytes`.
    pub fn node_get(
        &self,
        node_id: &str,
        run_id: Option<&str>,
        max_content_bytes: Option<usize>,
    ) -> Result<Value, String> {
        let conn = self.journal()?.ok_or("no journal yet")?;
        let run = Self::resolve_run(&conn, run_id)?.ok_or("no run in the journal")?;
        let rid = run["run_id"].as_str().unwrap_or_default();
        let max = clamp(max_content_bytes, DEFAULT_CONTENT_BYTES, 1024 * 1024);
        conn.query_row(
            "SELECT node_id, depends_on_json, target_file, prompt, state, retry_count,
                    last_good_content, extracted_signatures_json, injected_context_count,
                    last_error, kind
             FROM dag_nodes WHERE run_id = ?1 AND node_id = ?2",
            params![rid, node_id],
            |r| {
                let deps: String = r.get(1)?;
                let sigs: String = r.get(7)?;
                let content: String = r.get(6)?;
                let (content, truncated) = truncate_utf8(&content, max);
                Ok(json!({
                    "run_id": rid,
                    "id": r.get::<_, String>(0)?,
                    "depends_on": serde_json::from_str::<Value>(&deps).unwrap_or_else(|_| json!([])),
                    "target_file": r.get::<_, String>(2)?,
                    "prompt": r.get::<_, String>(3)?,
                    "state": r.get::<_, String>(4)?,
                    "retry_count": r.get::<_, i64>(5)?,
                    "last_good_content": content,
                    "content_truncated": truncated,
                    "extracted_signatures": serde_json::from_str::<Value>(&sigs).unwrap_or_else(|_| json!([])),
                    "injected_context_count": r.get::<_, i64>(8)?,
                    "last_error": r.get::<_, String>(9)?,
                    "kind": r.get::<_, String>(10)?,
                }))
            },
        )
        .optional()
        .map_err(|e| format!("read dag_nodes: {e}"))?
        .ok_or_else(|| format!("unknown node `{node_id}` in run `{rid}`"))
    }

    /// Newest journal events, oldest first, optionally for one run and/or one node.
    pub fn journal_tail(
        &self,
        limit: Option<usize>,
        run_id: Option<&str>,
        node_id: Option<&str>,
    ) -> Result<Value, String> {
        let Some(conn) = self.journal()? else {
            return Ok(json!({ "events": [] }));
        };
        let limit = clamp(limit, DEFAULT_LIST, MAX_LIST) as i64;
        let mut stmt = conn
            .prepare(
                "SELECT seq, run_id, ts, node_id, event_type, detail FROM journal_events
                 WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR node_id = ?2)
                 ORDER BY seq DESC LIMIT ?3",
            )
            .map_err(|e| format!("read journal_events: {e}"))?;
        let mut events: Vec<Value> = stmt
            .query_map(params![run_id, node_id, limit], |r| {
                Ok(json!({
                    "seq": r.get::<_, i64>(0)?,
                    "run_id": r.get::<_, String>(1)?,
                    "ts": r.get::<_, String>(2)?,
                    "node_id": r.get::<_, String>(3)?,
                    "event_type": r.get::<_, String>(4)?,
                    "detail": r.get::<_, String>(5)?,
                }))
            })
            .map_err(|e| format!("read journal_events: {e}"))?
            .flatten()
            .collect();
        events.reverse();
        Ok(json!({ "events": events }))
    }

    /// Every lesson, or only the ones that match an error's class.
    pub fn lessons_get(&self, error: Option<&str>) -> Result<Value, String> {
        let book = LessonBook::load(&self.workspace);
        match error {
            Some(e) => Ok(json!({
                "error_class": error_class(e),
                "relevant": book.relevant(e),
            })),
            None => Ok(json!({
                "lessons": book.lessons.values().collect::<Vec<_>>(),
            })),
        }
    }

    /// Newest telemetry lines matching a level and/or substring, oldest first.
    pub fn telemetry_query(
        &self,
        level: Option<&str>,
        contains: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, String> {
        let limit = clamp(limit, DEFAULT_LIST, MAX_LIST);
        let path = self.factory_dir().join("TELEMETRY.jsonl");
        let Ok(f) = fs::File::open(&path) else {
            return Ok(json!({ "lines": [], "matched": 0 }));
        };
        let needle = contains.map(str::to_lowercase);
        let mut kept: VecDeque<Value> = VecDeque::with_capacity(limit);
        let mut matched = 0usize;
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(l) = level {
                if !v["level"]
                    .as_str()
                    .is_some_and(|x| x.eq_ignore_ascii_case(l))
                {
                    continue;
                }
            }
            if let Some(n) = &needle {
                if !v["event"]
                    .as_str()
                    .is_some_and(|x| x.to_lowercase().contains(n))
                {
                    continue;
                }
            }
            matched += 1;
            if kept.len() == limit {
                kept.pop_front();
            }
            kept.push_back(v);
        }
        Ok(json!({ "lines": kept, "matched": matched }))
    }

    /// Where the accepted output of the latest run lives: the workspace and the target file of
    /// every Completed node, resolved inside the workspace.
    pub fn artifact_path(&self) -> Result<Value, String> {
        let status = self.dag_status(None)?;
        let mut accepted = Vec::new();
        for n in status["nodes"].as_array().into_iter().flatten() {
            if n["state"] != "Completed" {
                continue;
            }
            let target = n["target_file"].as_str().unwrap_or_default();
            let Ok(rel) = plain_relative(target) else {
                continue;
            };
            let Ok(abs) = anchored_canonicalize(&self.workspace, &rel) else {
                continue;
            };
            accepted.push(json!({
                "node_id": n["id"],
                "target_file": target,
                "path": abs.display().to_string(),
                "exists": abs.is_file(),
            }));
        }
        Ok(json!({
            "workspace": self.workspace.display().to_string(),
            "run_id": status["run"]["run_id"],
            "all_completed": status["all_completed"],
            "accepted": accepted,
        }))
    }

    fn evidence_file(&self, raw: &str) -> Result<(String, Vec<u8>), String> {
        let canon = fs::canonicalize(raw).map_err(|e| format!("evidence `{raw}`: {e}"))?;
        if !self.evidence_roots.iter().any(|r| canon.starts_with(r)) {
            return Err(format!(
                "evidence `{raw}` is outside the workspace and the allowed evidence directories"
            ));
        }
        let meta = fs::metadata(&canon).map_err(|e| format!("evidence `{raw}`: {e}"))?;
        if !meta.is_file() {
            return Err(format!("evidence `{raw}` is not a regular file"));
        }
        if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "evidence `{raw}` is {} bytes (cap {MAX_ATTACHMENT_BYTES})",
                meta.len()
            ));
        }
        let name = canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("evidence.txt")
            .to_string();
        let bytes = fs::read(&canon).map_err(|e| format!("evidence `{raw}`: {e}"))?;
        Ok((name, bytes))
    }

    /// Stores each evidence item in the attachment store; returns workspace-relative paths.
    fn store_evidence(&self, evidence: &[Evidence]) -> Result<Vec<String>, String> {
        if evidence.len() > MAX_EVIDENCE {
            return Err(format!(
                "{} evidence items (cap {MAX_EVIDENCE})",
                evidence.len()
            ));
        }
        if evidence.is_empty() {
            return Ok(Vec::new());
        }
        let store = AttachmentStore::open(&self.workspace)?;
        let mut out = Vec::new();
        for item in evidence {
            let (name, bytes) = match (&item.path, &item.text) {
                (Some(p), None) => self.evidence_file(p)?,
                (None, Some(t)) => {
                    let name = evidence_name(item.name.as_deref().unwrap_or("evidence.txt"));
                    (name, t.replace("\r\n", "\n").into_bytes())
                }
                _ => return Err("each evidence item needs exactly one of `path` or `text`".into()),
            };
            let blob = store.put_bytes(&name, mime_for(&name), bytes)?;
            let ext = Path::new(&blob.reference.name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin");
            out.push(format!(
                ".factory/attachments/{}.{ext}",
                blob.reference.sha256
            ));
        }
        Ok(out)
    }

    /// Appends a finding for E6 intake. Repeated titles are appended too, so intake can count
    /// reopenings (pre-mortem F7); the reply says how often the title was filed before.
    pub fn file_finding(&self, input: &FindingInput) -> Result<Value, String> {
        let kind = input.kind.trim();
        let title = input.title.trim();
        if kind.is_empty() || kind.chars().count() > MAX_KIND_CHARS {
            return Err(format!("`kind` must be 1 to {MAX_KIND_CHARS} characters"));
        }
        if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            return Err(format!("`title` must be 1 to {MAX_TITLE_CHARS} characters"));
        }
        if input.repro.len() > MAX_TEXT_BYTES {
            return Err(format!("`repro` is over {MAX_TEXT_BYTES} bytes"));
        }
        let evidence = self.store_evidence(&input.evidence)?;
        let path = self.factory_dir().join(FINDINGS_FILE);
        let key = normalise_title(title);
        let previous = read_jsonl(&path)
            .iter()
            .filter(|v| v["title"].as_str().map(normalise_title).as_deref() == Some(&key))
            .count();
        let ts = now_rfc3339();
        let id = sha256_hex(format!("{key}\n{ts}\n{previous}").as_bytes())[..16].to_string();
        let line = json!({
            "id": id,
            "ts": ts,
            "source": "mcp",
            "kind": kind,
            "title": title,
            "evidence": evidence,
            "repro": input.repro,
            "severity": input.severity,
        });
        append_jsonl(&path, &line)?;
        Ok(json!({
            "id": id,
            "file": format!(".factory/{FINDINGS_FILE}"),
            "evidence": evidence,
            "previous_reports": previous,
        }))
    }

    /// Writes a sealed test under `.factory/sealed/`. The path is relative to that directory and
    /// resolved through `anchored_canonicalize`, so links cannot point the write elsewhere.
    pub fn add_sealed_test(&self, rel: &str, body: &str) -> Result<Value, String> {
        let rel_path = plain_relative(rel)?;
        if body.trim().is_empty() {
            return Err("`body` is empty".into());
        }
        if body.len() > MAX_SEALED_BYTES {
            return Err(format!("`body` is over {MAX_SEALED_BYTES} bytes"));
        }
        let root = self.factory_dir().join(SEALED_DIR);
        fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
        let root = fs::canonicalize(&root).map_err(|e| format!("sealed dir: {e}"))?;
        let target = anchored_canonicalize(&root, &rel_path)
            .map_err(|e| format!("sealed path `{rel}` rejected: {e}"))?;
        if !target.starts_with(&root) || target == root {
            return Err(format!("sealed path `{rel}` escapes .factory/sealed"));
        }
        if target.is_dir() {
            return Err(format!("sealed path `{rel}` is a directory"));
        }
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        let replaced = target.exists();
        let text = body.replace("\r\n", "\n");
        let tmp = target.with_extension("sealed.tmp");
        fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &target).map_err(|e| format!("rename {}: {e}", target.display()))?;
        let shown = target
            .strip_prefix(&self.workspace)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| target.display().to_string());
        Ok(json!({
            "path": shown,
            "sha256": sha256_hex(text.as_bytes()),
            "replaced": replaced,
        }))
    }

    /// Records a candidate instruction version for a notebook role. Identical proposals are
    /// stored once.
    pub fn propose_instruction(&self, role: &str, text: &str) -> Result<Value, String> {
        let role = role.trim().to_ascii_lowercase();
        let Some(role) = NotebookRole::ALL.iter().find(|r| r.slug() == role) else {
            let known: Vec<_> = NotebookRole::ALL.iter().map(|r| r.slug()).collect();
            return Err(format!(
                "unknown role `{role}`; one of {}",
                known.join(", ")
            ));
        };
        let text = text.replace("\r\n", "\n");
        if text.trim().is_empty() {
            return Err("`text` is empty".into());
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(format!("`text` is over {MAX_TEXT_BYTES} bytes"));
        }
        let id = sha256_hex(format!("{}\n{text}", role.slug()).as_bytes())[..16].to_string();
        let path = self.factory_dir().join(PROPOSALS_FILE);
        let duplicate = read_jsonl(&path).iter().any(|v| v["id"] == id);
        if !duplicate {
            append_jsonl(
                &path,
                &json!({
                    "id": id,
                    "ts": now_rfc3339(),
                    "source": "mcp",
                    "role": role.slug(),
                    "text": text,
                    "status": "candidate",
                }),
            )?;
        }
        Ok(json!({
            "id": id,
            "role": role.slug(),
            "file": format!(".factory/{PROPOSALS_FILE}"),
            "duplicate": duplicate,
        }))
    }
}

/// File-name-safe `stem.ext` for inline evidence; `.txt` when no usable extension is given.
fn evidence_name(raw: &str) -> String {
    let (stem, ext) = match raw.rsplit_once('.') {
        Some((s, e))
            if !s.is_empty() && !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            (s, e.to_ascii_lowercase())
        }
        _ => (raw, "txt".to_string()),
    };
    format!("{}.{ext}", safe_stem(stem))
}

fn run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "run_id": r.get::<_, String>(0)?,
        "intent": r.get::<_, String>(1)?,
        "created_at": r.get::<_, String>(2)?,
        "status": r.get::<_, String>(3)?,
    }))
}
