//! Automatic error reports from the cockpit (`docs/ERROR_REPORTS.md`).
//!
//! 1. The panic hook writes the panic message and a backtrace to `.factory/cockpit_panic.txt`.
//! 2. The next start turns that file, plus the end of `cockpit.log`, into a spooled report
//!    (`dagi_core::error_report::spool`) and removes it.
//! 3. A background thread then sends every spooled report, the launcher's included, through
//!    `dagi_api::report::flush`, which redacts, deduplicates and rate-limits them.
//!
//! `dagi-cockpit --report-errors <factory-dir>...` runs step 3 alone, for the launcher.

pub use dagi_api::report::now_secs;
use dagi_api::report::{flush, process_redactor};
use dagi_core::error_report::{self as er, panic_report};
use std::fs;
use std::path::{Path, PathBuf};

/// Written by the panic hook, read on the next start.
pub const PANIC_FILE: &str = "cockpit_panic.txt";
/// The cockpit's log, under `.factory/`.
pub const LOG_FILE: &str = "cockpit.log";

/// What the panic hook writes: the panic message, then a backtrace.
pub fn panic_text(info: &dyn std::fmt::Display) -> String {
    format!(
        "{info}\n\nbacktrace:\n{}",
        std::backtrace::Backtrace::force_capture()
    )
}

/// The last `max_bytes` of a file, starting at a line, or empty when it cannot be read.
fn file_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let from = bytes.len().saturating_sub(max_bytes);
    let text = String::from_utf8_lossy(&bytes[from..]).into_owned();
    if from == 0 {
        return text;
    }
    match text.find('\n') {
        Some(i) => text[i + 1..].to_string(),
        None => text,
    }
}

/// Turns a panic left by the previous run into a spooled report. Returns the spool file.
pub fn spool_previous_panic(factory_dir: &Path, now: u64) -> Option<PathBuf> {
    let panic_path = factory_dir.join(PANIC_FILE);
    let text = fs::read_to_string(&panic_path).ok()?;
    // Remove first: a report that cannot be spooled must not be retried on every start.
    let _ = fs::remove_file(&panic_path);
    if text.trim().is_empty() {
        return None;
    }
    let log = file_tail(&factory_dir.join(LOG_FILE), 64 * 1024);
    let report = panic_report(&text, &log, env!("CARGO_PKG_VERSION"), now);
    er::spool(factory_dir, &report).ok()
}

/// Sends every spooled report under `factory_dir`; returns lines for the log.
pub fn send_spooled(factory_dir: &Path) -> Vec<String> {
    let out = flush(
        factory_dir,
        env!("CARGO_PKG_REPOSITORY"),
        &process_redactor(factory_dir),
        now_secs(),
    );
    let mut lines = vec![format!("error reports: {}", out.summary())];
    if let Some(link) = out.link {
        lines.push(format!(
            "file the newest error report with one click: {link}"
        ));
    }
    lines
}

/// `--report-errors <factory-dir>...`: send and print, for the launcher. Exit code 0 always.
pub fn run_cli(dirs: &[String]) {
    for dir in dirs {
        for line in send_spooled(Path::new(dir)) {
            println!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_panic_becomes_one_spooled_report() {
        let dir = std::env::temp_dir().join(format!("dagi-cockpit-panic-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(spool_previous_panic(&dir, 1).is_none());
        let log: String = (0..5000).map(|i| format!("log line {i}\n")).collect();
        fs::write(dir.join(LOG_FILE), log).unwrap();
        fs::write(
            dir.join(PANIC_FILE),
            panic_text(&"panicked at x.rs:1:1:\nboom"),
        )
        .unwrap();
        let spooled = spool_previous_panic(&dir, 7).unwrap();
        assert!(!dir.join(PANIC_FILE).exists());
        let r = er::read_spooled(&spooled).unwrap();
        assert_eq!(
            (r.source.as_str(), r.step.as_str(), r.at),
            ("cockpit", "panic", 7)
        );
        assert!(r
            .error
            .starts_with("panicked at x.rs:1:1:\nboom\n\nbacktrace:"));
        assert!(r.log.starts_with("log line ") && r.log.ends_with("log line 4999\n"));
        assert!(r.log.len() <= 64 * 1024);
        fs::write(dir.join(PANIC_FILE), "  ").unwrap();
        assert!(spool_previous_panic(&dir, 8).is_none());
        assert!(!dir.join(PANIC_FILE).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
