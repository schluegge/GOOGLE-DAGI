//! Automatic error reports: turns a failure on a user's machine into one public GitHub issue,
//! with repeats folded into comments on that issue.
//!
//! The launcher (`bootstrap/Install-GoogleDagi.ps1`) and the cockpit (its panic hook) drop raw
//! reports as JSON files into a spool directory, `.factory/error_reports/`. Nothing in a raw
//! report leaves the machine as written: [`Redactor`] strips tokens, `key=value` secrets, e-mail
//! addresses, URL user info, home directories and the user's account and machine names first,
//! and only the redacted text is fingerprinted, rendered and sent. The transport lives in
//! `dagi-api` (`report.rs`); this module decides what is sent and when, and does no network I/O.
//!
//! Deduplication happens twice: locally, the ledger (`.factory/ERROR_REPORTS.json`) maps a
//! [`fingerprint`] to the issue it was filed as and rate-limits repeats; on GitHub, the issue
//! body carries a [`marker`] that another machine's reporter (or the triage workflow) can find.

use crate::swarm_ext::notebooks::write_atomic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Spool of raw reports, under `.factory/`.
pub const SPOOL_DIR: &str = "error_reports";
/// Ledger of fingerprints already filed, under `.factory/`.
pub const LEDGER_FILE: &str = "ERROR_REPORTS.json";
/// Optional configuration, under `.factory/`.
pub const CONFIG_FILE: &str = "REPORTING.json";
/// Label the reporter asks for and the triage workflow applies.
pub const REPORT_LABEL: &str = "auto-report";
/// Start of the hidden marker in every issue body; the fingerprint and ` -->` follow.
pub const MARKER_PREFIX: &str = "<!-- dagi-auto-report fingerprint=";
/// What replaces a secret.
pub const REDACTED: &str = "[redacted]";
/// Log lines carried into an issue (the end of the log, where the failure is).
pub const MAX_LOG_LINES: usize = 60;
/// Characters of one rendered section; the whole body stays far below GitHub's 65 536.
pub const MAX_SECTION_CHARS: usize = 12_000;
/// New issues one machine may open per UTC day; more are held and counted, never dropped.
pub const MAX_NEW_ISSUES_PER_DAY: u32 = 3;
/// Seconds between two "seen again" comments for the same fingerprint.
pub const REPEAT_COMMENT_SECS: u64 = 86_400;
/// Raw reports kept in the spool while they cannot be sent; the oldest go first.
pub const MAX_SPOOLED: usize = 50;
/// Characters of the issue body put into a prefilled "new issue" link (URLs stay short).
pub const MAX_LINK_BODY_CHARS: usize = 3_000;

/// One failure as the launcher or the cockpit writes it into the spool. Unknown fields are
/// ignored, missing ones are empty, so either side can add context without breaking the other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawReport {
    /// `launcher`, `cockpit`, ... (who failed).
    pub source: String,
    /// What it was doing, e.g. `build dagi-cockpit`.
    #[serde(default)]
    pub step: String,
    /// The error message; the first line names the failure.
    pub error: String,
    /// Log or stack text; only the last [`MAX_LOG_LINES`] lines are sent.
    #[serde(default)]
    pub log: String,
    /// Tool versions, e.g. `{"pwsh": "7.5.4", "dagi": "14.0.0"}`.
    #[serde(default)]
    pub versions: BTreeMap<String, String>,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub commit: String,
    /// Unix seconds when it happened.
    #[serde(default)]
    pub at: u64,
}

/// Removes secrets and personal details from text before it is published.
///
/// Rules, in order: exact secret values (from the environment), URL user info, home directory
/// paths, account and machine names as whole words, `key: value` pairs whose key names a secret,
/// known token prefixes, long random-looking runs, and e-mail addresses. Over-redaction is
/// accepted; a leak is not.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
    names: Vec<String>,
}

/// Prefixes of credentials issued by common services (GitHub, Anthropic, OpenAI, Google, Slack,
/// GitLab, AWS, Hugging Face, npm).
const TOKEN_PREFIXES: [&str; 14] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "AIza",
    "xoxb-",
    "xoxp-",
    "glpat-",
    "AKIA",
    "hf_",
    "npm_",
];

/// Key words that make the value after `:` or `=` a secret.
const SECRET_KEYS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "cookie",
    "bearer",
];

/// Environment variables whose values are personal names, redacted as whole words.
const NAME_VARS: [&str; 6] = [
    "USERNAME",
    "USER",
    "LOGNAME",
    "COMPUTERNAME",
    "HOSTNAME",
    "USERDOMAIN",
];

/// Environment variable name parts that mark a secret value (`PAT` only as a whole `_` part,
/// so `PATH` is not one).
const SECRET_VAR_PARTS: [&str; 5] = ["TOKEN", "SECRET", "KEY", "PASSWORD", "COOKIE"];

fn is_secret_var(upper: &str) -> bool {
    upper
        .split('_')
        .any(|p| p == "PAT" || SECRET_VAR_PARTS.iter().any(|s| p.contains(s)))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_token_byte(b: u8) -> bool {
    is_word_byte(b) || b == b'+' || b == b'='
}

fn is_value_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b'&' | b'<' | b'>' | b'`')
}

/// Replaces every ASCII-case-insensitive occurrence of `needle` with `with`. When `whole` is
/// set, only occurrences not touching another word character count.
fn replace_ci(text: &str, needle: &str, with: &str, whole: bool) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let hay = text.as_bytes();
    let pat = needle.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i + pat.len() <= hay.len() {
        let hit = hay[i..i + pat.len()].eq_ignore_ascii_case(pat)
            && text.is_char_boundary(i)
            && text.is_char_boundary(i + pat.len());
        let bounded = !whole
            || ((i == 0 || !is_word_byte(hay[i - 1]))
                && (i + pat.len() == hay.len() || !is_word_byte(hay[i + pat.len()])));
        if hit && bounded {
            out.push_str(&text[last..i]);
            out.push_str(with);
            i += pat.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// Applies `f` to every maximal run of bytes matching `class`; `f` returns a replacement or
/// `None` to keep the run. Runs end at ASCII bytes only, so cuts are on char boundaries.
fn map_runs(text: &str, class: fn(u8) -> bool, f: impl Fn(&str) -> Option<String>) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if class(b[i]) {
            let start = i;
            while i < b.len() && class(b[i]) {
                i += 1;
            }
            let run = &text[start..i];
            out.push_str(&f(run).unwrap_or_else(|| run.to_string()));
        } else {
            let start = i;
            while i < b.len() && !class(b[i]) {
                i += 1;
            }
            out.push_str(&text[start..i]);
        }
    }
    out
}

/// A run that looks like a generated secret: long, mixed letters and digits. Plain hex is kept
/// up to 40 characters, so commit ids survive while 64-character hex session tokens do not.
fn looks_random(run: &str) -> bool {
    let core = run.trim_end_matches('=');
    let hex = core.bytes().all(|b| b.is_ascii_hexdigit());
    if hex {
        return core.len() > 40;
    }
    let upper = core.bytes().any(|b| b.is_ascii_uppercase());
    let lower = core.bytes().any(|b| b.is_ascii_lowercase());
    let digit = core.bytes().any(|b| b.is_ascii_digit());
    core.len() >= 32 && upper && lower && digit
}

fn redact_token(run: &str) -> Option<String> {
    let prefixed = TOKEN_PREFIXES
        .iter()
        .any(|p| run.starts_with(p) && run.len() >= p.len() + 16);
    (prefixed || looks_random(run)).then(|| REDACTED.to_string())
}

/// `scheme://user:pass@host` becomes `scheme://[redacted]@host`.
fn redact_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let (head, tail) = rest.split_at(pos + 3);
        out.push_str(head);
        let auth_end = tail
            .bytes()
            .position(|b| b == b'/' || is_value_end(b))
            .unwrap_or(tail.len());
        match tail[..auth_end].rfind('@') {
            Some(at) if at > 0 => {
                out.push_str(REDACTED);
                rest = &tail[at..];
            }
            _ => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// `C:\Users\<name>`, `/home/<name>` and `/Users/<name>` become `<home>`.
fn redact_homes(text: &str) -> String {
    let mut out = text.to_string();
    for prefix in [":\\users\\", ":/users/", "/home/", "/users/"] {
        let mut result = String::with_capacity(out.len());
        let lower = out.to_ascii_lowercase();
        let mut last = 0;
        let mut from = 0;
        while let Some(rel) = lower[from..].find(prefix) {
            let at = from + rel;
            let seg_start = at + prefix.len();
            let seg_end = out[seg_start..]
                .bytes()
                .position(|b| b == b'\\' || b == b'/' || is_value_end(b))
                .map_or(out.len(), |p| seg_start + p);
            // A Windows drive letter is part of the home path; keep `/home/` matches as-is.
            let start = if prefix.starts_with(':') && at > 0 {
                at - 1
            } else {
                at
            };
            if seg_end > seg_start && start >= last {
                result.push_str(&out[last..start]);
                result.push_str("<home>");
                last = seg_end;
            }
            from = seg_end.max(at + 1);
        }
        result.push_str(&out[last..]);
        out = result;
    }
    out
}

/// The value after a secret key word and `:`/`=` (or a space after `bearer`) becomes `[redacted]`.
fn redact_key_values(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let b = text.as_bytes();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    for key in SECRET_KEYS {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(key) {
            let mut i = from + rel + key.len();
            from = i;
            let mut sep = false;
            while i < b.len() && matches!(b[i], b' ' | b'"' | b'\'' | b':' | b'=' | b'\t') {
                sep |= matches!(b[i], b':' | b'=') || (key == "bearer" && b[i] == b' ');
                i += 1;
            }
            // `Authorization: Bearer x`: the scheme word is not the secret, the next word is.
            if key == "authorization" && lower[i..].starts_with("bearer ") {
                continue;
            }
            let start = i;
            while i < b.len() && !is_value_end(b[i]) {
                i += 1;
            }
            if sep && i > start && &text[start..i] != REDACTED {
                cuts.push((start, i));
            }
        }
    }
    cuts.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (s, e) in cuts {
        if s < last {
            continue;
        }
        out.push_str(&text[last..s]);
        out.push_str(REDACTED);
        last = e;
    }
    out.push_str(&text[last..]);
    out
}

/// `local@domain.tld` becomes `[email]`.
fn redact_emails(text: &str) -> String {
    let b = text.as_bytes();
    let local = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-');
    let domain = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-');
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            let mut s = i;
            while s > last && local(b[s - 1]) {
                s -= 1;
            }
            let mut e = i + 1;
            while e < b.len() && domain(b[e]) {
                e += 1;
            }
            let dom = text[i + 1..e].trim_end_matches('.');
            if s < i && dom.contains('.') && !dom.starts_with('.') {
                out.push_str(&text[last..s]);
                out.push_str("[email]");
                last = i + 1 + dom.len();
                i = last;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

impl Redactor {
    /// `secrets` are removed wherever they appear (values of eight or more characters);
    /// `names` only as whole words (values of three or more characters).
    pub fn new(
        secrets: impl IntoIterator<Item = String>,
        names: impl IntoIterator<Item = String>,
    ) -> Self {
        let clean = |v: Vec<String>, min: usize| {
            let mut v: Vec<String> = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| s.chars().count() >= min)
                .collect();
            // Longest first, so a secret that contains another is removed whole.
            v.sort_by_key(|s| std::cmp::Reverse(s.len()));
            v.dedup();
            v
        };
        Self {
            secrets: clean(secrets.into_iter().collect(), 8),
            names: clean(names.into_iter().collect(), 3),
        }
    }

    /// Built from `vars` (name, value): values of variables whose names contain `TOKEN`,
    /// `SECRET`, `KEY`, `PASSWORD`, `PAT` or `COOKIE` are secrets; `USERNAME`, `USER`,
    /// `COMPUTERNAME` and similar are names. `extra` adds secrets read elsewhere (the hub token).
    pub fn from_vars(
        vars: impl IntoIterator<Item = (String, String)>,
        extra: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut secrets: Vec<String> = extra.into_iter().collect();
        let mut names = Vec::new();
        for (k, v) in vars {
            let upper = k.to_ascii_uppercase();
            if NAME_VARS.contains(&upper.as_str()) {
                names.push(v);
            } else if is_secret_var(&upper) {
                secrets.push(v);
            }
        }
        Self::new(secrets, names)
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for s in &self.secrets {
            out = replace_ci(&out, s, REDACTED, false);
        }
        out = redact_userinfo(&out);
        out = redact_homes(&out);
        for n in &self.names {
            out = replace_ci(&out, n, "<user>", true);
        }
        out = redact_key_values(&out);
        out = map_runs(&out, is_token_byte, redact_token);
        redact_emails(&out)
    }

    /// A copy of `raw` with every free-text field redacted.
    pub fn report(&self, raw: &RawReport) -> RawReport {
        RawReport {
            source: self.redact(&raw.source),
            step: self.redact(&raw.step),
            error: self.redact(&raw.error),
            log: self.redact(&raw.log),
            versions: raw
                .versions
                .iter()
                .map(|(k, v)| (self.redact(k), self.redact(v)))
                .collect(),
            os: self.redact(&raw.os),
            commit: self.redact(&raw.commit),
            at: raw.at,
        }
    }
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// Lower case, numbers to `#`, runs of whitespace to one space: what stays equal between two
/// occurrences of the same failure on different machines and days.
fn normalize(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut in_num = false;
    let mut in_space = false;
    for c in lowered.chars() {
        if c.is_ascii_digit() {
            if !in_num {
                out.push('#');
            }
            in_num = true;
            in_space = false;
        } else if c.is_whitespace() {
            if !in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = true;
            in_num = false;
        } else {
            out.push(c);
            in_num = false;
            in_space = false;
        }
    }
    out.trim_end().to_string()
}

/// The first compiler diagnostic in a log (`error[E0425]: ...` or `error: ...`), which names a
/// build failure better than the launcher's generic "cargo exited with 101".
fn first_diagnostic(log: &str) -> Option<&str> {
    log.lines()
        .map(str::trim)
        .find(|l| l.starts_with("error[") || (l.starts_with("error:") && l.len() > 6))
}

/// The first compiler diagnostic of a report: in the error message (the launcher puts the
/// command's output there), else in the log.
fn report_diagnostic(report: &RawReport) -> &str {
    first_diagnostic(&report.error)
        .or_else(|| first_diagnostic(&report.log))
        .unwrap_or("")
}

/// Twelve hex characters of SHA-256 over the normalised source, step, first error line and
/// first compiler diagnostic of a **redacted** report.
pub fn fingerprint(report: &RawReport) -> String {
    let key = format!(
        "{}\n{}\n{}\n{}",
        normalize(&report.source),
        normalize(&report.step),
        normalize(first_line(&report.error)),
        normalize(report_diagnostic(report))
    );
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The hidden marker carried by every issue body for `fp`.
pub fn marker(fp: &str) -> String {
    format!("{MARKER_PREFIX}{fp} -->")
}

/// The fingerprint in an issue body, if it carries a marker.
pub fn marker_fingerprint(body: &str) -> Option<&str> {
    let rest = &body[body.find(MARKER_PREFIX)? + MARKER_PREFIX.len()..];
    let fp = rest.split_whitespace().next()?;
    (fp.len() == 12 && fp.bytes().all(|b| b.is_ascii_hexdigit())).then_some(fp)
}

fn clip_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// A fenced block that cannot be closed early by backticks inside `text`.
fn fenced(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}text\n{}\n{fence}\n", text.trim_end())
}

fn log_tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let from = lines.len().saturating_sub(MAX_LOG_LINES);
    let tail = lines[from..].join("\n");
    // Keep the end of an over-long tail: that is where the failure is.
    let chars = tail.chars().count();
    if chars <= MAX_SECTION_CHARS {
        tail
    } else {
        let skip = chars - MAX_SECTION_CHARS;
        format!("…{}", tail.chars().skip(skip).collect::<String>())
    }
}

/// Issue title for a redacted report.
pub fn issue_title(report: &RawReport) -> String {
    let diagnostic = report_diagnostic(report);
    let what = if !diagnostic.is_empty() && first_line(&report.error).contains("exit") {
        diagnostic
    } else {
        first_line(&report.error)
    };
    let what = if what.is_empty() {
        "unknown error"
    } else {
        what
    };
    clip_chars(
        &format!("[{REPORT_LABEL}] {}: {}", report.source.trim(), what),
        120,
    )
}

fn context_rows(report: &RawReport) -> String {
    let mut rows = String::new();
    let mut row = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            let cell = v.replace('|', "\\|").replace(['\n', '\r'], " ");
            rows.push_str(&format!("| {k} | {} |\n", clip_chars(cell.trim(), 300)));
        }
    };
    row("Source", &report.source);
    row("Step", &report.step);
    row("Commit", &report.commit);
    row("OS", &report.os);
    let versions: Vec<String> = report
        .versions
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect();
    row("Versions", &versions.join(", "));
    rows
}

/// Issue body for a redacted report with fingerprint `fp`.
pub fn issue_body(report: &RawReport, fp: &str) -> String {
    let mut body = format!(
        "{}\nFiled automatically by the GOOGLE-DAGI {} after a failure on a user's machine. \
         Tokens, secrets, e-mail addresses, home folders and account names were removed before \
         sending. Repeats of the same failure (fingerprint `{fp}`) are added here as comments.\n\n\
         | | |\n|---|---|\n| Fingerprint | `{fp}` |\n{}",
        marker(fp),
        report.source.trim(),
        context_rows(report)
    );
    body.push_str("\n### Error\n\n");
    body.push_str(&fenced(&clip_chars(report.error.trim(), MAX_SECTION_CHARS)));
    let tail = log_tail(&report.log);
    if !tail.trim().is_empty() {
        body.push_str(&format!(
            "\n### Log (last {MAX_LOG_LINES} lines at most)\n\n"
        ));
        body.push_str(&fenced(&tail));
    }
    body.push_str(
        "\nHow these reports are fixed: see `docs/ERROR_REPORTS.md`. The triage workflow marks \
         reports from maintainers `agent-ready`, and the cockpit's **Pull next work** picks them up.\n",
    );
    body
}

/// Comment for a repeat, with how many occurrences it stands for.
pub fn repeat_comment(report: &RawReport, fp: &str, occurrences: u32) -> String {
    let times = if occurrences == 1 {
        "once more".to_string()
    } else {
        format!("{occurrences} more times")
    };
    let mut body = format!(
        "Seen again {times} (fingerprint `{fp}`).\n\n| | |\n|---|---|\n{}\n",
        context_rows(report)
    );
    body.push_str(&fenced(&clip_chars(first_line(&report.error), 1_000)));
    body
}

/// Percent-encodes everything but unreserved characters (RFC 3986).
pub fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A "new issue" link prefilled with a redacted report, for when no token is available: one
/// click in a browser signed in to GitHub files it.
pub fn new_issue_link(repo: &str, report: &RawReport, fp: &str) -> String {
    let body = clip_chars(&issue_body(report, fp), MAX_LINK_BODY_CHARS);
    format!(
        "https://github.com/{repo}/issues/new?title={}&body={}",
        url_encode(&issue_title(report)),
        url_encode(&body)
    )
}

/// `owner/name` from a GitHub repository URL such as `CARGO_PKG_REPOSITORY`.
pub fn repo_slug(url: &str) -> Option<String> {
    let rest = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = rest
        .strip_prefix("https://github.com/")
        .or_else(|| rest.strip_prefix("git@github.com:"))?;
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let ok = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (ok(owner) && ok(name) && parts.next().is_none()).then(|| format!("{owner}/{name}"))
}

/// `.factory/REPORTING.json`. Every field is optional; without the file, reports go to the
/// repository the cockpit was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportConfig {
    /// `false` keeps reports in the spool and never sends them.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// `owner/name`; empty means the repository the cockpit was built from.
    #[serde(default)]
    pub repo: String,
    /// Environment variable with a token that may create issues; empty tries `GITHUB_TOKEN`,
    /// `GH_TOKEN`, then `gh auth token`.
    #[serde(default)]
    pub token_env: String,
    #[serde(default = "default_api_base")]
    pub api_base: String,
}

fn yes() -> bool {
    true
}

fn default_api_base() -> String {
    crate::intake::GITHUB_API.to_string()
}

impl Default for ReportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: String::new(),
            token_env: String::new(),
            api_base: default_api_base(),
        }
    }
}

impl ReportConfig {
    pub fn path(factory_dir: &Path) -> PathBuf {
        factory_dir.join(CONFIG_FILE)
    }

    /// Loads the configuration; a missing file is the default.
    pub fn load(factory_dir: &Path) -> Result<Self, String> {
        let me: Self = match fs::read_to_string(Self::path(factory_dir)) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{CONFIG_FILE}: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(format!("{CONFIG_FILE}: {e}")),
        };
        let probe = crate::intake::Intake {
            repo: me.repo.clone(),
            token_env: me.token_env.clone(),
            api_base: me.api_base.clone(),
            ..crate::intake::Intake::default()
        };
        probe
            .validate()
            .map_err(|e| format!("{CONFIG_FILE}: {e}"))?;
        Ok(me)
    }

    /// The configured repository, or `fallback` (the build's own) when none is set.
    pub fn repo_or(&self, fallback: &str) -> Option<String> {
        if self.repo.is_empty() {
            repo_slug(fallback)
        } else {
            Some(self.repo.clone())
        }
    }
}

/// What the ledger knows about one fingerprint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    /// The issue it was filed as, once known.
    #[serde(default)]
    pub issue: Option<u64>,
    /// Occurrences on this machine.
    #[serde(default)]
    pub count: u32,
    /// Occurrences not yet reported on GitHub.
    #[serde(default)]
    pub unsent: u32,
    #[serde(default)]
    pub last_sent: u64,
    #[serde(default)]
    pub last_seen: u64,
}

/// What to do with one report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// No issue known: look for one on GitHub, else open one.
    Open,
    /// Comment on this issue.
    Comment(u64),
    /// Rate-limited: counted, sent with a later occurrence.
    Hold,
}

/// `.factory/ERROR_REPORTS.json`: fingerprints already filed, and today's issue budget.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub fingerprints: BTreeMap<String, Seen>,
    /// UTC day number (`unix seconds / 86400`) that `opened_today` counts.
    #[serde(default)]
    pub day: u64,
    #[serde(default)]
    pub opened_today: u32,
}

impl Ledger {
    pub fn path(factory_dir: &Path) -> PathBuf {
        factory_dir.join(LEDGER_FILE)
    }

    /// Loads the ledger; a missing or unreadable file starts a new one (the GitHub marker search
    /// still finds issues filed before).
    pub fn load(factory_dir: &Path) -> Self {
        fs::read_to_string(Self::path(factory_dir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, factory_dir: &Path) -> Result<(), String> {
        let mut body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        body.push('\n');
        write_atomic(&Self::path(factory_dir), body.as_bytes())
    }

    /// Counts one occurrence of `fp` at `now` and decides what to send.
    pub fn record(&mut self, fp: &str, now: u64) -> Action {
        let today = now / 86_400;
        if today != self.day {
            self.day = today;
            self.opened_today = 0;
        }
        let opened_today = self.opened_today;
        let seen = self.fingerprints.entry(fp.to_string()).or_default();
        seen.count += 1;
        seen.unsent += 1;
        seen.last_seen = now;
        match seen.issue {
            Some(n) if now.saturating_sub(seen.last_sent) >= REPEAT_COMMENT_SECS => {
                Action::Comment(n)
            }
            Some(_) => Action::Hold,
            None if opened_today < MAX_NEW_ISSUES_PER_DAY => Action::Open,
            None => Action::Hold,
        }
    }

    /// Occurrences of `fp` not reported yet.
    pub fn unsent(&self, fp: &str) -> u32 {
        self.fingerprints.get(fp).map_or(0, |s| s.unsent)
    }

    /// `fp` was filed as a new issue `issue` at `now`.
    pub fn opened(&mut self, fp: &str, issue: u64, now: u64) {
        self.opened_today += 1;
        self.sent(fp, issue, now);
    }

    /// `fp`'s occurrences were reported on `issue` at `now` (a comment, or an issue found by its
    /// marker).
    pub fn sent(&mut self, fp: &str, issue: u64, now: u64) {
        let seen = self.fingerprints.entry(fp.to_string()).or_default();
        seen.issue = Some(issue);
        seen.unsent = 0;
        seen.last_sent = now;
    }

    /// The issue for `fp` was closed: the next occurrence is a regression and opens a new one.
    pub fn forget_issue(&mut self, fp: &str) {
        if let Some(seen) = self.fingerprints.get_mut(fp) {
            seen.issue = None;
        }
    }
}

/// The spool directory under a `.factory/` directory.
pub fn spool_dir(factory_dir: &Path) -> PathBuf {
    factory_dir.join(SPOOL_DIR)
}

/// Writes `report` into the spool as `<at>-<n>.json` and trims the spool to [`MAX_SPOOLED`].
pub fn spool(factory_dir: &Path, report: &RawReport) -> Result<PathBuf, String> {
    let dir = spool_dir(factory_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let body = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
    let mut n = 0u32;
    let path = loop {
        let p = dir.join(format!("{:012}-{n}.json", report.at));
        if !p.exists() {
            break p;
        }
        n += 1;
    };
    write_atomic(&path, body.as_bytes())?;
    trim_spool(&dir);
    Ok(path)
}

/// Spooled report files, oldest first (names start with the zero-padded time).
pub fn spooled(factory_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(spool_dir(factory_dir))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files
}

fn trim_spool(dir: &Path) {
    let factory = dir.parent().unwrap_or(dir);
    let files = spooled(factory);
    let excess = files.len().saturating_sub(MAX_SPOOLED);
    for old in files.into_iter().take(excess) {
        // Best effort: a file that cannot be removed is retried on the next spool.
        let _ = fs::remove_file(old);
    }
}

/// Reads one spooled report; `Err` for a file that is not a report (it is then discarded).
pub fn read_spooled(path: &Path) -> Result<RawReport, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // The launcher's PowerShell may write a BOM despite the repository rules; accept it.
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// A cockpit panic, as the panic hook wrote it to `cockpit_panic.txt`, plus the end of
/// `cockpit.log`, as a raw report.
pub fn panic_report(panic_text: &str, log: &str, version: &str, at: u64) -> RawReport {
    let mut versions = BTreeMap::new();
    versions.insert("dagi-cockpit".to_string(), version.to_string());
    RawReport {
        source: "cockpit".into(),
        step: "panic".into(),
        error: panic_text.trim().to_string(),
        log: log.to_string(),
        versions,
        os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        commit: String::new(),
        at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dagi-report-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn report(error: &str, log: &str) -> RawReport {
        RawReport {
            source: "launcher".into(),
            step: "build dagi-cockpit".into(),
            error: error.into(),
            log: log.into(),
            ..RawReport::default()
        }
    }

    #[test]
    fn strips_known_tokens_and_env_secrets() {
        let r = Redactor::from_vars(
            [
                ("MY_API_KEY".to_string(), "s3cr3t-value-123".to_string()),
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("GH_PAT".to_string(), "personal-access-1".to_string()),
            ],
            ["f00dcafe-hub".to_string()],
        );
        let gh = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2");
        let text = format!("token {gh} and s3cr3t-value-123 and f00dcafe-hub and /usr/bin");
        let out = r.redact(&text);
        assert!(!out.contains("ghp_"), "{out}");
        assert!(!out.contains("s3cr3t"), "{out}");
        assert!(!out.contains("f00dcafe-hub"), "{out}");
        assert!(out.contains("/usr/bin"), "{out}");
        assert!(!r.redact("personal-access-1").contains("personal"));
        let ant = format!("sk-ant-api03-{}", "x".repeat(20));
        assert_eq!(Redactor::default().redact(&ant), REDACTED);
    }

    #[test]
    fn strips_key_values_bearer_and_userinfo() {
        let r = Redactor::default();
        assert_eq!(r.redact("password=hunter22 ok"), "password=[redacted] ok");
        assert_eq!(
            r.redact("\"api_key\": \"abc\", next"),
            "\"api_key\": \"[redacted]\", next"
        );
        assert_eq!(
            r.redact("Authorization: Bearer abc.def"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            r.redact("clone https://me:pw@github.com/o/r"),
            "clone https://[redacted]@github.com/o/r"
        );
        // A key word without a separator is prose, not a secret.
        assert_eq!(r.redact("the token was missing"), "the token was missing");
    }

    #[test]
    fn strips_homes_names_and_emails() {
        let r = Redactor::from_vars(
            [
                ("USERNAME".to_string(), "volkn".to_string()),
                ("COMPUTERNAME".to_string(), "DESKTOP-7Q".to_string()),
            ],
            [],
        );
        let out = r.redact(
            "C:\\Users\\Volkn\\x.rs and /home/bob/y and /Users/al/z on DESKTOP-7Q by volkn mail a.b@ex.org",
        );
        assert_eq!(
            out,
            "<home>\\x.rs and <home>/y and <home>/z on <user> by <user> mail [email]"
        );
        // Names are whole words only: no damage inside other words.
        let r = Redactor::new([], ["bob".to_string()]);
        assert_eq!(r.redact("bobcat bob"), "bobcat <user>");
    }

    #[test]
    fn keeps_commits_and_ordinary_text() {
        let r = Redactor::default();
        let commit = "5dc5c83a1b2c3d4e5f60718293a4b5c6d7e8f901";
        assert_eq!(r.redact(commit), commit);
        let hub = "ab".repeat(32);
        assert_eq!(r.redact(&hub), REDACTED);
        let text = "error[E0425]: cannot find value `x` in this scope --> src/main.rs:10:5";
        assert_eq!(r.redact(text), text);
        assert_eq!(r.redact("Grüße ünïcode ok"), "Grüße ünïcode ok");
        // Random-looking: 32+ characters with upper case, lower case and digits.
        let mixed = "xY7".repeat(11);
        assert_eq!(r.redact(&mixed), REDACTED);
        assert_eq!(r.redact(&mixed[..31]), &mixed[..31]);
        let no_upper = "xy7".repeat(11);
        assert_eq!(r.redact(&no_upper), no_upper);
        let no_digit = "xYz".repeat(11);
        assert_eq!(r.redact(&no_digit), no_digit);
        assert_eq!(r.redact("a://@b"), "a://@b");
    }

    #[test]
    fn redacts_every_field_of_a_report() {
        let r = Redactor::new(["topsecret-1".to_string()], []);
        let mut raw = report("failed topsecret-1", "log topsecret-1");
        raw.versions.insert("x".into(), "topsecret-1".into());
        raw.os = "topsecret-1".into();
        let red = r.report(&raw);
        let all = serde_json::to_string(&red).unwrap();
        assert!(!all.contains("topsecret"), "{all}");
        assert_eq!(red.error, "failed [redacted]");
        assert_eq!(red.source, "launcher");
        assert_eq!(red.versions["x"], REDACTED);
    }

    #[test]
    fn fingerprint_ignores_numbers_and_case_but_not_the_failure() {
        let a = fingerprint(&report("Timeout after 30 s on port 9420", ""));
        let b = fingerprint(&report("timeout after 45 s on port 9555", ""));
        let c = fingerprint(&report("Disk full", ""));
        assert_eq!(a, b);
        assert_eq!(fingerprint(&report("  disk   FULL\t", "")), c);
        assert_ne!(fingerprint(&report("diskfull", "")), c);
        assert_ne!(a, c);
        assert_eq!(a.len(), 12);
        let d1 = fingerprint(&report(
            "cargo exited 101",
            "x\nerror[E0425]: cannot find `a`\n",
        ));
        let d2 = fingerprint(&report(
            "cargo exited 101",
            "error[E0308]: mismatched types\n",
        ));
        assert_ne!(d1, d2);
        let mut other = report("Disk full", "");
        other.source = "cockpit".into();
        assert_ne!(fingerprint(&other), c);
    }

    #[test]
    fn marker_round_trips_and_rejects_junk() {
        let body = format!("x\n{}\ny", marker("0123456789ab"));
        assert_eq!(marker_fingerprint(&body), Some("0123456789ab"));
        assert_eq!(
            marker_fingerprint("<!-- dagi-auto-report fingerprint=zz -->"),
            None
        );
        assert_eq!(marker_fingerprint("nothing"), None);
    }

    #[test]
    fn title_and_body_carry_context_and_survive_backticks() {
        let mut raw = report(
            "cargo exited with exit code 101",
            "Compiling\nerror[E0425]: cannot find value `x`\n```\nend",
        );
        raw.commit = "abc1234".into();
        raw.os = "Windows 11 | x64".into();
        raw.versions.insert("pwsh".into(), "7.5.4".into());
        assert_eq!(
            issue_title(&raw),
            "[auto-report] launcher: error[E0425]: cannot find value `x`"
        );
        let body = issue_body(&raw, "0123456789ab");
        assert!(body.starts_with(&marker("0123456789ab")));
        assert!(body.contains("| Commit | abc1234 |"));
        assert!(body.contains("| OS | Windows 11 \\| x64 |"));
        assert!(body.contains("| Versions | pwsh 7.5.4 |"));
        assert!(body.contains("````text\n"), "{body}");
        assert!(issue_title(&report("", "")).ends_with("unknown error"));
        let inline = report(
            "'cargo build' failed (exit 101).\nerror: linker `cc` not found",
            "",
        );
        assert_eq!(
            issue_title(&inline),
            "[auto-report] launcher: error: linker `cc` not found"
        );
        assert_eq!(
            issue_title(&report("Disk full", "error: x y")),
            "[auto-report] launcher: Disk full"
        );
        assert!(issue_title(&report(&"x".repeat(500), "")).chars().count() <= 121);
    }

    #[test]
    fn log_tail_keeps_the_end() {
        let log: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let body = issue_body(&report("e", &log), "0123456789ab");
        assert!(body.contains("line 199"));
        assert!(body.contains("line 140"));
        assert!(!body.contains("line 139\n"));
        let long = "y".repeat(MAX_SECTION_CHARS * 2);
        let tail = log_tail(&long);
        assert_eq!(tail.chars().count(), MAX_SECTION_CHARS + 1);
    }

    #[test]
    fn repeat_comment_counts() {
        let raw = report("boom", "");
        assert!(repeat_comment(&raw, "0123456789ab", 1).contains("once more"));
        assert!(repeat_comment(&raw, "0123456789ab", 4).contains("4 more times"));
    }

    #[test]
    fn link_is_encoded_and_short() {
        let link = new_issue_link("o/r", &report("a b&c", &"z".repeat(9_000)), "0123456789ab");
        assert!(link.starts_with("https://github.com/o/r/issues/new?title=%5Bauto-report%5D%20launcher%3A%20a%20b%26c&body="));
        assert!(link.len() < MAX_LINK_BODY_CHARS * 3 + 400);
        assert_eq!(url_encode("a-Z_9.~ /"), "a-Z_9.~%20%2F");
    }

    #[test]
    fn repo_slug_accepts_github_urls_only() {
        assert_eq!(
            repo_slug("https://github.com/schluegge/GOOGLE-DAGI").as_deref(),
            Some("schluegge/GOOGLE-DAGI")
        );
        assert_eq!(repo_slug("git@github.com:o/r.git").as_deref(), Some("o/r"));
        assert_eq!(repo_slug("https://example.com/o/r"), None);
        assert_eq!(repo_slug("https://github.com/o/r/extra"), None);
        assert_eq!(repo_slug("https://github.com/../r"), None);
    }

    #[test]
    fn ledger_opens_once_then_rate_limits_repeats() {
        let mut l = Ledger::default();
        let t = 10 * 86_400;
        assert_eq!(l.record("fp", t), Action::Open);
        l.opened("fp", 7, t);
        assert_eq!(l.unsent("fp"), 0);
        assert_eq!(l.record("fp", t + 60), Action::Hold);
        assert_eq!(l.record("fp", t + 120), Action::Hold);
        assert_eq!(l.unsent("fp"), 2);
        assert_eq!(l.record("fp", t + REPEAT_COMMENT_SECS), Action::Comment(7));
        assert_eq!(l.unsent("fp"), 3);
        l.sent("fp", 7, t + REPEAT_COMMENT_SECS);
        assert_eq!(l.fingerprints["fp"].count, 4);
        l.forget_issue("fp");
        assert_eq!(l.record("fp", t + REPEAT_COMMENT_SECS + 1), Action::Open);
    }

    #[test]
    fn ledger_caps_new_issues_per_day() {
        let mut l = Ledger::default();
        let t = 20 * 86_400;
        for i in 0..MAX_NEW_ISSUES_PER_DAY {
            let fp = format!("f{i}");
            assert_eq!(l.record(&fp, t), Action::Open);
            l.opened(&fp, u64::from(i) + 1, t);
        }
        assert_eq!(l.record("extra", t), Action::Hold);
        assert_eq!(l.record("extra", t + 86_400), Action::Open);
    }

    #[test]
    fn ledger_and_config_persist() {
        let dir = tmp("ledger");
        let mut l = Ledger::default();
        l.record("fp", 5);
        l.save(&dir).unwrap();
        assert_eq!(Ledger::load(&dir), l);
        fs::write(Ledger::path(&dir), "not json").unwrap();
        assert_eq!(Ledger::load(&dir), Ledger::default());
        assert_eq!(ReportConfig::load(&dir).unwrap(), ReportConfig::default());
        fs::write(ReportConfig::path(&dir), r#"{"repo": "a/b"}"#).unwrap();
        assert!(ReportConfig::load(&dir).unwrap().enabled);
        fs::write(ReportConfig::path(&dir), r#"{"token_env": "1BAD"}"#).unwrap();
        assert!(ReportConfig::load(&dir).is_err());
        fs::write(
            ReportConfig::path(&dir),
            r#"{"enabled": false, "repo": "a/b"}"#,
        )
        .unwrap();
        let c = ReportConfig::load(&dir).unwrap();
        assert!(!c.enabled);
        assert_eq!(c.repo_or("https://github.com/x/y").as_deref(), Some("a/b"));
        assert_eq!(
            ReportConfig::default()
                .repo_or("https://github.com/x/y")
                .as_deref(),
            Some("x/y")
        );
        fs::write(ReportConfig::path(&dir), r#"{"repo": "nope"}"#).unwrap();
        assert!(ReportConfig::load(&dir).is_err());
        fs::write(
            ReportConfig::path(&dir),
            r#"{"api_base": "http://10.0.0.1"}"#,
        )
        .unwrap();
        assert!(ReportConfig::load(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spool_orders_trims_and_reads_bom_files() {
        let dir = tmp("spool");
        for at in (0..MAX_SPOOLED as u64 + 3).rev() {
            let mut r = report("e", "");
            r.at = at;
            spool(&dir, &r).unwrap();
        }
        let files = spooled(&dir);
        assert_eq!(files.len(), MAX_SPOOLED);
        assert_eq!(read_spooled(&files[0]).unwrap().at, 3);
        let mut same = report("e", "");
        same.at = 3;
        let second = spool(&dir, &same).unwrap();
        assert!(second.to_string_lossy().ends_with("-1.json"));
        let bom = spool_dir(&dir).join("999999999999-0.json");
        fs::write(&bom, "\u{feff}{\"source\":\"launcher\",\"error\":\"x\"}").unwrap();
        assert_eq!(read_spooled(&bom).unwrap().error, "x");
        fs::write(&bom, "junk").unwrap();
        assert!(read_spooled(&bom).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn panic_report_names_the_cockpit() {
        let r = panic_report(" panicked at src/main.rs:1:1:\nboom ", "log", "14.0.0", 9);
        assert_eq!(r.source, "cockpit");
        assert_eq!(r.step, "panic");
        assert!(r.error.starts_with("panicked"));
        assert_eq!(r.versions["dagi-cockpit"], "14.0.0");
        assert_eq!(r.at, 9);
    }
}
