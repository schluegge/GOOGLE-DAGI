//! Prints the Rust-side defaults that the extension mirrors, for tools/ci/check-consistency.mjs.
use dagi_core::swarm_ext::selectors;

fn main() {
    let out = serde_json::json!({ "selectorRegistry": selectors::default_registry() });
    println!("{out}");
}
