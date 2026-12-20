//! The MCP surface: one `rmcp` tool per contract entry in docs/SUPERVISED_FACTORY.md section 4.
//! Read tools carry `read_only_hint`; write tools are limited to findings, sealed tests and
//! instruction proposals. No tool writes a product file, changes a gate or edits selectors.

use crate::factory::{Factory, FindingInput};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router, ServerHandler,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

pub const INSTRUCTIONS: &str = "GOOGLE-DAGI cockpit. Read the run with dag_status, node_get, \
journal_tail, lessons_get and telemetry_query; artifact_path says where accepted output lives so \
your own browser tools can open it. Report problems with file_finding, write tests the tabs must \
never see with add_sealed_test, and suggest notebook instructions with propose_instruction. You \
cannot write product files: every fix goes through the cockpit's gates.";

fn reply(r: Result<Value, String>) -> CallToolResult {
    match r {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RunArgs {
    /// Run id; the latest run when omitted.
    #[serde(default)]
    pub run_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NodeArgs {
    pub node_id: String,
    /// Run id; the latest run when omitted.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Cap for `last_good_content` in bytes (default 65536).
    #[serde(default)]
    pub max_content_bytes: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct JournalArgs {
    /// Number of newest events (default 50, max 500).
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LessonsArgs {
    /// An error message; returns only the lessons for its error class.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TelemetryArgs {
    /// `OK`, `INFO`, `WARN` or `ERR` (case-insensitive).
    #[serde(default)]
    pub level: Option<String>,
    /// Case-insensitive substring of the event text.
    #[serde(default)]
    pub contains: Option<String>,
    /// Number of newest matching lines (default 50, max 500).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SealedArgs {
    /// Path relative to `.factory/sealed/`, e.g. `ui/login.spec.ts`.
    pub path: String,
    pub body: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposalArgs {
    /// Notebook role: architect, worker, healer, reviewer, researcher or visual-qa.
    pub role: String,
    pub text: String,
}

#[derive(Clone)]
pub struct CockpitMcp {
    factory: Arc<Factory>,
    tool_router: ToolRouter<Self>,
}

#[tool_router(router = tool_router)]
impl CockpitMcp {
    pub fn new(factory: Factory) -> Self {
        Self {
            factory: Arc::new(factory),
            tool_router: Self::tool_router(),
        }
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect()
    }

    /// Tools that declare `read_only_hint`; everything else is one of the three write tools.
    pub fn read_only_tools(&self) -> Vec<String> {
        self.tool_router
            .list_all()
            .into_iter()
            .filter(|t| t.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true))
            .map(|t| t.name.to_string())
            .collect()
    }

    #[tool(
        description = "Latest (or named) DAG run: intent, status, node states and counts.",
        annotations(read_only_hint = true)
    )]
    async fn dag_status(&self, Parameters(a): Parameters<RunArgs>) -> CallToolResult {
        reply(self.factory.dag_status(a.run_id.as_deref()))
    }

    #[tool(
        description = "One node in full: prompt, state, retries, last error and last accepted content.",
        annotations(read_only_hint = true)
    )]
    async fn node_get(&self, Parameters(a): Parameters<NodeArgs>) -> CallToolResult {
        reply(
            self.factory
                .node_get(&a.node_id, a.run_id.as_deref(), a.max_content_bytes),
        )
    }

    #[tool(
        description = "Newest journal events (dispatch, verify, heal, accept), oldest first.",
        annotations(read_only_hint = true)
    )]
    async fn journal_tail(&self, Parameters(a): Parameters<JournalArgs>) -> CallToolResult {
        reply(
            self.factory
                .journal_tail(a.limit, a.run_id.as_deref(), a.node_id.as_deref()),
        )
    }

    #[tool(
        description = "Error classes this project has healed before, optionally only those matching an error.",
        annotations(read_only_hint = true)
    )]
    async fn lessons_get(&self, Parameters(a): Parameters<LessonsArgs>) -> CallToolResult {
        reply(self.factory.lessons_get(a.error.as_deref()))
    }

    #[tool(
        description = "Newest cockpit telemetry lines, filtered by level and substring.",
        annotations(read_only_hint = true)
    )]
    async fn telemetry_query(&self, Parameters(a): Parameters<TelemetryArgs>) -> CallToolResult {
        reply(
            self.factory
                .telemetry_query(a.level.as_deref(), a.contains.as_deref(), a.limit),
        )
    }

    #[tool(
        description = "Where the latest run's accepted output lives (workspace and absolute target paths), for your own browser or shell tools.",
        annotations(read_only_hint = true)
    )]
    async fn artifact_path(&self) -> CallToolResult {
        reply(self.factory.artifact_path())
    }

    #[tool(
        description = "Queue a finding for work intake. Evidence files or inline text go to the attachment store. Severity: critical, high, medium or low.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn file_finding(&self, Parameters(a): Parameters<FindingInput>) -> CallToolResult {
        reply(self.factory.file_finding(&a))
    }

    #[tool(
        description = "Store a sealed test under .factory/sealed/. Sealed tests gate fixes but never reach a tab, pack or notebook.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn add_sealed_test(&self, Parameters(a): Parameters<SealedArgs>) -> CallToolResult {
        reply(self.factory.add_sealed_test(&a.path, &a.body))
    }

    #[tool(
        description = "Propose a candidate instruction version for a notebook role (A/B tested later).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn propose_instruction(&self, Parameters(a): Parameters<ProposalArgs>) -> CallToolResult {
        reply(self.factory.propose_instruction(&a.role, &a.text))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CockpitMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "dagi-cockpit",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}
