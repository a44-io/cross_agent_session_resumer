//! Amp provider — reads/writes threads from Amp's local JSON thread store.
//!
//! Amp stores each conversation "thread" as a single JSON file named by thread ID.
//! In recent versions the VS Code extension migrates threads from VS Code
//! `globalStorage` into a centralized data directory.
//!
//! ## Centralized thread storage (preferred)
//!
//! - Linux (default): `~/.local/share/amp/threads/<thread-id>.json`
//! - Controlled by `XDG_DATA_HOME` (and casr override `AMP_DATA_HOME`)
//! - Direct casr override: `AMP_HOME` points to the directory that contains `threads/`
//!
//! ## Legacy VS Code extension storage (fallback during migration)
//!
//! - `<HOST_CONFIG>/User/globalStorage/sourcegraph.amp/threads3/<thread-id>.json`
//! - Where `<HOST_CONFIG>` can be VS Code (`Code`, `Code - Insiders`, `VSCodium`),
//!   Cursor, or Windsurf.
//!
//! ## Current Amp has its threads on a server
//!
//! The CLI (checked with 0.0.1797854438 of December 2026) asks ampcode.com for
//! every thread. It never opens the files above, not even if the server doesn't
//! know the thread. Its own way in is `amp threads import`, which takes the
//! sessions of Claude Code, Codex and others, uploads them and creates
//! read-only threads. A dry run of it accepts what casr writes for Claude Code
//! and Codex.
//!
//! `amp threads export` prints a thread the way the files above have it, so
//! casr reads that output with `--source <file>`.
//!
//! ## Messages
//!
//! The format is Amp-internal. The blocks below are what `amp threads import`
//! uploads and `amp threads markdown` shows, seen with a server that stands in
//! for Amp's. No thread from a real account was at hand.
//!
//! - A message has a `role` (`user`, `assistant`, `info`) and an array
//!   `content`. The time is in `meta.sentAt`, if there is one
//! - `{"type":"text","text":…}`, `{"type":"thinking","thinking":…}`
//! - `{"type":"tool_use","id":…,"name":…,"input":…}`
//! - `{"type":"tool_result","toolUseID":…,"run":…}` with
//!   `{"status":"done","result":…}` or `{"status":"error","error":{"message":…}}`.
//!   Commands have the result `{"output":…,"exitCode":…}`. In older threads the
//!   text can be in `progress`, where casr writes it too
//! - `{"type":"manual_bash_invocation","args":{"cmd":…},"toolRun":…}` in an
//!   `info` message: a command the user ran. `toolRun` is like `run`

use std::path::{Path, PathBuf};

use anyhow::Context;
use tracing::{debug, trace};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    flatten_content, flatten_text, normalize_role, reindex_messages, truncate_title,
};
use crate::providers::{Provider, ProviderCapabilities, WriteOptions, WrittenSession};

/// VS Code Marketplace extension identifier.
const AMP_EXTENSION_ID: &str = "sourcegraph.amp";

/// Centralized thread directory name.
const CENTRAL_THREADS_DIR: &str = "threads";
/// Legacy thread directory name under VS Code globalStorage.
const LEGACY_THREADS_DIR: &str = "threads3";

/// Amp provider implementation.
pub struct Amp;

impl Amp {
    fn amp_home_dir() -> Option<PathBuf> {
        if let Ok(home) = std::env::var("AMP_HOME") {
            return Some(PathBuf::from(home));
        }

        // Match Amp's own centralized storage behavior: XDG_DATA_HOME or ~/.local/share.
        if let Ok(data_home) = std::env::var("AMP_DATA_HOME") {
            return Some(PathBuf::from(data_home).join("amp"));
        }

        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            return Some(PathBuf::from(xdg).join("amp"));
        }

        dirs::home_dir().map(|h| h.join(".local").join("share").join("amp"))
    }

    fn centralized_threads_root() -> Option<PathBuf> {
        Self::amp_home_dir().map(|h| h.join(CENTRAL_THREADS_DIR))
    }

    fn legacy_threads_roots() -> Vec<PathBuf> {
        // Editor config roots that can host VS Code-style `User/globalStorage`.
        // Probe both config_dir and data_dir to cover Linux/Windows vs macOS.
        let mut host_roots: Vec<PathBuf> = Vec::new();
        if let Some(cfg) = dirs::config_dir() {
            host_roots.push(cfg.join("Code"));
            host_roots.push(cfg.join("Code - Insiders"));
            host_roots.push(cfg.join("VSCodium"));
            host_roots.push(cfg.join("Cursor"));
            host_roots.push(cfg.join("Windsurf"));
        }
        if let Some(data) = dirs::data_dir() {
            host_roots.push(data.join("Code"));
            host_roots.push(data.join("Code - Insiders"));
            host_roots.push(data.join("VSCodium"));
            host_roots.push(data.join("Cursor"));
            host_roots.push(data.join("Windsurf"));
        }

        host_roots.sort();
        host_roots.dedup();

        host_roots
            .into_iter()
            .map(|host| {
                host.join("User")
                    .join("globalStorage")
                    .join(AMP_EXTENSION_ID)
                    .join(LEGACY_THREADS_DIR)
            })
            .filter(|p| p.is_dir())
            .collect()
    }

    fn looks_like_thread_id(session_id: &str) -> bool {
        let Some(rest) = session_id.strip_prefix("T-") else {
            return false;
        };
        uuid::Uuid::parse_str(rest).is_ok()
    }

    fn owns_session_in_roots(session_id: &str, roots: &[PathBuf]) -> Option<PathBuf> {
        if !Self::looks_like_thread_id(session_id) {
            return None;
        }
        for root in roots {
            let candidate = root.join(format!("{session_id}.json"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn read_json(path: &Path) -> anyhow::Result<serde_json::Value> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let reader = std::io::BufReader::new(file);
        serde_json::from_reader(reader).with_context(|| format!("invalid json: {}", path.display()))
    }

    fn file_uri_to_path(s: &str) -> Option<PathBuf> {
        let rest = s.strip_prefix("file://")?;
        // Handle file://localhost/... by stripping host component.
        let rest = rest.strip_prefix("localhost/").unwrap_or(rest);
        let decoded = urlencoding::decode(rest).ok()?.into_owned();
        // Keep leading slash if present (file:///... => rest starts with '/').
        Some(PathBuf::from(decoded))
    }

    fn extract_workspace(thread: &serde_json::Value) -> Option<PathBuf> {
        let env_init = thread
            .get("env")
            .and_then(|v| v.get("initial"))
            .and_then(|v| v.as_object())?;

        // 1) explicit cwd
        if let Some(cwd) = env_init.get("cwd").and_then(|v| v.as_str()) {
            return Some(PathBuf::from(cwd));
        }

        // 2) first workspace tree URI
        if let Some(serde_json::Value::Array(trees)) = env_init.get("trees") {
            for t in trees {
                let Some(obj) = t.as_object() else { continue };
                let Some(uri) = obj.get("uri") else { continue };
                match uri {
                    serde_json::Value::String(s) => {
                        if let Some(p) = Self::file_uri_to_path(s) {
                            return Some(p);
                        }
                        // Some builds may store plain paths.
                        if !s.is_empty() {
                            return Some(PathBuf::from(s));
                        }
                    }
                    serde_json::Value::Object(o) => {
                        if let Some(fs_path) = o.get("fsPath").and_then(|v| v.as_str()) {
                            return Some(PathBuf::from(fs_path));
                        }
                        if let Some(path) = o.get("path").and_then(|v| v.as_str()) {
                            return Some(PathBuf::from(path));
                        }
                    }
                    _ => {}
                }
            }
        }

        None
    }

    fn extract_tool_calls(content: &serde_json::Value) -> Vec<ToolCall> {
        let serde_json::Value::Array(blocks) = content else {
            return vec![];
        };
        blocks
            .iter()
            .filter_map(|block| {
                let obj = block.as_object()?;
                if obj.get("type")?.as_str()? != "tool_use" {
                    return None;
                }
                Some(ToolCall {
                    id: obj.get("id").and_then(|v| v.as_str()).map(String::from),
                    name: obj
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    arguments: obj.get("input").cloned().unwrap_or(serde_json::Value::Null),
                })
            })
            .collect()
    }

    fn render_tool_progress(progress: &serde_json::Value) -> Option<String> {
        match progress {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Array(arr) => {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if parts.is_empty() {
                    None
                } else {
                    Some(parts.join("\n"))
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(out) = obj.get("output").and_then(|v| v.as_str()) {
                    return Some(out.to_string());
                }
                // Last resort: stringify structured progress.
                serde_json::to_string(obj).ok()
            }
            _ => None,
        }
    }

    /// What a finished tool returned: text, a list, or an object.
    fn result_text(result: &serde_json::Value) -> String {
        // Commands have their output in `output`, files their text in `content`.
        let text = match result["output"].as_str().or(result["content"].as_str()) {
            Some(text) => text.to_string(),
            None => match flatten_content(result) {
                text if text.is_empty() && !result.is_string() => result.to_string(),
                text => text,
            },
        };
        match result["exitCode"].as_i64() {
            None | Some(0) => text,
            Some(code) => format!("Exit code {code}\n{text}").trim_end().to_string(),
        }
    }

    /// The text of a `run`, which is what became of a tool call.
    fn run_text(run: &serde_json::Value) -> String {
        let result = run.get("result").filter(|result| !result.is_null());
        let error = &run["error"];
        result
            .map(Self::result_text)
            .or_else(|| error["message"].as_str().or(error.as_str()).map(Into::into))
            .or_else(|| run.get("progress").and_then(Self::render_tool_progress))
            .unwrap_or_else(|| match run["status"].as_str() {
                None | Some("") => String::new(),
                Some(status) => format!("[tool_result status: {status}]"),
            })
    }

    /// The model's reasoning in the content of a message.
    fn extract_thinking(content: &serde_json::Value) -> String {
        let thinking: Vec<&str> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "thinking")
            .filter_map(|block| block["thinking"].as_str())
            .filter(|text| !text.trim().is_empty())
            .collect();
        thinking.join("\n")
    }

    /// The block of a shell command the user ran themselves.
    fn manual_command(msg: &serde_json::Value) -> Option<&serde_json::Value> {
        let mut blocks = msg["content"].as_array()?.iter();
        blocks.find(|block| block["type"] == "manual_bash_invocation")
    }

    fn command_context(block: &serde_json::Value) -> Option<HarnessContext> {
        Some(HarnessContext::ShellCommand {
            command: block["args"]["cmd"].as_str()?.to_string(),
            output: Self::run_text(&block["toolRun"]).trim_end().to_string(),
        })
    }

    fn extract_tool_results(content: &serde_json::Value) -> Vec<ToolResult> {
        let serde_json::Value::Array(blocks) = content else {
            return vec![];
        };

        blocks
            .iter()
            .filter_map(|block| {
                let obj = block.as_object()?;
                if obj.get("type")?.as_str()? != "tool_result" {
                    return None;
                }

                let call_id = obj
                    .get("toolUseID")
                    .or_else(|| obj.get("tool_use_id"))
                    .or_else(|| obj.get("tool_useId"))
                    .and_then(|v| v.as_str())
                    .map(String::from);

                let run = obj.get("run").unwrap_or(&serde_json::Value::Null);
                Some(ToolResult {
                    call_id,
                    content: Self::run_text(run),
                    is_error: matches!(
                        run["status"].as_str(),
                        Some("error" | "cancelled" | "rejected-by-user")
                    ),
                })
            })
            .collect()
    }

    fn extract_message_timestamp(msg: &serde_json::Value) -> Option<i64> {
        msg.get("meta")
            .and_then(|v| v.get("sentAt"))
            .and_then(|v| v.as_i64())
    }

    fn extract_info_summary_text(msg: &serde_json::Value) -> Option<String> {
        let role = msg.get("role").and_then(|v| v.as_str())?;
        if role != "info" {
            return None;
        }
        let serde_json::Value::Array(blocks) = msg.get("content")? else {
            return None;
        };
        for block in blocks {
            let Some(obj) = block.as_object() else {
                continue;
            };
            if obj.get("type").and_then(|v| v.as_str()) != Some("summary") {
                continue;
            }
            let Some(summary) = obj.get("summary").and_then(|v| v.as_object()) else {
                continue;
            };
            let stype = summary.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match stype {
                "message" => {
                    if let Some(text) = summary.get("summary").and_then(|v| v.as_str()) {
                        return Some(text.to_string());
                    }
                }
                "thread" => {
                    if let Some(id) = summary.get("thread").and_then(|v| v.as_str()) {
                        return Some(format!("[summary thread: {id}]"));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pick_threads_root_for_write() -> anyhow::Result<PathBuf> {
        if let Some(root) = Self::centralized_threads_root() {
            return Ok(root);
        }
        // Last-resort: write into first detected legacy root.
        Self::legacy_threads_roots()
            .into_iter()
            .next()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Amp storage not found. Set AMP_HOME (dir containing threads/) or ensure Amp has created its thread storage."
                )
            })
    }

    fn generate_thread_id() -> String {
        format!("T-{}", uuid::Uuid::new_v4())
    }

    fn amp_role_for_canonical(role: &MessageRole) -> &'static str {
        match role {
            MessageRole::Assistant => "assistant",
            MessageRole::User => "user",
            MessageRole::System | MessageRole::Tool | MessageRole::Other(_) => "info",
        }
    }

    fn build_amp_message(msg: &CanonicalMessage) -> serde_json::Value {
        let mut blocks: Vec<serde_json::Value> = Vec::new();
        if !msg.content.trim().is_empty() {
            blocks.push(serde_json::json!({"type":"text","text": msg.content}));
        }

        // Preserve tool invocations as assistant tool_use blocks when possible.
        if msg.role == MessageRole::Assistant {
            for call in &msg.tool_calls {
                let id = call
                    .id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4()));
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": id,
                    "name": call.name,
                    "input": call.arguments,
                }));
            }
        }

        // Render tool results as Amp internal tool_result blocks (toolUseID + run).
        for tr in &msg.tool_results {
            let id = tr
                .call_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4()));
            let status = if tr.is_error { "error" } else { "done" };
            blocks.push(serde_json::json!({
                "type": "tool_result",
                "toolUseID": id,
                "run": {
                    "status": status,
                    "progress": tr.content,
                }
            }));
        }

        // `info` is for the user's eyes only. The answer to a call is not.
        let role = match msg.role {
            MessageRole::Tool if !msg.tool_results.is_empty() => "user",
            ref role => Self::amp_role_for_canonical(role),
        };

        let mut obj = serde_json::Map::new();
        obj.insert("role".to_string(), role.into());
        obj.insert("content".to_string(), serde_json::Value::Array(blocks));
        if let Some(ts) = msg.timestamp {
            obj.insert("meta".to_string(), serde_json::json!({"sentAt": ts}));
        }
        serde_json::Value::Object(obj)
    }

    fn build_thread_json(
        session: &CanonicalSession,
        thread_id: &str,
        created: i64,
    ) -> serde_json::Value {
        let title = session
            .title
            .as_ref()
            .map(|t| truncate_title(t, 100))
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                session
                    .messages
                    .iter()
                    .find(|m| m.role == MessageRole::User && !m.content.trim().is_empty())
                    .map(|m| truncate_title(&m.content, 100))
                    .filter(|t| !t.trim().is_empty())
            });

        let mut thread_obj = serde_json::Map::new();
        thread_obj.insert("v".to_string(), serde_json::Value::Number(0.into()));
        thread_obj.insert(
            "id".to_string(),
            serde_json::Value::String(thread_id.to_string()),
        );
        thread_obj.insert(
            "created".to_string(),
            serde_json::Value::Number(created.into()),
        );
        if let Some(t) = title {
            thread_obj.insert("title".to_string(), serde_json::Value::String(t));
        }
        if let Some(ws) = session.workspace.as_ref() {
            let ws_str = ws.display().to_string();
            let file_uri = format!("file://{}", ws_str);
            thread_obj.insert(
                "env".to_string(),
                serde_json::json!({
                    "initial": {
                        "cwd": ws_str,
                        "trees": [{"uri": file_uri, "displayName": ws.file_name().and_then(|s| s.to_str()).unwrap_or("")}],
                    }
                }),
            );
        }

        let amp_messages: Vec<serde_json::Value> = session
            .messages
            .iter()
            .map(Self::build_amp_message)
            .collect();
        thread_obj.insert(
            "messages".to_string(),
            serde_json::Value::Array(amp_messages),
        );

        serde_json::Value::Object(thread_obj)
    }
}

/// How to get `session` into Amp with Amp's own import, which reads the
/// sessions of a few other tools.
fn import_command(session: &CanonicalSession) -> String {
    let id = &session.session_id;
    match session.provider_slug.as_str() {
        "claude-code" => format!("amp threads import claude {id}"),
        "codex" => format!("amp threads import codex {id}"),
        _ => format!(
            "casr resume cc {id}, and then: amp threads import claude <the new session's ID>"
        ),
    }
}

impl Provider for Amp {
    fn name(&self) -> &str {
        "Amp"
    }

    fn slug(&self) -> &str {
        "amp"
    }

    fn cli_alias(&self) -> &str {
        "amp"
    }

    fn detect(&self) -> DetectionResult {
        let mut evidence = Vec::new();
        let mut installed = false;

        if let Ok(home) = std::env::var("AMP_HOME") {
            evidence.push(format!("AMP_HOME={home}"));
            let p = PathBuf::from(&home);
            if p.is_dir() {
                evidence.push(format!("{} exists", p.display()));
            } else {
                evidence.push(format!("{} missing", p.display()));
            }
        }
        if let Ok(data_home) = std::env::var("AMP_DATA_HOME") {
            evidence.push(format!("AMP_DATA_HOME={data_home}"));
        }

        if let Some(root) = Self::centralized_threads_root()
            && root.is_dir()
        {
            installed = true;
            evidence.push(format!("{} detected", root.display()));
        }
        let legacy = Self::legacy_threads_roots();
        if !legacy.is_empty() {
            installed = true;
            for r in &legacy {
                evidence.push(format!("{} detected", r.display()));
            }
        }

        trace!(provider = "amp", installed, ?evidence, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(root) = Self::centralized_threads_root()
            && root.is_dir()
        {
            roots.push(root);
        }
        roots.extend(Self::legacy_threads_roots());

        // Dedup preserving order.
        let mut seen = std::collections::HashSet::new();
        roots.retain(|p| seen.insert(p.clone()));
        roots
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let roots = self.session_roots();
        Self::owns_session_in_roots(session_id, &roots)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        let thread = Self::read_json(path)?;
        let thread_obj = thread
            .as_object()
            .context("Amp thread JSON should be an object")?;

        let session_id = thread_obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .context("Amp thread missing id and filename has no stem")?;

        let created = thread_obj.get("created").and_then(|v| v.as_i64());
        let title = thread_obj
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| truncate_title(s, 100));
        // Amp thread titles are user-facing native names (distinct from the
        // first-user-message fallback derived below).
        let native_name = title.as_ref().and_then(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        let workspace = Self::extract_workspace(&thread);

        let mut messages: Vec<CanonicalMessage> = Vec::new();
        let serde_json::Value::Array(msgs) = thread_obj
            .get("messages")
            .cloned()
            .unwrap_or(serde_json::Value::Array(vec![]))
        else {
            anyhow::bail!("Amp thread messages must be an array");
        };

        for (idx, msg) in msgs.iter().enumerate() {
            let role_str = msg.get("role").and_then(|v| v.as_str()).unwrap_or("other");
            let role = normalize_role(role_str);
            let content_val = msg
                .get("content")
                .cloned()
                .unwrap_or(serde_json::Value::Null);

            if let Some(block) = Self::manual_command(msg) {
                // Amp itself leaves out the hidden ones when it shows a thread.
                if block["hidden"] != true
                    && let Some(context) = Self::command_context(block)
                {
                    messages.push(CanonicalMessage {
                        idx,
                        role: MessageRole::User,
                        content: context.plain_text(),
                        timestamp: Self::extract_message_timestamp(msg),
                        author: None,
                        tool_calls: vec![],
                        tool_results: vec![],
                        extra: msg.clone(),
                    });
                }
                continue;
            }

            let thinking = Self::extract_thinking(&content_val);
            if !thinking.is_empty() {
                messages.push(CanonicalMessage {
                    idx,
                    role: MessageRole::Assistant,
                    content: thinking,
                    timestamp: Self::extract_message_timestamp(msg),
                    author: Some("reasoning".to_string()),
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: serde_json::json!({}),
                });
            }

            let mut content = flatten_text(&content_val);
            if content.trim().is_empty()
                && let Some(summary_text) = Self::extract_info_summary_text(msg)
            {
                content = summary_text;
            }

            let tool_calls = Self::extract_tool_calls(&content_val);
            let tool_results = Self::extract_tool_results(&content_val);
            let timestamp = Self::extract_message_timestamp(msg);

            if content.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty() {
                continue;
            }

            messages.push(CanonicalMessage {
                idx,
                role,
                content,
                timestamp,
                author: None,
                tool_calls,
                tool_results,
                extra: msg.clone(),
            });
        }

        reindex_messages(&mut messages);

        let started_at = created;
        let ended_at = messages
            .iter()
            .filter_map(|m| m.timestamp)
            .max()
            .or(started_at);

        // If the thread has no explicit title, fall back to the first user message.
        let title = title.or_else(|| {
            messages
                .iter()
                .filter(|m| Self::manual_command(&m.extra).is_none())
                .find(|m| m.role == MessageRole::User && !m.content.trim().is_empty())
                .map(|m| truncate_title(&m.content, 100))
        });

        debug!(
            provider = "amp",
            session_id,
            msg_count = messages.len(),
            path = %path.display(),
            "read Amp thread"
        );

        // Surface the native thread title under the canonical metadata key so
        // `casr list`/`info` can render it in the provider-neutral Name column.
        let mut metadata = thread.clone();
        if let (Some(name), Some(obj)) = (native_name, metadata.as_object_mut()) {
            obj.insert(
                crate::model::NATIVE_NAME_META_KEY.to_string(),
                serde_json::Value::String(name),
            );
        }

        Ok(CanonicalSession {
            session_id,
            provider_slug: "amp".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata,
            source_path: path.to_path_buf(),
            model_name: None,
        })
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let threads_root = Self::pick_threads_root_for_write()?;
        let thread_id = Self::generate_thread_id();

        let created = session
            .started_at
            .unwrap_or_else(|| jiff::Timestamp::now().as_millisecond());

        let thread_json = Self::build_thread_json(session, &thread_id, created);
        let bytes = serde_json::to_vec_pretty(&thread_json)?;

        let target_path = threads_root.join(format!("{thread_id}.json"));
        let outcome = crate::pipeline::atomic_write(&target_path, &bytes, opts.force, self.slug())?;

        Ok(WrittenSession {
            paths: vec![outcome.target_path.clone()],
            session_id: thread_id.clone(),
            resume_command: self.resume_command(&thread_id),
            backup_path: outcome.backup_path,
            warnings: vec![format!(
                "Current Amp doesn't open this file, since it has its threads on ampcode.com. To \
                 upload the session there as a read-only thread, run: {}",
                import_command(session)
            )],
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        // Amp doesn't have a stable "resume exact local thread file" CLI contract.
        // The most portable action is to reference the thread by ID in a new prompt.
        format!("amp threads continue --execute \"Continue from @{session_id}\"")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::without_resume_by_id(
            "casr writes the thread to a local file, but current Amp only opens threads from its \
             server. Convert for Claude Code (cc) instead, then run: amp threads import claude \
             <session-id>",
        )
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        for msg in &mut session.messages {
            let context = match Self::manual_command(&msg.extra) {
                Some(block) => Self::command_context(block),
                // A summary, or a note. No other tool has this role.
                None if msg.role == MessageRole::Other("info".to_string()) => {
                    Some(HarnessContext::Notice(std::mem::take(&mut msg.content)))
                }
                None => None,
            };
            if let Some(context) = context {
                msg.role = MessageRole::User;
                msg.content = target.render_harness_context(&context);
                msg.extra["synthetic"] = true.into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Amp, import_command};
    use crate::model::{
        CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    };
    use crate::providers::Provider;
    use crate::providers::codex::Codex;
    use serde_json::json;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    fn read_thread(json: serde_json::Value) -> CanonicalSession {
        let mut tmp = tempfile::NamedTempFile::with_suffix(".json").expect("tmp thread file");
        let bytes = serde_json::to_vec_pretty(&json).expect("serialize thread json");
        tmp.write_all(&bytes).expect("write thread json");
        tmp.flush().expect("flush thread json");
        Amp.read_session(tmp.path())
            .expect("read_session should succeed")
    }

    fn base_thread(id: &str, created: i64) -> serde_json::Value {
        serde_json::json!({
            "v": 0,
            "id": id,
            "created": created,
            "messages": []
        })
    }

    fn user_msg(text: &str, sent_at: i64) -> serde_json::Value {
        serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": text}],
            "meta": {"sentAt": sent_at}
        })
    }

    fn assistant_msg(blocks: Vec<serde_json::Value>, sent_at: i64) -> serde_json::Value {
        serde_json::json!({
            "role": "assistant",
            "content": blocks,
            "meta": {"sentAt": sent_at}
        })
    }

    #[test]
    fn reader_basic_thread_extracts_core_fields() {
        let id = "T-550e8400-e29b-41d4-a716-446655440000";
        let created = 1_700_000_000_000_i64;
        let mut thread = base_thread(id, created);
        thread["title"] = serde_json::Value::String("My Amp Thread".to_string());
        thread["env"] = serde_json::json!({
            "initial": {"cwd": "/data/projects/ws", "trees": [{"uri": "file:///data/projects/ws", "displayName": "ws"}]}
        });
        thread["messages"] = serde_json::Value::Array(vec![
            user_msg("Hello", created),
            assistant_msg(
                vec![
                    serde_json::json!({"type":"text","text":"Hi"}),
                    serde_json::json!({"type":"tool_use","id":"tool-1","name":"Read","input":{"path":"src/lib.rs"}}),
                ],
                created + 1,
            ),
            assistant_msg(
                vec![
                    serde_json::json!({"type":"tool_result","toolUseID":"tool-1","run":{"status":"done","progress":"ok"}}),
                ],
                created + 2,
            ),
        ]);

        let session = read_thread(thread);
        assert_eq!(session.provider_slug, "amp");
        assert_eq!(session.session_id, id);
        assert_eq!(session.title.as_deref(), Some("My Amp Thread"));
        assert_eq!(session.workspace, Some(PathBuf::from("/data/projects/ws")));
        assert_eq!(session.started_at, Some(created));
        assert_eq!(session.ended_at, Some(created + 2));

        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello");
        assert_eq!(session.messages[0].timestamp, Some(created));

        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi");
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(
            session.messages[1].tool_calls[0].id.as_deref(),
            Some("tool-1")
        );
        assert_eq!(session.messages[1].tool_calls[0].name, "Read");
        assert_eq!(
            session.messages[1].tool_calls[0].arguments["path"].as_str(),
            Some("src/lib.rs")
        );

        assert_eq!(session.messages[2].role, MessageRole::Assistant);
        assert!(session.messages[2].content.trim().is_empty());
        assert_eq!(session.messages[2].tool_results.len(), 1);
        assert_eq!(
            session.messages[2].tool_results[0].call_id.as_deref(),
            Some("tool-1")
        );
        assert_eq!(session.messages[2].tool_results[0].content, "ok");
        assert!(!session.messages[2].tool_results[0].is_error);
    }

    #[test]
    fn a_run_is_read_whatever_the_tool_returned() {
        for (run, expected) in [
            (json!({"status": "done", "result": "text"}), "text"),
            (json!({"status": "done", "result": ""}), ""),
            (
                json!({"status": "done", "result": {"output": "a\nb"}}),
                "a\nb",
            ),
            (
                json!({"status": "done", "result": {"output": "", "exitCode": 0}}),
                "",
            ),
            (
                json!({"status": "done", "result": {"output": "no", "exitCode": 2}}),
                "Exit code 2\nno",
            ),
            (
                json!({"status": "done", "result": {"output": "", "exitCode": 1}}),
                "Exit code 1",
            ),
            (
                json!({"status": "done", "result": {"content": "1: x", "absolutePath": "/p"}}),
                "1: x",
            ),
            (
                json!({"status": "done", "result": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}),
                "a\nb",
            ),
            (
                json!({"status": "done", "result": ["a.rs:1", "b.rs:2"]}),
                "a.rs:1\nb.rs:2",
            ),
            (
                json!({"status": "done", "result": {"diff": "+x"}}),
                r#"{"diff":"+x"}"#,
            ),
            // How casr writes results.
            (json!({"status": "done", "progress": "ok"}), "ok"),
            (
                json!({"status": "done", "result": null, "progress": {"output": "ok"}}),
                "ok",
            ),
            (
                json!({"status": "error", "error": {"message": "no such file"}}),
                "no such file",
            ),
            (json!({"status": "error", "progress": "ok"}), "ok"),
            (
                json!({"status": "cancelled", "progress": {"output": "half"}}),
                "half",
            ),
            (
                json!({"status": "rejected-by-user"}),
                "[tool_result status: rejected-by-user]",
            ),
            (json!(null), ""),
        ] {
            assert_eq!(Amp::run_text(&run), expected, "{run}");
        }
    }

    #[test]
    fn reader_understands_what_amp_exports() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/amp/exported_thread.json"
        );
        let mut session = Amp.read_session(Path::new(path)).unwrap();
        assert_eq!(
            session.workspace,
            Some(PathBuf::from("/data/projects/notes"))
        );

        let info = MessageRole::Other("info".to_string());
        let messages: Vec<_> = session
            .messages
            .iter()
            .map(|m| (&m.role, m.author.as_deref(), m.content.as_str()))
            .collect();
        let command = "The user ran a shell command themselves (not a request):\n\
                       $ git status --short\n M notes.txt";
        assert_eq!(
            messages,
            [
                (&MessageRole::User, None, command),
                (
                    &MessageRole::User,
                    None,
                    "List the files, then read todo.txt"
                ),
                (
                    &MessageRole::Assistant,
                    Some("reasoning"),
                    "I should list first."
                ),
                (&MessageRole::Assistant, None, "Listing them."),
                (&MessageRole::User, None, ""),
                (&MessageRole::Assistant, None, ""),
                (&MessageRole::User, None, ""),
                (&info, None, "There is no todo.txt, and two checks fail."),
                (&MessageRole::Assistant, None, "There is no todo.txt."),
            ]
        );
        let results: Vec<_> = session
            .messages
            .iter()
            .flat_map(|m| &m.tool_results)
            .map(|r| {
                (
                    r.call_id.as_deref().unwrap(),
                    r.content.as_str(),
                    r.is_error,
                )
            })
            .collect();
        assert_eq!(
            results,
            [
                ("toolu_01", "notes.txt\nsrc", false),
                ("toolu_02", "File does not exist.", true),
                ("toolu_03", "Exit code 2\n2 failed", false),
            ]
        );

        // For another tool, the command and the summary are context.
        Amp.translate_harness_records(&mut session, &Codex);
        assert_eq!(
            session.messages[0].content,
            Codex.render_harness_context(&HarnessContext::ShellCommand {
                command: "git status --short".to_string(),
                output: " M notes.txt".to_string(),
            })
        );
        assert_eq!(session.messages[7].role, MessageRole::User);
        for (idx, msg) in session.messages.iter().enumerate() {
            assert_eq!(
                msg.extra["synthetic"] == true,
                idx == 0 || idx == 7,
                "{idx}"
            );
        }
    }

    #[test]
    fn title_is_never_a_command_of_the_user() {
        let mut thread = base_thread("T-550e8400-e29b-41d4-a716-446655440006", 1);
        thread["messages"] = json!([
            {"role": "info", "content": [{
                "type": "manual_bash_invocation",
                "args": {"cmd": "ls"},
                "toolRun": {"status": "done", "result": {"output": "a"}}
            }]},
            user_msg("Fix the bug", 2),
        ]);
        assert_eq!(read_thread(thread).title.as_deref(), Some("Fix the bug"));
    }

    #[test]
    fn reader_extracts_info_summary_when_text_is_empty() {
        let id = "T-550e8400-e29b-41d4-a716-446655440001";
        let created = 1_700_000_000_000_i64;
        let mut thread = base_thread(id, created);
        thread["messages"] = serde_json::Value::Array(vec![
            user_msg("Hello", created),
            assistant_msg(
                vec![serde_json::json!({"type":"text","text":"Hi"})],
                created + 1,
            ),
            serde_json::json!({
                "role": "info",
                "content": [{"type":"summary","summary":{"type":"message","summary":"Short summary"}}],
                "meta": {"sentAt": created + 2}
            }),
        ]);

        let session = read_thread(thread);
        assert_eq!(session.messages.len(), 3);
        assert_eq!(
            session.messages[2].role,
            MessageRole::Other("info".to_string())
        );
        assert_eq!(session.messages[2].content, "Short summary");
    }

    #[test]
    fn reader_extracts_workspace_from_tree_uri_when_cwd_missing() {
        let id = "T-550e8400-e29b-41d4-a716-446655440002";
        let created = 1_700_000_000_000_i64;
        let mut thread = base_thread(id, created);
        thread["env"] = serde_json::json!({
            "initial": {"trees": [{"uri": "file:///data/projects/tree_ws", "displayName": "tree_ws"}]}
        });
        thread["messages"] = serde_json::Value::Array(vec![user_msg("Hello", created)]);

        let session = read_thread(thread);
        assert_eq!(
            session.workspace,
            Some(PathBuf::from("/data/projects/tree_ws"))
        );
    }

    #[test]
    fn reader_title_falls_back_to_first_user_message_when_missing() {
        let id = "T-550e8400-e29b-41d4-a716-446655440003";
        let created = 1_700_000_000_000_i64;
        let mut thread = base_thread(id, created);
        thread["messages"] = serde_json::Value::Array(vec![
            user_msg("Fix the bug in auth.rs", created),
            assistant_msg(
                vec![serde_json::json!({"type":"text","text":"OK"})],
                created + 1,
            ),
        ]);

        let session = read_thread(thread);
        assert_eq!(session.title.as_deref(), Some("Fix the bug in auth.rs"));
    }

    #[test]
    fn reader_skips_messages_with_empty_content_and_no_tool_blocks() {
        let id = "T-550e8400-e29b-41d4-a716-446655440004";
        let created = 1_700_000_000_000_i64;
        let mut thread = base_thread(id, created);
        thread["messages"] = serde_json::Value::Array(vec![
            user_msg("Before", created),
            assistant_msg(
                vec![serde_json::json!({"type":"unknown","data":{}})],
                created + 1,
            ),
            assistant_msg(
                vec![serde_json::json!({"type":"text","text":"After"})],
                created + 2,
            ),
        ]);

        let session = read_thread(thread);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].idx, 0);
        assert_eq!(session.messages[0].content, "Before");
        assert_eq!(session.messages[1].idx, 1);
        assert_eq!(session.messages[1].content, "After");
    }

    #[test]
    fn reader_session_id_falls_back_to_filename_stem_when_missing() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let path = tmp.path().join("thread-stem.json");
        let json = serde_json::json!({
            "v": 0,
            "created": 1_700_000_000_000_i64,
            "messages": [user_msg("Hello", 1_700_000_000_000_i64), assistant_msg(vec![serde_json::json!({"type":"text","text":"Hi"})], 1_700_000_000_001_i64)]
        });
        let bytes = serde_json::to_vec_pretty(&json).expect("serialize json");
        std::fs::write(&path, &bytes).expect("write json");

        let session = Amp.read_session(&path).expect("read_session");
        assert_eq!(session.session_id, "thread-stem");
    }

    #[test]
    fn writer_generate_thread_id_matches_expected_format() {
        let tid = Amp::generate_thread_id();
        assert!(
            Amp::looks_like_thread_id(&tid),
            "generated thread id should be parseable: {tid}"
        );
    }

    #[test]
    fn writer_role_mapping_matches_expectations() {
        assert_eq!(Amp::amp_role_for_canonical(&MessageRole::User), "user");
        assert_eq!(
            Amp::amp_role_for_canonical(&MessageRole::Assistant),
            "assistant"
        );
        assert_eq!(Amp::amp_role_for_canonical(&MessageRole::System), "info");
        assert_eq!(Amp::amp_role_for_canonical(&MessageRole::Tool), "info");
        assert_eq!(
            Amp::amp_role_for_canonical(&MessageRole::Other("reviewer".to_string())),
            "info"
        );
    }

    #[test]
    fn writer_answers_a_call_in_a_user_message() {
        let mut msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Tool,
            content: "a note".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: serde_json::Value::Null,
        };
        assert_eq!(Amp::build_amp_message(&msg)["role"], "info");
        msg.tool_results.push(ToolResult {
            call_id: Some("t1".to_string()),
            content: "done".to_string(),
            is_error: false,
        });
        assert_eq!(Amp::build_amp_message(&msg)["role"], "user");
    }

    #[test]
    fn writer_build_amp_message_preserves_tool_blocks() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "Hello".to_string(),
            timestamp: Some(1_700_000_000_000_i64),
            author: None,
            tool_calls: vec![ToolCall {
                id: Some("tool-1".to_string()),
                name: "Read".to_string(),
                arguments: serde_json::json!({"path":"src/main.rs"}),
            }],
            tool_results: vec![ToolResult {
                call_id: Some("tool-1".to_string()),
                content: "ok".to_string(),
                is_error: false,
            }],
            extra: serde_json::Value::Null,
        };

        let amp_msg = Amp::build_amp_message(&msg);
        assert_eq!(amp_msg["role"].as_str(), Some("assistant"));
        let blocks = amp_msg["content"].as_array().expect("blocks array");
        assert!(
            blocks
                .iter()
                .any(|b| b.get("type") == Some(&serde_json::Value::String("tool_use".to_string()))),
            "expected tool_use block"
        );
        assert!(
            blocks
                .iter()
                .any(|b| b.get("type")
                    == Some(&serde_json::Value::String("tool_result".to_string()))),
            "expected tool_result block"
        );
    }

    #[test]
    fn writer_build_thread_json_roundtrips_through_reader() {
        let thread_id = "T-550e8400-e29b-41d4-a716-446655440005";
        let created = 1_700_000_000_000_i64;
        let session = CanonicalSession {
            session_id: "source".to_string(),
            provider_slug: "test".to_string(),
            workspace: Some(PathBuf::from("/data/projects/ws_roundtrip")),
            title: Some("Roundtrip title".to_string()),
            started_at: Some(created),
            ended_at: Some(created + 1),
            messages: vec![
                CanonicalMessage {
                    idx: 0,
                    role: MessageRole::User,
                    content: "Hello".to_string(),
                    timestamp: Some(created),
                    author: None,
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: serde_json::Value::Null,
                },
                CanonicalMessage {
                    idx: 1,
                    role: MessageRole::Assistant,
                    content: "Hi".to_string(),
                    timestamp: Some(created + 1),
                    author: None,
                    tool_calls: vec![ToolCall {
                        id: Some("tool-1".to_string()),
                        name: "Read".to_string(),
                        arguments: serde_json::json!({"path":"src/lib.rs"}),
                    }],
                    tool_results: vec![ToolResult {
                        call_id: Some("tool-1".to_string()),
                        content: "ok".to_string(),
                        is_error: false,
                    }],
                    extra: serde_json::Value::Null,
                },
            ],
            metadata: serde_json::Value::Null,
            source_path: PathBuf::from("/tmp/source.jsonl"),
            model_name: None,
        };

        let thread_json = Amp::build_thread_json(&session, thread_id, created);
        let readback = read_thread(thread_json);
        assert_eq!(readback.session_id, thread_id);
        assert_eq!(readback.title.as_deref(), Some("Roundtrip title"));
        assert_eq!(
            readback.workspace,
            Some(PathBuf::from("/data/projects/ws_roundtrip"))
        );
        assert_eq!(readback.messages.len(), session.messages.len());
        fn strip_tool_lines(s: &str) -> String {
            s.lines()
                .filter(|line| !line.trim_start().starts_with("[Tool:"))
                .collect::<Vec<&str>>()
                .join("\n")
        }

        for (orig, rb) in session.messages.iter().zip(readback.messages.iter()) {
            assert_eq!(orig.role, rb.role);
            assert_eq!(orig.content, strip_tool_lines(&rb.content));
        }
        assert_eq!(readback.messages[1].tool_calls.len(), 1);
        assert_eq!(readback.messages[1].tool_results.len(), 1);
    }

    #[test]
    fn resume_command_contains_thread_id() {
        let cmd = <Amp as Provider>::resume_command(&Amp, "T-123");
        assert!(cmd.contains("@T-123"));
    }

    #[test]
    fn import_command_fits_the_source() {
        let command = |slug: &str| {
            import_command(&CanonicalSession {
                session_id: "s-1".to_string(),
                provider_slug: slug.to_string(),
                workspace: None,
                title: None,
                started_at: None,
                ended_at: None,
                messages: vec![],
                metadata: serde_json::Value::Null,
                source_path: PathBuf::new(),
                model_name: None,
            })
        };
        assert_eq!(command("claude-code"), "amp threads import claude s-1");
        assert_eq!(command("codex"), "amp threads import codex s-1");
        assert!(command("gemini").starts_with("casr resume cc s-1, and then: amp threads import"));
    }

    #[test]
    fn looks_like_thread_id_valid_and_invalid() {
        assert!(Amp::looks_like_thread_id(
            "T-550e8400-e29b-41d4-a716-446655440000"
        ));
        assert!(!Amp::looks_like_thread_id(
            "550e8400-e29b-41d4-a716-446655440000"
        ));
        assert!(!Amp::looks_like_thread_id("T-not-a-uuid"));
        assert!(!Amp::looks_like_thread_id("T-"));
    }

    #[test]
    fn file_uri_to_path_parses_standard_localhost_and_encoded_forms() {
        assert_eq!(
            Amp::file_uri_to_path("file:///data/projects/ws"),
            Some(PathBuf::from("/data/projects/ws"))
        );
        assert_eq!(
            Amp::file_uri_to_path("file://localhost//data/projects/ws"),
            Some(PathBuf::from("/data/projects/ws"))
        );
        assert_eq!(
            Amp::file_uri_to_path("file:///data/projects/my%20ws"),
            Some(PathBuf::from("/data/projects/my ws"))
        );
        assert_eq!(Amp::file_uri_to_path("http://example.com"), None);
    }

    #[test]
    fn provider_metadata() {
        assert_eq!(Amp.name(), "Amp");
        assert_eq!(Amp.slug(), "amp");
        assert_eq!(Amp.cli_alias(), "amp");
    }

    #[test]
    fn owns_session_in_roots_finds_existing_thread_file() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let root = dir.path().join("threads");
        std::fs::create_dir_all(&root).expect("threads root");

        let sid = "T-550e8400-e29b-41d4-a716-446655440000";
        let path = root.join(format!("{sid}.json"));
        std::fs::write(&path, "{}").expect("seed thread file");

        assert_eq!(
            Amp::owns_session_in_roots(sid, std::slice::from_ref(&root)).as_deref(),
            Some(path.as_path())
        );
        assert_eq!(
            Amp::owns_session_in_roots("not-a-thread", std::slice::from_ref(&root)),
            None
        );
    }
}
