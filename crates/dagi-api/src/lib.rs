//! E5 transport: one blocking `ComputePort` over two wire protocols.
//!
//! * `anthropic` endpoints go through the official Anthropic Rust SDK (`anthropic` crate), which
//!   owns authentication, retries with back-off and `Retry-After`, and error typing.
//! * `openai` endpoints are OpenAI-compatible Chat Completions servers (vLLM, Ollama, llama.cpp,
//!   LiteLLM, hosted gateways). The request and reply shapes come from `dagi_core::compute`.
//!
//! The cockpit runs each call on its own thread, so the port is blocking: every port owns a
//! small current-thread Tokio runtime. Nothing here decides what a result means for the DAG;
//! that is `dagi_core::compute::outcome`.

use anthropic::types::beta::messages::{
    BetaCacheControlEphemeral, BetaContentBlock, BetaFallbacksParam, BetaMessageParam,
    BetaStopReason, BetaTextBlockParam, MessageCreateParams,
};
use anthropic::{CallError, ClientBuilder};
use dagi_core::compute::{
    self, ChatRequest, Completion, ComputeError, Endpoint, Protocol, Speaker, StopKind,
};
use std::time::Duration;
use tokio::runtime::Runtime;

pub mod github;
pub mod report;

#[cfg(any(test, feature = "mock"))]
pub mod mock;

/// Beta flag for server-side refusal fallbacks on the Anthropic Messages API.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// Models that accept `fallbacks: "default"`; other models get the plain request.
const FALLBACK_MODELS: [&str; 5] = [
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-sonnet-5-5",
];

/// A compute endpoint the scheduler can send one request to and wait for the reply.
pub trait ComputePort: Send + Sync {
    fn complete(&self, req: &ChatRequest) -> Result<Completion, ComputeError>;
}

fn setup_error(message: String) -> ComputeError {
    ComputeError::Fatal {
        status: None,
        message,
    }
}

/// Reads the key named by `api_key_env`. `Ok(None)` when no variable is configured.
pub fn resolve_key(endpoint: &Endpoint) -> Result<Option<String>, ComputeError> {
    if endpoint.api_key_env.is_empty() {
        return Ok(None);
    }
    match std::env::var(&endpoint.api_key_env) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_string())),
        _ => Err(setup_error(format!(
            "environment variable {} is not set",
            endpoint.api_key_env
        ))),
    }
}

/// Loopback endpoints bypass any HTTP(S)_PROXY from the environment.
fn is_loopback(base_url: Option<&str>) -> bool {
    base_url.is_some_and(|u| {
        let rest = u.split_once("://").map_or(u, |(_, r)| r);
        rest.starts_with("127.0.0.1") || rest.starts_with("localhost") || rest.starts_with("[::1]")
    })
}

fn runtime() -> Result<Runtime, ComputeError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| setup_error(format!("async runtime: {e}")))
}

/// Builds the port for `endpoint`, after validating it again (a port is never built from an
/// unchecked configuration).
pub fn connect(endpoint: &Endpoint) -> Result<Box<dyn ComputePort>, ComputeError> {
    endpoint.validate("connect").map_err(setup_error)?;
    let key = resolve_key(endpoint)?;
    match endpoint.protocol {
        Protocol::Anthropic => Ok(Box::new(AnthropicPort::new(endpoint, key)?)),
        Protocol::Openai => Ok(Box::new(OpenAiPort::new(endpoint, key)?)),
    }
}

// ---------------------------------------------------------------------------
// Anthropic Messages, through the official SDK
// ---------------------------------------------------------------------------

struct AnthropicPort {
    rt: Runtime,
    client: anthropic::Client,
    model: String,
    max_tokens: u32,
    fallbacks: bool,
}

impl AnthropicPort {
    fn new(endpoint: &Endpoint, key: Option<String>) -> Result<Self, ComputeError> {
        // from_env keeps the SDK's own credential chain (ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN,
        // `ant auth login` profiles) when the configuration names no variable.
        let mut builder = ClientBuilder::from_env()
            .timeout(Duration::from_millis(endpoint.timeout_ms))
            .max_retries(endpoint.max_retries);
        if let Some(url) = &endpoint.base_url {
            builder = builder.base_url(url.clone());
        }
        if is_loopback(endpoint.base_url.as_deref()) {
            builder = builder.no_proxy();
        }
        if let Some(k) = key {
            builder = builder.api_key(k);
        }
        let client = builder
            .build()
            .map_err(|e| setup_error(format!("Anthropic client: {e}")))?;
        Ok(Self {
            rt: runtime()?,
            client,
            model: endpoint.model.clone(),
            max_tokens: endpoint.max_tokens,
            fallbacks: FALLBACK_MODELS.contains(&endpoint.model.as_str()),
        })
    }
}

fn anthropic_stop(stop: Option<&BetaStopReason>) -> StopKind {
    match stop {
        Some(BetaStopReason::EndTurn | BetaStopReason::StopSequence) | None => StopKind::EndTurn,
        Some(BetaStopReason::MaxTokens) => StopKind::MaxTokens,
        Some(BetaStopReason::Refusal) => StopKind::Refusal,
        Some(other) => StopKind::Other(format!("{other:?}")),
    }
}

fn anthropic_error(e: CallError) -> ComputeError {
    match e {
        CallError::Api(api) => compute::status_error(
            api.status().as_u16(),
            format!(
                "HTTP {}: {}",
                api.status().as_u16(),
                api.message().unwrap_or("no message")
            ),
            api.retry_after()
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        ),
        CallError::Timeout(t) => ComputeError::Retryable {
            status: None,
            message: format!("timed out: {t}"),
            retry_after_ms: None,
        },
        CallError::Connection(c) => ComputeError::Retryable {
            status: None,
            message: format!("connection failed: {c}"),
            retry_after_ms: None,
        },
        CallError::Decode(d) => ComputeError::Retryable {
            status: None,
            message: format!("unreadable reply: {d}"),
            retry_after_ms: None,
        },
        other => setup_error(format!("request refused: {other}")),
    }
}

impl ComputePort for AnthropicPort {
    fn complete(&self, req: &ChatRequest) -> Result<Completion, ComputeError> {
        let messages: Vec<BetaMessageParam> = req
            .messages
            .iter()
            .map(|m| match m.role {
                Speaker::User => BetaMessageParam::user(m.text.clone()),
                Speaker::Assistant => BetaMessageParam::assistant(m.text.clone()),
            })
            .collect();
        // The system prompt (role instructions + notebook sources) is byte-stable per role, so
        // it carries the cache breakpoint.
        let system = BetaTextBlockParam::new(req.system.clone())
            .cache_control(BetaCacheControlEphemeral::new());
        let mut params =
            MessageCreateParams::new(self.model.clone(), messages, i64::from(self.max_tokens))
                .system(vec![system]);
        if self.fallbacks {
            params = params
                .add_beta(FALLBACK_BETA)
                .fallbacks(BetaFallbacksParam::Default);
        }
        let msg = self
            .rt
            .block_on(self.client.beta().messages().create(params).send())
            .map_err(anthropic_error)?;
        // Text before a `fallback` block came from the model that refused; keep what follows it.
        let mut text = String::new();
        for block in &msg.content {
            match block {
                BetaContentBlock::Text(t) => text.push_str(&t.text),
                b if b.kind() == "fallback" => text.clear(),
                _ => {}
            }
        }
        let tokens = |n: i64| u64::try_from(n).unwrap_or(0);
        Ok(Completion {
            text,
            stop: anthropic_stop(msg.stop_reason.as_ref()),
            input_tokens: tokens(msg.usage.input_tokens),
            output_tokens: tokens(msg.usage.output_tokens),
        })
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible Chat Completions
// ---------------------------------------------------------------------------

struct OpenAiPort {
    rt: Runtime,
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    endpoint: Endpoint,
}

impl OpenAiPort {
    fn new(endpoint: &Endpoint, key: Option<String>) -> Result<Self, ComputeError> {
        let base = endpoint
            .base_url
            .as_deref()
            .ok_or_else(|| setup_error("openai endpoints need a base_url".into()))?;
        // No redirects: a redirect must never carry the Authorization header elsewhere.
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_millis(endpoint.timeout_ms))
            .redirect(reqwest::redirect::Policy::none());
        if is_loopback(Some(base)) {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| setup_error(format!("HTTP client: {e}")))?;
        Ok(Self {
            rt: runtime()?,
            http,
            url: compute::openai_url(base),
            key,
            endpoint: endpoint.clone(),
        })
    }

    async fn attempt(&self, body: &str) -> Result<Completion, ComputeError> {
        let mut request = self
            .http
            .post(&self.url)
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(k) = &self.key {
            request = request.bearer_auth(k);
        }
        let response = request.send().await.map_err(|e| ComputeError::Retryable {
            status: None,
            message: if e.is_timeout() {
                "timed out".to_string()
            } else {
                format!("connection failed: {e}")
            },
            retry_after_ms: None,
        })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let raw = response.text().await.map_err(|e| ComputeError::Retryable {
            status: Some(status),
            message: format!("reply cut off: {e}"),
            retry_after_ms: None,
        })?;
        compute::parse_openai(status, &raw, retry_after.as_deref())
    }
}

impl ComputePort for OpenAiPort {
    fn complete(&self, req: &ChatRequest) -> Result<Completion, ComputeError> {
        let body = compute::openai_body(&self.endpoint, req).to_string();
        self.rt.block_on(async {
            let mut attempt = 0u32;
            loop {
                match self.attempt(&body).await {
                    Err(ComputeError::Retryable { retry_after_ms, .. })
                        if attempt < self.endpoint.max_retries =>
                    {
                        let wait = compute::retry_delay_ms(attempt, retry_after_ms);
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        attempt += 1;
                    }
                    other => return other,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::serve;
    use dagi_core::compute::{ChatMessage, MaxTokensField};

    fn endpoint(protocol: Protocol, base: &str, key_env: &str) -> Endpoint {
        Endpoint {
            protocol,
            base_url: Some(base.to_string()),
            model: "test-model".into(),
            api_key_env: key_env.into(),
            max_tokens: 64,
            max_tokens_field: MaxTokensField::MaxTokens,
            timeout_ms: 5_000,
            max_retries: 2,
            min_interval_ms: 0,
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            system: "SYS".into(),
            messages: vec![ChatMessage {
                role: Speaker::User,
                text: "hi".into(),
            }],
        }
    }

    fn openai_ok(text: &str) -> String {
        crate::mock::openai_reply(text)
    }

    #[test]
    fn missing_key_variable_is_a_setup_error() {
        let ep = endpoint(
            Protocol::Openai,
            "http://127.0.0.1:9/v1",
            "DAGI_TEST_UNSET_KEY_VAR",
        );
        let err = connect(&ep).err().unwrap();
        assert_eq!(err.status(), None);
        assert!(!err.is_retryable());
        assert!(err.message().contains("DAGI_TEST_UNSET_KEY_VAR"));
    }

    #[test]
    fn invalid_endpoint_is_refused_before_any_request() {
        let mut ep = endpoint(Protocol::Openai, "http://10.1.2.3/v1", "");
        assert!(connect(&ep).is_err());
        ep.base_url = Some("http://127.0.0.1:9/v1".into());
        ep.model = String::new();
        assert!(connect(&ep).is_err());
    }

    #[test]
    fn openai_retries_retryable_statuses_then_succeeds() {
        let (base, seen) = serve(vec![
            (429, vec![("retry-after", "0".into())], "{}".into()),
            (503, vec![], "{}".into()),
            (200, vec![], openai_ok("done")),
        ]);
        let port = connect(&endpoint(Protocol::Openai, &format!("{base}/v1"), "")).unwrap();
        let c = port.complete(&request()).unwrap();
        assert_eq!(c.text, "done");
        assert_eq!((c.input_tokens, c.output_tokens), (3, 2));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].starts_with("POST /v1/chat/completions"));
        assert!(!seen[0].to_ascii_lowercase().contains("authorization"));
        assert!(seen[0].contains(r#""max_tokens":64"#));
    }

    #[test]
    fn openai_gives_up_after_max_retries() {
        let (base, seen) = serve(vec![
            (500, vec![], "{}".into()),
            (500, vec![], "{}".into()),
            (500, vec![], "{}".into()),
        ]);
        let port = connect(&endpoint(Protocol::Openai, &format!("{base}/v1"), "")).unwrap();
        let err = port.complete(&request()).unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(err.status(), Some(500));
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn openai_does_not_retry_fatal_and_sends_bearer_key() {
        std::env::set_var("DAGI_TEST_OPENAI_KEY", "sk-test-123");
        let (base, seen) = serve(vec![(
            401,
            vec![],
            r#"{"error":{"message":"bad key"}}"#.into(),
        )]);
        let port = connect(&endpoint(
            Protocol::Openai,
            &format!("{base}/v1"),
            "DAGI_TEST_OPENAI_KEY",
        ))
        .unwrap();
        let err = port.complete(&request()).unwrap_err();
        assert_eq!(err.status(), Some(401));
        assert!(!err.is_retryable());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-test-123"));
    }

    fn anthropic_ok(content: serde_json::Value, stop: &str) -> String {
        serde_json::json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "test-model",
            "content": content, "stop_reason": stop, "stop_sequence": null,
            "usage": { "input_tokens": 9, "output_tokens": 4 }
        })
        .to_string()
    }

    #[test]
    fn anthropic_round_trip_through_the_sdk() {
        std::env::set_var("DAGI_TEST_ANTHROPIC_KEY", "sk-ant-test");
        let (base, seen) = serve(vec![(
            200,
            vec![],
            anthropic_ok(
                serde_json::json!([{ "type": "text", "text": "hello" }]),
                "end_turn",
            ),
        )]);
        let port = connect(&endpoint(
            Protocol::Anthropic,
            &base,
            "DAGI_TEST_ANTHROPIC_KEY",
        ))
        .unwrap();
        let c = port.complete(&request()).unwrap();
        assert_eq!(c.text, "hello");
        assert_eq!(c.stop, StopKind::EndTurn);
        assert_eq!((c.input_tokens, c.output_tokens), (9, 4));
        let seen = seen.lock().unwrap();
        let req = seen[0].to_ascii_lowercase();
        assert!(req.starts_with("post /v1/messages"));
        // SDK 0.3 sends API version 2026-10-21 and the key as a bearer token.
        assert!(req.contains("authorization: bearer sk-ant-test"));
        assert!(req.contains("anthropic-version: 2026-10-21"));
        assert!(seen[0].contains(r#""cache_control":{"type":"ephemeral"}"#));
        assert!(
            !req.contains(FALLBACK_BETA),
            "test-model takes no fallbacks"
        );
    }

    #[test]
    fn anthropic_fallback_models_opt_in_and_keep_only_fallback_text() {
        let content = serde_json::json!([
            { "type": "text", "text": "partial from the refusing model" },
            { "type": "fallback", "from": { "model": "claude-opus-5-5" }, "to": { "model": "claude-opus-4-8" }, "trigger": { "type": "refusal" } },
            { "type": "text", "text": "answer" }
        ]);
        let (base, seen) = serve(vec![(200, vec![], anthropic_ok(content, "end_turn"))]);
        std::env::set_var("DAGI_TEST_ANTHROPIC_KEY4", "k");
        let mut ep = endpoint(Protocol::Anthropic, &base, "DAGI_TEST_ANTHROPIC_KEY4");
        ep.model = "claude-opus-5-5".into();
        let port = connect(&ep).unwrap();
        assert_eq!(port.complete(&request()).unwrap().text, "answer");
        let seen = seen.lock().unwrap();
        assert!(seen[0].to_ascii_lowercase().contains(FALLBACK_BETA));
        assert!(seen[0].contains(r#""fallbacks":"default""#));
    }

    #[test]
    fn anthropic_maps_refusal_and_max_tokens() {
        let (base, _) = serve(vec![
            (200, vec![], anthropic_ok(serde_json::json!([]), "refusal")),
            (
                200,
                vec![],
                anthropic_ok(
                    serde_json::json!([{ "type": "text", "text": "cut" }]),
                    "max_tokens",
                ),
            ),
        ]);
        std::env::set_var("DAGI_TEST_ANTHROPIC_KEY2", "k");
        let port = connect(&endpoint(
            Protocol::Anthropic,
            &base,
            "DAGI_TEST_ANTHROPIC_KEY2",
        ))
        .unwrap();
        assert_eq!(port.complete(&request()).unwrap().stop, StopKind::Refusal);
        assert_eq!(port.complete(&request()).unwrap().stop, StopKind::MaxTokens);
    }

    #[test]
    fn anthropic_fatal_status_is_not_retried() {
        let (base, seen) = serve(vec![(
            404,
            vec![],
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: nope"}}"#.into(),
        )]);
        std::env::set_var("DAGI_TEST_ANTHROPIC_KEY3", "k");
        let port = connect(&endpoint(
            Protocol::Anthropic,
            &base,
            "DAGI_TEST_ANTHROPIC_KEY3",
        ))
        .unwrap();
        let err = port.complete(&request()).unwrap_err();
        assert_eq!(err.status(), Some(404));
        assert!(err.message().contains("model: nope"));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn loopback_detection() {
        assert!(is_loopback(Some("http://127.0.0.1:1/v1")));
        assert!(is_loopback(Some("http://localhost:1")));
        assert!(is_loopback(Some("http://[::1]:1")));
        assert!(!is_loopback(Some("https://api.anthropic.com")));
        assert!(!is_loopback(None));
    }
}
