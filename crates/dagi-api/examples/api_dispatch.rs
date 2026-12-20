//! Runs a sequence of node dispatches through the API adapter exactly as the cockpit does
//! (system prompt from the role's notebook, packs inlined, heals continuing the conversation,
//! `compute::outcome` deciding what happens next) and prints one JSON result per dispatch.
//! Used by tests/js/api-adapter.test.mjs against a recorded-response mock server.
//!
//! Usage: api_dispatch <job.json>
//!
//! ```json
//! { "endpoint": { "protocol": "openai", "base_url": "http://127.0.0.1:8080/v1", "model": "m" },
//!   "workspace": "/tmp/ws", "tab_role": "canvas-worker-1",
//!   "dispatches": [ { "fresh": true, "compact": "Use CONTEXT_n1.md", "inline": "full prompt",
//!                     "files": [["CONTEXT_n1.md", "..."]] } ] }
//! ```
use dagi_core::compute::{self, ChatRequest, ComputeError, Conversation, Endpoint, Outcome};
use serde_json::{json, Value};
use std::path::PathBuf;

fn files_of(d: &Value) -> Vec<(String, String)> {
    d.get("files")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|pair| {
                    Some((
                        pair.get(0)?.as_str()?.to_string(),
                        pair.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn text_of<'a>(d: &'a Value, key: &str) -> &'a str {
    d.get(key).and_then(Value::as_str).unwrap_or("")
}

fn main() -> Result<(), String> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: api_dispatch <job.json>")?;
    let job: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?)
            .map_err(|e| format!("{path}: {e}"))?;
    let endpoint: Endpoint =
        serde_json::from_value(job["endpoint"].clone()).map_err(|e| format!("endpoint: {e}"))?;
    let workspace = PathBuf::from(text_of(&job, "workspace"));
    let tab_role = text_of(&job, "tab_role");
    let (instructions, sources) = compute::notebook_bundle(&workspace, tab_role, "{}");
    let system = compute::system_prompt(&instructions, &sources);

    let port = compute_port(&endpoint);
    let mut conversation = Conversation::default();
    let mut failures = 0u32;
    let mut results = Vec::new();
    for d in job["dispatches"].as_array().cloned().unwrap_or_default() {
        let user = compute::compose_user_message(
            text_of(&d, "compact"),
            text_of(&d, "inline"),
            &files_of(&d),
        );
        let fresh = d.get("fresh").and_then(Value::as_bool).unwrap_or(true);
        let messages = conversation.begin(fresh, user);
        let result = match &port {
            Ok(p) => p.complete(&ChatRequest {
                system: system.clone(),
                messages,
            }),
            Err(e) => Err(e.clone()),
        };
        match &result {
            Ok(c) => {
                conversation.record_reply(&c.text);
                failures = 0;
            }
            Err(_) => {
                conversation.abandon();
                failures += 1;
            }
        }
        let outcome = match compute::outcome(&result, failures.max(1)) {
            Outcome::Deliver(t) => json!({ "kind": "deliver", "text": t }),
            Outcome::Requeue { cooldown_ms } => {
                json!({ "kind": "requeue", "cooldownMs": cooldown_ms })
            }
            Outcome::FailNode(r) => json!({ "kind": "fail_node", "reason": r }),
            Outcome::DisableWorker(r) => json!({ "kind": "disable_worker", "reason": r }),
        };
        results.push(json!({
            "outcome": outcome,
            "completion": result.as_ref().ok(),
            "error": result.as_ref().err(),
        }));
    }
    println!("{}", Value::Array(results));
    Ok(())
}

fn compute_port(endpoint: &Endpoint) -> Result<Box<dyn dagi_api::ComputePort>, ComputeError> {
    dagi_api::connect(endpoint)
}
