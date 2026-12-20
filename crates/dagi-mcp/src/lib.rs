//! E8: the cockpit's MCP server. A supervisor (any MCP client) launches it over stdio, reads the
//! run and files findings, sealed tests and instruction proposals. See
//! docs/SUPERVISED_FACTORY.md section 4 for the contract.

pub mod factory;
pub mod server;
#[cfg(test)]
mod tests;

use rmcp::ServiceExt;
use std::path::{Path, PathBuf};

/// Serves `workspace` over stdin/stdout until the client disconnects. Nothing else may write to
/// stdout while this runs.
pub fn run_stdio(workspace: &Path, evidence_dirs: &[PathBuf]) -> Result<(), String> {
    let factory = factory::Factory::new(workspace, evidence_dirs)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(async move {
        let service = server::CockpitMcp::new(factory)
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| format!("MCP initialize: {e}"))?;
        service
            .waiting()
            .await
            .map(|_| ())
            .map_err(|e| format!("MCP server: {e}"))
    })
}

/// Parses `[workspace] [--evidence-dir <dir>]...` (other `--flags` ignored) into the workspace
/// (default `.`) and the evidence directories, which also come from the `DAGI_MCP_EVIDENCE_DIRS`
/// environment variable (a platform path list).
pub fn parse_args(args: &[String]) -> (PathBuf, Vec<PathBuf>) {
    let mut workspace = None;
    let mut dirs = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--evidence-dir" {
            if let Some(d) = it.next() {
                dirs.push(PathBuf::from(d));
            }
        } else if !a.starts_with("--") && workspace.is_none() {
            workspace = Some(PathBuf::from(a));
        }
    }
    if let Some(v) = std::env::var_os("DAGI_MCP_EVIDENCE_DIRS") {
        dirs.extend(std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()));
    }
    (workspace.unwrap_or_else(|| PathBuf::from(".")), dirs)
}
