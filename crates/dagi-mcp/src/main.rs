//! `dagi-mcp [workspace] [--evidence-dir <dir>]...`: the cockpit MCP server over stdio.
//! `dagi-cockpit --mcp [workspace] [--evidence-dir <dir>]...` runs the same server from the
//! installed cockpit binary.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (ws, evidence_dirs) = dagi_mcp::parse_args(&args);
    if let Err(e) = dagi_mcp::run_stdio(&ws, &evidence_dirs) {
        eprintln!("dagi-mcp: {e}");
        std::process::exit(1);
    }
}
