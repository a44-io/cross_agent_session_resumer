//! Claude Code provider — reads/writes JSONL sessions under `~/.claude/projects/`.
//!
//! Session files: `<project-key>/<session-id>.jsonl`
//! Resume command: `claude --resume <session-id>`
//!
//! ## JSONL format
//!
//! Each line is a JSON object with a `type` field:
//! - `"user"` / `"assistant"` — conversational messages (extracted).
//! - `"file-history-snapshot"` / `"summary"` — non-conversational (skipped).
//!
//! Conversational entries carry:
//! - `message.role` / `message.content` / `message.model`
//! - Top-level `cwd`, `sessionId`, `version`, `gitBranch`, `timestamp`
//! - `message.content` may be a string or array of content blocks.
//!
//! Claude Code also records harness notes for its model as user entries:
//! `!` commands and their output, `<system-reminder>`s, skill bodies, slash
//! commands. A session headed to another tool gets them translated
//! (`translate_harness_records`); one written back to Claude Code keeps them.
//!
//! Entries form a tree through `parentUuid`. A rewind, or a
//! `claude --fork-session` resumed from an earlier message, leaves the
//! abandoned branch in the file beside the live one. The reader keeps the
//! live branch (see [`RecordTree`]).

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::Context;
use tracing::{debug, info, trace, warn};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    main_model, normalize_role, parse_timestamp, reindex_messages, truncate_title,
};
use crate::providers::{Provider, WriteOptions, WrittenSession};

/// Claude Code provider implementation.
pub struct ClaudeCode;

/// Derive Claude Code's project directory key from a workspace path.
///
/// Reverse-engineered from real Claude Code installations: every non-alphanumeric
/// character is replaced by `-` while alphanumeric characters (including case)
/// are preserved.
///
/// Examples:
/// - `/data/projects/cross_agent_session_resumer` -> `-data-projects-cross-agent-session-resumer`
/// - `/data/projects/jeffreys-skills.md` -> `-data-projects-jeffreys-skills-md`
pub fn project_dir_key(workspace: &Path) -> String {
    workspace
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

/// The folder Claude Code keeps its data in, and the variable that chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeHome {
    pub dir: PathBuf,
    /// `None` for the default `~/.claude`.
    pub variable: Option<&'static str>,
}

/// Find Claude Code's data folder.
///
/// `CLAUDE_HOME` is casr's own override and wins. `CLAUDE_CONFIG_DIR` is the
/// one Claude Code reads, set for example to run several accounts side by
/// side. Without either it is `~/.claude`.
#[must_use]
pub fn claude_home() -> Option<ClaudeHome> {
    static REPORT: Once = Once::new();

    let home = resolve_claude_home(
        |name| std::env::var_os(name),
        dirs::home_dir(),
        std::env::current_dir().ok(),
    )?;
    REPORT.call_once(|| {
        debug!(
            dir = %home.dir.display(),
            variable = home.variable.unwrap_or("none"),
            "Claude Code folder"
        );
        if std::env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|dir| Path::new(&dir).is_relative())
            && home.variable == Some("CLAUDE_CONFIG_DIR")
        {
            warn!(
                dir = %home.dir.display(),
                "CLAUDE_CONFIG_DIR is a relative path; using it relative to the current folder"
            );
        }
    });
    Some(home)
}

fn resolve_claude_home(
    variable: impl Fn(&str) -> Option<OsString>,
    user_home: Option<PathBuf>,
    current_dir: Option<PathBuf>,
) -> Option<ClaudeHome> {
    let set = |name: &'static str| {
        variable(name)
            .filter(|value| !value.is_empty())
            .map(|value| ClaudeHome {
                dir: PathBuf::from(value),
                variable: Some(name),
            })
    };
    if let Some(home) = set("CLAUDE_HOME") {
        return Some(home);
    }
    if let Some(mut home) = set("CLAUDE_CONFIG_DIR") {
        if let Some(current_dir) = current_dir {
            // `join` keeps an absolute path as it is.
            home.dir = current_dir.join(home.dir);
        }
        return Some(home);
    }
    user_home.map(|home| ClaudeHome {
        dir: home.join(".claude"),
        variable: None,
    })
}

impl ClaudeCode {
    /// Projects directory where session files live.
    fn projects_dir() -> Option<PathBuf> {
        claude_home().map(|home| home.dir.join("projects"))
    }
}

impl Provider for ClaudeCode {
    fn name(&self) -> &str {
        "Claude Code"
    }

    fn slug(&self) -> &str {
        "claude-code"
    }

    fn cli_alias(&self) -> &str {
        "cc"
    }

    fn detect(&self) -> DetectionResult {
        let mut evidence = Vec::new();
        let mut installed = false;

        // Check for binary in PATH.
        if which::which("claude").is_ok() {
            evidence.push("claude binary found in PATH".to_string());
            installed = true;
        }

        // Check for config directory.
        if let Some(home) = claude_home()
            && home.dir.is_dir()
        {
            let dir = home.dir.display();
            evidence.push(match home.variable {
                Some(variable) => format!("{dir} exists ({variable})"),
                None => format!("{dir} exists"),
            });
            installed = true;
        }

        trace!(provider = "claude-code", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        match Self::projects_dir() {
            Some(dir) if dir.is_dir() => vec![dir],
            _ => vec![],
        }
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let projects_dir = Self::projects_dir()?;
        if !projects_dir.is_dir() {
            return Some(vec![]);
        }

        let mut sessions: Vec<(String, PathBuf)> = Vec::new();
        let project_entries = match std::fs::read_dir(&projects_dir) {
            Ok(entries) => entries,
            Err(_) => return Some(vec![]),
        };

        for project_entry in project_entries.flatten() {
            let project_path = project_entry.path();
            if !project_path.is_dir() {
                continue;
            }

            let session_entries = match std::fs::read_dir(&project_path) {
                Ok(entries) => entries,
                Err(_) => continue,
            };

            for session_entry in session_entries.flatten() {
                let path = session_entry.path();
                if !path.is_file() {
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }

                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let session_id = claude_session_id_hint(&path).unwrap_or_else(|| stem.to_string());
                if session_id.trim().is_empty() {
                    continue;
                }
                sessions.push((session_id, path));
            }
        }

        Some(sessions)
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let projects_dir = Self::projects_dir()?;
        if !projects_dir.is_dir() {
            return None;
        }
        // Scan project directories for a file matching <session-id>.jsonl
        let target_filename = format!("{session_id}.jsonl");
        for entry in std::fs::read_dir(&projects_dir).ok()?.flatten() {
            if entry.file_type().ok()?.is_dir() {
                let candidate = entry.path().join(&target_filename);
                if candidate.is_file() {
                    debug!(path = %candidate.display(), "found Claude Code session");
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Claude Code session");

        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let reader = BufReader::new(file);

        // Session-level metadata. The session ID and version come from the
        // first entry that has them; the workspace and branch from the latest.
        let mut session_id: Option<String> = None;
        let mut workspace: Option<PathBuf> = None;
        let mut git_branch: Option<String> = None;
        let mut version: Option<String> = None;
        // Provider-native display names. `/rename` appends `custom-title` entries
        // (highest priority); the harness auto-generates `ai-title` entries as a
        // fallback; classic transcripts carry `summary` entries. Later entries
        // supersede earlier ones, so we keep the last seen of each.
        let mut custom_title: Option<String> = None;
        let mut ai_title: Option<String> = None;
        let mut summary_title: Option<String> = None;
        let mut away_summary: Option<String> = None;

        let mut messages: Vec<CanonicalMessage> = Vec::new();
        // Each message's place in the record tree, in step with `messages`.
        let mut message_nodes: Vec<Option<usize>> = Vec::new();
        let mut tree = RecordTree::default();
        let mut line_num: usize = 0;
        let mut skipped: usize = 0;

        for line_result in reader.lines() {
            line_num += 1;

            let line = match line_result {
                Ok(l) => l,
                Err(e) => {
                    warn!(line = line_num, error = %e, "skipping unreadable line");
                    skipped += 1;
                    continue;
                }
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let entry: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    warn!(line = line_num, error = %e, "skipping malformed JSON line");
                    skipped += 1;
                    continue;
                }
            };

            // Extract session-level metadata from first entry that has them.
            if session_id.is_none()
                && let Some(sid) = entry.get("sessionId").and_then(|v| v.as_str())
            {
                session_id = Some(sid.to_string());
            }
            // The latest `cwd` wins: `/cd` moves a session mid-conversation,
            // and Claude Code then files the session under the new folder's
            // project directory. Resuming elsewhere should continue there too.
            // The branch belongs to the folder it was recorded in.
            if let Some(cwd) = entry.get("cwd").and_then(|v| v.as_str())
                && workspace.as_deref() != Some(Path::new(cwd))
            {
                workspace = Some(PathBuf::from(cwd));
                git_branch = None;
            }
            if let Some(gb) = entry.get("gitBranch").and_then(|v| v.as_str())
                && gb != "HEAD"
            {
                git_branch = Some(gb.to_string());
            }
            if version.is_none()
                && let Some(v) = entry.get("version").and_then(|v| v.as_str())
            {
                version = Some(v.to_string());
            }

            // Filter: only extract user/assistant conversational messages.
            let entry_type = entry.get("type").and_then(|v| v.as_str());
            let node = tree.record(&entry, entry_type);

            // Capture the provider-native session name from title-metadata
            // entries (kept even though they are non-conversational).
            match entry_type {
                Some("custom-title") => {
                    if let Some(t) = entry.get("customTitle").and_then(|v| v.as_str()) {
                        custom_title = Some(t.to_string());
                    }
                }
                Some("ai-title") => {
                    if let Some(t) = entry.get("aiTitle").and_then(|v| v.as_str()) {
                        ai_title = Some(t.to_string());
                    }
                }
                Some("summary") => {
                    if let Some(t) = entry.get("summary").and_then(|v| v.as_str()) {
                        summary_title = Some(t.to_string());
                    }
                }
                Some("system") => {
                    // Claude Code writes a running recap of the session as
                    // `system`/`away_summary` entries. The last one is the
                    // freshest description and doubles as a title for
                    // sessions that never received a title entry.
                    if entry.get("subtype").and_then(|v| v.as_str()) == Some("away_summary")
                        && let Some(content) = entry.get("content").and_then(|v| v.as_str())
                        && let Some(description) = away_summary_description(content)
                    {
                        away_summary = Some(description);
                    }
                }
                _ => {}
            }

            let is_conversational = matches!(entry_type, Some("user") | Some("assistant"));
            if !is_conversational {
                trace!(
                    line = line_num,
                    ?entry_type,
                    "skipping non-conversational entry"
                );
                continue;
            }

            // Extract role from message.role → top-level type.
            let role_str = entry
                .pointer("/message/role")
                .and_then(|v| v.as_str())
                .or(entry_type)
                .unwrap_or("user");
            let role = normalize_role(role_str);

            // Extract content from message.content → top-level content.
            let content_value = entry
                .pointer("/message/content")
                .or_else(|| entry.get("content"));
            let content = claude_extract_text_content(content_value);
            let tool_calls = extract_tool_calls(content_value);
            let tool_results = extract_tool_results(content_value);

            // Skip messages that have neither text nor tool payloads.
            if content.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty() {
                trace!(line = line_num, "skipping empty content message");
                continue;
            }

            // Extract timestamp.
            let ts_value = entry
                .get("timestamp")
                .or_else(|| entry.pointer("/message/timestamp"));
            let timestamp = ts_value.and_then(parse_timestamp);

            // Extract model name (author).
            let author = entry
                .get(AUTHOR_FIELD)
                .or_else(|| entry.pointer("/message/model"))
                .and_then(|v| v.as_str())
                .filter(|author| *author != SYNTHETIC_MODEL)
                .map(String::from);

            let message = CanonicalMessage {
                idx: 0, // Re-indexed below.
                role,
                content,
                timestamp,
                author,
                tool_calls,
                tool_results,
                extra: entry,
            };
            if let Some(index) = node
                && is_typed_prompt(&message)
            {
                tree.mark_typed_prompt(index);
            }
            message_nodes.push(node);
            messages.push(message);
        }

        let abandoned = tree.abandoned();
        let read_count = messages.len();
        let mut nodes = message_nodes.into_iter();
        messages.retain(|_| !nodes.next().flatten().is_some_and(|index| abandoned[index]));
        if messages.len() < read_count {
            info!(
                left_out = read_count - messages.len(),
                "left out messages on branches abandoned by a rewind or fork"
            );
        }
        reindex_messages(&mut messages);

        let started_at = messages.iter().filter_map(|m| m.timestamp).min();
        let ended_at = messages.iter().filter_map(|m| m.timestamp).max();

        // Derive session ID from filename if not found in content.
        let session_id = session_id.unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });

        // Derive title: prefer the latest away_summary recap.
        let title = away_summary
            .as_deref()
            .map(|s| truncate_title(s, 100))
            .filter(|s| !s.is_empty())
            .or_else(|| typed_title(&messages, |_| false));

        let model_name = main_model(&messages);

        // Build metadata.
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "source".into(),
            serde_json::Value::String("claude_code".to_string()),
        );
        if let Some(ref gb) = git_branch {
            metadata.insert("gitBranch".into(), serde_json::Value::String(gb.clone()));
        }
        if let Some(ref v) = version {
            metadata.insert("claudeVersion".into(), serde_json::Value::String(v.clone()));
        }
        // Provider-native display name: user `/rename` wins, then the
        // auto-generated title, then a classic summary, then the latest
        // away_summary recap. Blank values are ignored.
        let native_name = custom_title
            .or(ai_title)
            .or(summary_title)
            .or(away_summary)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(name) = native_name {
            metadata.insert(
                crate::model::NATIVE_NAME_META_KEY.into(),
                serde_json::Value::String(name),
            );
        }

        debug!(
            session_id,
            messages = messages.len(),
            skipped,
            "Claude Code session parsed"
        );

        let mut session = CanonicalSession {
            session_id,
            provider_slug: "claude-code".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata: serde_json::Value::Object(metadata),
            source_path: path.to_path_buf(),
            model_name,
        };
        session.warn_of_skipped_lines(skipped);
        Ok(session)
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let target_session_id = uuid::Uuid::new_v4().to_string();
        let now = jiff::Timestamp::now();
        let now_iso = format!("{now:.3}");

        // Determine the project directory key from workspace. When the session
        // recorded none, fall back to the invoking cwd (never /tmp): Claude Code
        // resolves `--resume` by matching the current cwd against this bucket.
        let workspace_buf = crate::model::effective_workspace(session);
        let workspace_str = workspace_buf.as_path();
        let dir_key = project_dir_key(workspace_str);

        let projects_dir = Self::projects_dir()
            .ok_or_else(|| anyhow::anyhow!("cannot determine Claude Code projects directory"))?;
        let target_dir = projects_dir.join(&dir_key);
        let target_path = target_dir.join(format!("{target_session_id}.jsonl"));

        debug!(
            target_session_id,
            target_path = %target_path.display(),
            "writing Claude Code session"
        );

        // Build JSONL content: one line per message.
        let mut lines: Vec<String> = Vec::with_capacity(session.messages.len());
        let mut prev_uuid: Option<String> = None;

        for msg in &session.messages {
            let entry_uuid = uuid::Uuid::new_v4().to_string();
            let msg_ts = msg
                .timestamp
                .and_then(|ts| jiff::Timestamp::from_millisecond(ts).ok())
                .map(|dt| format!("{dt:.3}"))
                .unwrap_or_else(|| now_iso.clone());

            let entry_type = claude_entry_type(&msg.role);
            let inner_msg = build_inner_message(msg, session.model_name.as_deref(), entry_type);

            // Build the full JSONL entry.
            let parent_uuid_val = match &prev_uuid {
                Some(u) => serde_json::Value::String(u.clone()),
                None => serde_json::Value::Null,
            };
            let mut entry = serde_json::json!({
                "parentUuid": parent_uuid_val,
                "isSidechain": false,
                "userType": "external",
                "cwd": workspace_str.to_string_lossy(),
                "sessionId": target_session_id,
                "version": "casr",
                "gitBranch": "main",
                "type": entry_type,
                "message": inner_msg,
                "uuid": entry_uuid,
                "timestamp": msg_ts,
            });
            let author = source_author(msg, session.model_name.as_deref(), entry_type);
            if let Some(author) = author
                && entry["message"]["model"] != author
            {
                trace!(message = msg.idx, author, "no model of Claude Code");
                entry[AUTHOR_FIELD] = author.into();
            }
            if is_plain_user_record(msg)
                && msg.content.starts_with(SYSTEM_REMINDER_OPEN)
                && strip_system_reminders(&msg.content).is_empty()
            {
                entry["isMeta"] = true.into();
            }

            lines.push(serde_json::to_string(&entry)?);
            prev_uuid = Some(entry_uuid);
        }

        // Terminate the final line with a newline. Claude Code appends new turns
        // to this file on resume; without a trailing newline its first appended
        // record is concatenated onto casr's last line, corrupting it.
        let mut content = lines.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        let content_bytes = content.into_bytes();

        // Use atomic write.
        let outcome =
            crate::pipeline::atomic_write(&target_path, &content_bytes, opts.force, self.slug())?;

        info!(
            target_session_id,
            path = %outcome.target_path.display(),
            messages = session.messages.len(),
            "Claude Code session written"
        );

        Ok(WrittenSession {
            paths: vec![outcome.target_path],
            session_id: target_session_id.clone(),
            resume_command: self.resume_command(&target_session_id),
            backup_path: outcome.backup_path,
            warnings: Vec::new(),
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("claude --resume {session_id}")
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    /// In `<system-reminder>` tags, which Claude knows as the harness speaking.
    /// The writer marks such a record `isMeta`, as Claude Code does.
    fn render_harness_context(&self, context: &HarnessContext) -> String {
        let text = context.plain_text();
        format!("{SYSTEM_REMINDER_OPEN}\n{text}\n{SYSTEM_REMINDER_CLOSE}")
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        let before = session.messages.len();
        translate_harness_records(session, target);
        debug!(
            before,
            after = session.messages.len(),
            target = target.slug(),
            "translated Claude Code harness records"
        );
    }
}

// ---------------------------------------------------------------------------
// Helpers — tool call/result extraction from content blocks
// ---------------------------------------------------------------------------

/// Extract tool invocations from a content value (array of content blocks).
fn extract_tool_calls(content: Option<&serde_json::Value>) -> Vec<ToolCall> {
    let Some(serde_json::Value::Array(blocks)) = content else {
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

/// Extract tool results from a content value (array of content blocks).
fn extract_tool_results(content: Option<&serde_json::Value>) -> Vec<ToolResult> {
    let Some(serde_json::Value::Array(blocks)) = content else {
        return vec![];
    };
    blocks
        .iter()
        .filter_map(|block| {
            let obj = block.as_object()?;
            if obj.get("type")?.as_str()? != "tool_result" {
                return None;
            }
            let text = obj
                .get("content")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("output").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            Some(ToolResult {
                call_id: obj
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                content: text,
                is_error: obj
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn claude_entry_type(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool | MessageRole::System | MessageRole::Other(_) => "user",
    }
}

/// Coerce `tool_use.input` to a JSON object.
///
/// The Anthropic API requires `tool_use.input` to be a JSON object. Source
/// agents (notably Codex) can store tool arguments as a JSON-encoded string.
/// These historical tool calls are never re-executed — they are replayed as
/// context only — so coercing to `{"value": <original>}` is safe for any
/// string that isn't itself a JSON object.
pub(crate) fn coerce_tool_input(arguments: &serde_json::Value) -> serde_json::Value {
    match arguments {
        serde_json::Value::Object(_) => arguments.clone(),
        serde_json::Value::String(s) => match serde_json::from_str::<serde_json::Value>(s) {
            Ok(v @ serde_json::Value::Object(_)) => v,
            _ => serde_json::json!({ "value": s }),
        },
        serde_json::Value::Null => serde_json::json!({}),
        other => serde_json::json!({ "value": other }),
    }
}

fn build_message_content(msg: &CanonicalMessage) -> serde_json::Value {
    match msg.role {
        MessageRole::Assistant => {
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            if !msg.content.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": msg.content }));
            }
            for tc in &msg.tool_calls {
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": tc.id.as_deref().unwrap_or(""),
                    "name": tc.name,
                    "input": coerce_tool_input(&tc.arguments),
                }));
            }
            // The pipeline has moved results to a message of their own
            // (`split_tool_results`), because the API accepts none here. This
            // only keeps those of a session that didn't come through it.
            for tr in &msg.tool_results {
                blocks.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": tr.call_id.as_deref().unwrap_or(""),
                    "content": tr.content,
                    "is_error": tr.is_error,
                }));
            }
            serde_json::Value::Array(blocks)
        }
        _ => {
            if !msg.tool_results.is_empty() {
                let mut blocks: Vec<serde_json::Value> = Vec::new();
                for tr in &msg.tool_results {
                    blocks.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tr.call_id.as_deref().unwrap_or(""),
                        "content": tr.content,
                        "is_error": tr.is_error,
                    }));
                }
                // The API wants the results first.
                if !msg.content.trim().is_empty() {
                    blocks.push(serde_json::json!({ "type": "text", "text": msg.content }));
                }
                serde_json::Value::Array(blocks)
            } else {
                serde_json::Value::String(msg.content.clone())
            }
        }
    }
}

/// The model Claude Code gives assistant records that no model wrote. It knows
/// no models but its own, and warns on resume if a record names another.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Field of a record for an author that isn't one of Claude Code's models, so
/// that it is still there when casr reads the session.
const AUTHOR_FIELD: &str = "casrAuthor";

/// Who wrote a message, for its record. The session's model wrote the answers
/// that don't name one.
fn source_author<'a>(
    msg: &'a CanonicalMessage,
    session_model_name: Option<&'a str>,
    entry_type: &str,
) -> Option<&'a str> {
    let session_model = session_model_name.filter(|_| entry_type == "assistant");
    msg.author.as_deref().or(session_model)
}

fn build_inner_message(
    msg: &CanonicalMessage,
    session_model_name: Option<&str>,
    entry_type: &str,
) -> serde_json::Value {
    let mut inner_msg = serde_json::json!({
        "role": entry_type,
        "content": build_message_content(msg),
    });
    // Claude Code's resume loader expects assistant messages to carry the full
    // Anthropic message envelope (id / type / model / stop_reason / usage),
    // the same shape its own API responses are persisted in. Without these
    // fields, `claude --resume` hangs on load and reports "Failed to resume
    // session". The source agent doesn't provide real values, so synthesize
    // benign defaults.
    if entry_type == "assistant" {
        inner_msg["model"] = source_author(msg, session_model_name, entry_type)
            .filter(|author| author.starts_with("claude-"))
            .unwrap_or(SYNTHETIC_MODEL)
            .into();
        inner_msg["id"] =
            serde_json::Value::String(format!("msg_casr_{}", uuid::Uuid::new_v4().simple()));
        inner_msg["type"] = serde_json::Value::String("message".to_string());
        inner_msg["stop_reason"] = serde_json::Value::String("end_turn".to_string());
        inner_msg["stop_sequence"] = serde_json::Value::Null;
        inner_msg["usage"] = serde_json::json!({
            "input_tokens": 0,
            "output_tokens": 0,
        });
    }
    inner_msg
}

/// Trailing UI hint Claude Code appends to `away_summary` recap entries. It
/// is terminal chrome, not part of the session description.
const AWAY_SUMMARY_HINT: &str = "(disable recaps in /config)";

/// The descriptive text of an `away_summary` entry, or `None` when nothing
/// remains once surrounding whitespace and the trailing UI hint are removed.
fn away_summary_description(content: &str) -> Option<String> {
    let trimmed = content.trim();
    let body = trimmed
        .strip_suffix(AWAY_SUMMARY_HINT)
        .unwrap_or(trimmed)
        .trim();
    (!body.is_empty()).then(|| body.to_string())
}

/// Openers of the lines Claude Code puts around pasted text. Both have an id.
const PASTE_TAGS: [&str; 2] = ["<pasted_content ", "</pasted_content "];

/// A title from what the person typed: the first prompt, or else the first
/// command, the way Claude Code shows it. Never the markup around it.
///
/// Codex sessions have such records, too, since Codex imports sessions of
/// Claude Code. `is_context` is for what the provider itself writes.
pub(crate) fn typed_title(
    messages: &[CanonicalMessage],
    is_context: impl Fn(&str) -> bool,
) -> Option<String> {
    let prompts = messages
        .iter()
        .filter(|msg| is_typed_prompt(msg) && !is_context(&msg.content))
        .map(|msg| {
            let text = strip_system_reminders(&msg.content);
            let is_paste_tag = |line: &&str| PASTE_TAGS.iter().any(|tag| line.starts_with(tag));
            let mut lines = text.lines().map(str::trim);
            let line = lines.find(|line| !line.is_empty() && !is_paste_tag(line));
            (msg, line.unwrap_or_default().to_string())
        });
    let commands = messages
        .iter()
        .filter(|msg| is_plain_user_record(msg))
        .filter_map(|msg| Some((msg, typed_command(msg.content.trim())?)));
    prompts
        .chain(commands)
        .map(|(msg, text)| (msg, truncate_title(&text, 100)))
        .find(|(_, title)| !title.is_empty())
        .map(|(msg, title)| {
            trace!(message = msg.idx, title, "title taken from a user record");
            title
        })
}

/// The line the person typed for a `!` command, as Claude Code or Codex
/// records it, or for a slash command.
fn typed_command(text: &str) -> Option<String> {
    if text.starts_with("<bash-input>") {
        Some(format!("! {}", tag_body(text, "bash-input")?.trim()))
    } else if text.starts_with("<user_shell_command>") {
        Some(format!("! {}", tag_body(text, "command")?.trim()))
    } else if text.starts_with("<command-") {
        Some(slash_command_line(text))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Rewound and forked branches
// ---------------------------------------------------------------------------

/// Openers of user records Claude Code writes for the person: `!` and slash
/// commands and their output, background-task notices and interrupt markers.
const RECORDED_INPUT_OPENERS: [&str; 8] = [
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<command-name>",
    "<command-message>",
    "<local-command-",
    TASK_NOTIFICATION_OPENER,
    "[Request interrupted by user",
];

/// Something the person typed: plain user text that is not a command record,
/// a compaction summary or an interrupt marker.
fn is_typed_prompt(msg: &CanonicalMessage) -> bool {
    let flagged = |key: &str| msg.extra.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    let text = msg.content.trim_start();
    is_plain_user_record(msg)
        && !flagged("isMeta")
        && !flagged("isCompactSummary")
        && !RECORDED_INPUT_OPENERS
            .iter()
            .any(|opener| text.starts_with(opener))
}

/// The tree a Claude Code session file forms: each entry names its parent in
/// `parentUuid`, or in `logicalParentUuid` across a compaction.
///
/// Rewinding to an earlier message, or resuming an earlier message with
/// `claude --fork-session`, starts a new branch there and leaves the old one
/// in the file. Read in file order, the old branch would replay as if it
/// were still part of the conversation, and the question asked again would
/// appear twice.
#[derive(Default)]
struct RecordTree {
    nodes: Vec<RecordNode>,
    by_uuid: HashMap<String, usize>,
    /// The latest user or assistant entry, where the live branch ends.
    leaf: Option<usize>,
}

struct RecordNode {
    /// Always an earlier node: a parent the file has not shown yet is unknown.
    parent: Option<usize>,
    /// A user entry other than a tool result: the conversation picked up
    /// here with the person's own input.
    user_input: bool,
    typed_prompt: bool,
}

impl RecordTree {
    /// Add an entry in file order. Returns its node, or `None` for an entry
    /// outside the main conversation: one without a `uuid`, a subagent's
    /// (`isSidechain`) or a repeated `uuid`.
    fn record(&mut self, entry: &serde_json::Value, entry_type: Option<&str>) -> Option<usize> {
        let uuid = entry.get("uuid").and_then(serde_json::Value::as_str)?;
        if entry
            .get("isSidechain")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
            || self.by_uuid.contains_key(uuid)
        {
            return None;
        }

        let link = |key: &str| {
            entry
                .get(key)
                .and_then(serde_json::Value::as_str)
                .and_then(|parent| self.by_uuid.get(parent).copied())
        };
        let is_away_summary = entry_type == Some("system")
            && entry.get("subtype").and_then(serde_json::Value::as_str) == Some("away_summary");
        // An away summary sometimes names a parent from before the latest
        // exchange, though it summarizes that exchange and the conversation
        // carries on after it. It belongs after the entry written before it.
        let parent = if is_away_summary && !self.nodes.is_empty() {
            Some(self.nodes.len() - 1)
        } else {
            link("parentUuid").or_else(|| link("logicalParentUuid"))
        };

        let is_user = entry_type == Some("user");
        let is_tool_result = entry
            .pointer("/message/content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                })
            });

        let index = self.nodes.len();
        self.nodes.push(RecordNode {
            parent,
            user_input: is_user && !is_tool_result,
            typed_prompt: false,
        });
        self.by_uuid.insert(uuid.to_string(), index);
        if is_user || entry_type == Some("assistant") {
            self.leaf = Some(index);
        }
        Some(index)
    }

    fn mark_typed_prompt(&mut self, index: usize) {
        self.nodes[index].typed_prompt = true;
    }

    /// Which nodes lie on abandoned branches.
    ///
    /// The live branch runs from the latest message back to the root. A side
    /// branch off it is abandoned when it holds a typed prompt and the live
    /// branch picks up at the same point with the person's own input: they
    /// went back and asked again. Every other side branch stays, because
    /// branching is routine: parallel tool calls branch, and so do records
    /// Claude Code links loosely. A compaction names the end of its
    /// preserved messages as its parent, not the last message before it.
    fn abandoned(&self) -> Vec<bool> {
        let count = self.nodes.len();
        let mut abandoned = vec![false; count];
        let Some(leaf) = self.leaf else {
            return abandoned;
        };

        let mut on_path = vec![false; count];
        let mut live_child: Vec<Option<usize>> = vec![None; count];
        on_path[leaf] = true;
        let mut current = leaf;
        while let Some(parent) = self.nodes[current].parent {
            on_path[parent] = true;
            live_child[parent] = Some(current);
            current = parent;
        }

        // Parents come before their children, so one pass from the end
        // gathers whether each subtree holds a typed prompt.
        let mut holds_prompt: Vec<bool> = self.nodes.iter().map(|n| n.typed_prompt).collect();
        for index in (0..count).rev() {
            if holds_prompt[index]
                && let Some(parent) = self.nodes[index].parent
            {
                holds_prompt[parent] = true;
            }
        }

        for index in 0..count {
            let Some(parent) = self.nodes[index].parent else {
                continue;
            };
            abandoned[index] = abandoned[parent]
                || (on_path[parent]
                    && !on_path[index]
                    && holds_prompt[index]
                    && live_child[parent].is_some_and(|live| self.nodes[live].user_input));
        }
        abandoned
    }
}

// ---------------------------------------------------------------------------
// Harness records, translated for another tool
// ---------------------------------------------------------------------------

/// Openers of `isMeta` records that report an event the conversation
/// responds to. Every other `isMeta` record (the `!` command caveat,
/// `<system-reminder>` steering, skill bodies, injected tool docs) is
/// dropped, as Codex's own importer drops them all.
const META_NOTICE_OPENERS: [&str; 4] = [
    TASK_NOTIFICATION_OPENER,
    "Another Claude session sent a message:",
    "[Cross-session idle notice]",
    "[Image: source: ",
];
/// Background-task completions, which Claude Code also queues as ordinary
/// user records.
const TASK_NOTIFICATION_OPENER: &str = "<task-notification>";
const SYSTEM_REMINDER_OPEN: &str = "<system-reminder>";
const SYSTEM_REMINDER_CLOSE: &str = "</system-reminder>";

/// Rewrite Claude Code's harness records for a session headed to `target`.
///
/// - A `!` command (`<bash-input>`, plus the `<bash-stdout>`/`<bash-stderr>`
///   record after it) becomes one [`HarnessContext::ShellCommand`].
/// - A folder change (`/cd`), seen as a new `cwd` on the records, becomes a
///   [`HarnessContext::WorkingDirectory`] ahead of the first message recorded
///   in the new folder. A session that moved also gets one for the folder it
///   started in, ahead of its first message.
/// - Background-task notifications, messages from other sessions and notes
///   naming an attached image become [`HarnessContext::Notice`]s.
/// - A slash command becomes the line the user typed (`/name args`). A local
///   one, answered with `<local-command-stdout>`, is dropped with its output.
/// - `<system-reminder>` blocks are stripped from what the user typed.
/// - Every other `isMeta` record and the `!` command caveat are dropped.
fn translate_harness_records(session: &mut CanonicalSession, target: &dyn Provider) {
    let mut folders = session
        .messages
        .iter()
        .filter_map(|m| m.extra.get("cwd").and_then(serde_json::Value::as_str));
    let session_moved = folders
        .next()
        .is_some_and(|first| folders.any(|cwd| cwd != first));

    let mut records = std::mem::take(&mut session.messages).into_iter().peekable();
    let mut messages = Vec::with_capacity(records.len());
    let mut cwd: Option<String> = None;

    while let Some(mut msg) = records.next() {
        if is_plain_user_record(&msg) {
            match translate_user_record(&msg, &mut records, target) {
                UserRecord::Keep => {}
                UserRecord::Rewrite(content) => {
                    msg.content = content;
                    // The raw `message` no longer describes this record, and
                    // writers that replay `extra` would carry it along.
                    if let Some(raw) = msg.extra.as_object_mut() {
                        raw.remove("message");
                    }
                }
                UserRecord::Drop => continue,
            }
        }

        if let Some(record_cwd) = msg.extra.get("cwd").and_then(serde_json::Value::as_str)
            && cwd.as_deref() != Some(record_cwd)
        {
            if session_moved {
                let folder = HarnessContext::WorkingDirectory(PathBuf::from(record_cwd));
                messages.push(harness_context_message(
                    target.render_harness_context(&folder),
                    msg.timestamp,
                ));
            }
            cwd = Some(record_cwd.to_string());
        }
        messages.push(msg);
    }

    reindex_messages(&mut messages);
    session.messages = messages;
}

/// What a Claude Code user record becomes for another tool.
enum UserRecord {
    Keep,
    Rewrite(String),
    Drop,
}

/// A user record that carries text only, no tool payloads.
fn is_plain_user_record(msg: &CanonicalMessage) -> bool {
    msg.role == MessageRole::User && msg.tool_calls.is_empty() && msg.tool_results.is_empty()
}

/// Translate one plain user record. May consume the record after it: a `!`
/// command's output, or a local slash command's output.
fn translate_user_record(
    msg: &CanonicalMessage,
    rest: &mut Peekable<impl Iterator<Item = CanonicalMessage>>,
    target: &dyn Provider,
) -> UserRecord {
    let text = msg.content.trim();
    let is_meta = msg.extra.get("isMeta").and_then(serde_json::Value::as_bool) == Some(true);

    if text.starts_with("<bash-input>")
        && let Some(command) = tag_body(text, "bash-input")
    {
        let output = rest
            .next_if(|next| {
                record_starts_with(next, "<bash-stdout>")
                    || record_starts_with(next, "<bash-stderr>")
            })
            .map(|next| shell_output(&next.content))
            .unwrap_or_default();
        let command = HarnessContext::ShellCommand {
            command: command.to_string(),
            output,
        };
        return UserRecord::Rewrite(target.render_harness_context(&command));
    }

    if text.starts_with("<command-") {
        if rest
            .next_if(|next| record_starts_with(next, "<local-command-stdout>"))
            .is_some()
        {
            return UserRecord::Drop;
        }
        let line = slash_command_line(text);
        return if line.is_empty() {
            UserRecord::Drop
        } else {
            UserRecord::Rewrite(line)
        };
    }

    if text.starts_with("<local-command-") {
        return UserRecord::Drop;
    }

    let is_notice = if is_meta {
        META_NOTICE_OPENERS
            .iter()
            .any(|opener| text.starts_with(opener))
    } else {
        text.starts_with(TASK_NOTIFICATION_OPENER)
    };
    if is_notice {
        let notice = HarnessContext::Notice(text.to_string());
        return UserRecord::Rewrite(target.render_harness_context(&notice));
    }

    if is_meta {
        return UserRecord::Drop;
    }

    if !text.contains(SYSTEM_REMINDER_OPEN) {
        return UserRecord::Keep;
    }
    let typed = strip_system_reminders(text);
    if typed.is_empty() {
        UserRecord::Drop
    } else {
        UserRecord::Rewrite(typed)
    }
}

/// A plain user record whose text opens with `opener`.
fn record_starts_with(msg: &CanonicalMessage, opener: &str) -> bool {
    is_plain_user_record(msg) && msg.content.trim_start().starts_with(opener)
}

/// The text between the first `<tag>` and the `</tag>` after it.
pub(crate) fn tag_body<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let len = text[start..].find(&close)?;
    Some(&text[start..start + len])
}

/// A `!` command's output: stdout, then stderr.
fn shell_output(text: &str) -> String {
    [tag_body(text, "bash-stdout"), tag_body(text, "bash-stderr")]
        .into_iter()
        .flatten()
        .map(str::trim_end)
        .filter(|stream| !stream.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line the user typed for a slash command: `/name args`.
fn slash_command_line(text: &str) -> String {
    let name = tag_body(text, "command-name")
        .or_else(|| tag_body(text, "command-message"))
        .unwrap_or_default()
        .trim();
    let args = tag_body(text, "command-args").unwrap_or_default().trim();
    if args.is_empty() {
        name.to_string()
    } else {
        format!("{name} {args}")
    }
}

/// `text` without its `<system-reminder>` blocks.
fn strip_system_reminders(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(SYSTEM_REMINDER_OPEN) {
        let Some(len) = rest[start..].find(SYSTEM_REMINDER_CLOSE) else {
            break;
        };
        kept.push_str(&rest[..start]);
        rest = &rest[start + len + SYSTEM_REMINDER_CLOSE.len()..];
    }
    kept.push_str(rest);
    kept.trim().to_string()
}

/// A user message carrying harness context rendered for the target.
pub(crate) fn harness_context_message(content: String, timestamp: Option<i64>) -> CanonicalMessage {
    CanonicalMessage {
        idx: 0,
        role: MessageRole::User,
        content,
        timestamp,
        author: None,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        extra: serde_json::json!({ "synthetic": true }),
    }
}

fn claude_session_id_hint(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok).take(8) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(session_id) = entry.get("sessionId").and_then(|v| v.as_str()) {
            return Some(session_id.to_string());
        }
    }
    None
}

fn claude_extract_text_content(content: Option<&serde_json::Value>) -> String {
    let Some(value) = content else {
        return String::new();
    };

    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => {
            let mut parts: Vec<String> = Vec::new();
            for block in blocks {
                match block {
                    serde_json::Value::String(s) => parts.push(s.clone()),
                    serde_json::Value::Object(obj) => {
                        let block_type = obj.get("type").and_then(|v| v.as_str());
                        if (matches!(block_type, Some("text") | Some("input_text"))
                            || block_type.is_none())
                            && let Some(text) = obj.get("text").and_then(|v| v.as_str())
                        {
                            parts.push(text.to_string());
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        serde_json::Value::Object(obj) => obj
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ClaudeHome, build_inner_message, build_message_content, claude_entry_type, project_dir_key,
        resolve_claude_home, strip_system_reminders,
    };

    #[test]
    fn claude_home_prefers_casrs_variable_then_claudes_own_then_the_default() {
        let resolve = |claude_home: Option<&str>, config_dir: Option<&str>| {
            resolve_claude_home(
                |name| {
                    match name {
                        "CLAUDE_HOME" => claude_home,
                        "CLAUDE_CONFIG_DIR" => config_dir,
                        other => panic!("unexpected variable {other}"),
                    }
                    .map(Into::into)
                },
                Some("/home/user".into()),
                Some("/work".into()),
            )
        };
        let home = |dir: &str, variable| {
            Some(ClaudeHome {
                dir: dir.into(),
                variable,
            })
        };
        let casr = Some("CLAUDE_HOME");
        let claude = Some("CLAUDE_CONFIG_DIR");

        assert_eq!(resolve(None, None), home("/home/user/.claude", None));
        assert_eq!(resolve(None, Some("/acct2")), home("/acct2", claude));
        assert_eq!(resolve(Some("/casr"), None), home("/casr", casr));
        assert_eq!(resolve(Some("/casr"), Some("/acct2")), home("/casr", casr));
        // Empty counts as unset.
        assert_eq!(
            resolve(Some(""), Some("")),
            home("/home/user/.claude", None)
        );
        assert_eq!(resolve(Some(""), Some("/acct2")), home("/acct2", claude));
        assert_eq!(resolve(None, Some("acct2")), home("/work/acct2", claude));

        // The default needs a home folder; the variables don't.
        assert_eq!(resolve_claude_home(|_| None, None, None), None);
    }

    use crate::model::{CanonicalMessage, MessageRole, ToolCall, ToolResult};
    use std::path::Path;

    #[test]
    fn project_dir_key_matches_observed_workspace_mapping() {
        let got = project_dir_key(Path::new("/data/projects/cross_agent_session_resumer"));
        assert_eq!(got, "-data-projects-cross-agent-session-resumer");
    }

    #[test]
    fn project_dir_key_replaces_dots_underscores_and_slashes() {
        let got = project_dir_key(Path::new("/data/projects/jeffreys-skills.md"));
        assert_eq!(got, "-data-projects-jeffreys-skills-md");
    }

    #[test]
    fn project_dir_key_handles_simple_home_paths() {
        let got = project_dir_key(Path::new("/home/ubuntu"));
        assert_eq!(got, "-home-ubuntu");
    }

    fn sample_message(role: MessageRole, content: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx: 0,
            role,
            content: content.to_string(),
            timestamp: None,
            author: None,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            extra: serde_json::Value::Null,
        }
    }

    #[test]
    fn writer_assistant_content_serializes_text_and_tool_use_blocks() {
        let mut msg = sample_message(MessageRole::Assistant, "Plan generated.");
        msg.tool_calls.push(ToolCall {
            id: Some("tool-1".to_string()),
            name: "Read".to_string(),
            arguments: serde_json::json!({"file_path": "src/main.rs"}),
        });

        let content = build_message_content(&msg);
        let blocks = content
            .as_array()
            .expect("assistant content should be serialized as blocks");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "Plan generated.");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "tool-1");
        assert_eq!(blocks[1]["name"], "Read");
    }

    #[test]
    fn writer_non_assistant_tool_results_serialize_as_blocks() {
        let mut msg = sample_message(MessageRole::Tool, "");
        msg.tool_results.push(ToolResult {
            call_id: Some("call-42".to_string()),
            content: "Done".to_string(),
            is_error: false,
        });

        let content = build_message_content(&msg);
        let blocks = content
            .as_array()
            .expect("tool result content should be serialized as blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "call-42");
        assert_eq!(blocks[0]["content"], "Done");
        assert_eq!(blocks[0]["is_error"], false);
    }

    #[test]
    fn writer_inner_message_uses_fallback_model_for_assistant() {
        let msg = sample_message(MessageRole::Assistant, "hi");
        let inner = build_inner_message(&msg, Some("claude-3-7-sonnet"), "assistant");
        assert_eq!(inner["role"], "assistant");
        assert_eq!(inner["model"], "claude-3-7-sonnet");
    }

    #[test]
    fn harness_context_renders_as_a_system_reminder() {
        let notice = crate::model::HarnessContext::Notice("Task done.".to_string());
        let text = ClaudeCode.render_harness_context(&notice);
        assert_eq!(text, "<system-reminder>\nTask done.\n</system-reminder>");
        // The writer marks a record `isMeta` when nothing else is in it.
        assert!(strip_system_reminders(&text).is_empty());
        assert_eq!(strip_system_reminders(&format!("{text}\nhi")), "hi");
    }

    #[test]
    fn writer_entry_type_maps_non_assistant_roles_to_user() {
        assert_eq!(claude_entry_type(&MessageRole::User), "user");
        assert_eq!(claude_entry_type(&MessageRole::Assistant), "assistant");
        assert_eq!(claude_entry_type(&MessageRole::Tool), "user");
        assert_eq!(claude_entry_type(&MessageRole::System), "user");
        assert_eq!(
            claude_entry_type(&MessageRole::Other("reviewer".to_string())),
            "user"
        );
    }

    // -----------------------------------------------------------------------
    // Reader unit tests
    // -----------------------------------------------------------------------

    use super::ClaudeCode;
    use crate::providers::Provider;
    use std::io::Write;

    /// Write JSONL content to a temp file and read it back.
    fn read_cc_jsonl(content: &str) -> crate::model::CanonicalSession {
        let mut tmp = tempfile::NamedTempFile::with_suffix(".jsonl").unwrap();
        tmp.write_all(content.as_bytes()).unwrap();
        tmp.flush().unwrap();
        ClaudeCode
            .read_session(tmp.path())
            .unwrap_or_else(|e| panic!("read_session failed: {e}"))
    }

    #[test]
    fn reader_basic_user_assistant_exchange() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s1","cwd":"/tmp/proj","message":{"role":"user","content":"Hello"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s1","cwd":"/tmp/proj","message":{"role":"assistant","content":[{"type":"text","text":"Hi there"}],"model":"claude-3"},"uuid":"u2","timestamp":"2026-01-01T00:00:05Z"}"#,
        );
        assert_eq!(session.session_id, "s1");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi there");
        assert_eq!(
            session.workspace,
            Some(std::path::PathBuf::from("/tmp/proj"))
        );
        assert_eq!(session.model_name.as_deref(), Some("claude-3"));
    }

    #[test]
    fn reader_string_content_for_assistant() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s2","message":{"role":"user","content":"Q"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s2","message":{"role":"assistant","content":"A plain string answer"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.messages[1].content, "A plain string answer");
    }

    #[test]
    fn reader_skips_non_conversational_types() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s3","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"file-history-snapshot","data":{"files":{}}}
{"type":"summary","summary":"test summary"}
{"type":"assistant","sessionId":"s3","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}],"model":"m1"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_skips_empty_content_messages() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s4","message":{"role":"user","content":"Real"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s4","message":{"role":"assistant","content":""},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}
{"type":"assistant","sessionId":"s4","message":{"role":"assistant","content":"   "},"uuid":"u3","timestamp":"2026-01-01T00:00:02Z"}
{"type":"assistant","sessionId":"s4","message":{"role":"assistant","content":[{"type":"text","text":"Valid"}],"model":"m1"},"uuid":"u4","timestamp":"2026-01-01T00:00:03Z"}"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].content, "Valid");
    }

    #[test]
    fn reader_extracts_tool_calls() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s5","message":{"role":"user","content":"Read the file"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s5","message":{"role":"assistant","content":[{"type":"text","text":"Reading it now."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"main.rs"}}],"model":"m1"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.messages[1].content, "Reading it now.");
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(session.messages[1].tool_calls[0].name, "Read");
        assert_eq!(session.messages[1].tool_calls[0].id.as_deref(), Some("t1"));
    }

    #[test]
    fn reader_extracts_tool_results() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s6","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"file contents here","is_error":false},{"type":"text","text":"Here's the result"}]},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s6","message":{"role":"assistant","content":[{"type":"text","text":"Got it"}],"model":"m1"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        // User message has text + tool_result, so content includes "Here's the result".
        assert_eq!(session.messages[0].tool_results.len(), 1);
        assert_eq!(
            session.messages[0].tool_results[0].content,
            "file contents here"
        );
    }

    #[test]
    fn reader_session_id_fallback_to_filename() {
        let session = read_cc_jsonl(
            r#"{"type":"user","message":{"role":"user","content":"No sessionId field"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","message":{"role":"assistant","content":"Reply"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        // No sessionId in content → falls back to filename stem.
        assert!(!session.session_id.is_empty());
    }

    #[test]
    fn reader_tolerates_malformed_lines() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s7","message":{"role":"user","content":"Valid 1"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
not json at all
{"broken json
{"type":"assistant","sessionId":"s7","message":{"role":"assistant","content":"Valid 2"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_preserves_git_branch_in_metadata() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s8","gitBranch":"feature/foo","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s8","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.metadata["gitBranch"].as_str(), Some("feature/foo"));
    }

    #[test]
    fn reader_workspace_and_branch_follow_the_latest_cwd() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"cd1","cwd":"/home/u/dev","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"cd1","cwd":"/home/u/dev","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}
{"type":"user","sessionId":"cd1","cwd":"/home/u/dev/app","gitBranch":"main","message":{"role":"user","content":"Now here"},"uuid":"u3","timestamp":"2026-01-01T00:00:02Z"}
{"type":"assistant","sessionId":"cd1","cwd":"/home/u/dev/app","gitBranch":"main","message":{"role":"assistant","content":"OK"},"uuid":"u4","timestamp":"2026-01-01T00:00:03Z"}"#,
        );
        assert_eq!(
            session.workspace,
            Some(std::path::PathBuf::from("/home/u/dev/app"))
        );
        assert_eq!(session.metadata["gitBranch"].as_str(), Some("main"));
    }

    #[test]
    fn reader_branch_is_dropped_when_moving_out_of_a_repo() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"cd2","cwd":"/home/u/repo","gitBranch":"feature/x","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"cd2","cwd":"/home/u/notes","message":{"role":"user","content":"Moved"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            session.workspace,
            Some(std::path::PathBuf::from("/home/u/notes"))
        );
        assert!(session.metadata.get("gitBranch").is_none());
    }

    #[test]
    fn reader_preserves_version_in_metadata() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s9","version":"1.2.3","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s9","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(session.metadata["claudeVersion"].as_str(), Some("1.2.3"));
    }

    #[test]
    fn reader_native_name_from_custom_title_wins() {
        // `/rename` custom title must win over the auto-generated ai-title.
        let session = read_cc_jsonl(
            r#"{"type":"ai-title","aiTitle":"Auto generated title","sessionId":"s10"}
{"type":"user","sessionId":"s10","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"custom-title","customTitle":"My Renamed Session","sessionId":"s10"}
{"type":"assistant","sessionId":"s10","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            crate::model::native_name_from_metadata(&session.metadata).as_deref(),
            Some("My Renamed Session")
        );
    }

    #[test]
    fn reader_native_name_falls_back_to_ai_title() {
        let session = read_cc_jsonl(
            r#"{"type":"ai-title","aiTitle":"Auto generated title","sessionId":"s11"}
{"type":"user","sessionId":"s11","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s11","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            crate::model::native_name_from_metadata(&session.metadata).as_deref(),
            Some("Auto generated title")
        );
    }

    #[test]
    fn reader_native_name_absent_without_title_entries() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s12","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s12","message":{"role":"assistant","content":"Hello"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert!(
            crate::model::native_name_from_metadata(&session.metadata).is_none(),
            "sessions without title metadata must have no native name"
        );
    }

    #[test]
    fn reader_away_summary_titles_session_over_command_caveat() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"as1","message":{"role":"user","content":"<local-command-caveat>Caveat: local commands</local-command-caveat>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"system","subtype":"away_summary","content":"Wiring the payments webhook retries","sessionId":"as1","timestamp":"2026-01-01T01:00:00Z"}
{"type":"assistant","sessionId":"as1","message":{"role":"assistant","content":"ok"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Wiring the payments webhook retries")
        );
        assert_eq!(
            crate::model::native_name_from_metadata(&session.metadata).as_deref(),
            Some("Wiring the payments webhook retries")
        );
    }

    #[test]
    fn reader_away_summary_last_entry_wins_and_hint_is_stripped() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"as2","message":{"role":"user","content":"go"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"system","subtype":"away_summary","content":"Early recap","sessionId":"as2","timestamp":"2026-01-01T00:30:00Z"}
{"type":"system","subtype":"away_summary","content":"Final recap of the session. (disable recaps in /config)","sessionId":"as2","timestamp":"2026-01-01T01:00:00Z"}
{"type":"assistant","sessionId":"as2","message":{"role":"assistant","content":"ok"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Final recap of the session.")
        );
    }

    #[test]
    fn reader_hint_only_away_summary_does_not_shadow_fallback() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"as3","message":{"role":"user","content":"Investigate flaky CI"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"system","subtype":"away_summary","content":"  (disable recaps in /config)","sessionId":"as3","timestamp":"2026-01-01T01:00:00Z"}"#,
        );
        assert_eq!(session.title.as_deref(), Some("Investigate flaky CI"));
    }

    #[test]
    fn reader_custom_title_beats_away_summary_for_native_name() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"as4","message":{"role":"user","content":"do"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"system","subtype":"away_summary","content":"A recap","sessionId":"as4","timestamp":"2026-01-01T00:30:00Z"}
{"type":"custom-title","customTitle":"Renamed By Hand","sessionId":"as4"}"#,
        );
        assert_eq!(
            crate::model::native_name_from_metadata(&session.metadata).as_deref(),
            Some("Renamed By Hand")
        );
    }

    #[test]
    fn reader_title_fallback_skips_harness_chrome_user_messages() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"as5","message":{"role":"user","content":"<local-command-caveat>Caveat: local commands</local-command-caveat>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"as5","message":{"role":"user","content":"<command-name>/effort</command-name>"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}
{"type":"user","sessionId":"as5","message":{"role":"user","content":"Fix the login redirect loop"},"uuid":"u3","timestamp":"2026-01-01T00:00:02Z"}"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Fix the login redirect loop")
        );
    }

    #[test]
    fn reader_title_is_what_the_person_typed() {
        // User records in order, some with a flag, and the title they give.
        let title = |records: &[(&str, &str)]| {
            let lines: Vec<String> = records
                .iter()
                .enumerate()
                .map(|(i, (flag, content))| {
                    let mut entry = serde_json::json!({
                        "type": "user", "sessionId": "t", "uuid": format!("u{i}"),
                        "message": {"role": "user", "content": content},
                    });
                    if !flag.is_empty() {
                        entry[*flag] = true.into();
                    }
                    entry.to_string()
                })
                .collect();
            read_cc_jsonl(&lines.join("\n")).title
        };

        let not_typed = [
            (
                "isMeta",
                "<local-command-caveat>Caveat</local-command-caveat>",
            ),
            ("", "<bash-input>git status</bash-input>"),
            (
                "",
                "<bash-stdout>On main</bash-stdout><bash-stderr></bash-stderr>",
            ),
            ("", "<bash-stderr>warning</bash-stderr>"),
            (
                "",
                "<command-name>/clear</command-name>\n<command-args></command-args>",
            ),
            (
                "",
                "<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>the parser</command-args>",
            ),
            ("", "<local-command-stdout>Done</local-command-stdout>"),
            ("", "<local-command-stderr>Failed</local-command-stderr>"),
            ("", "<task-notification>done</task-notification>"),
            ("", "[Request interrupted by user]"),
            ("isMeta", "Base directory for this skill: /skills/x"),
            (
                "isCompactSummary",
                "This session is being continued from a previous one.",
            ),
            ("", "<system-reminder>\nBe brief.\n</system-reminder>"),
        ];
        let prompt = "Summarise the repo state";
        for record in not_typed {
            assert_eq!(
                title(&[record, ("", prompt)]).as_deref(),
                Some(prompt),
                "after {record:?}"
            );
        }
        let reminded = format!("<system-reminder>\nBe brief.\n</system-reminder>\n{prompt}");
        assert_eq!(title(&[("", &reminded)]).as_deref(), Some(prompt));
        let pasted = format!(
            "\n\n<pasted_content id=\"1f\">\n{prompt}\nand more\n</pasted_content id=\"1f\">\n"
        );
        assert_eq!(title(&[("", &pasted)]).as_deref(), Some(prompt));

        // Without a prompt, the first command as Claude Code shows it.
        assert_eq!(title(&not_typed).as_deref(), Some("! git status"));
        assert_eq!(title(&not_typed[4..5]).as_deref(), Some("/clear"));
        assert_eq!(
            title(&not_typed[5..6]).as_deref(),
            Some("/review the parser")
        );
        // And nothing if there is none. An unclosed tag holds no command.
        assert_eq!(title(&not_typed[6..]), None);
        assert_eq!(title(&[("", "<bash-input>git status")]), None);
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s10","message":{"role":"user","content":"Fix the authentication bug in login.rs"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s10","message":{"role":"assistant","content":"Done"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Fix the authentication bug in login.rs")
        );
    }

    #[test]
    fn reader_timestamp_tracking() {
        let session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"s11","message":{"role":"user","content":"Start"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"s11","message":{"role":"assistant","content":"Middle"},"uuid":"u2","timestamp":"2026-01-01T00:05:00Z"}
{"type":"user","sessionId":"s11","message":{"role":"user","content":"End"},"uuid":"u3","timestamp":"2026-01-01T00:10:00Z"}
{"type":"assistant","sessionId":"s11","message":{"role":"assistant","content":"Done"},"uuid":"u4","timestamp":"2026-01-01T00:15:00Z"}"#,
        );
        assert!(session.started_at.is_some());
        assert!(session.ended_at.is_some());
        assert!(session.started_at.unwrap() < session.ended_at.unwrap());
    }

    #[test]
    fn reader_empty_file_returns_empty_session() {
        let session = read_cc_jsonl("");
        assert_eq!(session.messages.len(), 0);
    }

    // -----------------------------------------------------------------------
    // Rewound and forked branches
    // -----------------------------------------------------------------------

    fn tree_entry(
        kind: &str,
        uuid: &str,
        parent: Option<&str>,
        content: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": kind,
            "sessionId": "tree",
            "uuid": uuid,
            "parentUuid": parent,
            "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": kind, "content": content},
        })
    }

    fn tree_user(uuid: &str, parent: Option<&str>, text: &str) -> serde_json::Value {
        tree_entry("user", uuid, parent, serde_json::json!(text))
    }

    fn tree_assistant(uuid: &str, parent: Option<&str>, text: &str) -> serde_json::Value {
        tree_entry(
            "assistant",
            uuid,
            parent,
            serde_json::json!([{"type": "text", "text": text}]),
        )
    }

    fn tree_system(uuid: &str, parent: Option<&str>, subtype: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "system",
            "subtype": subtype,
            "uuid": uuid,
            "parentUuid": parent,
            "content": "",
            "timestamp": "2026-01-01T00:00:00Z",
        })
    }

    fn with_flag(mut entry: serde_json::Value, key: &str) -> serde_json::Value {
        entry[key] = serde_json::Value::Bool(true);
        entry
    }

    fn read_tree(entries: &[serde_json::Value]) -> Vec<String> {
        let jsonl: Vec<String> = entries.iter().map(ToString::to_string).collect();
        read_cc_jsonl(&jsonl.join("\n"))
            .messages
            .into_iter()
            .map(|m| m.content)
            .collect()
    }

    #[test]
    fn branches_a_rewind_leaves_out_the_abandoned_branch() {
        let contents = read_tree(&[
            // A forked file can start below a parent it did not copy.
            tree_user("u1", Some("not-in-this-file"), "First question"),
            tree_assistant("a1", Some("u1"), "First answer"),
            tree_system("s1", Some("a1"), "turn_duration"),
            tree_user("u2", Some("s1"), "Same question"),
            tree_assistant("a2", Some("u2"), "Old answer"),
            tree_user("u3", Some("s1"), "Same question"),
            tree_assistant("a3", Some("u3"), "New answer"),
        ]);
        assert_eq!(
            contents,
            [
                "First question",
                "First answer",
                "Same question",
                "New answer"
            ]
        );
    }

    #[test]
    fn branches_from_parallel_tool_calls_are_kept() {
        let tool_use = |id: &str| serde_json::json!([{"type": "tool_use", "id": id, "name": "Read", "input": {}}]);
        let tool_result = |id: &str| serde_json::json!([{"type": "tool_result", "tool_use_id": id, "content": "ok"}]);
        let jsonl: Vec<String> = [
            tree_user("u1", None, "Read both files"),
            tree_entry("assistant", "a1", Some("u1"), tool_use("t1")),
            tree_entry("assistant", "a2", Some("a1"), tool_use("t2")),
            tree_entry("user", "r1", Some("a1"), tool_result("t1")),
            tree_entry("user", "r2", Some("a2"), tool_result("t2")),
            tree_assistant("a3", Some("r2"), "Both read"),
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let session = read_cc_jsonl(&jsonl.join("\n"));
        assert_eq!(session.messages.len(), 6);
        let result_ids: Vec<&str> = session
            .messages
            .iter()
            .flat_map(|m| &m.tool_results)
            .map(|r| r.call_id.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(result_ids, ["t1", "t2"]);
    }

    #[test]
    fn branches_a_dead_end_shell_command_is_kept() {
        let contents = read_tree(&[
            tree_user("u1", None, "Question"),
            tree_assistant("a1", Some("u1"), "Answer"),
            tree_user("b1", Some("a1"), "<bash-input>pwd</bash-input>"),
            tree_user(
                "b2",
                Some("b1"),
                "<bash-stdout>/tmp</bash-stdout><bash-stderr></bash-stderr>",
            ),
            tree_user("b3", Some("b2"), "[Request interrupted by user]"),
            with_flag(
                tree_user(
                    "c1",
                    Some("a1"),
                    "<local-command-caveat>Caveat</local-command-caveat>",
                ),
                "isMeta",
            ),
            tree_user("u2", Some("c1"), "Next question"),
            tree_assistant("a2", Some("u2"), "Next answer"),
        ]);
        assert_eq!(contents.len(), 8);
        assert!(contents.contains(&"<bash-input>pwd</bash-input>".to_string()));
    }

    #[test]
    fn branches_a_compaction_keeps_the_exchange_after_its_preserved_messages() {
        let mut boundary = tree_system("cb", None, "compact_boundary");
        boundary["logicalParentUuid"] = serde_json::json!("a1");
        let contents = read_tree(&[
            tree_user("u1", None, "Question"),
            tree_assistant("a1", Some("u1"), "Answer"),
            tree_user("u2", Some("a1"), "Side question"),
            tree_assistant("a2", Some("u2"), "Side answer"),
            boundary,
            with_flag(
                tree_user("cs", Some("cb"), "This session is being continued"),
                "isCompactSummary",
            ),
            tree_user("u3", Some("cs"), "Carry on"),
            tree_assistant("a3", Some("u3"), "Carrying on"),
        ]);
        assert!(contents.contains(&"Side question".to_string()));
        assert!(contents.contains(&"Side answer".to_string()));
        assert_eq!(contents.len(), 7);
    }

    #[test]
    fn branches_an_away_summary_follows_the_entry_written_before_it() {
        let contents = read_tree(&[
            tree_user("u1", None, "Question"),
            tree_assistant("a1", Some("u1"), "Answer"),
            tree_system("s1", Some("a1"), "turn_duration"),
            // Sent, pulled back before any reply, then sent again.
            tree_user("u2", Some("s1"), "Pick a name"),
            tree_user("u3", Some("s1"), "Pick a name"),
            tree_assistant("a3", Some("u3"), "Open questions: name, path"),
            // Names the turn before the exchange it summarizes.
            tree_system("aw", Some("s1"), "away_summary"),
            tree_user("u4", Some("aw"), "Name X, path Y"),
            tree_assistant("a4", Some("u4"), "Thanks"),
        ]);
        assert_eq!(
            contents,
            [
                "Question",
                "Answer",
                "Pick a name",
                "Open questions: name, path",
                "Name X, path Y",
                "Thanks"
            ]
        );
    }

    #[test]
    fn branches_subagent_entries_do_not_end_the_live_branch() {
        let contents = read_tree(&[
            tree_user("u1", None, "Question"),
            tree_assistant("a1", Some("u1"), "Answer"),
            tree_user("u2", Some("a1"), "Again"),
            tree_assistant("a2", Some("u2"), "Old"),
            tree_user("u3", Some("a1"), "Again"),
            tree_assistant("a3", Some("u3"), "New"),
            with_flag(tree_user("sc1", None, "Subagent task"), "isSidechain"),
            with_flag(
                tree_assistant("sc2", Some("sc1"), "Subagent result"),
                "isSidechain",
            ),
        ]);
        assert_eq!(
            contents,
            [
                "Question",
                "Answer",
                "Again",
                "New",
                "Subagent task",
                "Subagent result"
            ]
        );
    }

    // -----------------------------------------------------------------------
    // Writer helper unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn writer_user_content_serializes_as_plain_string() {
        let msg = sample_message(MessageRole::User, "Just text");
        let content = build_message_content(&msg);
        assert!(
            content.is_string(),
            "CC user content should serialize as plain string"
        );
        assert_eq!(content.as_str().unwrap(), "Just text");
    }

    #[test]
    fn writer_assistant_empty_content_only_tool_calls() {
        let mut msg = sample_message(MessageRole::Assistant, "");
        msg.tool_calls.push(ToolCall {
            id: Some("t1".to_string()),
            name: "Bash".to_string(),
            arguments: serde_json::json!({"command": "ls"}),
        });
        let content = build_message_content(&msg);
        let blocks = content
            .as_array()
            .expect("assistant content should be array");
        // No text block since content is empty, only tool_use.
        assert_eq!(blocks.len(), 1, "should have only tool_use block");
        assert_eq!(blocks[0]["type"], "tool_use");
        assert_eq!(blocks[0]["name"], "Bash");
    }

    #[test]
    fn writer_multiple_tool_calls_all_serialized() {
        let mut msg = sample_message(MessageRole::Assistant, "Running two tools.");
        msg.tool_calls.push(ToolCall {
            id: Some("t1".to_string()),
            name: "Read".to_string(),
            arguments: serde_json::json!({"file_path": "a.rs"}),
        });
        msg.tool_calls.push(ToolCall {
            id: Some("t2".to_string()),
            name: "Write".to_string(),
            arguments: serde_json::json!({"file_path": "b.rs"}),
        });
        let content = build_message_content(&msg);
        let blocks = content.as_array().unwrap();
        assert_eq!(blocks.len(), 3, "text + 2 tool_use blocks");
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["name"], "Read");
        assert_eq!(blocks[2]["type"], "tool_use");
        assert_eq!(blocks[2]["name"], "Write");
    }

    #[test]
    fn writer_tool_result_error_flag_preserved() {
        let mut msg = sample_message(MessageRole::Tool, "");
        msg.tool_results.push(ToolResult {
            call_id: Some("call-err".to_string()),
            content: "permission denied".to_string(),
            is_error: true,
        });
        let content = build_message_content(&msg);
        let blocks = content.as_array().unwrap();
        assert_eq!(blocks[0]["is_error"], true);
        assert_eq!(blocks[0]["content"], "permission denied");
    }

    #[test]
    fn writer_inner_message_user_no_model_field() {
        let msg = sample_message(MessageRole::User, "question");
        let inner = build_inner_message(&msg, Some("claude-3-opus"), "user");
        assert_eq!(inner["role"], "user");
        // User messages should not have model field.
        assert!(inner.get("model").is_none());
    }

    #[test]
    fn writer_inner_message_assistant_explicit_author_overrides_session() {
        let mut msg = sample_message(MessageRole::Assistant, "answer");
        msg.author = Some("claude-4-opus".to_string());
        let inner = build_inner_message(&msg, Some("claude-3-opus"), "assistant");
        // Explicit author on message should override session model name.
        assert_eq!(inner["model"], "claude-4-opus");
    }

    // -----------------------------------------------------------------------
    // Harness record translation
    // -----------------------------------------------------------------------

    use crate::providers::codex::Codex;
    use crate::providers::gemini::Gemini;

    fn translated_fixture(target: &dyn Provider) -> crate::model::CanonicalSession {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude_code/cc_harness_records.jsonl");
        let mut session = ClaudeCode.read_session(&path).unwrap();
        ClaudeCode.translate_harness_records(&mut session, target);
        session
    }

    fn contents(session: &crate::model::CanonicalSession) -> Vec<&str> {
        session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect()
    }

    #[test]
    fn translation_for_codex_uses_codex_context_records() {
        let session = translated_fixture(&Codex);
        assert_eq!(
            contents(&session),
            [
                "<environment_context>\n  <cwd>/data/projects/start</cwd>\n</environment_context>",
                "Why did the hook block that command?",
                "It matched a destructive-command pattern.",
                "<user_shell_command>\n<command>\ngit clone https://example.com/tool.git\n</command>\n<result>\nOutput:\nCloning into 'tool'...\nwarning: redirecting to https://example.com/tool.git/\n</result>\n</user_shell_command>",
                "<environment_context>\n  <cwd>/data/projects/start/tool</cwd>\n</environment_context>",
                "/review the parser changes",
                "Reviewing the parser changes now.",
                "<codex_internal_context source=\"external_agent\">\n<task-notification>\n<task-id>bg-1</task-id>\n<status>completed</status>\n<summary>Background command \"cargo test\" completed (exit code 0)</summary>\n</task-notification>\n</codex_internal_context>",
                "Looks good. What should we rename?",
                "Rename the tokenizer module.",
            ]
        );
        let indices: Vec<usize> = session.messages.iter().map(|m| m.idx).collect();
        assert_eq!(indices, (0..10).collect::<Vec<_>>());
        // Rewritten records drop the raw text they no longer match; kept ones
        // keep it.
        assert!(session.messages[3].extra.get("message").is_none());
        assert!(session.messages[1].extra.get("message").is_some());
        assert_eq!(
            session.workspace.as_deref(),
            Some(Path::new("/data/projects/start/tool"))
        );
    }

    #[test]
    fn translation_for_other_targets_is_plain_text() {
        let session = translated_fixture(&Gemini);
        let got = contents(&session);
        assert_eq!(got.len(), 10);
        assert_eq!(got[0], "Working directory: /data/projects/start");
        assert_eq!(
            got[3],
            "The user ran a shell command themselves (not a request):\n$ git clone https://example.com/tool.git\nCloning into 'tool'...\nwarning: redirecting to https://example.com/tool.git/"
        );
        assert_eq!(got[4], "Working directory: /data/projects/start/tool");
        assert!(got[7].starts_with("<task-notification>"));
    }

    #[test]
    fn translation_folder_records_carry_the_next_message_timestamp() {
        let session = translated_fixture(&Codex);
        for folder in [0, 4] {
            let record = &session.messages[folder];
            assert_eq!(record.role, MessageRole::User);
            assert_eq!(record.timestamp, session.messages[folder + 1].timestamp);
            assert_eq!(record.extra["synthetic"], true);
        }
    }

    #[test]
    fn translation_keeps_a_session_that_never_moved_unchanged() {
        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t1","cwd":"/p","message":{"role":"user","content":"Hi"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"assistant","sessionId":"t1","cwd":"/p","message":{"role":"assistant","content":[{"type":"text","text":"Hello"},{"type":"tool_use","id":"t-1","name":"Bash","input":{"command":"ls"}}]},"uuid":"a1","timestamp":"2026-01-01T00:00:01Z"}
{"type":"user","sessionId":"t1","cwd":"/p","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t-1","content":"<system-reminder>x</system-reminder>"}]},"uuid":"u2","timestamp":"2026-01-01T00:00:02Z"}"#,
        );
        let original = session.clone();
        ClaudeCode.translate_harness_records(&mut session, &Codex);
        assert_eq!(session, original);
    }

    #[test]
    fn translation_of_a_shell_command_without_output() {
        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t2","cwd":"/p","message":{"role":"user","content":"<bash-input>true</bash-input>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"t2","cwd":"/p","message":{"role":"user","content":"Next question"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        ClaudeCode.translate_harness_records(&mut session, &Gemini);
        assert_eq!(
            contents(&session),
            [
                "The user ran a shell command themselves (not a request):\n$ true",
                "Next question",
            ]
        );
    }

    #[test]
    fn translation_joins_a_command_that_only_wrote_to_stderr() {
        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t4","message":{"role":"user","content":"<bash-input>ls x</bash-input>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"t4","message":{"role":"user","content":"<bash-stderr>No such file</bash-stderr>"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        ClaudeCode.translate_harness_records(&mut session, &Gemini);
        assert_eq!(
            contents(&session),
            ["The user ran a shell command themselves (not a request):\n$ ls x\nNo such file"]
        );
    }

    #[test]
    fn translation_drops_reminder_only_and_unknown_meta_records() {
        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t3","cwd":"/p","message":{"role":"user","content":"<system-reminder>steer</system-reminder>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"t3","cwd":"/p","isMeta":true,"message":{"role":"user","content":"[Image: original 1280x4200, displayed at 785x2576.]"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}
{"type":"user","sessionId":"t3","cwd":"/p","isMeta":true,"message":{"role":"user","content":"[Image: source: /tmp/shot.png]"},"uuid":"u3","timestamp":"2026-01-01T00:00:02Z"}
{"type":"user","sessionId":"t3","cwd":"/p","message":{"role":"user","content":"Before <system-reminder>a</system-reminder>middle<system-reminder>b</system-reminder> after"},"uuid":"u4","timestamp":"2026-01-01T00:00:03Z"}"#,
        );
        ClaudeCode.translate_harness_records(&mut session, &Gemini);
        assert_eq!(
            contents(&session),
            ["[Image: source: /tmp/shot.png]", "Before middle after"]
        );
    }

    #[test]
    fn translation_keeps_a_slash_command_without_local_output() {
        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t4","cwd":"/p","message":{"role":"user","content":"<command-name>/reload-skills</command-name>\n<command-message>reload-skills</command-message>\n<command-args></command-args>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"t4","cwd":"/p","message":{"role":"user","content":"<local-command-stdout>orphan output</local-command-stdout>"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}
{"type":"user","sessionId":"t4","cwd":"/p","message":{"role":"user","content":"Does it pick up new skills?"},"uuid":"u3","timestamp":"2026-01-01T00:00:02Z"}"#,
        );
        ClaudeCode.translate_harness_records(&mut session, &Gemini);
        // The output belongs to the command, so both go.
        assert_eq!(contents(&session), ["Does it pick up new skills?"]);

        let mut session = read_cc_jsonl(
            r#"{"type":"user","sessionId":"t5","cwd":"/p","message":{"role":"user","content":"<command-name>/reload-skills</command-name>\n<command-args></command-args>"},"uuid":"u1","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","sessionId":"t5","cwd":"/p","message":{"role":"user","content":"Does it pick up new skills?"},"uuid":"u2","timestamp":"2026-01-01T00:00:01Z"}"#,
        );
        ClaudeCode.translate_harness_records(&mut session, &Gemini);
        assert_eq!(
            contents(&session),
            ["/reload-skills", "Does it pick up new skills?"]
        );
    }

    #[test]
    fn tag_body_and_reminder_stripping_handle_unclosed_tags() {
        assert_eq!(super::tag_body("<a>x</a>", "a"), Some("x"));
        assert_eq!(super::tag_body("<a>x", "a"), None);
        assert_eq!(super::tag_body("x</a>", "a"), None);
        assert_eq!(
            super::strip_system_reminders("keep <system-reminder>unclosed"),
            "keep <system-reminder>unclosed"
        );
    }
}
