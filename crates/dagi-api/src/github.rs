//! E6 issue source: reads the open `agent-ready` issues of one repository through the GitHub
//! REST endpoint `GET /repos/{owner}/{repo}/issues`. What counts as work is decided by
//! `dagi_core::intake::issue_items`; this module only fetches pages.
//!
//! Reuses the `reqwest` client already in the tree for the E5 OpenAI-compatible port instead of
//! adding a GitHub SDK (see `.factory/REUSE_LEDGER.json`, entry `octocrab`).

use dagi_core::intake::Intake;
use serde_json::Value;
use std::time::Duration;

/// REST API version header value, as in the GitHub docs' samples for this endpoint.
pub const API_VERSION: &str = "2026-03-10";
/// The endpoint returns at most 100 entries per page.
pub const PER_PAGE: usize = 100;
/// Stop after this many pages (10 000 entries): intake is a queue, not an archive.
pub const MAX_PAGES: u32 = 100;
const TIMEOUT: Duration = Duration::from_secs(20);

/// The token named by `token_env`, `Ok(None)` when none is configured.
pub fn resolve_token(cfg: &Intake) -> Result<Option<String>, String> {
    if cfg.token_env.is_empty() {
        return Ok(None);
    }
    match std::env::var(&cfg.token_env) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_string())),
        _ => Err(format!("environment variable {} is not set", cfg.token_env)),
    }
}

/// An HTTP client that never follows redirects (a redirect must never carry the token to
/// another host), skips the proxy for loopback test servers, and a runtime to drive it.
pub(crate) fn client(api_base: &str) -> Result<(reqwest::Client, tokio::runtime::Runtime), String> {
    let mut builder = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("dagi-cockpit/", env!("CARGO_PKG_VERSION")));
    if crate::is_loopback(Some(api_base)) {
        builder = builder.no_proxy();
    }
    let http = builder.build().map_err(|e| format!("HTTP client: {e}"))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("async runtime: {e}"))?;
    Ok((http, rt))
}

/// GitHub's `message` from an error body, or the start of the body.
pub(crate) fn error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| text.chars().take(200).collect())
}

/// Fetches every page of open `agent-ready` issues (pull requests included, as GitHub returns
/// them; `issue_items` drops those). An empty list when no repository is configured.
pub fn fetch_ready_issues(cfg: &Intake) -> Result<Vec<Value>, String> {
    cfg.validate()?;
    if cfg.repo.is_empty() {
        return Ok(Vec::new());
    }
    let token = resolve_token(cfg)?;
    let (http, rt) = client(&cfg.api_base)?;
    rt.block_on(async {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let Some(url) = cfg.issues_url(page) else {
                break;
            };
            let mut req = http
                .get(&url)
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", API_VERSION);
            if let Some(t) = &token {
                req = req.bearer_auth(t);
            }
            let resp = req.send().await.map_err(|e| format!("GitHub: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(|e| format!("GitHub: {e}"))?;
            if status != 200 {
                return Err(format!(
                    "GitHub answered {status}: {}",
                    error_message(&text)
                ));
            }
            let entries = match serde_json::from_str::<Value>(&text) {
                Ok(Value::Array(a)) => a,
                _ => return Err("GitHub answered with something other than a list".into()),
            };
            let n = entries.len();
            all.extend(entries);
            if n < PER_PAGE {
                break;
            }
        }
        Ok(all)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::serve;
    use dagi_core::intake::issue_items;
    use serde_json::json;

    fn cfg(base: &str, token_env: &str) -> Intake {
        Intake {
            repo: "o/r".into(),
            token_env: token_env.into(),
            api_base: base.into(),
            ..Intake::default()
        }
    }

    fn page(from: u64, n: u64) -> String {
        Value::Array(
            (from..from + n)
                .map(|i| json!({"number": i, "title": format!("t{i}"), "state": "open", "labels": [{"name": "agent-ready"}]}))
                .collect(),
        )
        .to_string()
    }

    #[test]
    fn no_repo_means_no_request() {
        let mut c = cfg("http://127.0.0.1:9", "");
        c.repo.clear();
        assert!(fetch_ready_issues(&c).unwrap().is_empty());
    }

    #[test]
    fn invalid_config_and_missing_token_fail_before_any_request() {
        assert!(fetch_ready_issues(&cfg("http://10.0.0.1", "")).is_err());
        let err = fetch_ready_issues(&cfg("http://127.0.0.1:9", "DAGI_TEST_UNSET_GH")).unwrap_err();
        assert!(err.contains("DAGI_TEST_UNSET_GH"));
    }

    #[test]
    fn follows_pages_until_a_short_one_and_sends_headers() {
        let (base, seen) = serve(vec![
            (200, vec![], page(1, 100)),
            (200, vec![], page(101, 3)),
        ]);
        std::env::set_var("DAGI_TEST_GH_TOKEN", "tok123");
        let all = fetch_ready_issues(&cfg(&base, "DAGI_TEST_GH_TOKEN")).unwrap();
        assert_eq!(all.len(), 103);
        assert_eq!(issue_items(&all).len(), 103);
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with(
            "GET /repos/o/r/issues?labels=agent-ready&state=open&sort=created&direction=asc&per_page=100&page=1 "
        ));
        assert!(log[1].contains("&page=2 "));
        let head = log[0].to_ascii_lowercase();
        assert!(head.contains("authorization: bearer tok123"));
        assert!(head.contains("accept: application/vnd.github+json"));
        assert!(head.contains(&format!("x-github-api-version: {API_VERSION}")));
        assert!(head.contains("user-agent: dagi-cockpit/"));
    }

    #[test]
    fn anonymous_request_has_no_authorization() {
        let (base, seen) = serve(vec![(200, vec![], "[]".into())]);
        assert!(fetch_ready_issues(&cfg(&base, "")).unwrap().is_empty());
        assert!(!seen.lock().unwrap()[0]
            .to_ascii_lowercase()
            .contains("authorization:"));
    }

    #[test]
    fn errors_carry_status_and_message() {
        let (base, _) = serve(vec![(
            403,
            vec![],
            json!({"message": "API rate limit exceeded"}).to_string(),
        )]);
        let err = fetch_ready_issues(&cfg(&base, "")).unwrap_err();
        assert_eq!(err, "GitHub answered 403: API rate limit exceeded");
        let (base, _) = serve(vec![(
            301,
            vec![("location", "https://evil.example/".into())],
            String::new(),
        )]);
        assert!(fetch_ready_issues(&cfg(&base, ""))
            .unwrap_err()
            .starts_with("GitHub answered 301"));
        let (base, _) = serve(vec![(200, vec![], json!({"a": 1}).to_string())]);
        assert!(fetch_ready_issues(&cfg(&base, ""))
            .unwrap_err()
            .contains("other than a list"));
    }
}
