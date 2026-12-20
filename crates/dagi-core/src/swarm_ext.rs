//! DarkFactory v14 swarm extensions.
//!
//! Everything here is deterministic and free of UI or browser code, so it can
//! be unit-tested on its own and dropped into the GPUI cockpit as `src/swarm_ext.rs`:
//!
//! * `wire`      - chunked attachment frames for Chrome Native Messaging (1 MB host->Chrome cap).
//! * `store`     - content-addressed attachment store under `.factory/attachments/`.
//! * `packs`     - context / heal / repo-map packs and the compact prompts that reference them.
//! * `notebooks` - per-role AI Mode notebook instructions, manifest and drift detection.
//! * `selectors` - versioned DOM selector registry pushed to the extension at handshake.
//! * `lessons`   - error-class lessons distilled from healed nodes (the learning loop).
//! * `roles`     - DAG node kinds and which tab roles may execute them.
//! * `lifecycle` - the boot state machine: probe auth, recon, provision, prime, repair.
//! * `provision` - notebook reconciliation plans and read-back verification.

use base64::Engine as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

/// Triple backtick, spelled with escapes so this source can itself travel inside a
/// markdown code fence without terminating it.
pub const FENCE: &str = "\x60\x60\x60";

/// Chrome rejects native-host -> extension messages larger than 1 MB.
pub const NATIVE_HOST_TO_CHROME_MAX: usize = 1024 * 1024;
/// Raw bytes per chunk; base64 expands by 4/3, so 700 000 -> 933 336 chars + JSON envelope.
pub const CHUNK_RAW_BYTES: usize = 700_000;
/// Conservative per-prompt attachment cap (AI Mode limits are unverified; see ASSUMPTIONS).
pub const MAX_ATTACHMENTS_PER_PROMPT: usize = 5;
/// Conservative per-file cap for generated packs and screenshots.
pub const MAX_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        let _ = write!(out, "{:02x}", b);
    }
    out
}

/// Returns a backtick fence strictly longer than any backtick run inside `content`.
pub fn fence_for(content: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '\x60' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "\x60".repeat(longest.max(2) + 1)
}

fn lang_for_path(rel: &str) -> &'static str {
    match Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "rs" => "rust",
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "html" | "htm" => "html",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "ps1" => "powershell",
        "sh" => "bash",
        "feature" => "gherkin",
        _ => "text",
    }
}

fn fenced(rel_or_lang: &str, content: &str, is_lang: bool) -> String {
    let fence = fence_for(content);
    let lang = if is_lang {
        rel_or_lang
    } else {
        lang_for_path(rel_or_lang)
    };
    format!("{fence}{lang}\n{}\n{fence}", content.trim_end_matches('\n'))
}

// ---------------------------------------------------------------------------
// wire: chunked attachment frames
// ---------------------------------------------------------------------------
pub mod wire {
    use super::*;

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
    pub struct AttachmentRef {
        pub id: String,
        pub name: String,
        pub mime: String,
        pub size: usize,
        pub sha256: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct AttachmentBlob {
        pub reference: AttachmentRef,
        pub bytes: Vec<u8>,
    }

    /// Frames that must reach the extension *before* the `DISPATCH_PROMPT` with `msgId == for_msg_id`.
    ///
    /// * `ATTACH_MANIFEST` tells the tab what to expect, whether to open a fresh thread and
    ///   which compact prompt to submit if every upload succeeds. If any upload fails the
    ///   content script submits the original full inline prompt instead (no regression).
    /// * `ATTACH_BEGIN` / `ATTACH_CHUNK`* / `ATTACH_END` stream each file, each frame < 1 MB.
    pub fn build_dispatch_frames(
        for_msg_id: &str,
        compact_prompt: &str,
        fresh_thread: bool,
        blobs: &[AttachmentBlob],
    ) -> Vec<Value> {
        let refs: Vec<&AttachmentRef> = blobs.iter().map(|b| &b.reference).collect();
        let mut frames = vec![json!({
            "type": "ATTACH_MANIFEST",
            "forMsgId": for_msg_id,
            "compactPrompt": compact_prompt,
            "freshThread": fresh_thread,
            "attachments": refs,
        })];
        for blob in blobs {
            let r = &blob.reference;
            let chunks: Vec<&[u8]> = if blob.bytes.is_empty() {
                vec![&blob.bytes[..]]
            } else {
                blob.bytes.chunks(CHUNK_RAW_BYTES).collect()
            };
            frames.push(json!({
                "type": "ATTACH_BEGIN",
                "forMsgId": for_msg_id,
                "attId": r.id,
                "name": r.name,
                "mime": r.mime,
                "size": r.size,
                "sha256": r.sha256,
                "chunks": chunks.len(),
            }));
            for (seq, chunk) in chunks.iter().enumerate() {
                frames.push(json!({
                    "type": "ATTACH_CHUNK",
                    "forMsgId": for_msg_id,
                    "attId": r.id,
                    "seq": seq,
                    "data": base64::engine::general_purpose::STANDARD.encode(chunk),
                }));
            }
            frames.push(json!({
                "type": "ATTACH_END",
                "forMsgId": for_msg_id,
                "attId": r.id,
            }));
        }
        frames
    }

    struct Partial {
        reference: AttachmentRef,
        expected_chunks: usize,
        parts: BTreeMap<usize, Vec<u8>>,
    }

    /// Rust mirror of the extension's reassembly logic; used by tests and as the protocol spec.
    #[derive(Default)]
    pub struct Reassembler {
        pending: BTreeMap<String, Partial>,
    }

    fn field_str(frame: &Value, key: &str) -> Result<String, String> {
        frame
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("frame missing string field `{key}`"))
    }

    fn field_usize(frame: &Value, key: &str) -> Result<usize, String> {
        frame
            .get(key)
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .ok_or_else(|| format!("frame missing integer field `{key}`"))
    }

    impl Reassembler {
        pub fn feed(&mut self, frame: &Value) -> Result<Option<AttachmentBlob>, String> {
            match frame.get("type").and_then(Value::as_str).unwrap_or("") {
                "ATTACH_BEGIN" => {
                    let id = field_str(frame, "attId")?;
                    let reference = AttachmentRef {
                        id: id.clone(),
                        name: field_str(frame, "name")?,
                        mime: field_str(frame, "mime")?,
                        size: field_usize(frame, "size")?,
                        sha256: field_str(frame, "sha256")?,
                    };
                    let expected_chunks = field_usize(frame, "chunks")?;
                    self.pending.insert(
                        id,
                        Partial {
                            reference,
                            expected_chunks,
                            parts: BTreeMap::new(),
                        },
                    );
                    Ok(None)
                }
                "ATTACH_CHUNK" => {
                    let id = field_str(frame, "attId")?;
                    let seq = field_usize(frame, "seq")?;
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(field_str(frame, "data")?)
                        .map_err(|e| format!("base64 decode failed for {id}#{seq}: {e}"))?;
                    let partial = self
                        .pending
                        .get_mut(&id)
                        .ok_or_else(|| format!("chunk for unknown attachment {id}"))?;
                    if seq >= partial.expected_chunks {
                        return Err(format!("chunk {seq} out of range for {id}"));
                    }
                    partial.parts.insert(seq, data);
                    Ok(None)
                }
                "ATTACH_END" => {
                    let id = field_str(frame, "attId")?;
                    let partial = self
                        .pending
                        .remove(&id)
                        .ok_or_else(|| format!("end for unknown attachment {id}"))?;
                    if partial.parts.len() != partial.expected_chunks {
                        return Err(format!(
                            "attachment {id} incomplete: {}/{} chunks",
                            partial.parts.len(),
                            partial.expected_chunks
                        ));
                    }
                    let bytes: Vec<u8> = partial.parts.into_values().flatten().collect();
                    if bytes.len() != partial.reference.size {
                        return Err(format!(
                            "attachment {id} size mismatch: {} != {}",
                            bytes.len(),
                            partial.reference.size
                        ));
                    }
                    let actual = sha256_hex(&bytes);
                    if actual != partial.reference.sha256 {
                        return Err(format!("attachment {id} sha256 mismatch"));
                    }
                    Ok(Some(AttachmentBlob {
                        reference: partial.reference,
                        bytes,
                    }))
                }
                _ => Ok(None),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// store: content-addressed attachments
// ---------------------------------------------------------------------------
pub mod store {
    use super::wire::{AttachmentBlob, AttachmentRef};
    use super::*;

    pub fn mime_for(name: &str) -> &'static str {
        match Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "md" => "text/markdown",
            "json" => "application/json",
            "csv" => "text/csv",
            "pdf" => "application/pdf",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "html" | "htm" => "text/html",
            _ => "text/plain",
        }
    }

    /// Default accept list when DOM recon has not observed the real `accept` attribute yet.
    pub const DEFAULT_ACCEPT: &str =
        ".md,.txt,.pdf,.png,.jpg,.jpeg,.webp,text/plain,text/markdown,image/*";

    /// Mirrors the browser's `accept` attribute matching (extensions, exact MIME, `type/*`).
    pub fn accepts(name: &str, mime: &str, accept: &str) -> bool {
        let accept = if accept.trim().is_empty() {
            DEFAULT_ACCEPT
        } else {
            accept
        };
        let lower_name = name.to_ascii_lowercase();
        let mime = mime.to_ascii_lowercase();
        accept
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .any(|token| {
                if token.is_empty() {
                    false
                } else if token.starts_with('.') {
                    lower_name.ends_with(&token)
                } else if let Some(prefix) = token.strip_suffix("/*") {
                    mime.starts_with(&format!("{prefix}/"))
                } else {
                    token == mime
                }
            })
    }

    pub struct AttachmentStore {
        root: PathBuf,
        pub accept: String,
    }

    impl AttachmentStore {
        pub fn open(workspace: &Path) -> Result<Self, String> {
            let root = workspace.join(".factory").join("attachments");
            fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
            Ok(Self {
                root,
                accept: String::new(),
            })
        }

        pub fn root(&self) -> &Path {
            &self.root
        }

        /// Stores bytes under `<sha256>.<ext>` (idempotent) and returns the blob to transmit.
        pub fn put_bytes(
            &self,
            name: &str,
            mime: &str,
            bytes: Vec<u8>,
        ) -> Result<AttachmentBlob, String> {
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                return Err(format!(
                    "attachment `{name}` is {} bytes (cap {MAX_ATTACHMENT_BYTES})",
                    bytes.len()
                ));
            }
            if !accepts(name, mime, &self.accept) {
                return Err(format!(
                    "AI Mode file input does not accept `{name}` ({mime})"
                ));
            }
            let sha = sha256_hex(&bytes);
            let ext = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin");
            let path = self.root.join(format!("{sha}.{ext}"));
            if !path.exists() {
                let tmp = self.root.join(format!(".{sha}.{ext}.tmp"));
                fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
                fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))?;
            }
            Ok(AttachmentBlob {
                reference: AttachmentRef {
                    id: sha[..16].to_string(),
                    name: name.to_string(),
                    mime: mime.to_string(),
                    size: bytes.len(),
                    sha256: sha,
                },
                bytes,
            })
        }

        /// Stores text; when the observed `accept` list rejects the extension but takes `.txt`,
        /// uploads as `<name>.txt` so the pack name the prompt cites stays recognisable.
        pub fn put_text(&self, name: &str, text: &str) -> Result<AttachmentBlob, String> {
            let bytes = text.replace("\r\n", "\n").into_bytes();
            if !accepts(name, mime_for(name), &self.accept) {
                let as_txt = format!("{name}.txt");
                if accepts(&as_txt, "text/plain", &self.accept) {
                    return self.put_bytes(&as_txt, "text/plain", bytes);
                }
            }
            self.put_bytes(name, mime_for(name), bytes)
        }

        pub fn put_png(&self, name: &str, png: Vec<u8>) -> Result<AttachmentBlob, String> {
            self.put_bytes(name, "image/png", png)
        }
    }

    /// File-name-safe stem for a node id or workspace path.
    pub fn safe_stem(raw: &str) -> String {
        let s: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = s.trim_matches('_');
        if trimmed.is_empty() {
            "node".into()
        } else {
            trimmed.chars().take(80).collect()
        }
    }
}

// ---------------------------------------------------------------------------
// packs: per-task context and the compact prompts that point at them
// ---------------------------------------------------------------------------
pub mod packs {
    use super::*;

    pub struct UpstreamFile<'a> {
        pub node_id: &'a str,
        pub target_file: &'a str,
        pub content: &'a str,
        pub signatures: &'a [String],
    }

    pub fn build_context_pack(
        node_id: &str,
        target_file: &str,
        spec: &str,
        upstream: &[UpstreamFile<'_>],
        holdouts: &[(String, String)],
    ) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# CONTEXT PACK - node `{node_id}` -> `{target_file}`\n"
        );
        let _ = writeln!(out, "## Task specification\n\n{}\n", spec.trim());
        let _ = writeln!(out, "## Output contract\n");
        let _ = writeln!(
            out,
            "Return the COMPLETE contents of `{target_file}` as exactly one fenced code block. \
             No prose, no placeholders, no `todo!()`. Public symbols used from upstream files MUST match \
             the signatures below exactly.\n"
        );
        if upstream.is_empty() {
            let _ = writeln!(
                out,
                "## Upstream files\n\n_None: this node has no dependencies._\n"
            );
        } else {
            let _ = writeln!(out, "## Upstream files (verified, compiled, on disk)\n");
            for up in upstream {
                let _ = writeln!(out, "### `{}` (node `{}`)\n", up.target_file, up.node_id);
                if !up.signatures.is_empty() {
                    let _ = writeln!(
                        out,
                        "Public signatures:\n\n{}\n",
                        fenced("text", &up.signatures.join("\n"), true)
                    );
                }
                let _ = writeln!(
                    out,
                    "Full source:\n\n{}\n",
                    fenced(up.target_file, up.content, false)
                );
            }
        }
        if !holdouts.is_empty() {
            let _ = writeln!(out, "## Acceptance scenarios (holdout, must pass)\n");
            for (name, body) in holdouts {
                let _ = writeln!(out, "### {name}\n\n{}\n", fenced("gherkin", body, true));
            }
        }
        out
    }

    #[derive(Clone, Copy)]
    pub struct HealInput<'a> {
        pub node_id: &'a str,
        pub target_file: &'a str,
        pub attempt: u8,
        pub max_attempts: u8,
        pub error: &'a str,
        pub current_source: &'a str,
        pub unified_diff: &'a str,
        pub lessons: &'a [String],
    }

    pub fn build_heal_pack(h: &HealInput<'_>) -> String {
        let HealInput {
            node_id,
            target_file,
            attempt,
            max_attempts,
            error,
            current_source,
            unified_diff,
            lessons,
        } = *h;
        let mut out = String::new();
        let _ = writeln!(out, "# HEAL PACK - node `{node_id}` -> `{target_file}` (attempt {attempt}/{max_attempts})\n");
        let _ = writeln!(
            out,
            "## Verification failure (complete log)\n\n{}\n",
            fenced("text", error, true)
        );
        let _ = writeln!(
            out,
            "## Source that failed\n\n{}\n",
            fenced(target_file, current_source, false)
        );
        if !unified_diff.trim().is_empty() {
            let _ = writeln!(
                out,
                "## Diff against the last verified version\n\n{}\n",
                fenced("diff", unified_diff, true)
            );
        }
        if !lessons.is_empty() {
            let _ = writeln!(out, "## Known lessons for this error class\n");
            for l in lessons {
                let _ = writeln!(out, "- {l}");
            }
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "## Repair protocol\n\n1. Identify the bug CLASS, not just the cited line.\n\
             2. Audit the whole file for every occurrence of that class.\n\
             3. Return the COMPLETE corrected `{target_file}` as one fenced block."
        );
        out
    }

    pub fn build_repo_map(files: &[String], symbols: &BTreeMap<String, Vec<String>>) -> String {
        let mut out = String::from("# REPO MAP\n\n## Files\n\n");
        let mut sorted: Vec<&String> = files.iter().collect();
        sorted.sort();
        for f in sorted {
            let _ = writeln!(out, "- `{f}`");
        }
        if !symbols.is_empty() {
            out.push_str("\n## Public symbols\n");
            for (file, syms) in symbols {
                if syms.is_empty() {
                    continue;
                }
                let _ = writeln!(
                    out,
                    "\n### `{file}`\n\n{}",
                    fenced("text", &syms.join("\n"), true)
                );
            }
        }
        out
    }

    pub fn compact_node_prompt(node_id: &str, target_file: &str, pack_name: &str) -> String {
        format!(
            "DAG node `{node_id}`: write the complete `{target_file}`. Everything you need is in the attached `{pack_name}`. \
             Reply with exactly one {FENCE} fenced block containing the whole file."
        )
    }

    pub fn compact_heal_prompt(
        node_id: &str,
        target_file: &str,
        pack_name: &str,
        attempt: u8,
        max: u8,
    ) -> String {
        format!(
            "Repair `{target_file}` for node `{node_id}` (attempt {attempt}/{max}). The failure log, failing source and diff \
             are in the attached `{pack_name}`. Reply with exactly one {FENCE} fenced block containing the whole corrected file."
        )
    }

    pub fn compact_architect_prompt(worker_count: usize, intent: &str, pack_name: &str) -> String {
        format!(
            "Plan a file-level DAG for {worker_count} parallel workers. Repository map and existing symbols are in the attached \
             `{pack_name}`. Reply with exactly one {FENCE}json block that matches the DAG schema in your notebook instructions.\n\n\
             USER INTENT: {intent}"
        )
    }
}

// ---------------------------------------------------------------------------
// roles: node kinds and tab role pools
// ---------------------------------------------------------------------------
pub mod roles {
    use super::*;

    #[derive(
        Clone,
        Copy,
        Debug,
        Default,
        PartialEq,
        Eq,
        Hash,
        Serialize,
        Deserialize,
        JsonSchema,
        PartialOrd,
        Ord,
    )]
    #[serde(rename_all = "lowercase")]
    pub enum NodeKind {
        #[default]
        Code,
        Test,
        Research,
        Review,
        Visual,
    }

    impl NodeKind {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Code => "code",
                Self::Test => "test",
                Self::Research => "research",
                Self::Review => "review",
                Self::Visual => "visual",
            }
        }

        pub fn parse(s: &str) -> Self {
            match s.trim().to_ascii_lowercase().as_str() {
                "test" => Self::Test,
                "research" => Self::Research,
                "review" => Self::Review,
                "visual" => Self::Visual,
                _ => Self::Code,
            }
        }

        /// Notebook role whose instructions govern this kind of node.
        pub fn notebook_role(self) -> NotebookRole {
            match self {
                Self::Code | Self::Test => NotebookRole::Worker,
                Self::Research => NotebookRole::Researcher,
                Self::Review => NotebookRole::Reviewer,
                Self::Visual => NotebookRole::VisualQa,
            }
        }
    }

    /// Whether a tab role (as named in the cockpit: `architect`, `canvas-worker-N`,
    /// `researcher-N`, `reviewer-N`, `visual-qa-N`) may run a node of `kind`.
    /// Generic canvas workers accept every kind so a small swarm still completes any DAG.
    pub fn role_accepts(tab_role: &str, kind: NodeKind) -> bool {
        let r = tab_role.to_ascii_lowercase();
        if r == "architect" {
            return false;
        }
        if r.starts_with("canvas-worker") || r.starts_with("worker") {
            return true;
        }
        match kind {
            NodeKind::Research => r.starts_with("researcher"),
            NodeKind::Review => r.starts_with("reviewer"),
            NodeKind::Visual => r.starts_with("visual-qa"),
            NodeKind::Code | NodeKind::Test => false,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum NotebookRole {
        Architect,
        Worker,
        Healer,
        Reviewer,
        Researcher,
        VisualQa,
    }

    impl NotebookRole {
        pub const ALL: [NotebookRole; 6] = [
            Self::Architect,
            Self::Worker,
            Self::Healer,
            Self::Reviewer,
            Self::Researcher,
            Self::VisualQa,
        ];

        pub fn slug(self) -> &'static str {
            match self {
                Self::Architect => "architect",
                Self::Worker => "worker",
                Self::Healer => "healer",
                Self::Reviewer => "reviewer",
                Self::Researcher => "researcher",
                Self::VisualQa => "visual-qa",
            }
        }

        /// Notebook used by a cockpit tab role. Heals run in the worker's own tab (same thread),
        /// so the healer notebook is used only when a dedicated healer tab exists.
        pub fn for_tab_role(tab_role: &str) -> Self {
            let r = tab_role.to_ascii_lowercase();
            if r == "architect" {
                Self::Architect
            } else if r.starts_with("reviewer") {
                Self::Reviewer
            } else if r.starts_with("researcher") {
                Self::Researcher
            } else if r.starts_with("visual-qa") {
                Self::VisualQa
            } else if r.starts_with("healer") {
                Self::Healer
            } else {
                Self::Worker
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ReviewVerdict {
        Approve,
        Reject(String),
        Unparsed,
    }

    /// Parses a reviewer reply whose first non-empty line is `APPROVE` or `REJECT: <reasons>`.
    pub fn parse_review_verdict(reply: &str) -> ReviewVerdict {
        let mut lines = reply.lines().map(str::trim).filter(|l| !l.is_empty());
        let Some(first) = lines.next() else {
            return ReviewVerdict::Unparsed;
        };
        let head = first
            .trim_matches(|c: char| c == '*' || c == '#' || c == '\x60')
            .trim();
        let upper = head.to_ascii_uppercase();
        if upper.starts_with("APPROVE") {
            ReviewVerdict::Approve
        } else if upper.starts_with("REJECT") {
            let inline = head[6..]
                .trim_start_matches([':', '-', ' ', '*', '\x60'])
                .trim()
                .to_string();
            let rest: Vec<&str> = lines.collect();
            let reasons = if rest.is_empty() {
                inline
            } else if inline.is_empty() {
                rest.join("\n")
            } else {
                format!("{inline}\n{}", rest.join("\n"))
            };
            ReviewVerdict::Reject(reasons)
        } else {
            ReviewVerdict::Unparsed
        }
    }
}

// ---------------------------------------------------------------------------
// notebooks: per-role instructions, manifest and drift
// ---------------------------------------------------------------------------
pub mod notebooks {
    use super::roles::NotebookRole;
    use super::*;

    pub const INSTRUCTIONS_VERSION: u32 = 1;
    /// Sources copied from `.factory/` into every role's `sources/` folder when present.
    pub const SHARED_SOURCES: [&str; 5] = [
        "VISION.md",
        "ARCHITECTURE.md",
        "REUSE_LEDGER.json",
        "LESSONS.md",
        "CODING_STANDARDS.md",
    ];

    pub fn notebook_name(project: &str, role: NotebookRole) -> String {
        format!("DF {} - {}", project, role.slug())
    }

    pub fn instructions_for(role: NotebookRole, dag_schema_json: &str) -> String {
        let common = format!(
            "You are part of the DarkFactory build swarm (instructions v{INSTRUCTIONS_VERSION}). A local verifier \
             (JSON Schema, tree-sitter, compiler, tests) checks every reply; prose outside the requested block is discarded.\n\
             Ground every API, crate version and signature in this notebook's sources (REUSE_LEDGER.json is authoritative) \
             or in live search results. Never invent APIs. Never emit placeholders, TODO, FIXME, todo!() or unimplemented!().\n\
             Attached files in a message are the task context for that message only.\n"
        );
        let specific = match role {
            NotebookRole::Architect => format!(
                "ROLE: ARCHITECT.\nDecompose the user intent into an acyclic DAG of file-level tasks. Maximise parallelism: \
                 independent files get depends_on: []. Each node has one target_file. Set kind to one of code, test, research, \
                 review, visual (default code); put research nodes first when a crate or API is not in REUSE_LEDGER.json.\n\
                 Reply with exactly one {FENCE}json block matching this JSON Schema:\n{FENCE}json\n{dag_schema_json}\n{FENCE}"
            ),
            NotebookRole::Worker => format!(
                "ROLE: WORKER.\nEach message names one target file and attaches a CONTEXT pack (spec, full upstream sources, \
                 exact public signatures, acceptance scenarios). Reply with exactly one {FENCE} fenced block containing the \
                 COMPLETE file. Match upstream signatures exactly. Prefer vetted permissive (MIT/Apache-2.0/BSD) libraries over \
                 hand-rolled code."
            ),
            NotebookRole::Healer => format!(
                "ROLE: HEALER.\nEach message attaches a HEAL pack (complete verifier log, failing source, diff, known lessons). \
                 Identify the bug class, fix every occurrence, and reply with exactly one {FENCE} fenced block containing the \
                 complete corrected file."
            ),
            NotebookRole::Reviewer => "ROLE: REVIEWER.\nEach message attaches a diff, test output and acceptance scenarios. \
                 First line of your reply must be APPROVE or REJECT: <one-line reason>, followed by concrete, file:line findings. \
                 Reject on security issues (path escape, unbounded input, wildcard origins), placeholders, or unmet scenarios."
                .to_string(),
            NotebookRole::Researcher => format!(
                "ROLE: RESEARCHER.\nUse live search. For each crate/package/API asked about, report the current stable version, \
                 license, MSRV/engine floor, exact constructor/function signatures and a source URL. Reply with exactly one \
                 {FENCE}json block: {{\"crates\": {{\"<name>\": {{\"version\": \"..\", \"license\": \"..\", \"msrv\": \"..\", \
                 \"signatures\": [\"..\"], \"source\": \"https://..\"}}}}}}. Omit anything you could not verify."
            ),
            NotebookRole::VisualQa => "ROLE: VISUAL QA.\nEach message attaches a screenshot and the UI spec. First line must be \
                 APPROVE or REJECT: <reason>, followed by specific visual defects (layout, clipping, contrast, missing elements)."
                .to_string(),
        };
        format!("{common}\n{specific}\n")
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct SourceEntry {
        pub name: String,
        pub sha256: String,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct NotebookEntry {
        pub notebook_name: String,
        pub instructions_version: u32,
        pub instructions_sha256: String,
        pub sources: Vec<SourceEntry>,
        /// Hashes confirmed in AI Mode (by the extension's provisioning or the user's "mark synced").
        #[serde(default)]
        pub synced_instructions_sha256: String,
        #[serde(default)]
        pub synced_sources: Vec<SourceEntry>,
        #[serde(default)]
        pub last_synced: String,
    }

    impl NotebookEntry {
        pub fn drift(&self) -> Vec<String> {
            let mut out = Vec::new();
            if self.instructions_sha256 != self.synced_instructions_sha256 {
                out.push("instructions".to_string());
            }
            let synced: BTreeMap<&str, &str> = self
                .synced_sources
                .iter()
                .map(|s| (s.name.as_str(), s.sha256.as_str()))
                .collect();
            for s in &self.sources {
                if synced.get(s.name.as_str()) != Some(&s.sha256.as_str()) {
                    out.push(format!("source:{}", s.name));
                }
            }
            for s in &self.synced_sources {
                if !self.sources.iter().any(|l| l.name == s.name) {
                    out.push(format!("removed:{}", s.name));
                }
            }
            out
        }
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct NotebookManifest {
        pub schema_version: u32,
        pub project: String,
        pub roles: BTreeMap<String, NotebookEntry>,
    }

    impl NotebookManifest {
        pub fn path(workspace: &Path) -> PathBuf {
            workspace.join(".factory").join("NOTEBOOKS.json")
        }

        pub fn load(workspace: &Path) -> Self {
            fs::read_to_string(Self::path(workspace))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        }

        pub fn save(&self, workspace: &Path) -> Result<(), String> {
            let path = Self::path(workspace);
            let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
            write_atomic(&path, body.as_bytes())
        }

        /// Role -> notebook name map sent to the extension (`NOTEBOOK_MAP` frame).
        pub fn notebook_map_frame(&self) -> Value {
            let map: BTreeMap<&str, &str> = self
                .roles
                .iter()
                .map(|(k, v)| (k.as_str(), v.notebook_name.as_str()))
                .collect();
            json!({ "type": "NOTEBOOK_MAP", "notebooks": map })
        }

        pub fn drift_summary(&self) -> BTreeMap<String, Vec<String>> {
            self.roles
                .iter()
                .map(|(k, v)| (k.clone(), v.drift()))
                .filter(|(_, d)| !d.is_empty())
                .collect()
        }

        /// Marks a role as synced with its current local hashes.
        pub fn mark_synced(&mut self, role_slug: &str, when: &str) -> bool {
            if let Some(e) = self.roles.get_mut(role_slug) {
                e.synced_instructions_sha256 = e.instructions_sha256.clone();
                e.synced_sources = e.sources.clone();
                e.last_synced = when.to_string();
                true
            } else {
                false
            }
        }
    }

    pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
    }

    fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if fs::read(path).ok().as_deref() == Some(bytes) {
            return Ok(());
        }
        write_atomic(path, bytes)
    }

    /// Materialises `.factory/notebooks/<role>/{INSTRUCTIONS.md,sources/*}` and refreshes the
    /// local hashes in `NOTEBOOKS.json`, preserving the synced hashes so drift stays visible.
    pub fn materialize(
        workspace: &Path,
        project: &str,
        dag_schema_json: &str,
    ) -> Result<NotebookManifest, String> {
        let factory = workspace.join(".factory");
        let mut manifest = NotebookManifest::load(workspace);
        manifest.schema_version = 1;
        manifest.project = project.to_string();
        for role in NotebookRole::ALL {
            let dir = factory.join("notebooks").join(role.slug());
            let src_dir = dir.join("sources");
            fs::create_dir_all(&src_dir)
                .map_err(|e| format!("create {}: {e}", src_dir.display()))?;
            let instructions = instructions_for(role, dag_schema_json);
            write_if_changed(&dir.join("INSTRUCTIONS.md"), instructions.as_bytes())?;
            let mut sources = Vec::new();
            for name in SHARED_SOURCES {
                let from = factory.join(name);
                let Ok(bytes) = fs::read(&from) else { continue };
                // AI Mode may not accept .json; keep a .md wrapper alongside for upload.
                let (upload_name, upload_bytes) = if name.ends_with(".json") {
                    let text = String::from_utf8_lossy(&bytes);
                    (
                        format!("{name}.md"),
                        format!("# {name}\n\n{}\n", fenced("json", &text, true)).into_bytes(),
                    )
                } else {
                    (name.to_string(), bytes)
                };
                write_if_changed(&src_dir.join(&upload_name), &upload_bytes)?;
                sources.push(SourceEntry {
                    name: upload_name,
                    sha256: sha256_hex(&upload_bytes),
                });
            }
            let entry = manifest.roles.entry(role.slug().to_string()).or_default();
            entry.notebook_name = notebook_name(project, role);
            entry.instructions_version = INSTRUCTIONS_VERSION;
            entry.instructions_sha256 = sha256_hex(instructions.as_bytes());
            entry.sources = sources;
        }
        manifest.save(workspace)?;
        Ok(manifest)
    }
}

// ---------------------------------------------------------------------------
// selectors: versioned DOM registry for the content script
// ---------------------------------------------------------------------------
pub mod selectors {
    use super::*;

    pub const REGISTRY_VERSION: u32 = 2;

    /// Ordered CSS selector candidates per UI concept; the content script tries them in order.
    /// Text matchers are lower-case substrings checked against aria-label/title/innerText.
    pub fn default_registry() -> Value {
        json!({
            "version": REGISTRY_VERSION,
            "promptInput": [
                "textarea[aria-label*='Ask']", "textarea[placeholder*='Ask']", "textarea",
                "[contenteditable='true'][role='textbox']", "[contenteditable='true']"
            ],
            "sendButton": ["button[aria-label*='Send']", "button[aria-label*='Submit']", "button[type='submit']"],
            "stopButton": ["button[aria-label*='Stop']", "button[aria-label*='Cancel']"],
            "toolsButtonText": ["add", "more", "tools", "+"],
            "canvasMenuText": ["canvas"],
            "fileInput": ["input[type='file']"],
            "uploadMenuText": ["upload", "add file", "files"],
            "attachmentChip": [
                "[data-attachment-id]", "[aria-label*='Remove file']", "[aria-label*='Remove attachment']",
                "[aria-label*='remove file']", "[data-filename]"
            ],
            "uploadBusy": ["[role='progressbar']", "[aria-busy='true']", "circle-progress", "[data-uploading='true']"],
            "newThreadText": ["new chat", "new thread", "new search", "start new"],
            "notebookPickerText": ["notebook", "notebooks"],
            "canvasPane": ["[data-canvas-content]", "[aria-label*='Canvas'] pre code", "[aria-label*='Canvas'] [contenteditable='true']"],
            "responseCode": ["[role='region'] pre code", "pre code"],
            "reconRoots": ["form", "[role='search']", "[role='dialog']", "[role='menu']", "[role='listbox']", "nav", "aside"],
            "notebooksNavText": ["notebooks"],
            "newNotebookText": ["new notebook", "create notebook", "create a notebook"],
            "notebookTitleInput": [
                "[role='dialog'] input[type='text']", "input[aria-label*='name' i]", "input[aria-label*='title' i]",
                "input[placeholder*='name' i]", "input[placeholder*='title' i]"
            ],
            "notebookMoreText": ["more options", "more actions", "more"],
            "editInstructionsText": ["edit instructions", "instructions"],
            "instructionsInput": [
                "[role='dialog'] textarea", "textarea[aria-label*='instruction' i]",
                "[role='dialog'] [contenteditable='true']"
            ],
            "saveText": ["save", "done", "create"],
            "addSourcesText": ["add sources", "add source"],
            "sourceItem": ["[data-source-name]", "[data-source-id]", "[aria-label*='sources' i] [role='listitem']"],
            "removeSourceText": ["remove source", "delete source", "remove", "delete"],
            "confirmText": ["delete", "remove", "confirm"],
            "signInLink": [
                "a[href*='accounts.google.com/ServiceLogin']", "a[href*='accounts.google.com/signin']",
                "a[aria-label='Sign in']"
            ],
            "accountMarker": ["a[href*='accounts.google.com/SignOutOptions']", "[aria-label*='Google Account']"],
            "humanGateMarkers": ["iframe[src*='recaptcha']", "#captcha-form", "form[action*='/sorry/']"],
            "humanGateText": ["unusual traffic", "not a robot"]
        })
    }

    pub fn path(workspace: &Path) -> PathBuf {
        workspace.join(".factory").join("SELECTORS.json")
    }

    /// Loads `.factory/SELECTORS.json`, writing the defaults the first time. A file at the
    /// current version (or a newer one, from a self-healed registry) wins as long as it parses;
    /// a file from an older registry version is replaced by the defaults, since it predates the
    /// keys this build uses.
    pub fn load_or_init(workspace: &Path) -> Value {
        let p = path(workspace);
        if let Some(v) = fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            if v.get("version")
                .and_then(Value::as_u64)
                .is_some_and(|ver| ver >= u64::from(REGISTRY_VERSION))
            {
                return v;
            }
        }
        let def = default_registry();
        if let Ok(body) = serde_json::to_string_pretty(&def) {
            let _ = notebooks::write_atomic(&p, body.as_bytes());
        }
        def
    }

    pub fn registry_frame(registry: &Value) -> Value {
        json!({ "type": "SELECTOR_REGISTRY", "registry": registry })
    }
}

// ---------------------------------------------------------------------------
// lessons: the learning loop
// ---------------------------------------------------------------------------
pub mod lessons {
    use super::*;

    /// Normalises a verifier error into a stable class key: drops paths, line/col numbers,
    /// hex addresses and quoted identifiers so the same bug class hashes identically.
    pub fn error_class(error: &str) -> String {
        let first_meaningful = error
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("error") || l.contains("error[") || l.contains("Error"))
            .unwrap_or_else(|| {
                error
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
            });
        let mut out = String::new();
        let mut in_quote: Option<char> = None;
        let mut prev_space = false;
        for ch in first_meaningful.chars() {
            if let Some(q) = in_quote {
                if ch == q {
                    in_quote = None;
                    out.push('_');
                    out.push(q);
                }
                continue;
            }
            match ch {
                '\x60' | '\'' | '"' => {
                    in_quote = Some(ch);
                    out.push(ch);
                }
                '0'..='9' => {
                    if !out.ends_with('#') {
                        out.push('#');
                    }
                }
                c if c.is_whitespace() => {
                    if !prev_space {
                        out.push(' ');
                    }
                    prev_space = true;
                    continue;
                }
                c => out.push(c),
            }
            prev_space = false;
        }
        // Strip path-like tokens (contain / or \ or .rs:#)
        out.split(' ')
            .filter(|t| !(t.contains('/') || t.contains('\\') || t.contains(".rs:")))
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string()
    }

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Lesson {
        pub class_hash: String,
        pub error_class: String,
        pub target_file: String,
        pub heals: u8,
        pub fix_summary: String,
        pub first_seen: String,
        pub occurrences: u32,
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    pub struct LessonBook {
        pub lessons: BTreeMap<String, Lesson>,
    }

    impl LessonBook {
        fn json_path(workspace: &Path) -> PathBuf {
            workspace.join(".factory").join("LESSONS.json")
        }

        pub fn load(workspace: &Path) -> Self {
            fs::read_to_string(Self::json_path(workspace))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        }

        /// Records a healed failure. Returns true when this is a new error class.
        pub fn record(
            &mut self,
            error: &str,
            target_file: &str,
            heals: u8,
            fix_summary: &str,
            when: &str,
        ) -> bool {
            let class = error_class(error);
            if class.is_empty() {
                return false;
            }
            let hash = sha256_hex(class.as_bytes())[..12].to_string();
            if let Some(existing) = self.lessons.get_mut(&hash) {
                existing.occurrences += 1;
                if !fix_summary.trim().is_empty() {
                    existing.fix_summary = fix_summary.trim().to_string();
                }
                return false;
            }
            self.lessons.insert(
                hash.clone(),
                Lesson {
                    class_hash: hash,
                    error_class: class,
                    target_file: target_file.to_string(),
                    heals,
                    fix_summary: fix_summary.trim().to_string(),
                    first_seen: when.to_string(),
                    occurrences: 1,
                },
            );
            true
        }

        pub fn relevant(&self, error: &str) -> Vec<String> {
            let class = error_class(error);
            let hash = sha256_hex(class.as_bytes())[..12].to_string();
            self.lessons
                .get(&hash)
                .map(|l| vec![format!("{} -> {}", l.error_class, l.fix_summary)])
                .unwrap_or_default()
        }

        pub fn render_markdown(&self) -> String {
            let mut out = String::from(
                "# LESSONS\n\nError classes this project has already hit and healed. Avoid them up front.\n\n",
            );
            let mut items: Vec<&Lesson> = self.lessons.values().collect();
            items.sort_by(|a, b| {
                b.occurrences
                    .cmp(&a.occurrences)
                    .then(a.class_hash.cmp(&b.class_hash))
            });
            for l in items {
                let _ = writeln!(
                    out,
                    "## {} (seen {}x, first in `{}`)\n\n- Error class: {}\n- Fix pattern: {}\n",
                    l.class_hash,
                    l.occurrences,
                    l.target_file,
                    l.error_class,
                    if l.fix_summary.is_empty() {
                        "see healed diff in journal"
                    } else {
                        &l.fix_summary
                    }
                );
            }
            out
        }

        pub fn save(&self, workspace: &Path) -> Result<(), String> {
            let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
            notebooks::write_atomic(&Self::json_path(workspace), body.as_bytes())?;
            notebooks::write_atomic(
                &workspace.join(".factory").join("LESSONS.md"),
                self.render_markdown().as_bytes(),
            )
        }
    }

    /// One-line fix summary from a unified diff: counts and the first changed signature-ish line.
    pub fn summarize_fix(unified_diff: &str) -> String {
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut first_added: Option<&str> = None;
        for line in unified_diff.lines() {
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if let Some(rest) = line.strip_prefix('+') {
                added += 1;
                if first_added.is_none() && !rest.trim().is_empty() {
                    first_added = Some(rest.trim());
                }
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
        match first_added {
            Some(l) => format!(
                "+{added}/-{removed} lines; first change: {}",
                l.chars().take(120).collect::<String>()
            ),
            None => format!("+{added}/-{removed} lines"),
        }
    }
}

// ---------------------------------------------------------------------------
// recon: persist DOM recon dumps and capabilities
// ---------------------------------------------------------------------------
pub mod recon {
    use super::*;

    #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct AiModeCapabilities {
        pub file_input_present: bool,
        pub file_input_accept: String,
        pub file_input_multiple: bool,
        pub notebook_picker_present: bool,
        pub new_thread_control_present: bool,
        pub canvas_tool_present: bool,
        pub observed_at: String,
        pub page_url: String,
    }

    /// Derives capabilities from the extension's `RECON_DUMP` payload (`{url, elements:[...]}`).
    pub fn derive_capabilities(dump: &Value, when: &str) -> AiModeCapabilities {
        let mut caps = AiModeCapabilities {
            observed_at: when.to_string(),
            ..Default::default()
        };
        caps.page_url = dump
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let empty = Vec::new();
        let elements = dump
            .get("elements")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for el in elements {
            let tag = el
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let typ = el
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let text = format!(
                "{} {} {}",
                el.get("aria").and_then(Value::as_str).unwrap_or(""),
                el.get("title").and_then(Value::as_str).unwrap_or(""),
                el.get("text").and_then(Value::as_str).unwrap_or("")
            )
            .to_ascii_lowercase();
            if tag == "input" && typ == "file" {
                caps.file_input_present = true;
                if let Some(a) = el.get("accept").and_then(Value::as_str) {
                    if !a.is_empty() {
                        caps.file_input_accept = a.to_string();
                    }
                }
                caps.file_input_multiple |=
                    el.get("multiple").and_then(Value::as_bool).unwrap_or(false);
            }
            if text.contains("notebook") {
                caps.notebook_picker_present = true;
            }
            if text.contains("new chat")
                || text.contains("new thread")
                || text.contains("new search")
            {
                caps.new_thread_control_present = true;
            }
            if text.split_whitespace().any(|w| w == "canvas") {
                caps.canvas_tool_present = true;
            }
        }
        caps
    }

    /// Writes `.factory/DOM_RECON/<stamp>-<role>.json` and merges capabilities into
    /// `.factory/HOST_INVENTORY.json` under `aimode_capabilities` (other keys preserved).
    pub fn persist(
        workspace: &Path,
        role: &str,
        stamp: &str,
        dump: &Value,
    ) -> Result<AiModeCapabilities, String> {
        let dir = workspace.join(".factory").join("DOM_RECON");
        let body = serde_json::to_string_pretty(dump).map_err(|e| e.to_string())?;
        notebooks::write_atomic(
            &dir.join(format!(
                "{}-{}.json",
                store::safe_stem(stamp),
                store::safe_stem(role)
            )),
            body.as_bytes(),
        )?;
        let caps = derive_capabilities(dump, stamp);
        let inv_path = workspace.join(".factory").join("HOST_INVENTORY.json");
        let mut inv: Value = fs::read_to_string(&inv_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        inv["aimode_capabilities"] = serde_json::to_value(&caps).map_err(|e| e.to_string())?;
        let inv_body = serde_json::to_string_pretty(&inv).map_err(|e| e.to_string())?;
        notebooks::write_atomic(&inv_path, inv_body.as_bytes())?;
        Ok(caps)
    }

    pub fn load_capabilities(workspace: &Path) -> Option<AiModeCapabilities> {
        let inv: Value = serde_json::from_str(
            &fs::read_to_string(workspace.join(".factory").join("HOST_INVENTORY.json")).ok()?,
        )
        .ok()?;
        serde_json::from_value(inv.get("aimode_capabilities")?.clone()).ok()
    }
}

// ---------------------------------------------------------------------------
// lifecycle: the zero-touch boot state machine (E1)
// ---------------------------------------------------------------------------
pub mod lifecycle {
    use super::roles::NotebookRole;
    use super::*;
    use std::collections::BTreeSet;

    /// An auth probe that gets no answer is retried after this long.
    pub const AUTH_TIMEOUT_MS: u64 = 30_000;
    /// After this many unanswered probes, boot goes on with auth unknown.
    pub const MAX_AUTH_TIMEOUTS: u32 = 2;
    /// While signed out or gated, the tab is re-probed this often.
    pub const REPROBE_MS: u64 = 15_000;
    pub const RECON_TIMEOUT_MS: u64 = 30_000;
    /// After this many unanswered recon requests, boot goes on without capabilities.
    pub const MAX_RECON_TIMEOUTS: u32 = 3;
    pub const PROVISION_TIMEOUT_MS: u64 = 180_000;
    pub const PRIME_TIMEOUT_MS: u64 = 90_000;
    pub const PRIME_BACKOFF_BASE_MS: u64 = 5_000;
    pub const PRIME_BACKOFF_CAP_MS: u64 = 300_000;
    /// A role that failed to prime this many times in a row makes the swarm `Degraded`.
    pub const DEGRADED_AFTER_ATTEMPTS: u32 = 3;
    /// A notebook whose provisioning failed this many times is skipped for the session.
    pub const MAX_PROVISION_FAILURES: u32 = 3;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Phase {
        Offline,
        HumanGate,
        AuthRequired,
        Calibrating,
        Provisioning,
        Priming,
        Degraded,
        Ready,
    }

    impl Phase {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Offline => "offline",
                Self::HumanGate => "human-gate",
                Self::AuthRequired => "auth-required",
                Self::Calibrating => "calibrating",
                Self::Provisioning => "provisioning",
                Self::Priming => "priming",
                Self::Degraded => "degraded",
                Self::Ready => "ready",
            }
        }

        /// Whether DAG nodes may be dispatched in this phase.
        pub fn may_dispatch(self) -> bool {
            matches!(self, Self::Priming | Self::Degraded | Self::Ready)
        }
    }

    /// What the auth probe last reported. `Indeterminate` means the probe ran but found neither
    /// a sign-in control nor an account marker: boot proceeds, so a stale selector never blocks it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Auth {
        #[default]
        Unknown,
        Indeterminate,
        SignedIn,
        SignedOut,
    }

    impl Auth {
        /// Maps the `signedIn` field of an `AUTH_STATE` report (`true`, `false` or `null`).
        pub fn from_report(signed_in: Option<bool>) -> Self {
            match signed_in {
                Some(true) => Self::SignedIn,
                Some(false) => Self::SignedOut,
                None => Self::Indeterminate,
            }
        }
    }

    /// One outstanding or finished request. `open` is true until its answer arrives;
    /// `attempts` counts consecutive sends that timed out without an answer.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Track {
        pub sent_ms: u64,
        pub attempts: u32,
        pub open: bool,
    }

    impl Track {
        /// A new send at `now`, counting on from `prev` if that send timed out unanswered.
        pub fn start(prev: Option<&Track>, now_ms: u64) -> Self {
            let attempts = match prev {
                Some(p) if p.open => p.attempts + 1,
                _ => 1,
            };
            Self {
                sent_ms: now_ms,
                attempts,
                open: true,
            }
        }

        /// The answer arrived: the request is closed and the failure streak resets.
        pub fn answered(&mut self) {
            self.open = false;
            self.attempts = 0;
        }

        pub fn waiting(&self, now_ms: u64, timeout_ms: u64) -> bool {
            self.open && now_ms < self.sent_ms.saturating_add(timeout_ms)
        }

        pub fn timed_out(&self, now_ms: u64, timeout_ms: u64) -> bool {
            self.open && !self.waiting(now_ms, timeout_ms)
        }
    }

    /// Delay before re-priming a role whose last `attempts` primes timed out.
    pub fn prime_backoff_ms(attempts: u32) -> u64 {
        if attempts == 0 {
            return 0;
        }
        let shift = (attempts - 1).min(16);
        PRIME_BACKOFF_BASE_MS
            .saturating_mul(1u64 << shift)
            .min(PRIME_BACKOFF_CAP_MS)
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Snapshot {
        pub now_ms: u64,
        pub bridge: bool,
        pub auth: Auth,
        /// Non-empty when the page shows a captcha or an unusual-traffic interstitial.
        pub human_gate: String,
        pub auth_probe: Option<Track>,
        pub capabilities_known: bool,
        pub recon: Option<Track>,
        /// From recon (`notebook_picker_present`): without notebooks, provisioning is skipped.
        pub notebooks_supported: bool,
        /// Notebook slugs whose instructions or sources drifted and are still worth syncing.
        pub needs_sync: Vec<String>,
        pub provision: Option<(String, Track)>,
        /// Tab roles of the swarm and whether each is primed.
        pub pool: Vec<(String, bool)>,
        pub prime: BTreeMap<String, Track>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Action {
        ProbeAuth,
        RequestRecon,
        Provision(String),
        Prime(Vec<String>),
    }

    fn auth_settled(s: &Snapshot) -> Result<(), (Phase, Vec<Action>)> {
        let probe = s.auth_probe.as_ref();
        if let Some(t) = probe {
            if t.waiting(s.now_ms, AUTH_TIMEOUT_MS) {
                return Err((Phase::Calibrating, Vec::new()));
            }
        }
        let gated = !s.human_gate.is_empty();
        if gated || s.auth == Auth::SignedOut {
            let phase = if gated {
                Phase::HumanGate
            } else {
                Phase::AuthRequired
            };
            let due = probe.is_none_or(|t| s.now_ms >= t.sent_ms.saturating_add(REPROBE_MS));
            return Err((
                phase,
                if due {
                    vec![Action::ProbeAuth]
                } else {
                    Vec::new()
                },
            ));
        }
        if s.auth == Auth::Unknown {
            let gave_up = probe.is_some_and(|t| t.open && t.attempts >= MAX_AUTH_TIMEOUTS);
            if !gave_up {
                return Err((Phase::Calibrating, vec![Action::ProbeAuth]));
            }
        }
        Ok(())
    }

    fn recon_settled(s: &Snapshot) -> Result<(), (Phase, Vec<Action>)> {
        if s.capabilities_known {
            return Ok(());
        }
        match s.recon.as_ref() {
            Some(t) if t.waiting(s.now_ms, RECON_TIMEOUT_MS) => {
                Err((Phase::Calibrating, Vec::new()))
            }
            Some(t) if t.open && t.attempts >= MAX_RECON_TIMEOUTS => Ok(()),
            _ => Err((Phase::Calibrating, vec![Action::RequestRecon])),
        }
    }

    /// Decides the system phase and the next actions from one observation. Pure: the cockpit
    /// runs the actions, records the tracks, and calls this again on the next event or tick.
    pub fn decide(s: &Snapshot) -> (Phase, Vec<Action>) {
        if !s.bridge {
            return (Phase::Offline, Vec::new());
        }
        if let Err(out) = auth_settled(s) {
            return out;
        }
        if let Err(out) = recon_settled(s) {
            return out;
        }
        let mut actions = Vec::new();
        let syncing: BTreeSet<&str> = if s.notebooks_supported {
            s.needs_sync.iter().map(String::as_str).collect()
        } else {
            BTreeSet::new()
        };
        let provisioning = match s.provision.as_ref() {
            Some((_, t)) if t.waiting(s.now_ms, PROVISION_TIMEOUT_MS) => true,
            _ => match s
                .needs_sync
                .iter()
                .find(|slug| syncing.contains(slug.as_str()))
            {
                Some(slug) => {
                    actions.push(Action::Provision(slug.clone()));
                    true
                }
                None => false,
            },
        };
        let mut to_prime = Vec::new();
        let mut struggling = false;
        for (role, primed) in &s.pool {
            if *primed {
                continue;
            }
            if syncing.contains(NotebookRole::for_tab_role(role).slug()) {
                continue;
            }
            match s.prime.get(role) {
                // In flight or backing off: the retry time lies past the timeout, so one check
                // covers both. A role on its third failed attempt counts as struggling throughout.
                Some(t) if t.open => {
                    struggling |= t.attempts >= DEGRADED_AFTER_ATTEMPTS;
                    let retry_at = t
                        .sent_ms
                        .saturating_add(PRIME_TIMEOUT_MS)
                        .saturating_add(prime_backoff_ms(t.attempts));
                    if s.now_ms >= retry_at {
                        to_prime.push(role.clone());
                    }
                }
                _ => to_prime.push(role.clone()),
            }
        }
        if !to_prime.is_empty() {
            actions.push(Action::Prime(to_prime));
        }
        let primed = s.pool.iter().filter(|(_, p)| *p).count();
        let phase = if provisioning {
            Phase::Provisioning
        } else if primed == s.pool.len() {
            Phase::Ready
        } else if primed > 0 && struggling {
            Phase::Degraded
        } else {
            Phase::Priming
        };
        (phase, actions)
    }
}

// ---------------------------------------------------------------------------
// provision: notebook reconciliation plan and read-back check (E2)
// ---------------------------------------------------------------------------
pub mod provision {
    use super::notebooks::NotebookEntry;
    use super::roles::NotebookRole;
    use super::*;

    /// Notebook slugs the given tab roles use, in first-use order, without repeats.
    pub fn needed_slugs<'a>(tab_roles: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for r in tab_roles {
            let slug = NotebookRole::for_tab_role(r).slug().to_string();
            if !out.contains(&slug) {
                out.push(slug);
            }
        }
        out
    }

    /// What one provisioning run changes in an AI Mode notebook.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct NotebookPlan {
        pub role: String,
        pub notebook_name: String,
        pub set_instructions: bool,
        /// Local sources to upload (new or changed).
        pub add: Vec<String>,
        /// Sources to delete first: changed ones (replaced by the upload) and ones gone locally.
        pub remove: Vec<String>,
    }

    impl NotebookPlan {
        pub fn is_empty(&self) -> bool {
            !self.set_instructions && self.add.is_empty() && self.remove.is_empty()
        }
    }

    pub fn plan(role: &str, entry: &NotebookEntry) -> NotebookPlan {
        let synced: BTreeMap<&str, &str> = entry
            .synced_sources
            .iter()
            .map(|s| (s.name.as_str(), s.sha256.as_str()))
            .collect();
        let mut add = Vec::new();
        let mut remove = Vec::new();
        for s in &entry.sources {
            match synced.get(s.name.as_str()) {
                Some(sha) if *sha == s.sha256 => {}
                Some(_) => {
                    remove.push(s.name.clone());
                    add.push(s.name.clone());
                }
                None => add.push(s.name.clone()),
            }
        }
        for s in &entry.synced_sources {
            if !entry.sources.iter().any(|l| l.name == s.name) {
                remove.push(s.name.clone());
            }
        }
        remove.sort();
        add.sort();
        NotebookPlan {
            role: role.to_string(),
            notebook_name: entry.notebook_name.clone(),
            set_instructions: entry.instructions_sha256 != entry.synced_instructions_sha256,
            add,
            remove,
        }
    }

    /// The `PROVISION_NOTEBOOK` frame. Source files travel ahead of it as `ATTACH_*` frames
    /// with `forMsgId == msg_id`; `remove` names sources to delete before uploading.
    pub fn request_frame(msg_id: &str, plan: &NotebookPlan, instructions: &str) -> Value {
        json!({
            "type": "PROVISION_NOTEBOOK",
            "msgId": msg_id,
            "role": plan.role,
            "notebook": plan.notebook_name,
            "setInstructions": plan.set_instructions,
            "instructions": instructions,
            "removeSources": plan.remove,
        })
    }

    /// The `content` of a `NOTEBOOK_PROVISIONED` reply.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct ProvisionReport {
        pub ok: bool,
        pub step: String,
        pub created: bool,
        pub instructions_sha: String,
        pub sources: Vec<String>,
        pub error: String,
    }

    /// The text the page is expected to hold: line endings unified, trailing whitespace dropped
    /// (editors commonly trim it). The content script hashes its read-back the same way.
    pub fn normalized_instructions(text: &str) -> String {
        text.replace("\r\n", "\n").trim_end().to_string()
    }

    fn stem(name: &str) -> &str {
        name.rsplit_once('.').map_or(name, |(s, _)| s)
    }

    /// A source listed in the notebook UI matches a local name exactly (ignoring case) or by
    /// its name without the last extension, which some UIs hide.
    pub fn source_matches(local: &str, seen: &str) -> bool {
        let seen = seen.trim();
        local.eq_ignore_ascii_case(seen) || stem(local).eq_ignore_ascii_case(seen)
    }

    /// Accepts a report only if the page now holds exactly what the manifest describes:
    /// the instructions hash, every local source, and none of the removed ones.
    pub fn verify(
        entry: &NotebookEntry,
        plan: &NotebookPlan,
        instructions: &str,
        report: &ProvisionReport,
    ) -> Result<(), String> {
        if !report.ok {
            let step = if report.step.is_empty() {
                "unknown"
            } else {
                report.step.as_str()
            };
            return Err(format!("step `{step}` failed: {}", report.error));
        }
        if sha256_hex(instructions.as_bytes()) != entry.instructions_sha256 {
            return Err("local INSTRUCTIONS.md changed during provisioning".into());
        }
        let expected = sha256_hex(normalized_instructions(instructions).as_bytes());
        if report.instructions_sha != expected {
            return Err("instructions read back from the page do not match".into());
        }
        let missing: Vec<&str> = entry
            .sources
            .iter()
            .map(|s| s.name.as_str())
            .filter(|n| !report.sources.iter().any(|seen| source_matches(n, seen)))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "sources missing after upload: {}",
                missing.join(", ")
            ));
        }
        let stale: Vec<&str> = plan
            .remove
            .iter()
            .map(String::as_str)
            .filter(|n| !entry.sources.iter().any(|s| s.name == *n))
            .filter(|n| report.sources.iter().any(|seen| source_matches(n, seen)))
            .collect();
        if !stale.is_empty() {
            return Err(format!(
                "removed sources still listed: {}",
                stale.join(", ")
            ));
        }
        Ok(())
    }
}

/// Appends one JSON line to `.factory/TELEMETRY.jsonl` (shared with the cockpit's logger).
pub fn telemetry(workspace: &Path, event: &str, data: Value) {
    let path = workspace.join(".factory").join("TELEMETRY.jsonl");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", json!({ "event": event, "data": data }));
    }
}

#[cfg(test)]
mod tests {
    use super::lessons::*;
    use super::notebooks::*;
    use super::packs::*;
    use super::roles::*;
    use super::store::*;
    use super::wire::*;
    use super::*;

    fn tmp_workspace(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("df-swarm-ext-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join(".factory")).unwrap();
        p
    }

    fn pseudo_random_bytes(n: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0xff) as u8
            })
            .collect()
    }

    #[test]
    fn chunk_roundtrip_3_5_mb_and_frames_fit_native_messaging_cap() {
        let ws = tmp_workspace("chunk");
        let store = AttachmentStore::open(&ws).unwrap();
        let blob = store
            .put_bytes("shot.png", "image/png", pseudo_random_bytes(3_500_000))
            .unwrap();
        let frames =
            build_dispatch_frames("node-a-1", "compact", true, std::slice::from_ref(&blob));
        assert_eq!(frames[0]["type"], "ATTACH_MANIFEST");
        assert_eq!(frames[0]["attachments"][0]["sha256"], blob.reference.sha256);
        let chunk_frames = frames
            .iter()
            .filter(|f| f["type"] == "ATTACH_CHUNK")
            .count();
        assert_eq!(chunk_frames, 3_500_000usize.div_ceil(CHUNK_RAW_BYTES));
        for f in &frames {
            let len = serde_json::to_string(f).unwrap().len();
            assert!(
                len < NATIVE_HOST_TO_CHROME_MAX,
                "frame of {len} bytes exceeds the 1 MB cap"
            );
        }
        let mut r = Reassembler::default();
        let mut out = None;
        for f in &frames {
            if let Some(b) = r.feed(f).unwrap() {
                out = Some(b);
            }
        }
        assert_eq!(out.unwrap(), blob);
        assert!(store
            .root()
            .join(format!("{}.png", blob.reference.sha256))
            .exists());
    }

    #[test]
    fn reassembler_rejects_tampered_chunk() {
        let ws = tmp_workspace("tamper");
        let store = AttachmentStore::open(&ws).unwrap();
        let blob = store.put_text("CONTEXT_a.md", "hello world").unwrap();
        let mut frames = build_dispatch_frames("m", "", false, &[blob]);
        for f in frames.iter_mut() {
            if f["type"] == "ATTACH_CHUNK" {
                f["data"] = json!(base64::engine::general_purpose::STANDARD.encode(b"hello WORLD"));
            }
        }
        let mut r = Reassembler::default();
        let res: Result<Vec<_>, _> = frames.iter().map(|f| r.feed(f)).collect();
        assert!(res.unwrap_err().contains("sha256 mismatch"));
    }

    #[test]
    fn empty_attachment_still_has_one_chunk() {
        let ws = tmp_workspace("empty");
        let store = AttachmentStore::open(&ws).unwrap();
        let blob = store.put_text("EMPTY.md", "").unwrap();
        let frames = build_dispatch_frames("m", "", false, std::slice::from_ref(&blob));
        let mut r = Reassembler::default();
        let got = frames
            .iter()
            .filter_map(|f| r.feed(f).unwrap())
            .next()
            .unwrap();
        assert_eq!(got.bytes.len(), 0);
    }

    #[test]
    fn accept_matching_follows_browser_rules() {
        assert!(accepts("a.md", "text/markdown", ""));
        assert!(!accepts("main.rs", "text/plain", ".pdf,image/*"));
        assert!(accepts("x.PNG", "image/png", "image/*"));
        assert!(accepts("x.txt", "text/plain", "text/plain,.pdf"));
        let ws = tmp_workspace("accept");
        let mut store = AttachmentStore::open(&ws).unwrap();
        store.accept = ".pdf".into();
        assert!(store.put_text("CONTEXT.md", "x").is_err());
        store.accept = ".pdf,text/plain".into();
        let blob = store.put_text("CONTEXT.md", "x").unwrap();
        assert_eq!(
            (blob.reference.name.as_str(), blob.reference.mime.as_str()),
            ("CONTEXT.md.txt", "text/plain")
        );
    }

    #[test]
    fn packs_are_deterministic_and_fence_safe() {
        let sigs = vec!["pub fn add(a: i32, b: i32) -> i32".to_string()];
        let tricky = "fn f() {}\n// a \x60\x60\x60 run and a \x60\x60\x60\x60 run\n";
        let up = [UpstreamFile {
            node_id: "math",
            target_file: "src/math.rs",
            content: tricky,
            signatures: &sigs,
        }];
        let holdouts = vec![(
            "add.feature".to_string(),
            "Scenario: adds\n  Then 1+1 is 2".to_string(),
        )];
        let a = build_context_pack("main", "src/main.rs", "Use add.", &up, &holdouts);
        let b = build_context_pack("main", "src/main.rs", "Use add.", &up, &holdouts);
        assert_eq!(sha256_hex(a.as_bytes()), sha256_hex(b.as_bytes()));
        assert!(
            a.contains(&format!("{}rust\n", "\x60".repeat(5))),
            "fence must outgrow the 4-backtick run inside content"
        );
        assert!(a.contains("pub fn add"));
        let heal = build_heal_pack(&HealInput {
            node_id: "main",
            target_file: "src/main.rs",
            attempt: 1,
            max_attempts: 2,
            error: "error[E0425]: x",
            current_source: "fn main(){}",
            unified_diff: "-a\n+b",
            lessons: &[],
        });
        assert!(heal.contains("attempt 1/2") && heal.contains(&format!("{FENCE}diff")));
        let mut syms = BTreeMap::new();
        syms.insert("src/math.rs".to_string(), sigs.clone());
        let map = build_repo_map(&["src/math.rs".into(), "Cargo.toml".into()], &syms);
        assert!(map.find("Cargo.toml").unwrap() < map.find("src/math.rs").unwrap());
        assert!(compact_node_prompt("n", "f.rs", "CONTEXT_n.md").contains("CONTEXT_n.md"));
        assert!(!compact_architect_prompt(3, "x", "REPO_MAP.md").contains("__MD_FENCE__"));
    }

    #[test]
    fn notebook_drift_detects_instruction_and_source_changes() {
        let ws = tmp_workspace("drift");
        fs::write(ws.join(".factory/VISION.md"), "v1").unwrap();
        fs::write(ws.join(".factory/REUSE_LEDGER.json"), "{\"a\":1}").unwrap();
        let mut m = materialize(&ws, "demo", "{}").unwrap();
        assert_eq!(m.roles.len(), NotebookRole::ALL.len());
        assert!(
            m.drift_summary().contains_key("worker"),
            "never synced -> drift"
        );
        for role in NotebookRole::ALL {
            assert!(m.mark_synced(role.slug(), "t0"));
        }
        m.save(&ws).unwrap();
        assert!(materialize(&ws, "demo", "{}")
            .unwrap()
            .drift_summary()
            .is_empty());
        fs::write(ws.join(".factory/VISION.md"), "v2").unwrap();
        let after_src = materialize(&ws, "demo", "{}").unwrap();
        assert_eq!(
            after_src.roles["worker"].drift(),
            vec!["source:VISION.md".to_string()]
        );
        let after_schema = materialize(&ws, "demo", "{\"changed\":true}").unwrap();
        assert!(after_schema.roles["architect"]
            .drift()
            .contains(&"instructions".to_string()));
        assert!(!after_schema.roles["worker"]
            .drift()
            .contains(&"instructions".to_string()));
        assert!(ws
            .join(".factory/notebooks/worker/sources/REUSE_LEDGER.json.md")
            .exists());
        let frame = after_schema.notebook_map_frame();
        assert_eq!(frame["notebooks"]["architect"], "DF demo - architect");
    }

    #[test]
    fn role_pools_and_verdicts() {
        assert!(!role_accepts("architect", NodeKind::Code));
        assert!(role_accepts("canvas-worker-1", NodeKind::Review));
        assert!(role_accepts("reviewer-1", NodeKind::Review));
        assert!(!role_accepts("reviewer-1", NodeKind::Code));
        assert_eq!(NodeKind::parse("Research"), NodeKind::Research);
        assert_eq!(
            serde_json::to_string(&NodeKind::Visual).unwrap(),
            "\"visual\""
        );
        assert_eq!(
            NotebookRole::for_tab_role("canvas-worker-2"),
            NotebookRole::Worker
        );
        assert_eq!(
            parse_review_verdict("**APPROVE**\nlooks good"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("REJECT: unbounded read\nsrc/a.rs:10 no limit"),
            ReviewVerdict::Reject("unbounded read\nsrc/a.rs:10 no limit".into())
        );
        assert_eq!(parse_review_verdict("maybe"), ReviewVerdict::Unparsed);
    }

    #[test]
    fn lessons_dedupe_by_error_class() {
        let e1 = "error[E0425]: cannot find value `foo` in this scope\n --> src/a.rs:10:5";
        let e2 = "error[E0425]: cannot find value `bar_baz` in this scope\n --> src/other.rs:99:1";
        assert_eq!(error_class(e1), error_class(e2));
        let ws = tmp_workspace("lessons");
        let mut book = LessonBook::default();
        assert!(book.record(e1, "src/a.rs", 1, "import foo", "t0"));
        assert!(!book.record(e2, "src/other.rs", 2, "", "t1"));
        assert_eq!(book.lessons.values().next().unwrap().occurrences, 2);
        assert_eq!(book.relevant(e2).len(), 1);
        book.save(&ws).unwrap();
        assert!(fs::read_to_string(ws.join(".factory/LESSONS.md"))
            .unwrap()
            .contains("seen 2x"));
        assert_eq!(LessonBook::load(&ws).lessons.len(), 1);
        assert!(summarize_fix("--- a\n+++ b\n-x\n+use crate::foo;\n").starts_with("+1/-1"));
    }

    #[test]
    fn recon_persists_capabilities_and_preserves_inventory() {
        let ws = tmp_workspace("recon");
        fs::write(
            ws.join(".factory/HOST_INVENTORY.json"),
            "{\"drives\":[\"E:\"]}",
        )
        .unwrap();
        let dump = json!({
            "url": "https://www.google.com/search?udm=50",
            "elements": [
                {"tag": "INPUT", "type": "file", "accept": ".pdf,image/*,.txt", "multiple": true},
                {"tag": "BUTTON", "aria": "New chat"},
                {"tag": "DIV", "text": "Notebooks"},
                {"tag": "DIV", "text": "Canvas"}
            ]
        });
        let caps = recon::persist(&ws, "worker-1", "2026-12-20T10:00:00", &dump).unwrap();
        assert!(
            caps.file_input_present && caps.file_input_multiple && caps.notebook_picker_present
        );
        assert!(caps.new_thread_control_present && caps.canvas_tool_present);
        let inv: Value = serde_json::from_str(
            &fs::read_to_string(ws.join(".factory/HOST_INVENTORY.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(inv["drives"][0], "E:");
        assert_eq!(
            recon::load_capabilities(&ws).unwrap().file_input_accept,
            ".pdf,image/*,.txt"
        );
        let reg = selectors::load_or_init(&ws);
        assert_eq!(reg["version"], selectors::REGISTRY_VERSION);
        assert!(ws.join(".factory/SELECTORS.json").exists());
    }
}

/// Exact-behaviour tests written against the nightly mutation report: every assertion here
/// pins a branch that a surviving mutant showed was unchecked.
#[cfg(test)]
mod hardening_tests {
    use super::lessons::*;
    use super::notebooks::*;
    use super::packs::*;
    use super::recon::*;
    use super::roles::*;
    use super::store::*;
    use super::*;

    fn ws(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("dagi-hardening-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join(".factory")).unwrap();
        p
    }

    #[test]
    fn language_and_mime_tables_are_exact() {
        for (path, lang) in [
            ("a.rs", "rust"),
            ("A.RS", "rust"),
            ("a.py", "python"),
            ("a.ts", "typescript"),
            ("a.tsx", "typescript"),
            ("a.js", "javascript"),
            ("a.jsx", "javascript"),
            ("a.mjs", "javascript"),
            ("a.html", "html"),
            ("a.htm", "html"),
            ("a.json", "json"),
            ("a.toml", "toml"),
            ("a.yaml", "yaml"),
            ("a.yml", "yaml"),
            ("a.md", "markdown"),
            ("a.ps1", "powershell"),
            ("a.sh", "bash"),
            ("a.feature", "gherkin"),
            ("a.xyz", "text"),
        ] {
            assert_eq!(lang_for_path(path), lang, "{path}");
        }
        for (name, mime) in [
            ("a.md", "text/markdown"),
            ("a.txt", "text/plain"),
            ("a.json", "application/json"),
            ("a.csv", "text/csv"),
            ("a.pdf", "application/pdf"),
            ("a.png", "image/png"),
            ("a.jpg", "image/jpeg"),
            ("a.JPEG", "image/jpeg"),
            ("a.webp", "image/webp"),
            ("a.gif", "image/gif"),
            ("a.html", "text/html"),
            ("a.htm", "text/html"),
            ("a.unknown", "text/plain"),
        ] {
            assert_eq!(mime_for(name), mime, "{name}");
        }
    }

    #[test]
    fn fence_is_minimal_and_longer_than_any_inner_run() {
        assert_eq!(fence_for("plain text"), FENCE);
        assert_eq!(fence_for("one ` two ``"), FENCE);
        assert_eq!(fence_for("x ```` y"), "\x60".repeat(5));
    }

    #[test]
    fn safe_stem_rules() {
        assert_eq!(safe_stem("a/b c.rs"), "a_b_c_rs");
        assert_eq!(safe_stem("node-1_x"), "node-1_x");
        assert_eq!(safe_stem("_x_"), "x");
        assert_eq!(safe_stem("///"), "node");
        assert_eq!(safe_stem(&"a".repeat(100)).len(), 80);
    }

    #[test]
    fn attachment_size_cap_is_inclusive() {
        let st = AttachmentStore::open(&ws("cap")).unwrap();
        assert!(st
            .put_bytes("max.png", "image/png", vec![7u8; MAX_ATTACHMENT_BYTES])
            .is_ok());
        let err = st
            .put_bytes("over.png", "image/png", vec![7u8; MAX_ATTACHMENT_BYTES + 1])
            .unwrap_err();
        assert!(err.contains("cap"), "{err}");
    }

    #[test]
    fn optional_pack_sections_appear_only_with_content() {
        let pack = build_context_pack("n", "a.rs", "spec", &[], &[]);
        assert!(pack.contains("_None: this node has no dependencies._"));
        assert!(!pack.contains("Acceptance scenarios"));
        let base = HealInput {
            node_id: "n",
            target_file: "a.rs",
            attempt: 2,
            max_attempts: 2,
            error: "boom",
            current_source: "fn a() {}",
            unified_diff: "",
            lessons: &[],
        };
        let heal = build_heal_pack(&base);
        assert!(!heal.contains("Known lessons") && !heal.contains("Diff against"));
        let lessons = vec!["E0425 -> import it".to_string()];
        let heal2 = build_heal_pack(&HealInput {
            unified_diff: "+x",
            lessons: &lessons,
            ..base
        });
        assert!(heal2.contains("## Known lessons for this error class\n\n- E0425 -> import it"));
        assert!(heal2.contains("Diff against the last verified version"));
        let map = build_repo_map(&["a.rs".into()], &BTreeMap::new());
        assert!(!map.contains("Public symbols"));
        let mut syms = BTreeMap::new();
        syms.insert("empty.rs".to_string(), Vec::new());
        syms.insert("a.rs".to_string(), vec!["pub fn a()".to_string()]);
        let map2 = build_repo_map(&["a.rs".into()], &syms);
        assert!(map2.contains("### `a.rs`") && !map2.contains("### `empty.rs`"));
    }

    #[test]
    fn compact_prompts_name_everything_the_model_needs() {
        let h = compact_heal_prompt("n7", "src/x.rs", "HEAL_n7_1.md", 1, 2);
        assert!(
            h.contains("`src/x.rs`")
                && h.contains("`n7`")
                && h.contains("HEAL_n7_1.md")
                && h.contains("attempt 1/2")
        );
        let a = compact_architect_prompt(4, "build a CLI", "REPO_MAP.md");
        assert!(a.contains("4 parallel workers") && a.contains("USER INTENT: build a CLI"));
        assert!(a.contains("REPO_MAP.md") && a.contains(&format!("{FENCE}json")));
    }

    #[test]
    fn node_kind_round_trips() {
        for (k, s) in [
            (NodeKind::Code, "code"),
            (NodeKind::Test, "test"),
            (NodeKind::Research, "research"),
            (NodeKind::Review, "review"),
            (NodeKind::Visual, "visual"),
        ] {
            assert_eq!(k.as_str(), s);
            assert_eq!(NodeKind::parse(s), k);
            assert_eq!(NodeKind::parse(&format!(" {} ", s.to_uppercase())), k);
        }
        assert_eq!(NodeKind::parse("unknown"), NodeKind::Code);
        assert_eq!(NodeKind::Review.notebook_role(), NotebookRole::Reviewer);
        assert_eq!(NodeKind::Test.notebook_role(), NotebookRole::Worker);
    }

    #[test]
    fn review_verdict_strips_markdown_decoration() {
        assert_eq!(parse_review_verdict("## APPROVE"), ReviewVerdict::Approve);
        assert_eq!(
            parse_review_verdict("\x60APPROVE\x60"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("**REJECT** - no tests"),
            ReviewVerdict::Reject("no tests".into())
        );
        assert_eq!(parse_review_verdict(""), ReviewVerdict::Unparsed);
    }

    #[test]
    fn drift_reports_removed_sources_only_when_removed() {
        let src = |n: &str| SourceEntry {
            name: n.into(),
            sha256: "h".into(),
        };
        let entry = NotebookEntry {
            instructions_sha256: "i".into(),
            synced_instructions_sha256: "i".into(),
            sources: vec![src("kept.md")],
            synced_sources: vec![src("kept.md"), src("gone.md")],
            ..Default::default()
        };
        assert_eq!(entry.drift(), vec!["removed:gone.md".to_string()]);
    }

    #[test]
    fn registry_frame_wraps_the_registry() {
        let reg = selectors::default_registry();
        let frame = selectors::registry_frame(&reg);
        assert_eq!(frame["type"], "SELECTOR_REGISTRY");
        assert_eq!(frame["registry"], reg);
    }

    #[test]
    fn error_class_normalisation() {
        assert_eq!(
            error_class("warning: unused\nerror[E0308]: mismatched types"),
            "error[E#]: mismatched types"
        );
        assert_eq!(
            error_class("note: x\nTypeError: y is not a function"),
            "TypeError: y is not a function"
        );
        assert_eq!(
            error_class("note\nbuild failed: error[E0599]: no method"),
            "build failed: error[E#]: no method"
        );
        assert_eq!(error_class("\n\n  something bad 42  \n"), "something bad #");
        assert_eq!(
            error_class("error: cannot find \x60foo\x60 in 'bar' or \"baz\""),
            "error: cannot find \x60_\x60 in '_' or \"_\""
        );
        assert_eq!(
            error_class("error:   too    many   spaces"),
            "error: too many spaces"
        );
        assert_eq!(error_class("error 123 and 4"), "error # and #");
        assert_eq!(error_class("error: at src/lib here"), "error: at here");
        assert_eq!(error_class("error: at C:\\x\\y here"), "error: at here");
        assert_eq!(
            error_class("error: oops main.rs:3 here"),
            "error: oops here"
        );
    }

    #[test]
    fn lessons_keep_the_last_useful_fix_and_only_match_their_class() {
        let mut book = LessonBook::default();
        let e = "error[E0425]: cannot find value \x60x\x60";
        assert!(book.record(e, "a.rs", 1, "import x", "t0"));
        assert!(!book.record(e, "b.rs", 1, "   ", "t1"));
        let lesson = book.lessons.values().next().unwrap();
        assert_eq!(lesson.fix_summary, "import x");
        assert_eq!(
            book.relevant(e),
            vec![format!("{} -> import x", error_class(e))]
        );
        assert!(book.relevant("error[E0599]: no method").is_empty());
        assert!(
            !book.record("", "a.rs", 1, "x", "t2"),
            "empty errors are not lessons"
        );
    }

    #[test]
    fn fix_summary_skips_blank_additions() {
        assert_eq!(
            summarize_fix("+\n+  real change\n+other\n-old"),
            "+3/-1 lines; first change: real change"
        );
        assert_eq!(summarize_fix("-only removal"), "+0/-1 lines");
    }

    #[test]
    fn capability_detection_is_precise() {
        let caps = derive_capabilities(
            &json!({ "elements": [
                { "tag": "INPUT", "type": "text", "accept": ".md" },
                { "tag": "BUTTON", "type": "file" },
                { "tag": "DIV", "text": "canvases gallery" }
            ]}),
            "t-obs",
        );
        assert!(!caps.file_input_present && caps.file_input_accept.is_empty());
        assert!(
            !caps.canvas_tool_present,
            "'canvases' is not the Canvas tool"
        );
        assert_eq!(caps.observed_at, "t-obs");
        for label in ["New chat", "New thread", "New search"] {
            let c = derive_capabilities(
                &json!({ "elements": [{ "tag": "BUTTON", "aria": label }] }),
                "t",
            );
            assert!(c.new_thread_control_present, "{label}");
        }
        let c = derive_capabilities(
            &json!({ "elements": [{ "tag": "BUTTON", "title": "Open Canvas" }] }),
            "t",
        );
        assert!(c.canvas_tool_present);
    }

    #[test]
    fn telemetry_appends_json_lines() {
        let w = ws("telemetry");
        telemetry(&w, "UNIT", json!({ "n": 1 }));
        telemetry(&w, "UNIT", json!({ "n": 2 }));
        let body = fs::read_to_string(w.join(".factory/TELEMETRY.jsonl")).unwrap();
        let lines: Vec<Value> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], json!({ "event": "UNIT", "data": { "n": 2 } }));
    }
}

/// E1 (lifecycle) and E2 (provisioning) behaviour, pinned branch by branch.
#[cfg(test)]
mod lifecycle_provision_tests {
    use super::lifecycle::*;
    use super::notebooks::*;
    use super::provision::*;
    use super::*;

    fn pool(entries: &[(&str, bool)]) -> Vec<(String, bool)> {
        entries.iter().map(|(r, p)| (r.to_string(), *p)).collect()
    }

    /// Bridge up, signed in, recon done, notebooks supported and synced, nothing primed.
    fn booted(now_ms: u64) -> Snapshot {
        Snapshot {
            now_ms,
            bridge: true,
            auth: Auth::SignedIn,
            capabilities_known: true,
            notebooks_supported: true,
            pool: pool(&[("architect", false), ("worker-1", false)]),
            ..Default::default()
        }
    }

    fn open_track(sent_ms: u64, attempts: u32) -> Track {
        Track {
            sent_ms,
            attempts,
            open: true,
        }
    }

    #[test]
    fn phase_names_and_dispatch_permission() {
        let all = [
            (Phase::Offline, "offline", false),
            (Phase::HumanGate, "human-gate", false),
            (Phase::AuthRequired, "auth-required", false),
            (Phase::Calibrating, "calibrating", false),
            (Phase::Provisioning, "provisioning", false),
            (Phase::Priming, "priming", true),
            (Phase::Degraded, "degraded", true),
            (Phase::Ready, "ready", true),
        ];
        for (p, name, dispatch) in all {
            assert_eq!(p.as_str(), name);
            assert_eq!(p.may_dispatch(), dispatch, "{name}");
        }
        assert_eq!(Auth::from_report(Some(true)), Auth::SignedIn);
        assert_eq!(Auth::from_report(Some(false)), Auth::SignedOut);
        assert_eq!(Auth::from_report(None), Auth::Indeterminate);
        assert_eq!(Auth::default(), Auth::Unknown);
    }

    #[test]
    fn tracks_count_timeouts_and_reset_on_answer() {
        let first = Track::start(None, 100);
        assert_eq!((first.sent_ms, first.attempts, first.open), (100, 1, true));
        let second = Track::start(Some(&first), 200);
        assert_eq!((second.sent_ms, second.attempts), (200, 2));
        let mut done = second;
        done.answered();
        assert_eq!((done.open, done.attempts, done.sent_ms), (false, 0, 200));
        assert_eq!(Track::start(Some(&done), 300).attempts, 1);
        // A closed track starts a fresh streak whatever it counted before.
        let closed = Track {
            sent_ms: 0,
            attempts: 3,
            open: false,
        };
        assert_eq!(Track::start(Some(&closed), 1).attempts, 1);
        assert!(first.waiting(100, 10) && first.waiting(109, 10));
        assert!(!first.waiting(110, 10) && first.timed_out(110, 10));
        assert!(!first.timed_out(109, 10));
        assert!(!done.waiting(0, 10_000) && !done.timed_out(10_000_000, 1));
    }

    #[test]
    fn prime_backoff_doubles_and_caps() {
        assert_eq!(prime_backoff_ms(0), 0);
        assert_eq!(prime_backoff_ms(1), PRIME_BACKOFF_BASE_MS);
        assert_eq!(prime_backoff_ms(2), 2 * PRIME_BACKOFF_BASE_MS);
        assert_eq!(prime_backoff_ms(3), 4 * PRIME_BACKOFF_BASE_MS);
        assert_eq!(prime_backoff_ms(7), PRIME_BACKOFF_CAP_MS);
        assert_eq!(prime_backoff_ms(u32::MAX), PRIME_BACKOFF_CAP_MS);
    }

    #[test]
    fn offline_until_the_bridge_connects() {
        let s = Snapshot {
            bridge: false,
            ..booted(0)
        };
        assert_eq!(decide(&s), (Phase::Offline, vec![]));
    }

    #[test]
    fn auth_is_probed_first_and_waits_for_the_answer() {
        let mut s = Snapshot {
            auth: Auth::Unknown,
            capabilities_known: false,
            ..booted(1_000)
        };
        assert_eq!(decide(&s), (Phase::Calibrating, vec![Action::ProbeAuth]));
        s.auth_probe = Some(open_track(1_000, 1));
        assert_eq!(decide(&s), (Phase::Calibrating, vec![]));
        s.now_ms = 1_000 + AUTH_TIMEOUT_MS;
        assert_eq!(decide(&s), (Phase::Calibrating, vec![Action::ProbeAuth]));
        // After MAX_AUTH_TIMEOUTS unanswered probes, boot goes on with auth unknown.
        s.auth_probe = Some(open_track(1_000, MAX_AUTH_TIMEOUTS));
        assert_eq!(decide(&s), (Phase::Calibrating, vec![Action::RequestRecon]));
        s.auth_probe = Some(open_track(1_000, MAX_AUTH_TIMEOUTS - 1));
        assert_eq!(decide(&s).1, vec![Action::ProbeAuth]);
    }

    #[test]
    fn indeterminate_auth_proceeds() {
        let s = Snapshot {
            auth: Auth::Indeterminate,
            ..booted(0)
        };
        assert_eq!(
            decide(&s),
            (
                Phase::Priming,
                vec![Action::Prime(vec!["architect".into(), "worker-1".into()])]
            )
        );
    }

    #[test]
    fn signed_out_blocks_and_reprobes_on_a_slow_cadence() {
        let mut s = Snapshot {
            auth: Auth::SignedOut,
            ..booted(50_000)
        };
        assert_eq!(decide(&s), (Phase::AuthRequired, vec![Action::ProbeAuth]));
        let mut t = open_track(50_000, 1);
        t.answered();
        s.auth_probe = Some(t);
        assert_eq!(decide(&s), (Phase::AuthRequired, vec![]));
        s.now_ms = 50_000 + REPROBE_MS - 1;
        assert_eq!(decide(&s), (Phase::AuthRequired, vec![]));
        s.now_ms = 50_000 + REPROBE_MS;
        assert_eq!(decide(&s), (Phase::AuthRequired, vec![Action::ProbeAuth]));
    }

    #[test]
    fn a_human_gate_outranks_auth_and_stops_everything_else() {
        let mut s = Snapshot {
            human_gate: "unusual traffic".into(),
            ..booted(0)
        };
        assert_eq!(decide(&s), (Phase::HumanGate, vec![Action::ProbeAuth]));
        s.auth = Auth::SignedOut;
        assert_eq!(decide(&s).0, Phase::HumanGate);
        s.auth_probe = Some(open_track(0, 1));
        assert_eq!(decide(&s), (Phase::Calibrating, vec![]));
    }

    #[test]
    fn recon_runs_once_with_timeouts_and_a_give_up() {
        let mut s = Snapshot {
            capabilities_known: false,
            ..booted(10)
        };
        assert_eq!(decide(&s), (Phase::Calibrating, vec![Action::RequestRecon]));
        s.recon = Some(open_track(10, 1));
        assert_eq!(decide(&s), (Phase::Calibrating, vec![]));
        s.now_ms = 10 + RECON_TIMEOUT_MS;
        assert_eq!(decide(&s), (Phase::Calibrating, vec![Action::RequestRecon]));
        s.recon = Some(open_track(10, MAX_RECON_TIMEOUTS - 1));
        assert_eq!(decide(&s).1, vec![Action::RequestRecon]);
        s.recon = Some(open_track(10, MAX_RECON_TIMEOUTS));
        assert_eq!(decide(&s).0, Phase::Priming);
        // An answered recon with no capabilities (unparseable dump) asks again.
        let mut answered = open_track(10, 1);
        answered.answered();
        s.recon = Some(answered);
        assert_eq!(decide(&s).1, vec![Action::RequestRecon]);
    }

    #[test]
    fn provisioning_runs_one_notebook_at_a_time_and_holds_its_roles() {
        let mut s = Snapshot {
            needs_sync: vec!["worker".into(), "architect".into()],
            ..booted(0)
        };
        assert_eq!(
            decide(&s),
            (
                Phase::Provisioning,
                vec![Action::Provision("worker".into())]
            )
        );
        s.provision = Some(("worker".into(), open_track(0, 1)));
        assert_eq!(decide(&s), (Phase::Provisioning, vec![]));
        // The worker notebook synced: its tab primes while the architect notebook syncs.
        s.needs_sync = vec!["architect".into()];
        s.provision = Some(("architect".into(), open_track(0, 1)));
        assert_eq!(
            decide(&s),
            (
                Phase::Provisioning,
                vec![Action::Prime(vec!["worker-1".into()])]
            )
        );
        // A provision that timed out is issued again.
        s.now_ms = PROVISION_TIMEOUT_MS;
        assert_eq!(
            decide(&s).1,
            vec![
                Action::Provision("architect".into()),
                Action::Prime(vec!["worker-1".into()])
            ]
        );
    }

    #[test]
    fn without_notebook_support_provisioning_is_skipped() {
        let s = Snapshot {
            notebooks_supported: false,
            needs_sync: vec!["architect".into(), "worker".into()],
            ..booted(0)
        };
        assert_eq!(
            decide(&s),
            (
                Phase::Priming,
                vec![Action::Prime(vec!["architect".into(), "worker-1".into()])]
            )
        );
    }

    #[test]
    fn priming_targets_only_missing_roles_and_backs_off() {
        let mut s = Snapshot {
            pool: pool(&[("architect", true), ("worker-1", false), ("worker-2", true)]),
            ..booted(0)
        };
        assert_eq!(
            decide(&s),
            (Phase::Priming, vec![Action::Prime(vec!["worker-1".into()])])
        );
        s.prime.insert("worker-1".into(), open_track(0, 1));
        assert_eq!(decide(&s), (Phase::Priming, vec![]));
        let retry = PRIME_TIMEOUT_MS + prime_backoff_ms(1);
        s.now_ms = retry - 1;
        assert_eq!(decide(&s), (Phase::Priming, vec![]));
        s.now_ms = retry;
        assert_eq!(decide(&s).1, vec![Action::Prime(vec!["worker-1".into()])]);
        // A closed track (primed earlier, tab lost since) re-primes at once.
        let mut closed = open_track(0, 1);
        closed.answered();
        s.prime.insert("worker-1".into(), closed);
        s.now_ms = 1;
        assert_eq!(decide(&s).1, vec![Action::Prime(vec!["worker-1".into()])]);
    }

    #[test]
    fn repeated_prime_failures_degrade_but_keep_retrying() {
        let mut s = Snapshot {
            pool: pool(&[("architect", true), ("worker-1", false)]),
            ..booted(0)
        };
        s.prime
            .insert("worker-1".into(), open_track(0, DEGRADED_AFTER_ATTEMPTS));
        s.now_ms = PRIME_TIMEOUT_MS;
        assert_eq!(decide(&s), (Phase::Degraded, vec![]));
        s.now_ms = PRIME_TIMEOUT_MS + prime_backoff_ms(DEGRADED_AFTER_ATTEMPTS);
        assert_eq!(
            decide(&s),
            (
                Phase::Degraded,
                vec![Action::Prime(vec!["worker-1".into()])]
            )
        );
        s.prime.insert(
            "worker-1".into(),
            open_track(0, DEGRADED_AFTER_ATTEMPTS - 1),
        );
        s.now_ms = PRIME_TIMEOUT_MS;
        assert_eq!(decide(&s).0, Phase::Priming);
        // Still degraded while the next attempt is in flight.
        s.prime
            .insert("worker-1".into(), open_track(0, DEGRADED_AFTER_ATTEMPTS));
        s.now_ms = 1;
        assert_eq!(decide(&s), (Phase::Degraded, vec![]));
        // Nothing primed at all is never "degraded": it is still priming.
        s.pool = pool(&[("architect", false), ("worker-1", false)]);
        s.prime
            .insert("worker-1".into(), open_track(0, DEGRADED_AFTER_ATTEMPTS));
        s.prime.insert("architect".into(), open_track(0, 1));
        s.now_ms = 1;
        assert_eq!(decide(&s), (Phase::Priming, vec![]));
    }

    #[test]
    fn everything_primed_is_ready() {
        let s = Snapshot {
            pool: pool(&[("architect", true), ("worker-1", true)]),
            ..booted(0)
        };
        assert_eq!(decide(&s), (Phase::Ready, vec![]));
    }

    fn entry() -> NotebookEntry {
        let instructions = "Be exact.\n";
        NotebookEntry {
            notebook_name: "DF demo - worker".into(),
            instructions_version: 1,
            instructions_sha256: sha256_hex(instructions.as_bytes()),
            sources: vec![
                SourceEntry {
                    name: "VISION.md".into(),
                    sha256: "v2".into(),
                },
                SourceEntry {
                    name: "LESSONS.md".into(),
                    sha256: "l1".into(),
                },
                SourceEntry {
                    name: "REUSE_LEDGER.json.md".into(),
                    sha256: "r1".into(),
                },
            ],
            synced_instructions_sha256: String::new(),
            synced_sources: vec![
                SourceEntry {
                    name: "VISION.md".into(),
                    sha256: "v1".into(),
                },
                SourceEntry {
                    name: "LESSONS.md".into(),
                    sha256: "l1".into(),
                },
                SourceEntry {
                    name: "OLD.md".into(),
                    sha256: "o1".into(),
                },
            ],
            last_synced: String::new(),
        }
    }

    #[test]
    fn needed_slugs_follow_the_tab_roles() {
        assert_eq!(
            needed_slugs([
                "architect",
                "worker-1",
                "worker-2",
                "reviewer-1",
                "architect"
            ]),
            vec!["architect", "worker", "reviewer"]
        );
        assert!(needed_slugs(Vec::<&str>::new()).is_empty());
    }

    #[test]
    fn plan_replaces_changed_adds_new_and_removes_gone() {
        let p = plan("worker", &entry());
        assert_eq!(p.role, "worker");
        assert_eq!(p.notebook_name, "DF demo - worker");
        assert!(p.set_instructions);
        assert_eq!(p.add, vec!["REUSE_LEDGER.json.md", "VISION.md"]);
        assert_eq!(p.remove, vec!["OLD.md", "VISION.md"]);
        assert!(!p.is_empty());

        let mut synced = entry();
        synced.synced_instructions_sha256 = synced.instructions_sha256.clone();
        synced.synced_sources = synced.sources.clone();
        let none = plan("worker", &synced);
        assert!(!none.set_instructions && none.add.is_empty() && none.remove.is_empty());
        assert!(none.is_empty());
        for only in [
            NotebookPlan {
                set_instructions: true,
                ..none.clone()
            },
            NotebookPlan {
                add: vec!["a".into()],
                ..none.clone()
            },
            NotebookPlan {
                remove: vec!["a".into()],
                ..none.clone()
            },
        ] {
            assert!(!only.is_empty());
        }
    }

    #[test]
    fn request_frame_carries_the_plan() {
        let p = plan("worker", &entry());
        let f = request_frame("prov-1", &p, "Be exact.\n");
        assert_eq!(f["type"], "PROVISION_NOTEBOOK");
        assert_eq!(f["msgId"], "prov-1");
        assert_eq!(f["role"], "worker");
        assert_eq!(f["notebook"], "DF demo - worker");
        assert_eq!(f["setInstructions"], true);
        assert_eq!(f["instructions"], "Be exact.\n");
        assert_eq!(f["removeSources"], json!(["OLD.md", "VISION.md"]));
    }

    #[test]
    fn source_names_match_exactly_or_without_the_extension() {
        assert!(source_matches("VISION.md", "VISION.md"));
        assert!(source_matches("VISION.md", " vision.md "));
        assert!(source_matches("VISION.md", "VISION"));
        assert!(source_matches("REUSE_LEDGER.json.md", "REUSE_LEDGER.json"));
        assert!(source_matches("README", "readme"));
        assert!(!source_matches("VISION.md", "VISION.txt"));
        assert!(!source_matches("VISION.md", "LESSONS.md"));
        assert_eq!(normalized_instructions("a\r\nb\n\n  "), "a\nb");
    }

    fn good_report() -> ProvisionReport {
        serde_json::from_value(json!({
            "ok": true,
            "step": "done",
            "created": true,
            "instructionsSha": sha256_hex(b"Be exact."),
            "sources": ["VISION", "LESSONS.md", "REUSE_LEDGER.json.md"],
        }))
        .unwrap()
    }

    #[test]
    fn verify_accepts_only_an_exact_read_back() {
        let e = entry();
        let p = plan("worker", &e);
        let text = "Be exact.\n";
        let r = good_report();
        assert!(r.created && r.error.is_empty());
        assert_eq!(verify(&e, &p, text, &r), Ok(()));

        let failed = ProvisionReport {
            ok: false,
            step: "edit-instructions".into(),
            error: "no editor".into(),
            ..r.clone()
        };
        assert_eq!(
            verify(&e, &p, text, &failed),
            Err("step `edit-instructions` failed: no editor".into())
        );
        let anon = ProvisionReport {
            ok: false,
            step: String::new(),
            error: "boom".into(),
            ..r.clone()
        };
        assert_eq!(
            verify(&e, &p, text, &anon),
            Err("step `unknown` failed: boom".into())
        );
        assert_eq!(
            verify(&e, &p, "Be vague.\n", &r),
            Err("local INSTRUCTIONS.md changed during provisioning".into())
        );
        let wrong_sha = ProvisionReport {
            instructions_sha: sha256_hex(b"Be exact.\n"),
            ..r.clone()
        };
        assert_eq!(
            verify(&e, &p, text, &wrong_sha),
            Err("instructions read back from the page do not match".into())
        );
        let missing = ProvisionReport {
            sources: vec!["VISION.md".into()],
            ..r.clone()
        };
        assert_eq!(
            verify(&e, &p, text, &missing),
            Err("sources missing after upload: LESSONS.md, REUSE_LEDGER.json.md".into())
        );
        let stale = ProvisionReport {
            sources: vec![
                "VISION.md".into(),
                "LESSONS.md".into(),
                "REUSE_LEDGER.json.md".into(),
                "old".into(),
            ],
            ..r.clone()
        };
        assert_eq!(
            verify(&e, &p, text, &stale),
            Err("removed sources still listed: OLD.md".into())
        );
    }

    #[test]
    fn registry_v2_carries_the_notebook_and_auth_keys() {
        let reg = selectors::default_registry();
        assert_eq!(reg["version"], 2);
        for key in [
            "notebooksNavText",
            "newNotebookText",
            "notebookTitleInput",
            "notebookMoreText",
            "editInstructionsText",
            "instructionsInput",
            "saveText",
            "addSourcesText",
            "sourceItem",
            "removeSourceText",
            "confirmText",
            "signInLink",
            "accountMarker",
            "humanGateMarkers",
            "humanGateText",
        ] {
            assert!(
                reg[key].as_array().is_some_and(|a| !a.is_empty()),
                "{key} missing"
            );
        }
    }

    #[test]
    fn an_older_registry_file_is_upgraded_and_a_current_one_kept() {
        let ws = std::env::temp_dir().join(format!("dagi-registry-up-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join(".factory")).unwrap();
        let p = selectors::path(&ws);
        fs::write(&p, r#"{"version":1,"promptInput":["textarea.old"]}"#).unwrap();
        let reg = selectors::load_or_init(&ws);
        assert_eq!(reg, selectors::default_registry());
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(on_disk, selectors::default_registry());
        for ver in [2, 9] {
            let custom = json!({ "version": ver, "promptInput": ["textarea.mine"] });
            fs::write(&p, custom.to_string()).unwrap();
            assert_eq!(selectors::load_or_init(&ws), custom);
        }
        fs::write(&p, r#"{"promptInput":["x"]}"#).unwrap();
        assert_eq!(selectors::load_or_init(&ws), selectors::default_registry());
    }
}
