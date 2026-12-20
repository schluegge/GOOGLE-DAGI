//! `dagi-report <factory-dir>...`: sends the spooled error reports of each `.factory/` directory
//! to GitHub (see `docs/ERROR_REPORTS.md`). The launcher runs it after a failure; it builds
//! without the GPUI cockpit, so it works even when the cockpit itself does not compile.
//!
//! Always exits 0 when the arguments are valid: reporting must never turn into a second failure.

use dagi_api::report::{flush, now_secs, process_redactor};
use std::path::PathBuf;

fn main() {
    let dirs: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if dirs.is_empty() {
        eprintln!("usage: dagi-report <factory-dir>...");
        std::process::exit(2);
    }
    for dir in dirs {
        let out = flush(
            &dir,
            env!("CARGO_PKG_REPOSITORY"),
            &process_redactor(&dir),
            now_secs(),
        );
        println!("error reports ({}): {}", dir.display(), out.summary());
        if let Some(link) = out.link {
            println!(
                "To file the newest one now, open this link in a browser signed in to GitHub:"
            );
            println!("{link}");
        }
    }
}
