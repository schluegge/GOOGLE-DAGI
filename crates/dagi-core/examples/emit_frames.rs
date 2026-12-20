//! Emits the exact native-messaging frames the cockpit would send for one dispatch,
//! as a JSON array on stdout. Used by tests/background.test.mjs to prove that the
//! Rust chunker and the extension's reassembler agree byte-for-byte.
use dagi_core::swarm_ext::{packs, store::AttachmentStore, wire};
use std::path::PathBuf;

fn main() -> Result<(), String> {
    let ws: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("usage: emit_frames <workspace-dir>")?;
    let store = AttachmentStore::open(&ws)?;
    let pack = packs::build_context_pack("n1", "src/lib.rs", "Write a lib.", &[], &[]);
    let ctx = store.put_text("CONTEXT_n1.md", &pack)?;
    // 1.6 MB pseudo-random PNG payload forces 3 chunks with non-multiple-of-3 boundaries.
    let mut x: u32 = 0x1234_5678;
    let big: Vec<u8> = (0..1_600_000)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect();
    let shot = store.put_png("screen.png", big)?;
    let compact = packs::compact_node_prompt("n1", "src/lib.rs", "CONTEXT_n1.md");
    let frames = wire::build_dispatch_frames("n1-42", &compact, true, &[ctx, shot]);
    println!(
        "{}",
        serde_json::to_string(&frames).map_err(|e| e.to_string())?
    );
    Ok(())
}
