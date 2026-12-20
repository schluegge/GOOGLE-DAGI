//! E5: the pure half of the `api` compute adapter.
//!
//! The browser adapter sends a node to an AI Mode tab; the API adapter sends the same node to an
//! Anthropic Messages or OpenAI-compatible endpoint. Everything that decides *what* is sent and
//! *what happens next* lives here, free of I/O beyond `.factory/`, so it is unit-tested and
//! mutation-tested like the rest of the core. The transport lives in the `dagi-api` crate.
//!
//! * `ComputeConfig` - `.factory/COMPUTE.json`: endpoints, API worker slots, optional API architect.
//! * `system_prompt` - role instructions plus the role's notebook sources (the API has no notebook).
//! * `compose_user_message` - the compact prompt with every pack inlined after it.
//! * `Conversation` - per-worker history, so a heal continues the thread exactly like a tab does.
//! * `openai_body` / `parse_openai` - the OpenAI-compatible wire shape.
//! * `on_failure` - requeue with back-off, fail the node, or disable a misconfigured worker.

use crate::swarm_ext::{fence_for, notebooks, roles::NotebookRole};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

/// File name of the compute configuration inside `.factory/`.
pub const CONFIG_FILE: &str = "COMPUTE.json";
/// Every API worker id starts with this, so it can never collide with a browser tab role.
pub const API_WORKER_PREFIX: &str = "api-";
/// Upper bound for `max_tokens` on any endpoint (the largest output current models allow).
pub const MAX_OUTPUT_TOKENS: u32 = 128_000;
/// Budget for the notebook sources appended to a system prompt.
pub const SYSTEM_SOURCES_BUDGET: usize = 256 * 1024;
/// Messages kept per worker conversation: the opening exchange plus the latest two exchanges.
pub const MAX_CONVERSATION_MESSAGES: usize = 6;
/// First cool-down after a retryable failure; doubles per consecutive failure.
pub const COOLDOWN_BASE_MS: u64 = 5_000;
/// Cool-down ceiling.
pub const COOLDOWN_CAP_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Anthropic Messages API (`POST /v1/messages`), through the official SDK.
    Anthropic,
    /// OpenAI-compatible Chat Completions (`POST {base_url}/chat/completions`).
    Openai,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// Accepted by vLLM, Ollama, llama.cpp, LiteLLM and most compatible servers.
    #[default]
    MaxTokens,
    /// Required by OpenAI's reasoning models, which reject `max_tokens`.
    MaxCompletionTokens,
}

impl MaxTokensField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

fn default_max_tokens() -> u32 {
    16_000
}
fn default_timeout_ms() -> u64 {
    600_000
}
fn default_max_retries() -> u32 {
    2
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub protocol: Protocol,
    /// Optional for `anthropic` (the SDK default is used); required for `openai`, including the
    /// version path, for example `https://api.example.com/v1`.
    #[serde(default)]
    pub base_url: Option<String>,
    pub model: String,
    /// Name of the environment variable that holds the key. The key itself never appears in
    /// configuration, logs or telemetry. Empty: `anthropic` falls back to the SDK's own
    /// credential chain; `openai` sends no Authorization header (local servers).
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub max_tokens_field: MaxTokensField,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// Minimum gap between two requests to this endpoint, across all of its workers.
    #[serde(default)]
    pub min_interval_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiWorker {
    /// Worker id, `api-...`. Used as the role in dispatches and journal entries.
    pub id: String,
    /// Tab-style role that decides which node kinds it takes and which instructions it gets,
    /// for example `canvas-worker-9`, `reviewer-1` or `researcher-1`.
    pub role: String,
    /// Key into `endpoints`.
    pub endpoint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    pub workers: Vec<ApiWorker>,
    /// When set, the architect runs on this endpoint instead of the architect tab.
    #[serde(default)]
    pub architect: Option<String>,
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn is_env_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Accepts `https://host[:port][/path]`, or plain `http` only for a loopback host, so a key is
/// never sent in clear text over the network. No user info, query or fragment.
pub fn check_base_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("base_url `{url}` has no scheme"))?;
    if rest.contains(['?', '#', '@', ' ']) {
        return Err(format!(
            "base_url `{url}` must not carry user info, a query or a fragment"
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(format!("base_url `{url}` has no host"));
    }
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
    match scheme {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => Err(format!(
            "base_url `{url}` uses http to a non-loopback host; use https"
        )),
        other => Err(format!("base_url scheme `{other}` is not http(s)")),
    }
}

impl Endpoint {
    pub fn validate(&self, name: &str) -> Result<(), String> {
        let at = |e: String| format!("endpoint `{name}`: {e}");
        if self.model.trim().is_empty() {
            return Err(at("model is empty".into()));
        }
        if !self.api_key_env.is_empty() && !is_env_name(&self.api_key_env) {
            return Err(at(format!(
                "api_key_env `{}` is not an environment variable name (A-Z, 0-9, _)",
                self.api_key_env
            )));
        }
        match (&self.base_url, self.protocol) {
            (Some(url), _) => check_base_url(url).map_err(at)?,
            (None, Protocol::Openai) => return Err(at("openai endpoints need a base_url".into())),
            (None, Protocol::Anthropic) => {}
        }
        if self.max_tokens == 0 || self.max_tokens > MAX_OUTPUT_TOKENS {
            return Err(at(format!(
                "max_tokens {} is outside 1..={MAX_OUTPUT_TOKENS}",
                self.max_tokens
            )));
        }
        if !(1_000..=3_600_000).contains(&self.timeout_ms) {
            return Err(at(format!(
                "timeout_ms {} is outside 1000..=3600000",
                self.timeout_ms
            )));
        }
        if self.max_retries > 10 {
            return Err(at(format!("max_retries {} exceeds 10", self.max_retries)));
        }
        Ok(())
    }
}

impl ComputeConfig {
    pub fn path(workspace: &Path) -> std::path::PathBuf {
        workspace.join(".factory").join(CONFIG_FILE)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let cfg: Self =
            serde_json::from_str(text).map_err(|e| format!("{CONFIG_FILE} is not valid: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// `Ok(None)` when the workspace has no `COMPUTE.json` (browser-only, as before E5).
    pub fn load(workspace: &Path) -> Result<Option<Self>, String> {
        match fs::read_to_string(Self::path(workspace)) {
            Ok(text) => Self::parse(&text).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{CONFIG_FILE} could not be read: {e}")),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "{CONFIG_FILE} schema_version {} is not supported (expected 1)",
                self.schema_version
            ));
        }
        for (name, ep) in &self.endpoints {
            if !is_slug(name) {
                return Err(format!(
                    "endpoint name `{name}` must be lowercase letters, digits, - or _"
                ));
            }
            ep.validate(name)?;
        }
        let mut seen = BTreeSet::new();
        for w in &self.workers {
            let suffix = w.id.strip_prefix(API_WORKER_PREFIX).unwrap_or("");
            if !is_slug(suffix) {
                return Err(format!(
                    "worker id `{}` must be `{API_WORKER_PREFIX}` followed by lowercase letters, digits, - or _",
                    w.id
                ));
            }
            if !seen.insert(w.id.as_str()) {
                return Err(format!("worker id `{}` is listed twice", w.id));
            }
            if w.role.eq_ignore_ascii_case("architect") {
                return Err(format!(
                    "worker `{}`: use the top-level `architect` field for an API architect",
                    w.id
                ));
            }
            if !takes_some_kind(&w.role) {
                return Err(format!(
                    "worker `{}`: role `{}` takes no node kind (use canvas-worker-N, reviewer-N, researcher-N or visual-qa-N)",
                    w.id, w.role
                ));
            }
            if !self.endpoints.contains_key(&w.endpoint) {
                return Err(format!(
                    "worker `{}` names unknown endpoint `{}`",
                    w.id, w.endpoint
                ));
            }
        }
        if let Some(a) = &self.architect {
            if !self.endpoints.contains_key(a) {
                return Err(format!("architect names unknown endpoint `{a}`"));
            }
        }
        Ok(())
    }

    /// The endpoint serving `worker_id` (`architect` resolves through the `architect` field).
    pub fn endpoint_for(&self, worker_id: &str) -> Option<(&str, &Endpoint)> {
        let name = if worker_id == "architect" {
            self.architect.as_deref()?
        } else {
            self.workers
                .iter()
                .find(|w| w.id == worker_id)
                .map(|w| w.endpoint.as_str())?
        };
        self.endpoints
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
    }
}

/// Whether a tab-style role takes at least one node kind (a role that takes none would idle).
fn takes_some_kind(role: &str) -> bool {
    use crate::swarm_ext::roles::{role_accepts, NodeKind};
    [
        NodeKind::Code,
        NodeKind::Test,
        NodeKind::Research,
        NodeKind::Review,
        NodeKind::Visual,
    ]
    .into_iter()
    .any(|k| role_accepts(role, k))
}

// ---------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------

/// Role instructions followed by the role's notebook sources, in name order so the prefix is
/// byte-stable between calls (prompt caching). Sources that do not fit the budget are named but
/// left out, never truncated mid-file.
pub fn system_prompt(instructions: &str, sources: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = sources.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = instructions.trim_end().to_string();
    out.push_str(
        "\n\nThere is no notebook on this channel: its sources follow below, and files that a \
         message mentions as attachments are included inline in that message.\n",
    );
    let mut budget = SYSTEM_SOURCES_BUDGET;
    let mut skipped = Vec::new();
    for (name, text) in sorted {
        if text.len() > budget {
            skipped.push(name.as_str());
            continue;
        }
        budget -= text.len();
        let fence = fence_for(text);
        out.push_str(&format!(
            "\n## Source `{name}`\n{fence}\n{}\n{fence}\n",
            text.trim_end_matches('\n')
        ));
    }
    if !skipped.is_empty() {
        out.push_str(&format!(
            "\nSources left out for size: {}\n",
            skipped.join(", ")
        ));
    }
    out
}

/// Reads `.factory/notebooks/<role>/INSTRUCTIONS.md` and `sources/*` as materialised by
/// `notebooks::materialize`, falling back to freshly generated instructions.
pub fn notebook_bundle(
    workspace: &Path,
    tab_role: &str,
    dag_schema_json: &str,
) -> (String, Vec<(String, String)>) {
    let role = NotebookRole::for_tab_role(tab_role);
    let dir = workspace
        .join(".factory")
        .join("notebooks")
        .join(role.slug());
    let instructions = fs::read_to_string(dir.join("INSTRUCTIONS.md"))
        .unwrap_or_else(|_| notebooks::instructions_for(role, dag_schema_json));
    let mut sources = Vec::new();
    if let Ok(rd) = fs::read_dir(dir.join("sources")) {
        for entry in rd.flatten() {
            let path = entry.path();
            let (Some(name), Ok(text)) = (
                path.file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string),
                fs::read_to_string(&path),
            ) else {
                continue;
            };
            sources.push((name, text));
        }
    }
    (instructions, sources)
}

/// The user turn for one dispatch. With packs, the compact prompt (which names them as
/// attachments) is followed by each pack inline; without packs, the full inline prompt is used,
/// exactly as a tab without attachment support would get it.
pub fn compose_user_message(compact: &str, inline: &str, files: &[(String, String)]) -> String {
    if files.is_empty() || compact.trim().is_empty() {
        return inline.to_string();
    }
    let mut out = compact.trim_end().to_string();
    for (name, text) in files {
        let fence = fence_for(text);
        out.push_str(&format!(
            "\n\n## Attachment `{name}`\n{fence}\n{}\n{fence}",
            text.trim_end_matches('\n')
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Requests, replies, conversations
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Speaker,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<ChatMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopKind {
    EndTurn,
    MaxTokens,
    Refusal,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub text: String,
    pub stop: StopKind,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ComputeError {
    /// Rate limit, overload, server error, timeout or connection failure.
    Retryable {
        status: Option<u16>,
        message: String,
        retry_after_ms: Option<u64>,
    },
    /// The request itself or the configuration is wrong; repeating it cannot help.
    Fatal {
        status: Option<u16>,
        message: String,
    },
}

impl ComputeError {
    pub fn message(&self) -> &str {
        match self {
            Self::Retryable { message, .. } | Self::Fatal { message, .. } => message,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Retryable { status, .. } | Self::Fatal { status, .. } => *status,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable { .. })
    }
}

/// HTTP status classes: 408, 409, 429 and every 5xx (including Anthropic's 529 overloaded)
/// are worth retrying; everything else is a fault in the request or the configuration.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || (500..=599).contains(&status)
}

pub fn status_error(status: u16, message: String, retry_after_ms: Option<u64>) -> ComputeError {
    if is_retryable_status(status) {
        ComputeError::Retryable {
            status: Some(status),
            message,
            retry_after_ms,
        }
    } else {
        ComputeError::Fatal {
            status: Some(status),
            message,
        }
    }
}

/// `Retry-After` in whole seconds (the HTTP-date form is ignored), capped at the cool-down cap.
pub fn parse_retry_after(value: Option<&str>) -> Option<u64> {
    let secs: u64 = value?.trim().parse().ok()?;
    Some(secs.saturating_mul(1000).min(COOLDOWN_CAP_MS))
}

/// Delay before in-call retry `attempt` (0-based): the server's `Retry-After` when given,
/// otherwise 500 ms doubling, capped at 30 s.
pub fn retry_delay_ms(attempt: u32, retry_after_ms: Option<u64>) -> u64 {
    retry_after_ms.unwrap_or_else(|| 500u64.saturating_mul(1u64 << attempt.min(16)).min(30_000))
}

/// One worker's thread with the model. A fresh dispatch starts over; a heal (`fresh = false`)
/// continues after the model's own failed attempt, like the same-thread heal in a tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conversation {
    messages: Vec<ChatMessage>,
}

impl Conversation {
    /// Adds the next user turn and returns the messages to send.
    pub fn begin(&mut self, fresh: bool, user: String) -> Vec<ChatMessage> {
        if fresh || self.messages.last().map(|m| m.role) != Some(Speaker::Assistant) {
            self.messages.clear();
        }
        self.messages.push(ChatMessage {
            role: Speaker::User,
            text: user,
        });
        self.trim();
        self.messages.clone()
    }

    pub fn record_reply(&mut self, text: &str) {
        if self.messages.last().map(|m| m.role) == Some(Speaker::User) {
            self.messages.push(ChatMessage {
                role: Speaker::Assistant,
                text: text.to_string(),
            });
        }
    }

    /// The call failed: drop the unanswered user turn so the history still alternates.
    pub fn abandon(&mut self) {
        if self.messages.last().map(|m| m.role) == Some(Speaker::User) {
            self.messages.pop();
        }
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Keeps the opening exchange (the task) and the most recent turns, dropping whole
    /// exchanges from the middle so the list still starts with a user turn and alternates.
    fn trim(&mut self) {
        while self.messages.len() > MAX_CONVERSATION_MESSAGES {
            self.messages.drain(2..4);
        }
    }
}

/// OpenAI-compatible Chat Completions body.
pub fn openai_body(endpoint: &Endpoint, req: &ChatRequest) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": req.system })];
    for m in &req.messages {
        let role = match m.role {
            Speaker::User => "user",
            Speaker::Assistant => "assistant",
        };
        messages.push(json!({ "role": role, "content": m.text }));
    }
    let mut body = json!({
        "model": endpoint.model,
        "messages": messages,
        "stream": false,
    });
    body[endpoint.max_tokens_field.as_str()] = json!(endpoint.max_tokens);
    body
}

/// Chat Completions URL: `base_url` already ends in the version path (`.../v1`).
pub fn openai_url(base_url: &str) -> String {
    format!("{}/chat/completions", base_url.trim_end_matches('/'))
}

fn error_text(body: &Value, raw: &str) -> String {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| raw.chars().take(300).collect())
}

/// Parses an OpenAI-compatible reply (`status` is the HTTP status, `retry_after` the header).
pub fn parse_openai(
    status: u16,
    raw: &str,
    retry_after: Option<&str>,
) -> Result<Completion, ComputeError> {
    let body: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    if !(200..=299).contains(&status) {
        return Err(status_error(
            status,
            format!("HTTP {status}: {}", error_text(&body, raw)),
            parse_retry_after(retry_after),
        ));
    }
    let choice = body
        .pointer("/choices/0")
        .ok_or_else(|| ComputeError::Fatal {
            status: Some(status),
            message: format!("reply has no choices: {}", error_text(&body, raw)),
        })?;
    let content = choice.pointer("/message/content");
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    let refusal = choice
        .pointer("/message/refusal")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty());
    let stop = match (refusal, choice.get("finish_reason").and_then(Value::as_str)) {
        (Some(_), _) | (_, Some("content_filter")) => StopKind::Refusal,
        (_, Some("length")) => StopKind::MaxTokens,
        (_, Some("stop")) | (_, None) => StopKind::EndTurn,
        (_, Some(other)) => StopKind::Other(other.to_string()),
    };
    let tokens = |k: &str| body.pointer(k).and_then(Value::as_u64).unwrap_or(0);
    Ok(Completion {
        text: refusal.map(str::to_string).unwrap_or(text),
        stop,
        input_tokens: tokens("/usage/prompt_tokens"),
        output_tokens: tokens("/usage/completion_tokens"),
    })
}

// ---------------------------------------------------------------------------
// What the scheduler does with a result
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Hand the text to the gates as if a tab had captured it.
    Deliver(String),
    /// Put the node back to Pending and rest the worker for this long.
    Requeue { cooldown_ms: u64 },
    /// The node cannot succeed with this request: mark it Failed with this reason.
    FailNode(String),
    /// The worker is misconfigured (bad key, unknown model, wrong URL): stop using it.
    DisableWorker(String),
}

pub fn cooldown_ms(consecutive_failures: u32) -> u64 {
    let n = consecutive_failures.max(1) - 1;
    COOLDOWN_BASE_MS
        .saturating_mul(1u64 << n.min(16))
        .min(COOLDOWN_CAP_MS)
}

/// Decides what a finished call means. A reply cut off at `max_tokens` is still delivered:
/// the gates reject it and the normal heal loop asks again with the error in hand.
pub fn outcome(result: &Result<Completion, ComputeError>, consecutive_failures: u32) -> Outcome {
    match result {
        Ok(c) if c.stop == StopKind::Refusal => {
            Outcome::FailNode(format!("model refused: {}", c.text.trim()))
        }
        Ok(c) if c.text.trim().is_empty() => Outcome::Requeue {
            cooldown_ms: cooldown_ms(consecutive_failures),
        },
        Ok(c) => Outcome::Deliver(c.text.clone()),
        Err(ComputeError::Retryable { retry_after_ms, .. }) => Outcome::Requeue {
            cooldown_ms: cooldown_ms(consecutive_failures).max(retry_after_ms.unwrap_or(0)),
        },
        Err(ComputeError::Fatal {
            status: Some(400 | 413 | 422),
            message,
        }) => Outcome::FailNode(message.clone()),
        Err(ComputeError::Fatal { message, .. }) => Outcome::DisableWorker(message.clone()),
    }
}

/// Per-endpoint pacing: may a request start at `now_ms` given the previous start?
pub fn pace_ready(last_start_ms: Option<u64>, now_ms: u64, min_interval_ms: u64) -> bool {
    last_start_ms.is_none_or(|last| now_ms.saturating_sub(last) >= min_interval_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_json() -> Value {
        json!({
            "schema_version": 1,
            "endpoints": {
                "claude": { "protocol": "anthropic", "model": "claude-opus-5-5", "api_key_env": "ANTHROPIC_API_KEY" },
                "local": { "protocol": "openai", "base_url": "http://127.0.0.1:11434/v1", "model": "qwen3-coder" }
            },
            "workers": [
                { "id": "api-reviewer-1", "role": "reviewer-1", "endpoint": "claude" },
                { "id": "api-worker-1", "role": "canvas-worker-9", "endpoint": "local" }
            ],
            "architect": "claude"
        })
    }

    fn parse(v: &Value) -> Result<ComputeConfig, String> {
        ComputeConfig::parse(&v.to_string())
    }

    #[test]
    fn config_parses_with_defaults_and_resolves_endpoints() {
        let cfg = parse(&cfg_json()).unwrap();
        let (name, ep) = cfg.endpoint_for("api-reviewer-1").unwrap();
        assert_eq!(name, "claude");
        assert_eq!(ep.protocol, Protocol::Anthropic);
        assert_eq!(ep.max_tokens, 16_000);
        assert_eq!(ep.timeout_ms, 600_000);
        assert_eq!(ep.max_retries, 2);
        assert_eq!(ep.min_interval_ms, 0);
        assert_eq!(ep.max_tokens_field, MaxTokensField::MaxTokens);
        assert_eq!(cfg.endpoint_for("architect").unwrap().0, "claude");
        assert_eq!(cfg.endpoint_for("api-worker-1").unwrap().0, "local");
        assert!(cfg.endpoint_for("worker-1").is_none());
    }

    #[test]
    fn no_architect_field_keeps_the_architect_on_its_tab() {
        let mut v = cfg_json();
        v.as_object_mut().unwrap().remove("architect");
        assert!(parse(&v).unwrap().endpoint_for("architect").is_none());
    }

    #[test]
    fn missing_file_means_browser_only() {
        let dir = std::env::temp_dir().join(format!("dagi-compute-none-{}", std::process::id()));
        fs::create_dir_all(dir.join(".factory")).unwrap();
        assert_eq!(ComputeConfig::load(&dir).unwrap(), None);
        fs::write(ComputeConfig::path(&dir), cfg_json().to_string()).unwrap();
        assert!(ComputeConfig::load(&dir).unwrap().is_some());
        fs::write(ComputeConfig::path(&dir), "{").unwrap();
        assert!(ComputeConfig::load(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    type Mutation = Box<dyn Fn(&mut Value)>;

    #[test]
    fn config_rejects_each_invalid_field() {
        let cases: Vec<(&str, Mutation)> = vec![
            (
                "schema_version",
                Box::new(|v| v["schema_version"] = json!(2)),
            ),
            (
                "unknown field",
                Box::new(|v| v["endpoints"]["claude"]["apikey"] = json!("sk-x")),
            ),
            (
                "empty model",
                Box::new(|v| v["endpoints"]["claude"]["model"] = json!(" ")),
            ),
            (
                "env name",
                Box::new(|v| v["endpoints"]["claude"]["api_key_env"] = json!("sk-ant-123")),
            ),
            (
                "env lowercase",
                Box::new(|v| v["endpoints"]["claude"]["api_key_env"] = json!("key")),
            ),
            (
                "openai without url",
                Box::new(|v| {
                    v["endpoints"]["local"]
                        .as_object_mut()
                        .unwrap()
                        .remove("base_url");
                }),
            ),
            (
                "http remote",
                Box::new(|v| v["endpoints"]["local"]["base_url"] = json!("http://example.com/v1")),
            ),
            (
                "max_tokens 0",
                Box::new(|v| v["endpoints"]["claude"]["max_tokens"] = json!(0)),
            ),
            (
                "max_tokens big",
                Box::new(|v| v["endpoints"]["claude"]["max_tokens"] = json!(128_001)),
            ),
            (
                "timeout low",
                Box::new(|v| v["endpoints"]["claude"]["timeout_ms"] = json!(999)),
            ),
            (
                "timeout high",
                Box::new(|v| v["endpoints"]["claude"]["timeout_ms"] = json!(3_600_001)),
            ),
            (
                "retries",
                Box::new(|v| v["endpoints"]["claude"]["max_retries"] = json!(11)),
            ),
            (
                "endpoint name",
                Box::new(|v| {
                    let e = v["endpoints"]["claude"].clone();
                    v["endpoints"]["Bad Name"] = e;
                }),
            ),
            (
                "worker prefix",
                Box::new(|v| v["workers"][0]["id"] = json!("reviewer-1")),
            ),
            (
                "worker bare prefix",
                Box::new(|v| v["workers"][0]["id"] = json!("api-")),
            ),
            (
                "duplicate",
                Box::new(|v| v["workers"][1]["id"] = json!("api-reviewer-1")),
            ),
            (
                "architect role",
                Box::new(|v| v["workers"][0]["role"] = json!("architect")),
            ),
            (
                "idle role",
                Box::new(|v| v["workers"][0]["role"] = json!("provisioner")),
            ),
            (
                "unknown endpoint",
                Box::new(|v| v["workers"][0]["endpoint"] = json!("nope")),
            ),
            (
                "architect endpoint",
                Box::new(|v| v["architect"] = json!("nope")),
            ),
        ];
        for (label, mutate) in cases {
            let mut v = cfg_json();
            mutate(&mut v);
            assert!(parse(&v).is_err(), "{label} should be rejected");
        }
    }

    #[test]
    fn config_accepts_boundary_values() {
        let mut v = cfg_json();
        v["endpoints"]["claude"]["max_tokens"] = json!(128_000);
        v["endpoints"]["claude"]["timeout_ms"] = json!(1_000);
        v["endpoints"]["claude"]["max_retries"] = json!(10);
        v["endpoints"]["local"]["timeout_ms"] = json!(3_600_000);
        v["endpoints"]["local"]["max_tokens"] = json!(1);
        v["endpoints"]["local"]["api_key_env"] = json!("_LOCAL_KEY_2");
        assert!(parse(&v).is_ok());
    }

    #[test]
    fn base_url_rules() {
        for ok in [
            "https://api.anthropic.com",
            "https://api.example.com:8443/v1",
            "http://127.0.0.1:11434/v1",
            "http://localhost:8000/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(check_base_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "api.example.com/v1",
            "ftp://example.com",
            "http://10.0.0.5/v1",
            "http://127.0.0.2/v1",
            "https://user:pw@example.com/v1",
            "https://example.com/v1?key=1",
            "https://example.com/v1#x",
            "https:///v1",
            "http://[::2]/v1",
        ] {
            assert!(check_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn system_prompt_is_stable_ordered_and_budgeted() {
        let a = system_prompt(
            "ROLE: WORKER.\n",
            &[
                ("b.md".into(), "beta".into()),
                ("a.md".into(), "alpha".into()),
            ],
        );
        let b = system_prompt(
            "ROLE: WORKER.\n",
            &[
                ("a.md".into(), "alpha".into()),
                ("b.md".into(), "beta".into()),
            ],
        );
        assert_eq!(a, b);
        assert!(a.starts_with("ROLE: WORKER."));
        assert!(a.find("`a.md`").unwrap() < a.find("`b.md`").unwrap());
        assert!(a.contains("no notebook"));
        let big = "x".repeat(SYSTEM_SOURCES_BUDGET + 1);
        let c = system_prompt(
            "R",
            &[("huge.md".into(), big), ("small.md".into(), "s".into())],
        );
        assert!(c.contains("Sources left out for size: huge.md"));
        assert!(c.contains("`small.md`"));
        assert!(!c.contains("xxxxxxxxxx"));
        let exact = "y".repeat(SYSTEM_SOURCES_BUDGET);
        let d = system_prompt("R", &[("exact.md".into(), exact)]);
        assert!(!d.contains("left out"));
    }

    #[test]
    fn notebook_bundle_reads_materialized_files_or_falls_back() {
        let dir = std::env::temp_dir().join(format!("dagi-compute-nb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (instr, sources) = notebook_bundle(&dir, "reviewer-1", "{}");
        assert!(instr.contains("ROLE: REVIEWER"));
        assert!(sources.is_empty());
        let src = dir.join(".factory/notebooks/reviewer/sources");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            dir.join(".factory/notebooks/reviewer/INSTRUCTIONS.md"),
            "custom",
        )
        .unwrap();
        fs::write(src.join("LESSONS.md"), "lesson one").unwrap();
        let (instr, sources) = notebook_bundle(&dir, "reviewer-1", "{}");
        assert_eq!(instr, "custom");
        assert_eq!(
            sources,
            vec![("LESSONS.md".to_string(), "lesson one".to_string())]
        );
        let (worker, _) = notebook_bundle(&dir, "canvas-worker-9", "{}");
        assert!(worker.contains("ROLE: WORKER"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_message_inlines_packs_with_safe_fences() {
        let files = vec![("CONTEXT_n1.md".to_string(), "has ``` inside\n".to_string())];
        let m = compose_user_message("Use CONTEXT_n1.md", "FULL INLINE", &files);
        assert!(m.starts_with("Use CONTEXT_n1.md"));
        assert!(m.contains("## Attachment `CONTEXT_n1.md`\n````\nhas ``` inside\n````"));
        assert!(!m.contains("FULL INLINE"));
        assert_eq!(
            compose_user_message("Use it", "FULL INLINE", &[]),
            "FULL INLINE"
        );
        assert_eq!(
            compose_user_message(" ", "FULL INLINE", &files),
            "FULL INLINE"
        );
    }

    #[test]
    fn conversation_continues_heals_and_restarts_fresh() {
        let mut c = Conversation::default();
        assert!(c.is_empty());
        let first = c.begin(true, "task".into());
        assert_eq!(first.len(), 1);
        c.record_reply("attempt 1");
        let heal = c.begin(false, "heal 1".into());
        assert_eq!(
            heal.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["task", "attempt 1", "heal 1"]
        );
        assert_eq!(heal[1].role, Speaker::Assistant);
        c.record_reply("attempt 2");
        let fresh = c.begin(true, "next task".into());
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].text, "next task");
    }

    #[test]
    fn conversation_abandons_failed_turns_and_never_double_replies() {
        let mut c = Conversation::default();
        c.begin(true, "task".into());
        c.abandon();
        assert!(c.is_empty());
        c.abandon();
        assert!(c.is_empty());
        c.begin(true, "task".into());
        c.record_reply("a");
        c.record_reply("b");
        assert_eq!(c.len(), 2);
        // A heal after a failed call (no reply to continue from) starts over.
        let mut d = Conversation::default();
        d.begin(true, "task".into());
        let again = d.begin(false, "heal".into());
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn conversation_trims_middle_exchanges() {
        let mut c = Conversation::default();
        c.begin(true, "task".into());
        c.record_reply("r0");
        for i in 1..=5 {
            c.begin(false, format!("heal {i}"));
            c.record_reply(&format!("r{i}"));
        }
        let sent = c.begin(false, "heal 6".into());
        assert!(sent.len() <= MAX_CONVERSATION_MESSAGES);
        assert_eq!(sent[0].text, "task");
        assert_eq!(sent[1].text, "r0");
        assert_eq!(sent.last().unwrap().text, "heal 6");
        for (i, m) in sent.iter().enumerate() {
            let want = if i % 2 == 0 {
                Speaker::User
            } else {
                Speaker::Assistant
            };
            assert_eq!(m.role, want, "turns must alternate");
        }
    }

    fn openai_ep() -> Endpoint {
        parse(&cfg_json()).unwrap().endpoints["local"].clone()
    }

    #[test]
    fn openai_body_shape() {
        let req = ChatRequest {
            system: "SYS".into(),
            messages: vec![
                ChatMessage {
                    role: Speaker::User,
                    text: "u".into(),
                },
                ChatMessage {
                    role: Speaker::Assistant,
                    text: "a".into(),
                },
            ],
        };
        let mut ep = openai_ep();
        let body = openai_body(&ep, &req);
        assert_eq!(body["model"], "qwen3-coder");
        assert_eq!(body["max_tokens"], 16_000);
        assert_eq!(body["stream"], false);
        assert_eq!(
            body["messages"][0],
            json!({ "role": "system", "content": "SYS" })
        );
        assert_eq!(
            body["messages"][1],
            json!({ "role": "user", "content": "u" })
        );
        assert_eq!(
            body["messages"][2],
            json!({ "role": "assistant", "content": "a" })
        );
        ep.max_tokens_field = MaxTokensField::MaxCompletionTokens;
        let body = openai_body(&ep, &req);
        assert_eq!(body["max_completion_tokens"], 16_000);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(
            openai_url("http://127.0.0.1:1/v1/"),
            "http://127.0.0.1:1/v1/chat/completions"
        );
    }

    #[test]
    fn openai_reply_parsing() {
        let ok = json!({
            "choices": [{ "message": { "role": "assistant", "content": "hello" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 11, "completion_tokens": 7 }
        });
        let c = parse_openai(200, &ok.to_string(), None).unwrap();
        assert_eq!(
            (c.text.as_str(), c.input_tokens, c.output_tokens),
            ("hello", 11, 7)
        );
        assert_eq!(c.stop, StopKind::EndTurn);

        let parts = json!({ "choices": [{ "message": { "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] }, "finish_reason": "length" }] });
        let c = parse_openai(200, &parts.to_string(), None).unwrap();
        assert_eq!(
            (c.text.as_str(), c.stop.clone(), c.input_tokens),
            ("ab", StopKind::MaxTokens, 0)
        );

        let refused = json!({ "choices": [{ "message": { "content": null, "refusal": "no" }, "finish_reason": "stop" }] });
        let c = parse_openai(200, &refused.to_string(), None).unwrap();
        assert_eq!((c.text.as_str(), c.stop), ("no", StopKind::Refusal));
        let filtered = json!({ "choices": [{ "message": { "content": "" }, "finish_reason": "content_filter" }] });
        assert_eq!(
            parse_openai(200, &filtered.to_string(), None).unwrap().stop,
            StopKind::Refusal
        );
        let odd = json!({ "choices": [{ "message": { "content": "x" }, "finish_reason": "tool_calls" }] });
        assert_eq!(
            parse_openai(200, &odd.to_string(), None).unwrap().stop,
            StopKind::Other("tool_calls".into())
        );
        let none = json!({ "choices": [{ "message": { "content": "x" } }] });
        assert_eq!(
            parse_openai(200, &none.to_string(), None).unwrap().stop,
            StopKind::EndTurn
        );
    }

    #[test]
    fn openai_error_classification() {
        let limited =
            parse_openai(429, r#"{"error":{"message":"slow down"}}"#, Some("7")).unwrap_err();
        assert_eq!(
            limited,
            ComputeError::Retryable {
                status: Some(429),
                message: "HTTP 429: slow down".into(),
                retry_after_ms: Some(7_000)
            }
        );
        assert!(limited.is_retryable());
        assert_eq!(limited.status(), Some(429));
        assert_eq!(limited.message(), "HTTP 429: slow down");
        let auth = parse_openai(401, "denied", None).unwrap_err();
        assert_eq!(
            auth,
            ComputeError::Fatal {
                status: Some(401),
                message: "HTTP 401: denied".into()
            }
        );
        assert!(!auth.is_retryable());
        assert!(parse_openai(503, "", None).unwrap_err().is_retryable());
        assert!(parse_openai(200, "{}", None)
            .unwrap_err()
            .message()
            .contains("no choices"));
        assert!(parse_openai(299, r#"{"choices":[{"message":{"content":"ok"}}]}"#, None).is_ok());
        assert!(parse_openai(300, "", None).is_err());
        assert!(parse_openai(199, "", None).is_err());
    }

    #[test]
    fn retryable_status_table() {
        for s in [408, 409, 429, 500, 502, 529, 599] {
            assert!(is_retryable_status(s), "{s}");
        }
        for s in [400, 401, 403, 404, 413, 422, 499, 600] {
            assert!(!is_retryable_status(s), "{s}");
        }
    }

    #[test]
    fn retry_after_and_delays() {
        assert_eq!(parse_retry_after(Some(" 3 ")), Some(3_000));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("100000")), Some(COOLDOWN_CAP_MS));
        assert_eq!(retry_delay_ms(0, None), 500);
        assert_eq!(retry_delay_ms(1, None), 1_000);
        assert_eq!(retry_delay_ms(3, None), 4_000);
        assert_eq!(retry_delay_ms(10, None), 30_000);
        assert_eq!(retry_delay_ms(60, None), 30_000);
        assert_eq!(retry_delay_ms(2, Some(9_000)), 9_000);
    }

    fn done(text: &str, stop: StopKind) -> Result<Completion, ComputeError> {
        Ok(Completion {
            text: text.into(),
            stop,
            input_tokens: 1,
            output_tokens: 1,
        })
    }

    #[test]
    fn outcomes_for_each_result() {
        assert_eq!(
            outcome(&done("code", StopKind::EndTurn), 0),
            Outcome::Deliver("code".into())
        );
        assert_eq!(
            outcome(&done("cut", StopKind::MaxTokens), 0),
            Outcome::Deliver("cut".into())
        );
        assert_eq!(
            outcome(&done(" no ", StopKind::Refusal), 0),
            Outcome::FailNode("model refused: no".into())
        );
        assert_eq!(
            outcome(&done("  ", StopKind::EndTurn), 1),
            Outcome::Requeue { cooldown_ms: 5_000 }
        );
        let busy = Err(ComputeError::Retryable {
            status: Some(529),
            message: "overloaded".into(),
            retry_after_ms: None,
        });
        assert_eq!(
            outcome(&busy, 2),
            Outcome::Requeue {
                cooldown_ms: 10_000
            }
        );
        let told = Err(ComputeError::Retryable {
            status: Some(429),
            message: "rl".into(),
            retry_after_ms: Some(60_000),
        });
        assert_eq!(
            outcome(&told, 1),
            Outcome::Requeue {
                cooldown_ms: 60_000
            }
        );
        for s in [400, 413, 422] {
            let e = Err(ComputeError::Fatal {
                status: Some(s),
                message: "too long".into(),
            });
            assert_eq!(outcome(&e, 1), Outcome::FailNode("too long".into()));
        }
        for s in [Some(401), Some(403), Some(404), None] {
            let e = Err(ComputeError::Fatal {
                status: s,
                message: "bad key".into(),
            });
            assert_eq!(outcome(&e, 1), Outcome::DisableWorker("bad key".into()));
        }
    }

    #[test]
    fn cooldown_doubles_and_caps() {
        assert_eq!(cooldown_ms(0), 5_000);
        assert_eq!(cooldown_ms(1), 5_000);
        assert_eq!(cooldown_ms(2), 10_000);
        assert_eq!(cooldown_ms(3), 20_000);
        assert_eq!(cooldown_ms(7), 300_000);
        assert_eq!(cooldown_ms(40), 300_000);
    }

    #[test]
    fn pacing_gate() {
        assert!(pace_ready(None, 0, 1_000));
        assert!(!pace_ready(Some(500), 1_499, 1_000));
        assert!(pace_ready(Some(500), 1_500, 1_000));
        assert!(pace_ready(Some(500), 500, 0));
        assert!(pace_ready(Some(2_000), 1_000, 0));
    }
}
