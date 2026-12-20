//! E6 work intake: what the swarm builds next comes from durable sources instead of a typed
//! intent.
//!
//! Three sources feed one ranked queue:
//!
//! 1. **Findings** (`.factory/FINDINGS.jsonl`), filed by a supervisor through the E8
//!    `file_finding` tool or by hand: one JSON object per line.
//! 2. **Issues** labelled `agent-ready`, as returned by the GitHub REST endpoint
//!    `GET /repos/{owner}/{repo}/issues` (the transport lives in `dagi-api`).
//! 3. **Roadmap** milestones in `.factory/ROADMAP.json` that are `planned` and whose
//!    `depends_on` milestones are all `done`.
//!
//! The ledger (`.factory/INTAKE.json`) remembers which item is being built, which are done and
//! which were escalated after [`MAX_ATTEMPTS`] failed runs (`AGENTS.md` section 6), so an item is
//! never picked twice and a failing item cannot loop forever (pre-mortem F7). Nothing here does
//! network I/O; it reads and writes only `.factory/`.

use crate::swarm_ext::notebooks::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Intake configuration and ledger, under `.factory/`.
pub const INTAKE_FILE: &str = "INTAKE.json";
/// Supervisor findings, one JSON object per line, under `.factory/`.
pub const FINDINGS_FILE: &str = "FINDINGS.jsonl";
/// Roadmap, under `.factory/`.
pub const ROADMAP_FILE: &str = "ROADMAP.json";
/// The label that makes an issue eligible.
pub const READY_LABEL: &str = "agent-ready";
/// Labels that keep an issue out of the queue even when it is `agent-ready`.
pub const BLOCKING_LABELS: [&str; 2] = ["needs-human", "spec-change"];
/// Failed runs after which an item is escalated and never picked again automatically.
pub const MAX_ATTEMPTS: u32 = 2;
/// Upper bound on the item body carried into the architect intent.
pub const MAX_BODY_CHARS: usize = 4_000;
/// Default GitHub REST base URL.
pub const GITHUB_API: &str = "https://api.github.com";

/// Where an item came from. The declaration order is the tie-break order in [`rank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Finding,
    Issue,
    Roadmap,
}

/// Severity of a supervisor finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

/// One finding as `file_finding` writes it. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub repro: String,
    pub severity: Severity,
}

/// One unit of work, normalised from any source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    /// Stable ledger key: `finding:<title>`, `issue:<number>` or `roadmap:<id>`.
    pub key: String,
    pub source: Source,
    pub title: String,
    pub body: String,
    /// Lower runs first. See [`priority`].
    pub priority: u8,
}

/// Queue priority: urgent findings, then issues, then roadmap milestones, then minor findings.
/// A supervisor's critical or high finding is a defect in something already built, so it beats
/// new work; medium and low findings wait until the planned work is drained.
pub fn priority(source: Source, severity: Option<Severity>) -> u8 {
    match (source, severity) {
        (Source::Finding, Some(Severity::Critical)) => 0,
        (Source::Finding, Some(Severity::High)) => 1,
        (Source::Issue, _) => 2,
        (Source::Roadmap, _) => 3,
        (Source::Finding, Some(Severity::Medium)) => 4,
        (Source::Finding, _) => 5,
    }
}

/// Lower-cased title with runs of non-alphanumerics collapsed to one space: the dedup key, so
/// "Login: crash!" and "login crash" are the same item (same rule as `file-issue.sh`, loosened
/// for punctuation).
pub fn normalize_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut gap = false;
    for c in title.chars() {
        if c.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.extend(c.to_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// Cuts `text` to at most `max` characters on a char boundary, marking the cut.
pub fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}\n[truncated]", &text[..i]),
        None => text.to_string(),
    }
}

/// Parses `FINDINGS.jsonl`. Blank and malformed lines are skipped and counted, never fatal: a
/// supervisor's typo must not stop intake.
pub fn parse_findings(text: &str) -> (Vec<Finding>, usize) {
    let mut ok = Vec::new();
    let mut bad = 0;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match serde_json::from_str::<Finding>(line) {
            Ok(f) if !normalize_title(&f.title).is_empty() => ok.push(f),
            _ => bad += 1,
        }
    }
    (ok, bad)
}

/// Work items from findings, one per distinct title (the most severe one wins).
pub fn finding_items(findings: &[Finding]) -> Vec<WorkItem> {
    let mut by_title: BTreeMap<String, &Finding> = BTreeMap::new();
    for f in findings {
        let key = normalize_title(&f.title);
        match by_title.get(&key) {
            Some(prev) if prev.severity <= f.severity => {}
            _ => {
                by_title.insert(key, f);
            }
        }
    }
    by_title
        .into_iter()
        .map(|(norm, f)| {
            let mut body = format!("Kind: {}\nSeverity: {:?}\n", f.kind, f.severity);
            if !f.repro.trim().is_empty() {
                body.push_str(&format!("Repro:\n{}\n", f.repro.trim()));
            }
            if !f.evidence.is_empty() {
                body.push_str(&format!("Evidence: {}\n", f.evidence.join(", ")));
            }
            WorkItem {
                key: format!("finding:{norm}"),
                source: Source::Finding,
                title: f.title.trim().to_string(),
                body,
                priority: priority(Source::Finding, Some(f.severity)),
            }
        })
        .collect()
}

fn label_names(issue: &Value) -> BTreeSet<String> {
    issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str().or_else(|| l.as_str()))
        .map(str::to_string)
        .collect()
}

/// Work items from a GitHub "list repository issues" page (or several pages concatenated).
/// Pull requests (entries with a `pull_request` key), closed issues, issues without
/// `agent-ready` and issues with a blocking label are dropped. Oldest issue first.
pub fn issue_items(issues: &[Value]) -> Vec<WorkItem> {
    let mut out: Vec<(u64, WorkItem)> = issues
        .iter()
        .filter(|i| i.get("pull_request").is_none())
        .filter(|i| i["state"].as_str().unwrap_or("open") == "open")
        .filter_map(|i| {
            let number = i["number"].as_u64()?;
            let title = i["title"].as_str()?.trim();
            let labels = label_names(i);
            if title.is_empty()
                || !labels.contains(READY_LABEL)
                || BLOCKING_LABELS.iter().any(|b| labels.contains(*b))
            {
                return None;
            }
            Some((
                number,
                WorkItem {
                    key: format!("issue:{number}"),
                    source: Source::Issue,
                    title: title.to_string(),
                    body: format!(
                        "GitHub issue #{number}\n{}",
                        i["body"].as_str().unwrap_or("").trim()
                    ),
                    priority: priority(Source::Issue, None),
                },
            ))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.dedup_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, w)| w).collect()
}

/// Work items from `ROADMAP.json`: `planned` milestones whose `depends_on` are all `done`, in
/// file order. A milestone that depends on an unknown id is not ready.
pub fn roadmap_items(roadmap: &Value) -> Vec<WorkItem> {
    let milestones = roadmap["milestones"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let done: BTreeSet<&str> = milestones
        .iter()
        .filter(|m| m["status"] == "done")
        .filter_map(|m| m["id"].as_str())
        .collect();
    milestones
        .iter()
        .filter(|m| m["status"] == "planned")
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let ready = m["depends_on"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|d| d.as_str().is_some_and(|d| done.contains(d)));
            if !ready {
                return None;
            }
            let summary = m["summary"].as_str().unwrap_or("").trim();
            let mut body = format!("Roadmap milestone {id}\n{summary}\n");
            let acceptance: Vec<&str> = m["acceptance"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !acceptance.is_empty() {
                body.push_str(&format!("Acceptance:\n- {}\n", acceptance.join("\n- ")));
            }
            let reuse: Vec<&str> = m["reuse"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !reuse.is_empty() {
                body.push_str(&format!("Reuse: {}\n", reuse.join("; ")));
            }
            Some(WorkItem {
                key: format!("roadmap:{id}"),
                source: Source::Roadmap,
                title: if summary.is_empty() {
                    id.to_string()
                } else {
                    format!("{id}: {summary}")
                },
                body,
                priority: priority(Source::Roadmap, None),
            })
        })
        .collect()
}

/// Merges all sources into one queue: drops items whose normalised title repeats (the higher
/// priority copy stays), then orders by priority, then source, keeping each source's own order.
pub fn rank(mut items: Vec<WorkItem>) -> Vec<WorkItem> {
    items.sort_by_key(|w| (w.priority, w.source));
    let mut seen = BTreeSet::new();
    items.retain(|w| seen.insert(normalize_title(&w.title)));
    items
}

/// The architect intent for an item: a one-line header naming the source, then the body.
pub fn intent_text(item: &WorkItem) -> String {
    format!(
        "[intake {}] {}\n\n{}",
        item.key,
        item.title,
        clip(&item.body, MAX_BODY_CHARS)
    )
}

/// State of one item in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    /// Being built now.
    Claimed,
    /// Failed fewer than [`MAX_ATTEMPTS`] times; eligible again.
    Open,
    /// The run completed with every node verified.
    Done,
    /// Failed [`MAX_ATTEMPTS`] times; needs a human.
    Escalated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub title: String,
    pub state: ItemState,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub last_error: String,
}

/// What happened when a claimed item's run failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailOutcome {
    /// Back in the queue; `attempts` so far.
    Retry(u32),
    /// Reached [`MAX_ATTEMPTS`]; never picked again automatically.
    Escalated,
    /// No item was claimed.
    NothingClaimed,
}

/// `.factory/INTAKE.json`: where issues come from, and what has been built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intake {
    /// `owner/name` of the repository whose `agent-ready` issues are read; empty for none.
    #[serde(default)]
    pub repo: String,
    /// Environment variable holding a GitHub token; empty reads public issues unauthenticated.
    #[serde(default)]
    pub token_env: String,
    /// GitHub REST base URL (GitHub Enterprise Server or a local test server).
    #[serde(default = "default_api_base")]
    pub api_base: String,
    #[serde(default = "yes")]
    pub roadmap: bool,
    #[serde(default = "yes")]
    pub findings: bool,
    #[serde(default)]
    pub items: BTreeMap<String, Entry>,
}

fn default_api_base() -> String {
    GITHUB_API.to_string()
}

fn yes() -> bool {
    true
}

impl Default for Intake {
    fn default() -> Self {
        Self {
            repo: String::new(),
            token_env: String::new(),
            api_base: default_api_base(),
            roadmap: true,
            findings: true,
            items: BTreeMap::new(),
        }
    }
}

fn is_env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_repo_slug(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(s.split_once('/'), Some((o, n)) if part(o) && part(n))
}

impl Intake {
    pub fn path(workspace: &Path) -> PathBuf {
        workspace.join(".factory").join(INTAKE_FILE)
    }

    /// Checks the configuration part. Keys never live in the file, only a variable name.
    pub fn validate(&self) -> Result<(), String> {
        if !self.repo.is_empty() && !is_repo_slug(&self.repo) {
            return Err(format!("repo `{}` is not owner/name", self.repo));
        }
        if !self.token_env.is_empty() && !is_env_name(&self.token_env) {
            return Err(format!(
                "token_env `{}` must be an environment variable name",
                self.token_env
            ));
        }
        crate::compute::check_base_url(&self.api_base)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let me: Self = serde_json::from_str(text).map_err(|e| format!("{INTAKE_FILE}: {e}"))?;
        me.validate().map_err(|e| format!("{INTAKE_FILE}: {e}"))?;
        Ok(me)
    }

    /// Loads the ledger; a missing file is the default (roadmap and findings on, no repo).
    pub fn load(workspace: &Path) -> Result<Self, String> {
        match fs::read_to_string(Self::path(workspace)) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{INTAKE_FILE}: {e}")),
        }
    }

    pub fn save(&self, workspace: &Path) -> Result<(), String> {
        let mut body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        body.push('\n');
        write_atomic(&Self::path(workspace), body.as_bytes())
    }

    /// The `agent-ready` issues URL for one page, or `None` without a repo.
    pub fn issues_url(&self, page: u32) -> Option<String> {
        if self.repo.is_empty() {
            return None;
        }
        Some(format!(
            "{}/repos/{}/issues?labels={READY_LABEL}&state=open&sort=created&direction=asc&per_page=100&page={page}",
            self.api_base.trim_end_matches('/'),
            self.repo
        ))
    }

    /// The key of the item being built, if any.
    pub fn claimed(&self) -> Option<&str> {
        self.items
            .iter()
            .find(|(_, e)| e.state == ItemState::Claimed)
            .map(|(k, _)| k.as_str())
    }

    fn eligible(&self, item: &WorkItem) -> bool {
        self.items
            .get(&item.key)
            .is_none_or(|e| e.state == ItemState::Open)
    }

    /// The first eligible item of a ranked queue. Nothing while another item is claimed: one
    /// intake run at a time.
    pub fn next<'a>(&self, ranked: &'a [WorkItem]) -> Option<&'a WorkItem> {
        if self.claimed().is_some() {
            return None;
        }
        ranked.iter().find(|w| self.eligible(w))
    }

    /// How many items of a ranked queue are still eligible.
    pub fn pending(&self, ranked: &[WorkItem]) -> usize {
        ranked.iter().filter(|w| self.eligible(w)).count()
    }

    /// Marks `item` as being built. Refused while another item is claimed or when the item is
    /// done or escalated.
    pub fn claim(&mut self, item: &WorkItem) -> Result<(), String> {
        if let Some(k) = self.claimed() {
            return Err(format!("{k} is still being built"));
        }
        if !self.eligible(item) {
            return Err(format!("{} is not eligible", item.key));
        }
        let entry = self.items.entry(item.key.clone()).or_insert(Entry {
            title: item.title.clone(),
            state: ItemState::Open,
            attempts: 0,
            last_error: String::new(),
        });
        entry.title = item.title.clone();
        entry.state = ItemState::Claimed;
        Ok(())
    }

    fn claimed_mut(&mut self) -> Option<&mut Entry> {
        self.items
            .values_mut()
            .find(|e| e.state == ItemState::Claimed)
    }

    /// The claimed item's run verified every node. Returns its key.
    pub fn complete(&mut self) -> Option<String> {
        let key = self.claimed()?.to_string();
        if let Some(e) = self.claimed_mut() {
            e.state = ItemState::Done;
            e.last_error.clear();
        }
        Some(key)
    }

    /// The claimed item's run failed. It goes back to the queue, or is escalated on the
    /// [`MAX_ATTEMPTS`]th failure.
    pub fn fail(&mut self, error: &str) -> FailOutcome {
        let Some(e) = self.claimed_mut() else {
            return FailOutcome::NothingClaimed;
        };
        e.attempts += 1;
        e.last_error = clip(error, 500);
        if e.attempts >= MAX_ATTEMPTS {
            e.state = ItemState::Escalated;
            FailOutcome::Escalated
        } else {
            e.state = ItemState::Open;
            FailOutcome::Retry(e.attempts)
        }
    }

    /// Lets the claimed item go without counting a failure (the run was abandoned, not failed).
    pub fn release(&mut self) -> Option<String> {
        let key = self.claimed()?.to_string();
        if let Some(e) = self.claimed_mut() {
            e.state = ItemState::Open;
        }
        Some(key)
    }
}

/// Reads `ROADMAP.json` from `.factory/`; a missing or unreadable file yields no items.
pub fn load_roadmap(workspace: &Path) -> Result<Vec<WorkItem>, String> {
    let path = workspace.join(".factory").join(ROADMAP_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map(|v| roadmap_items(&v))
            .map_err(|e| format!("{ROADMAP_FILE}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{ROADMAP_FILE}: {e}")),
    }
}

/// Reads `FINDINGS.jsonl` from `.factory/`. Returns the items and the number of skipped lines.
pub fn load_findings(workspace: &Path) -> Result<(Vec<WorkItem>, usize), String> {
    let path = workspace.join(".factory").join(FINDINGS_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let (findings, bad) = parse_findings(&text);
            Ok((finding_items(&findings), bad))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), 0)),
        Err(e) => Err(format!("{FINDINGS_FILE}: {e}")),
    }
}

/// Appends one finding as a JSON line (for the E8 `file_finding` tool and for tests).
pub fn append_finding(workspace: &Path, finding: &Finding) -> Result<(), String> {
    if normalize_title(&finding.title).is_empty() {
        return Err("a finding needs a title".into());
    }
    let dir = workspace.join(".factory");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let line = serde_json::to_string(finding).map_err(|e| e.to_string())?;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(FINDINGS_FILE))
        .map_err(|e| format!("{FINDINGS_FILE}: {e}"))?;
    writeln!(f, "{line}").map_err(|e| format!("{FINDINGS_FILE}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp_ws(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dagi-intake-{tag}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(dir.join(".factory")).unwrap();
        dir
    }

    fn finding(title: &str, severity: Severity) -> Finding {
        Finding {
            kind: "bug".into(),
            title: title.into(),
            evidence: vec![],
            repro: String::new(),
            severity,
        }
    }

    fn item(key: &str, title: &str, source: Source, priority: u8) -> WorkItem {
        WorkItem {
            key: key.into(),
            source,
            title: title.into(),
            body: String::new(),
            priority,
        }
    }

    fn issue(number: u64, title: &str, labels: &[&str]) -> Value {
        json!({
            "number": number,
            "title": title,
            "state": "open",
            "body": format!("body of {number}"),
            "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn priority_orders_urgent_findings_issues_roadmap_minor_findings() {
        let order = [
            priority(Source::Finding, Some(Severity::Critical)),
            priority(Source::Finding, Some(Severity::High)),
            priority(Source::Issue, None),
            priority(Source::Roadmap, None),
            priority(Source::Finding, Some(Severity::Medium)),
            priority(Source::Finding, Some(Severity::Low)),
        ];
        assert_eq!(order, [0, 1, 2, 3, 4, 5]);
        assert_eq!(priority(Source::Finding, None), 5);
    }

    #[test]
    fn normalize_title_collapses_case_and_punctuation() {
        assert_eq!(
            normalize_title("  Login: CRASH!! on   save "),
            "login crash on save"
        );
        assert_eq!(normalize_title("a-b"), "a b");
        assert_eq!(normalize_title("!!!"), "");
        assert_eq!(normalize_title("Ärger_1"), "ärger 1");
    }

    #[test]
    fn clip_cuts_on_char_boundary_and_marks_it() {
        assert_eq!(clip("  abc  ", 3), "abc");
        assert_eq!(clip("äöüß", 2), "äö\n[truncated]");
        assert_eq!(clip("abcd", 4), "abcd");
        assert_eq!(clip("abcde", 4), "abcd\n[truncated]");
    }

    #[test]
    fn findings_parse_skips_bad_lines_and_untitled() {
        let text = format!(
            "{}\n\nnot json\n{}\n{}\n",
            json!({"kind":"bug","title":"Crash","severity":"high","extra":1}),
            json!({"kind":"bug","title":"  ","severity":"low"}),
            json!({"kind":"ux","title":"Slow","severity":"urgent"}),
        );
        let (ok, bad) = parse_findings(&text);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].title, "Crash");
        assert_eq!(ok[0].severity, Severity::High);
        assert_eq!(bad, 3);
    }

    #[test]
    fn finding_items_keep_most_severe_per_title() {
        let mut low = finding("Login crash", Severity::Low);
        low.repro = "click save".into();
        let mut crit = finding("login: crash", Severity::Critical);
        crit.evidence = vec!["shot.png".into(), "log.txt".into()];
        let medium = finding("LOGIN CRASH", Severity::Medium);
        let items = finding_items(&[low, crit, medium]);
        assert_eq!(items.len(), 1);
        let w = &items[0];
        assert_eq!(w.key, "finding:login crash");
        assert_eq!(w.title, "login: crash");
        assert_eq!(w.priority, 0);
        assert_eq!(w.source, Source::Finding);
        assert!(w.body.contains("Severity: Critical"));
        assert!(w.body.contains("Evidence: shot.png, log.txt"));
        assert!(!w.body.contains("Repro"));
    }

    #[test]
    fn finding_items_equal_severity_keeps_first() {
        let mut a = finding("Same", Severity::High);
        a.repro = "first".into();
        let mut b = finding("same", Severity::High);
        b.repro = "second".into();
        let items = finding_items(&[a, b]);
        assert_eq!(items.len(), 1);
        assert!(items[0].body.contains("Repro:\nfirst"));
        assert!(!items[0].body.contains("Evidence"));
    }

    #[test]
    fn issue_items_filter_prs_labels_state_and_sort_oldest_first() {
        let mut pr = issue(1, "A PR", &["agent-ready"]);
        pr["pull_request"] = json!({"url": "x"});
        let mut closed = issue(2, "Closed", &["agent-ready"]);
        closed["state"] = json!("closed");
        let issues = vec![
            issue(9, "Newer", &["agent-ready", "bug"]),
            pr,
            closed,
            issue(3, "Not ready", &["bug"]),
            issue(4, "Blocked", &["agent-ready", "needs-human"]),
            issue(5, "Spec", &["agent-ready", "spec-change"]),
            issue(6, "  ", &["agent-ready"]),
            issue(7, "Older", &["agent-ready"]),
            issue(7, "Older dup", &["agent-ready"]),
            json!({"title": "no number", "labels": [{"name": "agent-ready"}]}),
        ];
        let items = issue_items(&issues);
        let keys: Vec<_> = items.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, ["issue:7", "issue:9"]);
        assert_eq!(items[0].title, "Older");
        assert_eq!(items[0].body, "GitHub issue #7\nbody of 7");
        assert_eq!(items[0].priority, 2);
        assert_eq!(items[0].source, Source::Issue);
    }

    #[test]
    fn issue_items_accept_string_labels_and_missing_state() {
        let i = json!({"number": 12, "title": "T", "labels": ["agent-ready"], "body": null});
        let items = issue_items(&[i]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].body, "GitHub issue #12\n");
    }

    #[test]
    fn roadmap_items_take_planned_with_done_dependencies() {
        let roadmap = json!({"milestones": [
            {"id": "A", "status": "done"},
            {"id": "B", "status": "planned", "summary": "Build B", "acceptance": ["b works"], "reuse": ["crate x", "crate y"]},
            {"id": "C", "status": "planned", "depends_on": ["A"]},
            {"id": "D", "status": "planned", "depends_on": ["B"]},
            {"id": "E", "status": "blocked"},
            {"id": "F", "status": "planned", "depends_on": ["nope"]},
            {"id": "G", "status": "planned", "depends_on": []},
            {"status": "planned"}
        ]});
        let items = roadmap_items(&roadmap);
        let keys: Vec<_> = items.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, ["roadmap:B", "roadmap:C", "roadmap:G"]);
        assert_eq!(items[0].title, "B: Build B");
        assert_eq!(
            items[0].body,
            "Roadmap milestone B\nBuild B\nAcceptance:\n- b works\nReuse: crate x; crate y\n"
        );
        assert_eq!(items[1].title, "C");
        assert_eq!(items[1].body, "Roadmap milestone C\n\n");
        assert_eq!(items[0].priority, 3);
        assert_eq!(items[0].source, Source::Roadmap);
        assert!(roadmap_items(&json!({})).is_empty());
    }

    #[test]
    fn rank_orders_by_priority_then_source_and_dedups_titles() {
        let items = vec![
            item("roadmap:R", "Shared title", Source::Roadmap, 3),
            item("finding:low", "Low thing", Source::Finding, 5),
            item("issue:2", "shared  TITLE", Source::Issue, 2),
            item("roadmap:S", "Second", Source::Roadmap, 3),
            item("finding:crit", "Crit", Source::Finding, 0),
            item("issue:1", "Tie", Source::Issue, 3),
        ];
        let keys: Vec<_> = rank(items).into_iter().map(|w| w.key).collect();
        assert_eq!(
            keys,
            [
                "finding:crit",
                "issue:2",
                "issue:1",
                "roadmap:S",
                "finding:low"
            ]
        );
    }

    #[test]
    fn intent_text_names_source_and_clips_body() {
        let mut w = item("issue:3", "Fix it", Source::Issue, 2);
        w.body = "x".repeat(MAX_BODY_CHARS + 10);
        let text = intent_text(&w);
        assert!(text.starts_with("[intake issue:3] Fix it\n\nxxx"));
        assert!(text.ends_with("\n[truncated]"));
        assert_eq!(text.matches('x').count(), MAX_BODY_CHARS + 1);
    }

    #[test]
    fn config_validation() {
        assert!(Intake::default().validate().is_ok());
        let ok = Intake::parse(r#"{"repo":"o-1/n.r_2","token_env":"GH_TOKEN"}"#).unwrap();
        assert_eq!(ok.api_base, GITHUB_API);
        assert!(ok.roadmap && ok.findings);
        for bad in [
            r#"{"repo":"noslash"}"#,
            r#"{"repo":"a/b/c"}"#,
            r#"{"repo":"../x"}"#,
            r#"{"repo":"/x"}"#,
            r#"{"repo":"a b/c"}"#,
            r#"{"token_env":"ghp_abc def"}"#,
            r#"{"token_env":"1TOKEN"}"#,
            r#"{"token_env":"A-B"}"#,
            r#"{"api_base":"http://example.com"}"#,
            "not json",
        ] {
            assert!(Intake::parse(bad).is_err(), "{bad}");
        }
        assert!(Intake::parse(r#"{"api_base":"http://127.0.0.1:9"}"#).is_ok());
    }

    #[test]
    fn issues_url_needs_repo() {
        let mut i = Intake::default();
        assert_eq!(i.issues_url(1), None);
        i.repo = "o/r".into();
        i.api_base = "http://127.0.0.1:5/".into();
        assert_eq!(
            i.issues_url(2).unwrap(),
            "http://127.0.0.1:5/repos/o/r/issues?labels=agent-ready&state=open&sort=created&direction=asc&per_page=100&page=2"
        );
    }

    #[test]
    fn ledger_claim_complete_never_repicks() {
        let ranked = vec![
            item("a", "A", Source::Issue, 2),
            item("b", "B", Source::Roadmap, 3),
        ];
        let mut l = Intake::default();
        assert_eq!(l.pending(&ranked), 2);
        assert_eq!(l.next(&ranked).unwrap().key, "a");
        l.claim(&ranked[0]).unwrap();
        assert_eq!(l.claimed(), Some("a"));
        assert_eq!(l.next(&ranked), None, "one intake run at a time");
        assert!(l.claim(&ranked[1]).is_err());
        assert_eq!(l.pending(&ranked), 1);
        assert_eq!(l.complete(), Some("a".into()));
        assert_eq!(l.claimed(), None);
        assert_eq!(l.items["a"].state, ItemState::Done);
        assert!(l.claim(&ranked[0]).is_err(), "done is never claimed again");
        assert_eq!(l.next(&ranked).unwrap().key, "b");
        assert_eq!(l.complete(), None);
    }

    #[test]
    fn ledger_escalates_after_max_attempts() {
        let ranked = [item("a", "A", Source::Issue, 2)];
        let mut l = Intake::default();
        assert_eq!(l.fail("x"), FailOutcome::NothingClaimed);
        l.claim(&ranked[0]).unwrap();
        assert_eq!(l.fail("first"), FailOutcome::Retry(1));
        assert_eq!(l.items["a"].state, ItemState::Open);
        assert_eq!(l.items["a"].last_error, "first");
        assert_eq!(l.next(&ranked).unwrap().key, "a");
        l.claim(&ranked[0]).unwrap();
        assert_eq!(l.fail(&"e".repeat(600)), FailOutcome::Escalated);
        assert_eq!(l.items["a"].state, ItemState::Escalated);
        assert_eq!(l.items["a"].attempts, MAX_ATTEMPTS);
        assert!(l.items["a"].last_error.ends_with("[truncated]"));
        assert_eq!(l.next(&ranked), None);
        assert_eq!(l.pending(&ranked), 0);
    }

    #[test]
    fn ledger_complete_clears_error_and_release_keeps_attempts() {
        let ranked = [item("a", "A", Source::Issue, 2)];
        let mut l = Intake::default();
        assert_eq!(l.release(), None);
        l.claim(&ranked[0]).unwrap();
        l.fail("boom");
        l.claim(&ranked[0]).unwrap();
        assert_eq!(l.release(), Some("a".into()));
        assert_eq!(l.items["a"].state, ItemState::Open);
        assert_eq!(l.items["a"].attempts, 1);
        l.claim(&ranked[0]).unwrap();
        l.complete();
        assert_eq!(l.items["a"].last_error, "");
    }

    #[test]
    fn ledger_round_trips_on_disk() {
        let ws = tmp_ws("ledger");
        assert_eq!(Intake::load(&ws).unwrap(), Intake::default());
        let mut l = Intake {
            repo: "o/r".into(),
            ..Intake::default()
        };
        l.claim(&item("issue:1", "One", Source::Issue, 2)).unwrap();
        l.save(&ws).unwrap();
        let back = Intake::load(&ws).unwrap();
        assert_eq!(back, l);
        assert_eq!(back.claimed(), Some("issue:1"));
        fs::write(Intake::path(&ws), r#"{"repo":"bad"}"#).unwrap();
        assert!(Intake::load(&ws).is_err());
        fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn workspace_sources_load_and_append() {
        let ws = tmp_ws("sources");
        assert!(load_roadmap(&ws).unwrap().is_empty());
        assert_eq!(load_findings(&ws).unwrap().1, 0);
        fs::write(
            ws.join(".factory").join(ROADMAP_FILE),
            json!({"milestones":[{"id":"X","status":"planned"}]}).to_string(),
        )
        .unwrap();
        assert_eq!(load_roadmap(&ws).unwrap()[0].key, "roadmap:X");
        append_finding(&ws, &finding("Broken", Severity::High)).unwrap();
        append_finding(&ws, &finding("Other", Severity::Low)).unwrap();
        assert!(append_finding(&ws, &finding(" ? ", Severity::Low)).is_err());
        let (items, bad) = load_findings(&ws).unwrap();
        assert_eq!(bad, 0);
        assert_eq!(items.len(), 2);
        fs::write(ws.join(".factory").join(ROADMAP_FILE), "{").unwrap();
        assert!(load_roadmap(&ws).is_err());
        fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn unreadable_files_are_errors_not_empty_sources() {
        let ws = tmp_ws("unreadable");
        for name in [INTAKE_FILE, ROADMAP_FILE, FINDINGS_FILE] {
            fs::create_dir_all(ws.join(".factory").join(name)).unwrap();
        }
        assert!(Intake::load(&ws).is_err());
        assert!(load_roadmap(&ws).is_err());
        assert!(load_findings(&ws).is_err());
        fs::remove_dir_all(ws).ok();
    }
}
