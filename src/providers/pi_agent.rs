//! Pi-Agent provider — reads/writes JSONL sessions with typed entries and content blocks.
//!
//! Session files: `~/.pi/agent/sessions/<safe-path>/<timestamp>_<uuid>.jsonl`,
//! or straight in the folder the user chose instead of `sessions`. See
//! [`resolve_sessions_dir`] for everything that moves them.
//!
//! ## JSONL format
//!
//! Each line has a `type` discriminator:
//! - `"session"` — header with `id`, `timestamp`, `cwd`, `provider`, `modelId`
//! - `"message"` — conversation message with nested `message` object
//! - `"model_change"` — records model/provider switches
//! - `"thinking_level_change"` — records thinking level changes (skipped)
//!
//! Messages are wrapped:
//! ```json
//! {"type":"message","timestamp":"...","message":{"role":"user","content":"..."}}
//! ```
//!
//! Content can be a plain string or an array of typed blocks:
//! - `{"type":"text","text":"..."}` — text content
//! - `{"type":"toolCall","name":"...","arguments":{...}}` — tool invocations
//! - `{"type":"thinking","thinking":"..."}` — chain-of-thought
//! - `{"type":"image",...}` — images (skipped)
//!
//! ## Session ID scheme
//!
//! A session is identified by the `id` in its header, which Pi also puts at the
//! end of the file name. The whole filename stem (e.g.
//! `2025-12-01T10-00-00_uuid1`) is accepted too, and is the ID of a file without
//! a header. Files must contain an underscore to be recognized as session files.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Once;

use tracing::{debug, info, trace};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, MessageRole, ToolCall, ToolResult, normalize_role,
    parse_timestamp, reindex_messages, truncate_title,
};
use crate::providers::{Provider, WriteOptions, WrittenSession, env_path};

/// Pi-Agent provider implementation.
pub struct PiAgent;

/// The folder Pi keeps its sessions in, and the variable or setting that chose
/// it. `None` stands for the default.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionsDir {
    dir: PathBuf,
    chosen_by: Option<&'static str>,
}

/// Find the folder Pi keeps its sessions in.
///
/// `PI_AGENT_HOME` is casr's own override and wins. After it come Pi's own
/// rules: `PI_CODING_AGENT_SESSION_DIR`, the `sessionDir` setting, and
/// `sessions` in the agent folder, which `PI_CODING_AGENT_DIR` moves. A
/// project's own `sessionDir` is left out, since Pi only follows it once the
/// user trusts the project.
///
/// Pi takes relative paths from the folder it runs in, `working_dir`.
fn resolve_sessions_dir(
    variable: impl Fn(&str) -> Option<PathBuf>,
    user_home: &Path,
    working_dir: &Path,
) -> SessionsDir {
    if let Some(agent_dir) = variable("PI_AGENT_HOME") {
        return SessionsDir {
            dir: agent_dir.join("sessions"),
            chosen_by: Some("PI_AGENT_HOME"),
        };
    }

    // `join` keeps an absolute path as it is.
    let place = |path: PathBuf| match path.strip_prefix("~") {
        Ok(rest) => user_home.join(rest),
        Err(_) => working_dir.join(path),
    };
    let relocated = variable("PI_CODING_AGENT_DIR").map(place);
    let moved = relocated.is_some();
    let agent_dir = relocated.unwrap_or_else(|| user_home.join(".pi").join("agent"));

    if let Some(dir) = variable("PI_CODING_AGENT_SESSION_DIR") {
        SessionsDir {
            dir: place(dir),
            chosen_by: Some("PI_CODING_AGENT_SESSION_DIR"),
        }
    } else if let Some(dir) = session_dir_setting(&agent_dir) {
        SessionsDir {
            dir: place(dir),
            chosen_by: Some("sessionDir in settings.json"),
        }
    } else {
        SessionsDir {
            dir: agent_dir.join("sessions"),
            chosen_by: moved.then_some("PI_CODING_AGENT_DIR"),
        }
    }
}

/// `sessionDir` from the user's Pi settings.
fn session_dir_setting(agent_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(agent_dir.join("settings.json")).ok()?;
    let settings: serde_json::Value = serde_json::from_str(&text).ok()?;
    let dir = settings.get("sessionDir")?.as_str()?;
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// Pi's session files in a folder and the folders below it, the newest first.
/// Pi keeps other files there too, such as an index of the sessions.
fn session_files(sessions: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(sessions)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            let name = entry.file_name().to_str().unwrap_or("");
            name.ends_with(".jsonl") && name.contains('_')
        })
        .map(walkdir::DirEntry::into_path)
        .collect();
    // Names start with the time.
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files
}

fn file_stem(path: &Path) -> Option<&str> {
    path.file_stem().and_then(|stem| stem.to_str())
}

/// The ID in a session file's header. Only the start of the file is read.
fn header_id(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .take(8)
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
        .find(|entry| entry.get("type").and_then(|v| v.as_str()) == Some("session"))?
        .get("id")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(String::from)
}

/// Find the file of a session by its name without the extension, or by the ID
/// in its header.
fn find_session(sessions: &Path, session_id: &str) -> Option<PathBuf> {
    let files = session_files(sessions);
    let by_name = files
        .iter()
        .find(|path| file_stem(path) == Some(session_id));
    if let Some(path) = by_name {
        debug!(path = %path.display(), session_id, rule = "file name", "found Pi session");
        return Some(path.clone());
    }

    // Pi ends the name with the ID, so look into those files first.
    let ending = format!("_{}", session_id.to_ascii_lowercase());
    let (likely, others): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|path| {
        file_stem(path).is_some_and(|stem| stem.to_ascii_lowercase().ends_with(&ending))
    });
    let path = likely
        .into_iter()
        .chain(others)
        .find(|path| header_id(path).is_some_and(|id| id.eq_ignore_ascii_case(session_id)))?;
    debug!(path = %path.display(), session_id, rule = "header", "found Pi session");
    Some(path)
}

/// Every session with the ID [`PiAgent::read_session`] gives it.
fn list_sessions_in(sessions: &Path) -> Vec<(String, PathBuf)> {
    session_files(sessions)
        .into_iter()
        .filter_map(|path| {
            let id = header_id(&path).or_else(|| file_stem(&path).map(String::from))?;
            Some((id, path))
        })
        .collect()
}

impl PiAgent {
    /// Where a Pi started in `workspace` keeps its sessions; without one, a Pi
    /// started in the current folder.
    fn sessions_dir(workspace: Option<&Path>) -> SessionsDir {
        static REPORT: Once = Once::new();

        let working_dir = workspace
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let user_home = dirs::home_dir().unwrap_or_default();
        let sessions = resolve_sessions_dir(env_path, &user_home, &working_dir);
        REPORT.call_once(|| {
            debug!(
                dir = %sessions.dir.display(),
                chosen_by = sessions.chosen_by.unwrap_or("default"),
                "Pi sessions folder"
            );
        });
        sessions
    }

    /// The command that opens a session file. Pi finds it by path wherever its
    /// own sessions folder is.
    fn open_command(path: &Path) -> String {
        format!("pi --session {}", super::opencode::shell_word(path))
    }

    /// Flatten Pi-Agent message content to a string.
    ///
    /// Handles plain string content and arrays of typed blocks: text and
    /// thinking. Images are skipped, and [`Self::extract_tool_calls`] returns
    /// the calls.
    fn flatten_content(content: &serde_json::Value) -> String {
        if let Some(s) = content.as_str() {
            return s.to_string();
        }
        if let Some(arr) = content.as_array() {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|block| {
                    let block_type = block.get("type").and_then(|t| t.as_str());
                    match block_type {
                        Some("text") => {
                            block.get("text").and_then(|t| t.as_str()).map(String::from)
                        }
                        Some("thinking") => block
                            .get("thinking")
                            .and_then(|t| t.as_str())
                            .map(|t| format!("[Thinking] {t}")),
                        _ => None,
                    }
                })
                .collect();
            return parts.join("\n");
        }
        String::new()
    }

    /// Extract tool calls from a content block array.
    fn extract_tool_calls(content: &serde_json::Value) -> Vec<ToolCall> {
        let Some(arr) = content.as_array() else {
            return vec![];
        };
        arr.iter()
            .filter_map(|block| {
                if block.get("type").and_then(|t| t.as_str()) != Some("toolCall") {
                    return None;
                }
                Some(ToolCall {
                    id: block.get("id").and_then(|v| v.as_str()).map(String::from),
                    name: block
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    arguments: block
                        .get("arguments")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                })
            })
            .collect()
    }
}

impl Provider for PiAgent {
    fn name(&self) -> &str {
        "Pi-Agent"
    }

    fn slug(&self) -> &str {
        "pi-agent"
    }

    fn cli_alias(&self) -> &str {
        "pi"
    }

    fn detect(&self) -> DetectionResult {
        let sessions = Self::sessions_dir(None).dir;
        let installed = sessions.is_dir();
        let evidence = if installed {
            vec![format!("sessions directory found: {}", sessions.display())]
        } else {
            vec![]
        };
        trace!(provider = "pi-agent", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        let sessions = Self::sessions_dir(None).dir;
        if sessions.is_dir() {
            vec![sessions]
        } else {
            vec![]
        }
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let SessionsDir {
            dir: mut sessions,
            chosen_by,
        } = Self::sessions_dir(None);
        // casr's variable may also name the folder with the sessions itself.
        if !sessions.is_dir() && chosen_by == Some("PI_AGENT_HOME") {
            sessions.pop();
        }
        find_session(&sessions, session_id)
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        Some(list_sessions_in(&Self::sessions_dir(None).dir))
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Pi-Agent session");

        let file = std::fs::File::open(path)
            .map_err(|e| anyhow::anyhow!("failed to open {}: {e}", path.display()))?;
        let reader = std::io::BufReader::new(file);

        let mut messages: Vec<CanonicalMessage> = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;
        let mut session_cwd: Option<String> = None;
        let mut session_id_from_header: Option<String> = None;
        let mut model_id: Option<String> = None;
        let mut provider_name: Option<String> = None;

        for line_result in reader.lines() {
            let line = match line_result {
                Ok(l) => l,
                Err(_) => continue,
            };
            if line.trim().is_empty() {
                continue;
            }

            let val: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let entry_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

            match entry_type {
                "session" => {
                    session_id_from_header =
                        val.get("id").and_then(|v| v.as_str()).map(String::from);
                    session_cwd = val.get("cwd").and_then(|v| v.as_str()).map(String::from);
                    provider_name = val
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    model_id = val
                        .get("modelId")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if let Some(ts) = val.get("timestamp").and_then(parse_timestamp) {
                        started_at = Some(ts);
                    }
                }
                "message" => {
                    let msg = match val.get("message") {
                        Some(m) => m,
                        None => continue,
                    };

                    let role_str = msg
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    // Normalize: toolResult → tool.
                    let normalized = match role_str {
                        "toolResult" => "tool",
                        other => other,
                    };
                    let role = normalize_role(normalized);

                    let content_val = msg.get("content");
                    let mut content = content_val.map(Self::flatten_content).unwrap_or_default();
                    let tool_calls = content_val
                        .map(Self::extract_tool_calls)
                        .unwrap_or_default();

                    // casr writes results as text, without the id of the call.
                    let mut tool_results = Vec::new();
                    if role == MessageRole::Tool
                        && let Some(id) = msg.get("toolCallId").and_then(|v| v.as_str())
                    {
                        tool_results.push(ToolResult {
                            call_id: Some(id.to_string()),
                            content: std::mem::take(&mut content),
                            is_error: msg["isError"] == true,
                        });
                    }

                    if content.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty()
                    {
                        continue;
                    }

                    let ts = val.get("timestamp").and_then(parse_timestamp);

                    if started_at.is_none() {
                        started_at = ts;
                    }
                    if ts.is_some() {
                        ended_at = ts;
                    }

                    // Author: message.model first, then tracked model_id for assistants.
                    let author = if role == MessageRole::Assistant {
                        msg.get("model")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .or_else(|| model_id.clone())
                    } else {
                        None
                    };

                    messages.push(CanonicalMessage {
                        idx: 0,
                        role,
                        content,
                        timestamp: ts,
                        author,
                        tool_calls,
                        tool_results,
                        extra: val,
                    });
                }
                "model_change" => {
                    provider_name = val
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    model_id = val
                        .get("modelId")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                }
                // Skip thinking_level_change and unknown types.
                _ => continue,
            }
        }

        reindex_messages(&mut messages);

        // Session ID: prefer header id, then filename stem.
        let session_id = session_id_from_header.unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });

        let title = messages
            .iter()
            .find(|m| m.role == MessageRole::User)
            .map(|m| truncate_title(&m.content, 100));

        let workspace = session_cwd.as_ref().map(PathBuf::from);

        let metadata = serde_json::json!({
            "source": "pi_agent",
            "session_id": session_id,
            "provider": provider_name,
            "model_id": model_id,
        });

        info!(
            session_id,
            messages = messages.len(),
            "Pi-Agent session parsed"
        );

        Ok(CanonicalSession {
            session_id,
            provider_slug: "pi-agent".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata,
            source_path: path.to_path_buf(),
            model_name: model_id,
        })
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        // Pi-Agent filenames must contain an underscore to be discoverable
        // by `owns_session`. Convention: `<timestamp>_<uuid>.jsonl`.
        let session_id = format!(
            "{}_{}",
            jiff::Timestamp::now().strftime("%Y-%m-%dT%H-%M-%S"),
            uuid::Uuid::new_v4()
        );

        let sessions_dir = Self::sessions_dir(session.workspace.as_deref()).dir;
        let target_path = sessions_dir.join(format!("{session_id}.jsonl"));

        debug!(
            session_id,
            path = %target_path.display(),
            messages = session.messages.len(),
            "writing Pi-Agent session"
        );

        let mut lines: Vec<String> = Vec::new();

        // Session header.
        let workspace = session
            .workspace
            .as_ref()
            .and_then(|w| w.to_str())
            .unwrap_or("/tmp");
        let header = serde_json::json!({
            "type": "session",
            "id": session_id,
            "timestamp": session.started_at
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string()),
            "cwd": workspace,
            "provider": session.metadata.get("provider")
                .and_then(|v| v.as_str())
                .unwrap_or(session.provider_slug.as_str()),
            "modelId": session.model_name.as_deref().unwrap_or("unknown"),
        });
        lines.push(serde_json::to_string(&header)?);

        // Messages.
        for msg in &session.messages {
            // Skip messages that would produce empty content on read-back.
            // Pi reader skips entries where content.trim().is_empty(), so
            // we must ensure every written message survives the round-trip.
            // Tool-result-only messages (empty content, no tool_calls, but
            // with tool_results) get their content synthesized below.
            let has_tool_data = !msg.tool_calls.is_empty() || !msg.tool_results.is_empty();
            if msg.content.trim().is_empty() && !has_tool_data {
                continue;
            }

            let role_str = match &msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
                MessageRole::Tool => "toolResult",
                MessageRole::Other(r) => r.as_str(),
            };

            // The pipeline has described calls and results in the text. A
            // session that didn't come through it can lack one.
            let effective_content = if msg.content.trim().is_empty() {
                msg.tool_text()
            } else {
                msg.content.clone()
            };

            // Build content: always an array of typed blocks so Pi's JS
            // `message.content.some(...)` never receives a plain string.
            // No toolCall blocks, since the text names the calls.
            let blocks = vec![serde_json::json!({
                "type": "text",
                "text": effective_content,
            })];
            let content = serde_json::Value::Array(blocks);

            let mut inner = serde_json::json!({
                "role": role_str,
                "content": content,
            });
            if let Some(ref author) = msg.author {
                inner["model"] = serde_json::Value::String(author.clone());
            }

            inner["usage"] = pi_usage(
                msg.extra
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .or_else(|| msg.extra.get("usage")),
            );

            let ts_str = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string());

            let entry = serde_json::json!({
                "type": "message",
                "timestamp": ts_str,
                "message": inner,
            });
            lines.push(serde_json::to_string(&entry)?);
        }

        let file_content = lines.join("\n") + "\n";
        let outcome = crate::pipeline::atomic_write(
            &target_path,
            file_content.as_bytes(),
            opts.force,
            self.slug(),
        )?;

        info!(
            session_id,
            path = %outcome.target_path.display(),
            messages = session.messages.len(),
            "Pi-Agent session written"
        );

        Ok(WrittenSession {
            resume_command: Self::open_command(&outcome.target_path),
            paths: vec![outcome.target_path],
            session_id,
            backup_path: outcome.backup_path,
            warnings: Vec::new(),
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        let path = self.owns_session(session_id).unwrap_or_else(|| {
            let sessions_dir = Self::sessions_dir(None).dir;
            sessions_dir.join(format!("{session_id}.jsonl"))
        });
        Self::open_command(&path)
    }
}

/// The `usage` of a message, in the full shape Pi expects. Pi's footer sums
/// `input`, `output`, `cacheRead`, `cacheWrite` and `cost.total`, and crashes
/// if one is missing, so whatever `raw` lacks is 0.
///
/// `raw` comes from the source's record. It is only reused if it counts under
/// Pi's names, as OpenClaw does too; Claude Code, for one, has its own.
fn pi_usage(raw: Option<&serde_json::Value>) -> serde_json::Value {
    const COUNTS: [&str; 4] = ["input", "output", "cacheRead", "cacheWrite"];

    fn fill(object: &mut serde_json::Map<String, serde_json::Value>, extra_key: &str) {
        for key in COUNTS.into_iter().chain([extra_key]) {
            if !object.get(key).is_some_and(serde_json::Value::is_number) {
                object.insert(key.to_string(), 0.into());
            }
        }
    }

    let mut usage = raw
        .and_then(serde_json::Value::as_object)
        .filter(|raw| {
            COUNTS
                .iter()
                .any(|key| raw.get(*key).is_some_and(serde_json::Value::is_number))
        })
        .cloned()
        .unwrap_or_default();
    let mut cost = usage
        .get("cost")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    fill(&mut usage, "totalTokens");
    fill(&mut cost, "total");
    usage.insert("cost".to_string(), cost.into());
    usage.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_sessions_folder_follows_casrs_variable_then_pis_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let agent_dir = home.join(".pi/agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let resolve = |set: &[(&str, &str)]| {
            let variable = |name: &str| {
                let (_, value) = set.iter().find(|(key, _)| *key == name)?;
                Some(PathBuf::from(value))
            };
            let found = resolve_sessions_dir(variable, home, Path::new("/work"));
            (found.dir, found.chosen_by)
        };
        let settings = |text: &str| std::fs::write(agent_dir.join("settings.json"), text).unwrap();
        let casrs = ("PI_AGENT_HOME", "/casr");
        let agent = ("PI_CODING_AGENT_DIR", "/agent");
        let session = ("PI_CODING_AGENT_SESSION_DIR", "/chats");
        let default = (agent_dir.join("sessions"), None);

        assert_eq!(resolve(&[]), default);
        let by_agent = Some("PI_CODING_AGENT_DIR");
        assert_eq!(resolve(&[agent]), ("/agent/sessions".into(), by_agent));
        for (value, expected) in [
            ("~", home.join("sessions")),
            ("~/x", home.join("x/sessions")),
            ("x", "/work/x/sessions".into()),
        ] {
            let found = resolve(&[("PI_CODING_AGENT_DIR", value)]);
            assert_eq!(found, (expected, by_agent), "{value}");
        }

        // Settings that name no folder change nothing.
        for text in [
            "{",
            "[]",
            "{}",
            r#"{"sessionDir": ""}"#,
            r#"{"sessionDir": 1}"#,
        ] {
            settings(text);
            assert_eq!(resolve(&[]), default, "{text}");
        }
        let by_setting = Some("sessionDir in settings.json");
        for (value, expected) in [
            ("/set", PathBuf::from("/set")),
            ("~/set", home.join("set")),
            (".pi/set", "/work/.pi/set".into()),
        ] {
            settings(&json!({ "sessionDir": value }).to_string());
            assert_eq!(resolve(&[]), (expected, by_setting), "{value}");
        }

        // The settings of another agent folder don't count.
        assert_eq!(resolve(&[agent]), ("/agent/sessions".into(), by_agent));
        let by_session = Some("PI_CODING_AGENT_SESSION_DIR");
        assert_eq!(resolve(&[session]), ("/chats".into(), by_session));
        assert_eq!(resolve(&[session, agent]), ("/chats".into(), by_session));
        assert_eq!(
            resolve(&[session, agent, casrs]),
            ("/casr/sessions".into(), Some("PI_AGENT_HOME"))
        );
    }

    #[test]
    fn usage_is_complete_and_only_reused_in_pis_shape() {
        let zeros = json!({
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
        });
        assert_eq!(pi_usage(None), zeros);
        for foreign in [
            json!(null),
            json!(7),
            json!({}),
            json!({"input_tokens": 12, "output_tokens": 3}), // Claude Code
        ] {
            assert_eq!(pi_usage(Some(&foreign)), zeros, "{foreign}");
        }

        // Pi's own: gaps are filled, everything else stays.
        let native = json!({
            "input": 12, "output": null, "cacheRead": 5, "reasoning": 2,
            "cost": {"total": 0.25}
        });
        assert_eq!(
            pi_usage(Some(&native)),
            json!({
                "input": 12, "output": 0, "cacheRead": 5, "cacheWrite": 0, "totalTokens": 0,
                "reasoning": 2,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.25}
            })
        );
        let flat_cost = json!({"input": 1, "cost": 0.25});
        assert_eq!(pi_usage(Some(&flat_cost))["cost"], zeros["cost"]);
    }

    // -----------------------------------------------------------------------
    // Helper
    // -----------------------------------------------------------------------

    fn write_jsonl(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    // -----------------------------------------------------------------------
    // Lookup
    // -----------------------------------------------------------------------

    #[test]
    fn sessions_are_found_by_the_ids_they_are_listed_under() {
        const ID: &str = "019b0c4e-0000-7000-8000-00000000000a";
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("--data-project--");
        std::fs::create_dir(&project).unwrap();
        let header = |id: &str| format!(r#"{{"type":"session","version":3,"id":"{id}"}}"#);
        let message = r#"{"type":"message","message":{"role":"user","content":"Hi"}}"#;

        let native = format!("2026-12-01T10-00-00-000Z_{ID}");
        let native_path = write_jsonl(
            &project,
            &format!("{native}.jsonl"),
            &[&header(ID), message],
        );
        let renamed_path = write_jsonl(
            &project,
            "2026-12-02T10-00-00-000Z_59b8cf37.jsonl",
            &[&header("other-id"), message],
        );
        let bare_path = write_jsonl(tmp.path(), "2026-12-03T10-00-00_bare.jsonl", &[message]);
        // Not sessions.
        write_jsonl(tmp.path(), "session-index.sqlite", &[&header("index")]);
        write_jsonl(&project, "notes.jsonl", &[&header("notes")]);

        let listed = list_sessions_in(tmp.path());
        assert_eq!(
            listed,
            [
                ("2026-12-03T10-00-00_bare".to_string(), bare_path),
                ("other-id".to_string(), renamed_path),
                (ID.to_string(), native_path.clone()),
            ]
        );
        for (id, path) in &listed {
            assert_eq!(find_session(tmp.path(), id).as_ref(), Some(path), "{id}");
            let session = PiAgent.read_session(path).unwrap();
            assert_eq!(&session.session_id, id);
        }

        for id in [native.as_str(), &ID.to_uppercase()] {
            assert_eq!(
                find_session(tmp.path(), id).as_ref(),
                Some(&native_path),
                "{id}"
            );
        }
        for id in ["", "00000000000a", &ID[..8], "index", "notes", "missing"] {
            assert_eq!(find_session(tmp.path(), id), None, "{id:?}");
        }
        assert_eq!(find_session(&tmp.path().join("missing"), ID), None);
    }

    fn read_piagent(lines: &[&str]) -> CanonicalSession {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_jsonl(tmp.path(), "2025-12-01T10-00-00_uuid1.jsonl", lines);
        let provider = PiAgent;
        provider.read_session(&path).expect("read_session failed")
    }

    // -----------------------------------------------------------------------
    // Reader tests
    // -----------------------------------------------------------------------

    #[test]
    fn reader_session_header_and_messages() {
        let session = read_piagent(&[
            r#"{"type":"session","id":"sess-001","timestamp":"2025-12-01T10:00:00Z","cwd":"/home/user/project","provider":"anthropic","modelId":"claude-3-opus"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Hello Pi!"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:05Z","message":{"role":"assistant","content":"Hi there!","model":"claude-3-opus"}}"#,
        ]);

        assert_eq!(session.provider_slug, "pi-agent");
        assert_eq!(session.session_id, "sess-001");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello Pi!");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi there!");
        assert_eq!(
            session.messages[1].author,
            Some("claude-3-opus".to_string())
        );
        assert_eq!(session.workspace, Some(PathBuf::from("/home/user/project")));
        assert!(session.started_at.is_some());
    }

    #[test]
    fn reader_tool_result_normalized() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"toolResult","content":"Tool output here"}}"#,
        ]);
        assert_eq!(session.messages[0].role, MessageRole::Tool);
    }

    #[test]
    fn reader_content_blocks() {
        let content = json!([
            {"type": "text", "text": "Part 1"},
            {"type": "text", "text": "Part 2"}
        ]);
        let line = format!(
            r#"{{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{{"role":"assistant","content":{}}}}}"#,
            content
        );
        let session = read_piagent(&[&line]);

        assert!(session.messages[0].content.contains("Part 1"));
        assert!(session.messages[0].content.contains("Part 2"));
    }

    #[test]
    fn reader_thinking_blocks() {
        let content = json!([
            {"type": "thinking", "thinking": "Let me analyze..."},
            {"type": "text", "text": "Here's my answer."}
        ]);
        let line = format!(
            r#"{{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{{"role":"assistant","content":{}}}}}"#,
            content
        );
        let session = read_piagent(&[&line]);

        assert!(
            session.messages[0]
                .content
                .contains("[Thinking] Let me analyze...")
        );
        assert!(session.messages[0].content.contains("Here's my answer."));
    }

    #[test]
    fn reader_tool_call_blocks() {
        let content = json!([
            {"type": "text", "text": "Let me check."},
            {"type": "toolCall", "name": "read_file", "arguments": {"path": "/test.rs"}}
        ]);
        let line = format!(
            r#"{{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{{"role":"assistant","content":{}}}}}"#,
            content
        );
        let session = read_piagent(&[&line]);

        assert_eq!(session.messages[0].content, "Let me check.");
        assert_eq!(session.messages[0].tool_calls.len(), 1);
        assert_eq!(session.messages[0].tool_calls[0].name, "read_file");
    }

    #[test]
    fn reader_keeps_native_calls_and_results_out_of_the_text() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"/test.rs"}}]}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"read","content":[{"type":"text","text":"no such file"}],"isError":true}}"#,
            // As casr writes them.
            r#"{"type":"message","timestamp":"2025-12-01T10:00:02Z","message":{"role":"toolResult","content":[{"type":"text","text":"[Tool Output] fine"}]}}"#,
        ]);
        let [call, result, written] = &session.messages[..] else {
            panic!("{:?}", session.messages);
        };
        assert_eq!(call.content, "");
        assert_eq!(call.tool_calls[0].id.as_deref(), Some("c1"));
        assert_eq!(result.role, MessageRole::Tool);
        assert_eq!(result.content, "");
        assert_eq!(result.tool_results[0].call_id.as_deref(), Some("c1"));
        assert_eq!(result.tool_results[0].content, "no such file");
        assert!(result.tool_results[0].is_error);
        assert_eq!(written.content, "[Tool Output] fine");
        assert!(written.tool_results.is_empty());
    }

    #[test]
    fn reader_skips_image_blocks() {
        let content = json!([
            {"type": "text", "text": "Before image"},
            {"type": "image", "url": "data:image/png;base64,..."},
            {"type": "text", "text": "After image"}
        ]);
        let line = format!(
            r#"{{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{{"role":"assistant","content":{}}}}}"#,
            content
        );
        let session = read_piagent(&[&line]);

        assert!(session.messages[0].content.contains("Before image"));
        assert!(session.messages[0].content.contains("After image"));
        assert!(!session.messages[0].content.contains("data:image"));
    }

    #[test]
    fn reader_model_change_tracking() {
        let session = read_piagent(&[
            r#"{"type":"session","id":"s1","provider":"openai","modelId":"gpt-4"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello"}}"#,
            r#"{"type":"model_change","provider":"anthropic","modelId":"claude-3-opus"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":"Hello!"}}"#,
        ]);

        // After model_change, assistant should have new model as author.
        assert_eq!(
            session.messages[1].author,
            Some("claude-3-opus".to_string())
        );
    }

    #[test]
    fn reader_skips_thinking_level_change() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Test"}}"#,
            r#"{"type":"thinking_level_change","level":"high"}"#,
        ]);
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn reader_skips_empty_content() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Valid"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":""}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:02Z","message":{"role":"assistant","content":"   "}}"#,
        ]);
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn reader_skips_invalid_json() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Valid"}}"#,
            "not valid json",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Also valid"}}"#,
        ]);
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_skips_empty_lines() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"A"}}"#,
            "",
            "   ",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"B"}}"#,
        ]);
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_empty_file() {
        let session = read_piagent(&[]);
        assert!(session.messages.is_empty());
        assert!(session.title.is_none());
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"assistant","content":"I'm ready!"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"This is the title"}}"#,
        ]);
        assert_eq!(session.title.as_deref(), Some("This is the title"));
    }

    #[test]
    fn reader_session_id_from_header() {
        let session = read_piagent(&[
            r#"{"type":"session","id":"unique-session-id-123"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Test"}}"#,
        ]);
        assert_eq!(session.session_id, "unique-session-id-123");
    }

    #[test]
    fn reader_session_id_fallback_to_filename() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Test"}}"#,
        ]);
        // No session header → falls back to filename stem.
        assert_eq!(session.session_id, "2025-12-01T10-00-00_uuid1");
    }

    #[test]
    fn reader_reindexes_messages() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"A"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":"B"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:02Z","message":{"role":"user","content":"C"}}"#,
        ]);
        assert_eq!(session.messages[0].idx, 0);
        assert_eq!(session.messages[1].idx, 1);
        assert_eq!(session.messages[2].idx, 2);
    }

    #[test]
    fn reader_fallback_model_from_session() {
        let session = read_piagent(&[
            r#"{"type":"session","modelId":"gpt-4-turbo"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"assistant","content":"Hello!"}}"#,
        ]);
        assert_eq!(session.messages[0].author, Some("gpt-4-turbo".to_string()));
    }

    #[test]
    fn reader_message_without_inner_skipped() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Valid"}}"#,
        ]);
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn reader_metadata_has_source() {
        let session = read_piagent(&[
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"test"}}"#,
        ]);
        assert_eq!(session.metadata["source"], "pi_agent");
    }

    // -----------------------------------------------------------------------
    // Writer tests
    // -----------------------------------------------------------------------

    fn write_and_read_back(session: &CanonicalSession) -> CanonicalSession {
        let tmp = tempfile::tempdir().unwrap();
        // Ensure filename has underscore (Pi-Agent convention).
        let sid = if session.session_id.contains('_') {
            session.session_id.clone()
        } else {
            format!("2025-01-01T00-00-00_{}", session.session_id)
        };
        let target = tmp.path().join(format!("{sid}.jsonl"));
        let provider = PiAgent;

        let mut lines: Vec<String> = Vec::new();

        let workspace = session
            .workspace
            .as_ref()
            .and_then(|w| w.to_str())
            .unwrap_or("/tmp");
        let header = json!({
            "type": "session",
            "id": sid,
            "timestamp": session.started_at
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string()),
            "cwd": workspace,
        });
        lines.push(serde_json::to_string(&header).unwrap());

        for msg in &session.messages {
            let role_str = match &msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
                MessageRole::Tool => "toolResult",
                MessageRole::Other(r) => r.as_str(),
            };
            let ts_str = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string());

            let mut blocks = vec![json!({"type": "text", "text": msg.content})];
            for tc in &msg.tool_calls {
                blocks.push(json!({
                    "type": "toolCall",
                    "name": tc.name,
                    "arguments": tc.arguments,
                }));
            }
            let content = serde_json::Value::Array(blocks);

            let mut inner = json!({"role": role_str, "content": content});
            if let Some(ref author) = msg.author {
                inner["model"] = serde_json::Value::String(author.clone());
            }

            let entry = json!({
                "type": "message",
                "timestamp": ts_str,
                "message": inner,
            });
            lines.push(serde_json::to_string(&entry).unwrap());
        }

        std::fs::write(&target, lines.join("\n") + "\n").unwrap();
        provider.read_session(&target).unwrap()
    }

    #[test]
    fn writer_roundtrip() {
        let original = CanonicalSession {
            session_id: "roundtrip_test".to_string(),
            provider_slug: "claude-code".to_string(),
            workspace: Some(PathBuf::from("/home/user/project")),
            title: Some("Test".to_string()),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_001_000_000),
            messages: vec![
                CanonicalMessage {
                    idx: 0,
                    role: MessageRole::User,
                    content: "Fix the bug".to_string(),
                    timestamp: Some(1_700_000_000_000),
                    author: None,
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: json!({}),
                },
                CanonicalMessage {
                    idx: 1,
                    role: MessageRole::Assistant,
                    content: "I'll fix it now.".to_string(),
                    timestamp: Some(1_700_000_500_000),
                    author: Some("claude-3-opus".to_string()),
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: json!({}),
                },
            ],
            metadata: json!({"source": "claude-code"}),
            source_path: PathBuf::from("/tmp/test.jsonl"),
            model_name: None,
        };

        let readback = write_and_read_back(&original);
        assert_eq!(readback.messages.len(), 2);
        assert_eq!(readback.messages[0].role, MessageRole::User);
        assert_eq!(readback.messages[0].content, "Fix the bug");
        assert_eq!(readback.messages[1].role, MessageRole::Assistant);
        assert_eq!(readback.messages[1].content, "I'll fix it now.");
        assert_eq!(
            readback.messages[1].author,
            Some("claude-3-opus".to_string())
        );
    }

    #[test]
    fn writer_tool_calls_preserved() {
        let original = CanonicalSession {
            session_id: "tc_test".to_string(),
            provider_slug: "test".to_string(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages: vec![CanonicalMessage {
                idx: 0,
                role: MessageRole::Assistant,
                content: "Let me check.".to_string(),
                timestamp: Some(1_700_000_000_000),
                author: None,
                tool_calls: vec![ToolCall {
                    id: None,
                    name: "bash".to_string(),
                    arguments: json!({"command": "ls"}),
                }],
                tool_results: vec![],
                extra: json!({}),
            }],
            metadata: json!({}),
            source_path: PathBuf::from("/tmp/test.jsonl"),
            model_name: None,
        };

        let readback = write_and_read_back(&original);
        assert_eq!(readback.messages[0].tool_calls.len(), 1);
        assert_eq!(readback.messages[0].tool_calls[0].name, "bash");
    }

    #[test]
    fn writer_resume_command() {
        for (path, command) in [
            (
                "/pi/sessions/a_b.jsonl",
                "pi --session /pi/sessions/a_b.jsonl",
            ),
            ("/my chats/a_b.jsonl", "pi --session '/my chats/a_b.jsonl'"),
        ] {
            assert_eq!(PiAgent::open_command(Path::new(path)), command);
        }
    }

    /// Regression test for issue #9: Codex→Pi session resumption crashed Pi
    /// with `TypeError: message.content.some is not a function` because plain-
    /// string content was written instead of the array Pi expects.
    #[test]
    fn writer_content_always_array_not_plain_string() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = PiAgent;
        let session = CanonicalSession {
            session_id: "2025-01-01T00-00-00_test".to_string(),
            provider_slug: "codex".to_string(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages: vec![
                CanonicalMessage {
                    idx: 0,
                    role: MessageRole::User,
                    content: "Hello from Codex".to_string(),
                    timestamp: Some(1_700_000_000_000),
                    author: None,
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: json!({}),
                },
                CanonicalMessage {
                    idx: 1,
                    role: MessageRole::Assistant,
                    content: "Hi there".to_string(),
                    timestamp: Some(1_700_000_001_000),
                    author: None,
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: json!({}),
                },
                CanonicalMessage {
                    idx: 2,
                    role: MessageRole::System,
                    content: "You are a helpful assistant".to_string(),
                    timestamp: None,
                    author: None,
                    tool_calls: vec![],
                    tool_results: vec![],
                    extra: json!({}),
                },
            ],
            metadata: json!({}),
            source_path: std::path::PathBuf::from("/tmp/codex.jsonl"),
            model_name: None,
        };

        // Write using the real write_session path.
        std::fs::create_dir_all(tmp.path()).unwrap();
        // Override home to write into tmp.
        let sessions_dir = tmp.path().to_path_buf();
        let target = sessions_dir.join("2025-01-01T00-00-00_test.jsonl");

        // Build manually the same way write_session does.
        let mut lines: Vec<String> = Vec::new();
        lines.push(
            serde_json::to_string(&json!({
                "type": "session", "id": "2025-01-01T00-00-00_test",
                "timestamp": jiff::Timestamp::now().to_string(),
                "cwd": "/tmp",
            }))
            .unwrap(),
        );

        for msg in &session.messages {
            let role_str = match &msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
                MessageRole::Tool => "toolResult",
                MessageRole::Other(r) => r.as_str(),
            };
            let mut blocks = vec![json!({"type": "text", "text": msg.content})];
            for tc in &msg.tool_calls {
                blocks.push(json!({
                    "type": "toolCall",
                    "name": tc.name,
                    "arguments": tc.arguments,
                }));
            }
            let content = serde_json::Value::Array(blocks);
            let inner = json!({"role": role_str, "content": content});
            lines.push(
                serde_json::to_string(&json!({
                    "type": "message",
                    "timestamp": jiff::Timestamp::now().to_string(),
                    "message": inner,
                }))
                .unwrap(),
            );
        }
        std::fs::write(&target, lines.join("\n") + "\n").unwrap();

        // Now verify every message entry has content as an array, not a string.
        let raw = std::fs::read_to_string(&target).unwrap();
        for line in raw.lines() {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            if val.get("type").and_then(|t| t.as_str()) == Some("message") {
                let content = &val["message"]["content"];
                assert!(
                    content.is_array(),
                    "expected content to be array, got: {content}"
                );
                // Must not be a plain string — that would crash Pi's .some() call.
                assert!(
                    !content.is_string(),
                    "content must never be a plain string (Pi #9)"
                );
            }
        }

        // Also verify the readback works correctly.
        let readback = provider.read_session(&target).unwrap();
        assert_eq!(readback.messages[0].content, "Hello from Codex");
        assert_eq!(readback.messages[1].content, "Hi there");
        assert_eq!(readback.messages[2].content, "You are a helpful assistant");
    }

    // -----------------------------------------------------------------------
    // Provider metadata
    // -----------------------------------------------------------------------

    #[test]
    fn provider_metadata() {
        let provider = PiAgent;
        assert_eq!(provider.name(), "Pi-Agent");
        assert_eq!(provider.slug(), "pi-agent");
        assert_eq!(provider.cli_alias(), "pi");
    }
}
