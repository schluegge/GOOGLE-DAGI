//! Sends spooled error reports to GitHub as issues, one issue per fingerprint, repeats as
//! comments. What is sent and when is decided by `dagi_core::error_report`; this module only
//! talks to the REST API (`/search/issues`, `/repos/{repo}/issues`, `.../comments`).
//!
//! No token, no network call: the newest report becomes a prefilled "new issue" link instead,
//! and the spool keeps every report until a token is available. A network failure stops the
//! flush with the ledger as it was before the failed report, so nothing is counted twice.

use crate::github::{client, error_message, API_VERSION};
use dagi_core::error_report::{
    self as er, fingerprint, issue_body, issue_title, marker_fingerprint, new_issue_link,
    read_spooled, repeat_comment, Action, Ledger, RawReport, Redactor, ReportConfig,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// What one flush did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Issues opened.
    pub opened: Vec<u64>,
    /// Issues commented on (repeats, or a report another machine filed first).
    pub commented: Vec<u64>,
    /// Occurrences counted but not sent yet (rate limit).
    pub held: u32,
    /// Reports left in the spool.
    pub kept: usize,
    /// Spool files that were not reports and were removed.
    pub discarded: usize,
    /// Prefilled "new issue" link for the newest report, when no token is available.
    pub link: Option<String>,
    /// Why the flush stopped early, if it did.
    pub error: Option<String>,
}

impl Outcome {
    /// One line for a log or a console.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let list = |v: &[u64]| {
            v.iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !self.opened.is_empty() {
            parts.push(format!("opened {}", list(&self.opened)));
        }
        if !self.commented.is_empty() {
            parts.push(format!("commented on {}", list(&self.commented)));
        }
        if self.held > 0 {
            parts.push(format!("{} repeat(s) held for a later comment", self.held));
        }
        if self.kept > 0 {
            parts.push(format!("{} report(s) waiting in the spool", self.kept));
        }
        if let Some(e) = &self.error {
            parts.push(format!("stopped: {e}"));
        }
        if parts.is_empty() {
            "nothing to report".into()
        } else {
            parts.join("; ")
        }
    }
}

/// The token for creating issues: the configured variable, else `GITHUB_TOKEN`, `GH_TOKEN`, then
/// `gh auth token` (the GitHub CLI sign-in the launcher already uses for releases).
pub fn resolve_token(cfg: &ReportConfig) -> Option<String> {
    let from_env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    if !cfg.token_env.is_empty() {
        return from_env(&cfg.token_env);
    }
    from_env("GITHUB_TOKEN")
        .or_else(|| from_env("GH_TOKEN"))
        .or_else(gh_cli_token)
}

fn gh_cli_token() -> Option<String> {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["auth", "token"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: the cockpit is a GUI app; no console should flash up.
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    let token = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !token.is_empty()).then_some(token)
}

/// The issue API of one repository.
struct Issues {
    http: reqwest::Client,
    rt: tokio::runtime::Runtime,
    base: String,
    repo: String,
    token: String,
}

impl Issues {
    fn call(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        self.rt.block_on(async {
            let mut req = self
                .http
                .request(method, url)
                .bearer_auth(&self.token)
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", API_VERSION);
            if let Some(b) = body {
                req = req
                    .header("content-type", "application/json")
                    .body(b.to_string());
            }
            let resp = req.send().await.map_err(|e| format!("GitHub: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(|e| format!("GitHub: {e}"))?;
            if !(200..300).contains(&status) {
                return Err(format!(
                    "GitHub answered {status}: {}",
                    error_message(&text)
                ));
            }
            serde_json::from_str(&text).map_err(|e| format!("GitHub: {e}"))
        })
    }

    fn repo_url(&self, tail: &str) -> String {
        format!("{}/repos/{}/{tail}", self.base, self.repo)
    }

    /// An issue filed with this fingerprint by any machine: an open one first, else the newest
    /// closed one (`(number, open)`).
    fn find(&self, fp: &str) -> Result<Option<(u64, bool)>, String> {
        let q = format!("repo:{} is:issue in:body \"fingerprint={fp}\"", self.repo);
        let url = format!(
            "{}/search/issues?q={}&sort=created&order=desc&per_page=30",
            self.base,
            er::url_encode(&q)
        );
        let found = self.call(reqwest::Method::GET, &url, None)?;
        let hits: Vec<(u64, bool)> = found["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i.get("pull_request").is_none())
            .filter(|i| marker_fingerprint(i["body"].as_str().unwrap_or("")) == Some(fp))
            .filter_map(|i| Some((i["number"].as_u64()?, i["state"] == "open")))
            .collect();
        Ok(hits.iter().find(|h| h.1).or(hits.first()).copied())
    }

    fn is_open(&self, n: u64) -> Result<bool, String> {
        let issue = self.call(
            reqwest::Method::GET,
            &self.repo_url(&format!("issues/{n}")),
            None,
        )?;
        Ok(issue["state"] == "open")
    }

    fn create(&self, title: &str, body: &str) -> Result<u64, String> {
        // GitHub drops labels from people without triage access; the triage workflow adds it then.
        let issue = self.call(
            reqwest::Method::POST,
            &self.repo_url("issues"),
            Some(json!({ "title": title, "body": body, "labels": [er::REPORT_LABEL] })),
        )?;
        issue["number"]
            .as_u64()
            .ok_or_else(|| "GitHub returned no issue number".to_string())
    }

    fn comment(&self, n: u64, body: &str) -> Result<(), String> {
        self.call(
            reqwest::Method::POST,
            &self.repo_url(&format!("issues/{n}/comments")),
            Some(json!({ "body": body })),
        )
        .map(|_| ())
    }
}

/// Sends one redacted report and updates the ledger; `Ok(false)` when it must stay spooled.
fn send_one(
    gh: &Issues,
    ledger: &mut Ledger,
    report: &RawReport,
    now: u64,
    out: &mut Outcome,
) -> Result<bool, String> {
    let fp = fingerprint(report);
    let mut action = ledger.record(&fp, now);
    if let Action::Comment(n) = action {
        if !gh.is_open(n)? {
            // Fixed and closed, yet it happened again: a regression gets a new issue.
            ledger.forget_issue(&fp);
            action = Action::Open;
        }
    }
    match action {
        Action::Hold if ledger.fingerprints[&fp].issue.is_none() => return Ok(false),
        Action::Hold => out.held += 1,
        Action::Comment(n) => {
            gh.comment(n, &repeat_comment(report, &fp, ledger.unsent(&fp)))?;
            ledger.sent(&fp, n, now);
            out.commented.push(n);
        }
        Action::Open => match gh.find(&fp)? {
            Some((n, true)) => {
                gh.comment(n, &repeat_comment(report, &fp, ledger.unsent(&fp)))?;
                ledger.sent(&fp, n, now);
                out.commented.push(n);
            }
            _ => {
                let n = gh.create(&issue_title(report), &issue_body(report, &fp))?;
                ledger.opened(&fp, n, now);
                out.opened.push(n);
            }
        },
    }
    Ok(true)
}

/// Sends every spooled report under `factory_dir` (a `.factory/` directory) to the configured
/// repository, or to `fallback_repo_url` (the build's own repository) when none is configured.
pub fn flush(
    factory_dir: &Path,
    fallback_repo_url: &str,
    redactor: &Redactor,
    now: u64,
) -> Outcome {
    let mut out = Outcome::default();
    let files = er::spooled(factory_dir);
    if files.is_empty() {
        return out;
    }
    out.kept = files.len();
    let cfg = match ReportConfig::load(factory_dir) {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(e);
            return out;
        }
    };
    if !cfg.enabled {
        return out;
    }
    let Some(repo) = cfg.repo_or(fallback_repo_url) else {
        out.error = Some("no GitHub repository to report to".into());
        return out;
    };
    let Some(token) = resolve_token(&cfg) else {
        // Newest first: the link files the most recent failure.
        if let Some(r) = files.iter().rev().find_map(|f| read_spooled(f).ok()) {
            let r = redactor.report(&r);
            out.link = Some(new_issue_link(&repo, &r, &fingerprint(&r)));
        }
        out.error = Some("no GitHub token (set GITHUB_TOKEN or run `gh auth login` once)".into());
        return out;
    };
    let (http, rt) = match client(&cfg.api_base) {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(e);
            return out;
        }
    };
    let gh = Issues {
        http,
        rt,
        base: cfg.api_base.trim_end_matches('/').to_string(),
        repo,
        token,
    };
    let mut ledger = Ledger::load(factory_dir);
    out.kept = 0;
    for (i, file) in files.iter().enumerate() {
        let raw = match read_spooled(file) {
            Ok(r) => r,
            Err(_) => {
                let _ = fs::remove_file(file);
                out.discarded += 1;
                continue;
            }
        };
        let report = redactor.report(&raw);
        let before = ledger.clone();
        match send_one(&gh, &mut ledger, &report, now, &mut out) {
            Ok(true) => {
                let _ = fs::remove_file(file);
            }
            Ok(false) => {
                ledger = before;
                out.kept += 1;
            }
            Err(e) => {
                ledger = before;
                out.kept += files.len() - i;
                out.error = Some(e);
                break;
            }
        }
    }
    if let Err(e) = ledger.save(factory_dir) {
        out.error.get_or_insert(e);
    }
    out
}

/// A redactor for this process: secret-looking environment variables, account and machine
/// names, and the cockpit hub token of the workspace that owns `factory_dir`.
pub fn process_redactor(factory_dir: &Path) -> Redactor {
    let hub = factory_dir
        .parent()
        .and_then(dagi_core::hub_auth::read_token);
    Redactor::from_vars(std::env::vars(), hub)
}

/// Unix seconds now.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::serve;
    use dagi_core::error_report::{marker, spool, REPEAT_COMMENT_SECS};
    use std::path::PathBuf;

    const TOKEN_VAR: &str = "DAGI_TEST_REPORT_TOKEN";

    fn workspace(name: &str, base: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dagi-flush-{name}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        fs::create_dir_all(&d).unwrap();
        std::env::set_var(TOKEN_VAR, "tok-report-1");
        fs::write(
            ReportConfig::path(&d),
            json!({"repo": "o/r", "token_env": TOKEN_VAR, "api_base": base}).to_string(),
        )
        .unwrap();
        d
    }

    fn raw(error: &str, at: u64) -> RawReport {
        RawReport {
            source: "launcher".into(),
            step: "build".into(),
            error: error.into(),
            log: "password=hunter22\n".into(),
            at,
            ..RawReport::default()
        }
    }

    fn fp_of(error: &str) -> String {
        fingerprint(&Redactor::default().report(&raw(error, 0)))
    }

    #[test]
    fn opens_a_redacted_issue_then_holds_a_repeat() {
        let (base, seen) = serve(vec![
            (200, vec![], json!({"items": []}).to_string()),
            (201, vec![], json!({"number": 12}).to_string()),
        ]);
        let ws = workspace("open", &base);
        spool(&ws, &raw("boom 1", 1)).unwrap();
        spool(&ws, &raw("boom 2", 2)).unwrap();
        let out = flush(&ws, "", &Redactor::default(), 100);
        assert_eq!(out.opened, vec![12]);
        assert_eq!(out.held, 1);
        assert_eq!(out.kept, 0);
        assert!(out.error.is_none(), "{out:?}");
        assert!(er::spooled(&ws).is_empty());
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with(
            "GET /search/issues?q=repo%3Ao%2Fr%20is%3Aissue%20in%3Abody%20%22fingerprint%3D"
        ));
        assert!(log[1].starts_with("POST /repos/o/r/issues "));
        assert!(log[1]
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-report-1"));
        assert!(log[1].contains(&format!("fingerprint={}", fp_of("boom 1"))));
        assert!(log[1].contains("\"labels\":[\"auto-report\"]"));
        assert!(!log[1].contains("hunter22"), "secret leaked: {}", log[1]);
        let ledger = Ledger::load(&ws);
        assert_eq!(ledger.fingerprints[&fp_of("boom 1")].issue, Some(12));
        assert_eq!(ledger.fingerprints[&fp_of("boom 1")].unsent, 1);
    }

    #[test]
    fn comments_on_an_issue_another_machine_filed() {
        let fp = fp_of("shared failure");
        let (base, seen) = serve(vec![
            (
                200,
                vec![],
                json!({"items": [
                    {"number": 3, "state": "closed", "body": marker(&fp)},
                    {"number": 4, "state": "open", "body": marker(&fp)},
                    {"number": 5, "state": "open", "body": "no marker"}
                ]})
                .to_string(),
            ),
            (201, vec![], json!({"id": 1}).to_string()),
        ]);
        let ws = workspace("adopt", &base);
        spool(&ws, &raw("shared failure", 1)).unwrap();
        let out = flush(&ws, "", &Redactor::default(), 100);
        assert_eq!(out.commented, vec![4]);
        assert!(seen.lock().unwrap()[1].starts_with("POST /repos/o/r/issues/4/comments "));
        assert_eq!(Ledger::load(&ws).fingerprints[&fp].issue, Some(4));
    }

    #[test]
    fn repeat_after_a_day_comments_and_regression_reopens() {
        let fp = fp_of("again");
        let (base, seen) = serve(vec![
            (200, vec![], json!({"state": "open"}).to_string()),
            (201, vec![], json!({"id": 1}).to_string()),
            (200, vec![], json!({"state": "closed"}).to_string()),
            (200, vec![], json!({"items": []}).to_string()),
            (201, vec![], json!({"number": 30}).to_string()),
        ]);
        let ws = workspace("repeat", &base);
        let mut ledger = Ledger::default();
        ledger.record(&fp, 0);
        ledger.opened(&fp, 9, 0);
        ledger.save(&ws).unwrap();
        spool(&ws, &raw("again", 1)).unwrap();
        let out = flush(&ws, "", &Redactor::default(), REPEAT_COMMENT_SECS);
        assert_eq!(out.commented, vec![9]);
        assert!(seen.lock().unwrap()[0].starts_with("GET /repos/o/r/issues/9 "));
        spool(&ws, &raw("again", 2)).unwrap();
        let out = flush(&ws, "", &Redactor::default(), REPEAT_COMMENT_SECS * 2);
        assert_eq!(out.opened, vec![30]);
        assert_eq!(Ledger::load(&ws).fingerprints[&fp].issue, Some(30));
    }

    #[test]
    fn a_network_failure_keeps_the_spool_and_the_ledger() {
        let (base, _) = serve(vec![(
            403,
            vec![],
            json!({"message": "Resource not accessible"}).to_string(),
        )]);
        let ws = workspace("fail", &base);
        spool(&ws, &raw("x", 1)).unwrap();
        spool(&ws, &raw("y", 2)).unwrap();
        let out = flush(&ws, "", &Redactor::default(), 100);
        assert_eq!(out.kept, 2);
        assert_eq!(
            out.error.as_deref(),
            Some("GitHub answered 403: Resource not accessible")
        );
        assert_eq!(er::spooled(&ws).len(), 2);
        assert!(Ledger::load(&ws).fingerprints.is_empty());
        assert!(out.summary().contains("2 report(s) waiting"));
    }

    #[test]
    fn no_token_gives_a_link_and_sends_nothing() {
        let ws = workspace("link", "http://127.0.0.1:9");
        fs::write(
            ReportConfig::path(&ws),
            json!({"token_env": "DAGI_TEST_UNSET_REPORT_TOKEN"}).to_string(),
        )
        .unwrap();
        spool(&ws, &raw("old", 1)).unwrap();
        spool(&ws, &raw("newest", 2)).unwrap();
        let out = flush(
            &ws,
            "https://github.com/up/stream",
            &Redactor::default(),
            100,
        );
        let link = out.link.unwrap();
        assert!(link.starts_with("https://github.com/up/stream/issues/new?title="));
        assert!(link.contains("newest"));
        assert!(!link.contains("hunter22"));
        assert_eq!(out.kept, 2);
        assert!(out.error.unwrap().contains("gh auth login"));
    }

    #[test]
    fn disabled_junk_and_empty_spools() {
        let ws = workspace("off", "http://127.0.0.1:9");
        assert_eq!(flush(&ws, "", &Redactor::default(), 1), Outcome::default());
        assert_eq!(Outcome::default().summary(), "nothing to report");
        spool(&ws, &raw("x", 1)).unwrap();
        fs::write(ReportConfig::path(&ws), r#"{"enabled": false}"#).unwrap();
        let out = flush(&ws, "", &Redactor::default(), 1);
        assert_eq!((out.kept, out.error), (1, None));
        let (base, _) = serve(vec![]);
        let ws = workspace("junk", &base);
        fs::create_dir_all(er::spool_dir(&ws)).unwrap();
        fs::write(er::spool_dir(&ws).join("000000000001-0.json"), "junk").unwrap();
        let out = flush(&ws, "", &Redactor::default(), 1);
        assert_eq!((out.discarded, out.kept), (1, 0));
        assert!(er::spooled(&ws).is_empty());
    }

    #[test]
    fn resolve_token_prefers_the_configured_variable() {
        std::env::set_var("DAGI_TEST_REPORT_TOKEN_2", " abc ");
        let cfg = ReportConfig {
            token_env: "DAGI_TEST_REPORT_TOKEN_2".into(),
            ..ReportConfig::default()
        };
        assert_eq!(resolve_token(&cfg).as_deref(), Some("abc"));
        let cfg = ReportConfig {
            token_env: "DAGI_TEST_REPORT_TOKEN_UNSET".into(),
            ..ReportConfig::default()
        };
        assert_eq!(resolve_token(&cfg), None);
    }
}
