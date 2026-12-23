//! Vibe (Mistral) provider — reads/writes the session folders of Mistral Vibe.
//!
//! A session is a folder in `~/.vibe/logs/session`, or `$VIBE_HOME/logs/session`:
//!
//! ```text
//! session_20261223_010956_21c78d65/    prefix, time in UTC, start of the ID
//!   meta.json                          ID, working directory, title, times
//!   messages.jsonl                     one message per line
//! ```
//!
//! Vibe up to 2.25 keeps its sessions like this. Since 2.26, and for some users
//! since 2.25, there is another store next to it (see [`unified`]). casr reads
//! both, but only writes these folders: Vibe still lists them, and takes one
//! over into its store when it is resumed. Checked with Vibe 2.16, 2.22, 2.26
//! and 3.2. In its source, `core/session/session_loader.py` and
//! `session_logger.py` have the rules, and `LLMMessage` and `SessionMetadata` in
//! `core/types.py` the fields.
//!
//! ## Messages
//!
//! ```json
//! {"role":"user","content":"...","injected":false,"message_id":"..."}
//! {"role":"assistant","content":"...","reasoning_content":"...","tool_calls":[{"id":"...","index":0,"function":{"name":"...","arguments":"{...}"},"type":"function"}],"message_id":"..."}
//! {"role":"tool","content":"<tool_error>...</tool_error>","name":"...","tool_call_id":"..."}
//! ```
//!
//! `injected` marks what Vibe told its model in the user's place. Vibe doesn't
//! load a message with the role `system`, and ignores fields it doesn't know,
//! where casr keeps what has no place in Vibe: a message's time and role, and
//! the ID a call had before.
//!
//! casr up to version 0.5 wrote folders named after the ID, without
//! `meta.json`. It reads those too, and other names for role, content and time.

mod unified;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{debug, info, trace};

use crate::discovery::DetectionResult;
use crate::error::CasrError;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, NATIVE_NAME_META_KEY,
    ToolCall, ToolResult, effective_workspace, flatten_content, native_name_from_metadata,
    normalize_role, parse_timestamp, reindex_messages, truncate_title,
};
use crate::pipeline::{atomic_write, is_synthetic_context, rollback_written_files};
use crate::providers::claude_code::coerce_tool_input;
use crate::providers::json_lines::JsonLines;
use crate::providers::openclaw::CASR_CONTINUES_FIELD;
use crate::providers::pi_agent::iso_time;
use crate::providers::{Provider, WriteOptions, WrittenSession, env_path};

const MESSAGES_FILE: &str = "messages.jsonl";
const METADATA_FILE: &str = "meta.json";

/// The role a message had, where Vibe has no such role.
const CASR_ROLE_FIELD: &str = "casr_role";

/// The ID a call had in its own tool, on the call and on its result, if
/// [`mistral_call_id`] had to change it.
const CASR_CALL_ID_FIELD: &str = "casr_call_id";

/// A command the user ran, on messages from Vibe's store. The older layout has
/// it in `manual_shell`.
const SHELL_COMMAND_FIELD: &str = "casr_shell_command";

/// Tags around the text of a call that failed or was cancelled.
const FAILURE_TAGS: [&str; 2] = ["tool_error", "user_cancellation"];

/// Notes to Vibe's model that are about Vibe alone: which mode it is in, and
/// how full its context is.
const NOTES_ABOUT_VIBE: [&str; 5] = [
    "Plan mode is active",
    "Plan mode has ended",
    "Chat mode is active",
    "Chat mode has ended",
    "You have used ",
];

/// Vibe provider implementation.
pub struct Vibe;

impl Vibe {
    /// Vibe's own folder.
    fn home() -> PathBuf {
        env_path("VIBE_HOME").unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".vibe"))
    }

    /// Where Vibe keeps its sessions.
    fn sessions_dir() -> PathBuf {
        Self::home().join("logs").join("session")
    }

    /// Every folder with a session in the older layout.
    fn session_folders() -> impl Iterator<Item = PathBuf> {
        Vibe.session_roots()
            .into_iter()
            .flat_map(|root| folders_in(&root))
    }

    /// Every folder with a session in Vibe's store.
    fn stored_sessions() -> impl Iterator<Item = PathBuf> {
        Vibe.session_roots()
            .into_iter()
            .flat_map(|root| unified::folders(&root))
    }
}

/// The session in Vibe's store that goes on with an older one. Vibe opens the
/// first if there are several.
fn successor(session_id: &str) -> Option<PathBuf> {
    let candidates = Vibe::stored_sessions().filter_map(|folder| {
        let (id, taken_over_at) = unified::origin(&folder).ok()?.took_over?;
        (id == session_id).then_some((taken_over_at, folder))
    });
    Some(candidates.min()?.1)
}

/// The folders with a session in `root`.
fn folders_in(root: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.path())
        .filter(|folder| folder.join(MESSAGES_FILE).is_file())
}

/// The part of an ID that names the folder, and that `vibe --resume` looks for.
fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn folder_name(folder: &Path) -> Option<&str> {
    folder.file_name()?.to_str()
}

/// The ID in a session's metadata.
fn metadata_id(folder: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Metadata {
        session_id: String,
    }
    let content = std::fs::read(folder.join(METADATA_FILE)).ok()?;
    let metadata: Metadata = serde_json::from_slice(&content).ok()?;
    (!metadata.session_id.is_empty()).then_some(metadata.session_id)
}

/// The metadata next to a session's messages, if there is any.
fn read_metadata(folder: &Path) -> anyhow::Result<Option<Value>> {
    let path = folder.join(METADATA_FILE);
    let content = match std::fs::read(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        content => content.with_context(|| format!("failed to read {}", path.display()))?,
    };
    let metadata: Value = serde_json::from_slice(&content)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    anyhow::ensure!(
        metadata.is_object(),
        "{} has no JSON object",
        path.display()
    );
    Ok(Some(metadata))
}

/// The model a session was last set to. `active_model` is the name the user
/// gave it in Vibe's settings.
fn model_name(metadata: &Value) -> Option<String> {
    let config = &metadata["config"];
    let active = config["active_model"].as_str();
    let listed = config["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|model| active.is_some() && model["alias"].as_str() == active);
    config["model_name"]
        .as_str()
        .or_else(|| listed?["name"].as_str())
        .or(active)
        .filter(|name| !name.is_empty())
        .map(String::from)
}

/// The first of several fields a line has, itself or in its `message`.
fn field<'a>(line: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let get = |value: &'a Value| {
        names
            .iter()
            .find_map(|name| value.get(name).filter(|value| !value.is_null()))
    };
    get(line).or_else(|| get(line.get("message")?))
}

fn timestamp(line: &Value) -> Option<i64> {
    ["timestamp", "created_at", "createdAt", "time", "ts"]
        .iter()
        .find_map(|name| field(line, &[name]).and_then(parse_timestamp))
}

fn role(line: &Value) -> MessageRole {
    let role = field(line, &[CASR_ROLE_FIELD, "role", "speaker"]).and_then(Value::as_str);
    normalize_role(role.unwrap_or("assistant"))
}

fn tool_calls(line: &Value) -> Vec<ToolCall> {
    let calls = line["tool_calls"].as_array().into_iter().flatten();
    calls
        .map(|call| {
            let function = &call["function"];
            let arguments = match &function["arguments"] {
                Value::String(text) => {
                    serde_json::from_str(text).unwrap_or_else(|_| text.clone().into())
                }
                other => other.clone(),
            };
            let id = call[CASR_CALL_ID_FIELD].as_str().or(call["id"].as_str());
            ToolCall {
                id: id.map(String::from),
                name: function["name"].as_str().unwrap_or("unknown").to_string(),
                arguments,
            }
        })
        .collect()
}

/// The result a line has, with `text` as its content. Without the ID of its
/// call it is only text.
fn tool_result(line: &Value, text: &str) -> Option<ToolResult> {
    if line["role"] != "tool" {
        return None;
    }
    let call_id = line["tool_call_id"].as_str()?;
    let call_id = line[CASR_CALL_ID_FIELD].as_str().unwrap_or(call_id);
    let failure = FAILURE_TAGS.iter().find_map(|tag| untagged(text, tag));
    Some(ToolResult {
        call_id: Some(call_id.to_string()),
        content: failure.unwrap_or(text).to_string(),
        is_error: failure.is_some() || line["tool_result"]["cancelled"] == true,
    })
}

/// What is inside `<tag>`, if that is all of `text`.
fn untagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    text.strip_prefix(&format!("<{tag}>"))?
        .strip_suffix(&format!("</{tag}>"))
}

/// Whether Vibe, and not the user, wrote this message in the user's place.
fn is_injected(msg: &CanonicalMessage) -> bool {
    msg.role == MessageRole::User && msg.extra["injected"] == true
}

/// The text of a note to Vibe's model.
fn note(msg: &CanonicalMessage) -> &str {
    untagged(&msg.content, "vibe_warning").unwrap_or(&msg.content)
}

/// What an injected message tells the model.
fn injected_context(msg: &CanonicalMessage) -> HarnessContext {
    let shell = msg.extra.get("manual_shell");
    let shell = shell.unwrap_or(&msg.extra[SHELL_COMMAND_FIELD]);
    let Some(command) = shell["command"].as_str() else {
        return HarnessContext::Notice(note(msg).trim().to_string());
    };
    let text = |name: &str| shell[name].as_str().unwrap_or_default().trim_end();
    let output = match text("output_text") {
        "" => format!("{}\n{}", text("stdout"), text("stderr")),
        output => output.to_string(),
    };
    HarnessContext::ShellCommand {
        command: command.to_string(),
        output: output.trim_matches('\n').to_string(),
    }
}

/// The messages of a session, in the order of its lines.
#[derive(Default)]
struct Conversation {
    messages: Vec<CanonicalMessage>,
}

impl Conversation {
    fn add_line(&mut self, line: Value) {
        let mut content =
            field(&line, &["content", "text"]).map_or_else(String::new, flatten_content);
        let tool_calls = tool_calls(&line);
        let tool_results = Vec::from_iter(tool_result(&line, &content));
        if !tool_results.is_empty() {
            content.clear();
        }

        if line[CASR_CONTINUES_FIELD] == true
            && let Some(message) = self.messages.last_mut()
        {
            message.content.push_str(&content);
            message.tool_results.extend(tool_results);
            return;
        }

        let timestamp = timestamp(&line);
        let thinking = flatten_content(&line["reasoning_content"]);
        if !thinking.trim().is_empty() {
            self.messages.push(CanonicalMessage {
                idx: 0,
                role: MessageRole::Assistant,
                content: thinking,
                timestamp,
                author: Some("reasoning".to_string()),
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
                extra: json!({}),
            });
        }
        if content.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty() {
            return;
        }

        let is_summary = line["context_boundary"] == "compaction";
        self.messages.push(CanonicalMessage {
            idx: 0,
            role: role(&line),
            content,
            timestamp,
            author: is_summary.then(|| "summary".to_string()),
            tool_calls,
            tool_results,
            extra: line,
        });
    }
}

/// The lines of `messages.jsonl`.
///
/// Vibe has one message for each result, so what belongs to one message here
/// can take several lines, marked with [`CASR_CONTINUES_FIELD`] from the second
/// on. Thinking goes into the answer it led to.
fn message_lines(session: &CanonicalSession) -> Vec<Value> {
    let mut lines: Vec<Value> = Vec::with_capacity(session.messages.len());
    let mut thinking: Option<&CanonicalMessage> = None;
    let mut tool_names: HashMap<String, &str> = HashMap::new();
    // Calls without an ID get one, and so do the results that follow them.
    let mut made_up_ids: VecDeque<String> = VecDeque::new();

    for msg in &session.messages {
        let has_tool_data = !msg.tool_calls.is_empty() || !msg.tool_results.is_empty();
        if msg.content.trim().is_empty() && !has_tool_data {
            continue;
        }
        if msg.author.as_deref() == Some("reasoning")
            && msg.role == MessageRole::Assistant
            && !has_tool_data
        {
            if let Some(earlier) = thinking.replace(msg) {
                lines.push(answer(earlier, "", Some(earlier)));
            }
            continue;
        }

        let is_answer = msg.role == MessageRole::Assistant;
        let speaks = !msg.content.is_empty() || !msg.tool_calls.is_empty();
        let thought = thinking.take();
        if let Some(thought) = thought
            && !(is_answer && speaks)
        {
            lines.push(answer(thought, "", Some(thought)));
        }

        let spoken = if !speaks {
            None
        } else if is_answer {
            if !msg.tool_calls.is_empty() {
                made_up_ids.clear();
            }
            let mut calls = Vec::new();
            for (n, call) in msg.tool_calls.iter().enumerate() {
                let own_id = call.id.as_deref().filter(|id| !id.is_empty());
                let id = own_id.map(mistral_call_id).unwrap_or_else(|| {
                    let id = mistral_call_id(&format!("casr_{}_{n}", lines.len()));
                    made_up_ids.push_back(id.clone());
                    id
                });
                let mut entry = json!({
                    "id": id,
                    "index": n,
                    "function": {
                        "name": call.name,
                        "arguments": coerce_tool_input(&call.arguments).to_string(),
                    },
                    "type": "function",
                });
                keep_own_id(&mut entry, own_id, &id);
                calls.push(entry);
                tool_names.insert(id, &call.name);
            }
            let mut spoken = answer(msg, &msg.content, thought);
            if !calls.is_empty() {
                spoken["tool_calls"] = calls.into();
            }
            Some(spoken)
        } else {
            Some(note_or_prompt(msg, session.provider_slug == "vibe"))
        };

        let mut parts: Vec<Value> = msg
            .tool_results
            .iter()
            .map(|result| {
                let own_id = result.call_id.as_deref().filter(|id| !id.is_empty());
                let id = own_id
                    .map(mistral_call_id)
                    .or_else(|| made_up_ids.pop_front())
                    .unwrap_or_else(|| mistral_call_id("casr_unknown"));
                let content = if result.is_error {
                    let tag = FAILURE_TAGS[0];
                    format!("<{tag}>{}</{tag}>", result.content)
                } else {
                    result.content.clone()
                };
                let mut line = json!({
                    "role": "tool",
                    "content": content,
                    "injected": false,
                    "name": tool_names.get(&id).copied().unwrap_or("unknown"),
                    "tool_call_id": id,
                });
                keep_own_id(&mut line, own_id, &id);
                line
            })
            .collect();
        // Results come right after the turn with the calls, so ahead of what
        // the user wrote with them.
        let at = if is_answer { 0 } else { parts.len() };
        if let Some(spoken) = spoken {
            parts.insert(at, spoken);
        }

        for (n, mut part) in parts.into_iter().enumerate() {
            if n > 0 {
                part[CASR_CONTINUES_FIELD] = true.into();
            } else if role(&part) != msg.role {
                part[CASR_ROLE_FIELD] = role_name(&msg.role).into();
            }
            if let Some(timestamp) = msg.timestamp {
                part["timestamp"] = iso_time(timestamp).into();
            }
            lines.push(part);
        }
    }
    if let Some(thought) = thinking {
        lines.push(answer(thought, "", Some(thought)));
    }
    lines
}

/// Note the ID a call had in a call or a result that now has `id`.
fn keep_own_id(entry: &mut Value, own_id: Option<&str>, id: &str) {
    if let Some(own_id) = own_id.filter(|own_id| *own_id != id) {
        entry[CASR_CALL_ID_FIELD] = own_id.into();
    }
}

/// A message of the assistant, without its calls.
fn answer(msg: &CanonicalMessage, content: &str, thinking: Option<&CanonicalMessage>) -> Value {
    let mut line = json!({
        "role": "assistant",
        "content": content,
        "injected": false,
        "message_id": new_id(),
    });
    if let Some(thinking) = thinking {
        line["reasoning_content"] = thinking.content.as_str().into();
        line["reasoning_message_id"] = new_id().into();
    }
    if let Some(timestamp) = msg.timestamp {
        line["timestamp"] = iso_time(timestamp).into();
    }
    line
}

/// A message to the model that isn't a result: what the user wrote, or what a
/// tool added in their place.
fn note_or_prompt(msg: &CanonicalMessage, from_vibe: bool) -> Value {
    let injected = msg.role == MessageRole::System
        || is_synthetic_context(msg)
        || (from_vibe && is_injected(msg));
    let mut line = json!({
        "role": "user",
        "content": msg.content,
        "injected": injected,
        "message_id": new_id(),
    });
    if from_vibe {
        for name in ["manual_shell", "context_boundary"] {
            if let Some(value) = msg.extra.get(name) {
                line[name] = value.clone();
            }
        }
    }
    line
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn role_name(role: &MessageRole) -> &str {
    match role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::System => "system",
        MessageRole::Tool => "tool",
        MessageRole::Other(name) => name,
    }
}

/// The ID of a call as nine letters and digits. Mistral's API is known to
/// refuse requests with any other, and Vibe sends IDs as they are stored.
fn mistral_call_id(id: &str) -> String {
    const CHARACTERS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    if id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return id.to_string();
    }
    Sha256::digest(id)
        .iter()
        .take(9)
        .map(|byte| char::from(CHARACTERS[usize::from(*byte) % CHARACTERS.len()]))
        .collect()
}

/// The content of `meta.json`. Vibe skips a session if one of the fields up to
/// `username` is missing.
fn session_metadata(session: &CanonicalSession, session_id: &str, total_messages: usize) -> Value {
    let times = || session.messages.iter().filter_map(|msg| msg.timestamp);
    let start = session.started_at.or_else(|| times().next());
    let start = start.unwrap_or_else(|| jiff::Timestamp::now().as_millisecond());
    let end = session
        .ended_at
        .or_else(|| times().next_back())
        .unwrap_or(start);
    let workspace = effective_workspace(session);
    let given_name = native_name_from_metadata(&session.metadata);
    let title_source = if given_name.is_some() {
        "manual"
    } else {
        "auto"
    };
    json!({
        "session_id": session_id,
        "start_time": iso_time(start),
        "end_time": iso_time(end),
        "git_commit": null,
        "git_branch": null,
        "environment": {"working_directory": workspace},
        "username": "unknown",
        "parent_session_id": null,
        "origin_directory": workspace,
        "title": given_name.or_else(|| session.title.clone()),
        "title_source": title_source,
        "total_messages": total_messages,
        "casr_source_provider": session.provider_slug,
        "casr_source_session_id": session.session_id,
    })
}

impl Provider for Vibe {
    fn name(&self) -> &str {
        "Vibe"
    }

    fn slug(&self) -> &str {
        "vibe"
    }

    fn cli_alias(&self) -> &str {
        "vib"
    }

    fn detect(&self) -> DetectionResult {
        let home = Self::home();
        let installed = home.is_dir();
        let evidence = if installed {
            vec![format!("Vibe's folder found: {}", home.display())]
        } else {
            vec![]
        };
        trace!(provider = "vibe", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    /// casr used to read `VIBE_HOME` as the folder with the sessions, so that
    /// is another root if it has any.
    fn session_roots(&self) -> Vec<PathBuf> {
        let (home, sessions) = (Self::home(), Self::sessions_dir());
        let mut roots = Vec::new();
        if folders_in(&home).next().is_some() {
            roots.push(home);
        }
        if sessions.is_dir() {
            roots.push(sessions);
        }
        roots
    }

    /// Like Vibe, this takes the last used of several folders with the same ID,
    /// and the session in Vibe's store that goes on with it, if there is one.
    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let stored = Self::stored_sessions().find(|folder| folder_name(folder) == Some(session_id));
        if let Some(folder) = stored {
            debug!(provider = "vibe", folder = %folder.display(), session_id, "owns session");
            return Some(folder.join(unified::CURRENT_FILE));
        }
        let modified = |path: &PathBuf| -> Option<SystemTime> {
            path.metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        };
        let path = Self::session_folders()
            .filter(|folder| {
                folder_name(folder).is_some_and(|name| {
                    name == session_id
                        || (name.ends_with(short_id(session_id))
                            && metadata_id(folder).as_deref() == Some(session_id))
                })
            })
            .map(|folder| folder.join(MESSAGES_FILE))
            .max_by_key(modified)?;
        let path = match successor(session_id) {
            Some(folder) => folder.join(unified::CURRENT_FILE),
            None => path,
        };
        debug!(provider = "vibe", path = %path.display(), session_id, "owns session");
        Some(path)
    }

    /// Leaves out subagents, and older sessions that Vibe's store goes on with.
    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let mut sessions = Vec::new();
        let mut taken_over = HashSet::new();
        for folder in Self::stored_sessions() {
            // If this fails, so does reading the session, with a reason.
            let origin = unified::origin(&folder).unwrap_or_default();
            taken_over.extend(origin.took_over.map(|(id, _)| id));
            if let Some(id) = folder_name(&folder).filter(|_| !origin.is_subagent) {
                sessions.push((id.to_string(), folder.join(unified::CURRENT_FILE)));
            }
        }
        sessions.extend(Self::session_folders().filter_map(|folder| {
            let id = metadata_id(&folder).or_else(|| folder_name(&folder).map(String::from))?;
            (!taken_over.contains(&id)).then(|| (id, folder.join(MESSAGES_FILE)))
        }));
        Some(sessions)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Vibe session");
        let folder = path.parent().unwrap_or(Path::new(""));
        let (mut info, mut warnings) = match read_metadata(folder) {
            Ok(info) => (info.unwrap_or_default(), Vec::new()),
            Err(error) => {
                let warning =
                    format!("The folder and the title of the Vibe session are unknown: {error:#}");
                (Value::Null, vec![warning])
            }
        };

        let is_stored = path
            .file_name()
            .is_some_and(|name| name == unified::CURRENT_FILE);
        let (mut messages, lines) = if is_stored {
            let contents = unified::read(folder)?;
            // The store has these itself, so a damaged file is no loss.
            warnings.clear();
            let missing = "A part of the Vibe session is missing";
            let problems = contents.problems.iter();
            warnings.extend(problems.map(|problem| format!("{missing}: {problem}")));
            for (name, value) in contents.info.as_object().into_iter().flatten() {
                let is_known = name == "config" && !info[name].is_null();
                if !value.is_null() && !is_known {
                    info[name] = value.clone();
                }
            }
            (contents.messages, contents.journal)
        } else {
            let mut lines = JsonLines::open(path)?;
            let mut conversation = Conversation::default();
            for line in lines.by_ref() {
                conversation.add_line(line);
            }
            (conversation.messages, Some(lines))
        };
        reindex_messages(&mut messages);

        let text = |value: &Value| {
            let text = value.as_str().filter(|text| !text.trim().is_empty());
            text.map(String::from)
        };

        let session_id = text(&info["session_id"])
            .or_else(|| folder_name(folder).map(String::from))
            .or_else(|| Some(path.file_stem()?.to_str()?.to_string()))
            .unwrap_or_else(|| "unknown".to_string());
        let workspace = text(&info["environment"]["working_directory"])
            .or_else(|| text(&info["origin_directory"]));
        let title = text(&info["title"]);

        let mut metadata = json!({ "source": "vibe" });
        for name in ["parent_session_id", "git_branch", "git_commit"] {
            if let Some(value) = text(&info[name]) {
                metadata[name] = value.into();
            }
        }
        if info["title_source"] == "manual"
            && let Some(title) = &title
        {
            metadata[NATIVE_NAME_META_KEY] = title.as_str().into();
        }

        let first_prompt = || {
            let mut prompts = messages.iter().filter(|m| m.role == MessageRole::User);
            prompts.find(|m| !is_injected(m)).map(|m| m.content.clone())
        };
        let title = title
            .or_else(first_prompt)
            .map(|title| truncate_title(&title, 100));
        let started_at = parse_timestamp(&info["start_time"])
            .or_else(|| messages.iter().find_map(|m| m.timestamp));
        let ended_at = parse_timestamp(&info["end_time"])
            .or_else(|| messages.iter().rev().find_map(|m| m.timestamp));

        info!(session_id, messages = messages.len(), "Vibe session parsed");

        let mut session = CanonicalSession {
            session_id,
            provider_slug: "vibe".to_string(),
            workspace: workspace.map(PathBuf::from),
            title,
            started_at,
            ended_at,
            messages,
            metadata,
            source_path: path.to_path_buf(),
            model_name: model_name(&info),
        };
        if session.messages.is_empty() && is_stored && !warnings.is_empty() {
            anyhow::bail!(warnings.join(". "));
        }
        for warning in warnings {
            session.add_read_warning(warning);
        }
        match lines {
            Some(lines) => lines.finish(session),
            None => Ok(session),
        }
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let session_id = new_id();
        let folder = Self::sessions_dir().join(format!(
            "session_{}_{}",
            jiff::Timestamp::now().strftime("%Y%m%d_%H%M%S"),
            short_id(&session_id)
        ));
        debug!(
            session_id,
            folder = %folder.display(),
            messages = session.messages.len(),
            "writing Vibe session"
        );

        let lines = message_lines(session);
        let metadata = session_metadata(session, &session_id, lines.len());
        let messages: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let written = WrittenSession {
            // The pipeline reads the first one back.
            paths: vec![folder.join(MESSAGES_FILE), folder.join(METADATA_FILE)],
            resume_command: self.resume_command(&session_id),
            session_id,
            backup_path: None,
            warnings: Vec::new(),
        };
        let contents = [messages.into_bytes(), serde_json::to_vec_pretty(&metadata)?];
        for (path, content) in written.paths.iter().zip(&contents) {
            if let Err(error) = atomic_write(path, content, opts.force, self.slug()) {
                // Half a session is of no use.
                let _ = self.rollback_write(&written);
                return Err(error.into());
            }
        }

        info!(
            session_id = written.session_id,
            folder = %folder.display(),
            messages = session.messages.len(),
            "Vibe session written"
        );
        Ok(written)
    }

    fn rollback_write(&self, written: &WrittenSession) -> Result<(), CasrError> {
        rollback_written_files(self.slug(), written)?;
        if let Some(folder) = written.paths.first().and_then(|path| path.parent()) {
            // Only removes an empty folder.
            let _ = std::fs::remove_dir(folder);
        }
        Ok(())
    }

    /// Vibe goes to the session's working directory itself.
    fn resume_command(&self, session_id: &str) -> String {
        format!("vibe --resume {session_id}")
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        let total = session.messages.len();
        session.messages.retain(|msg| {
            let is_about_vibe = |note: &str| NOTES_ABOUT_VIBE.iter().any(|n| note.starts_with(n));
            !(is_injected(msg) && is_about_vibe(note(msg)))
        });
        let dropped = total - session.messages.len();
        let mut translated = 0;
        for msg in session.messages.iter_mut().filter(|msg| is_injected(msg)) {
            msg.content = target.render_harness_context(&injected_context(msg));
            msg.extra["synthetic"] = true.into();
            translated += 1;
        }
        reindex_messages(&mut session.messages);
        debug!(
            translated,
            dropped,
            target = target.slug(),
            "translated what Vibe injected"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::read_warnings_from_metadata;
    use crate::providers::pi_agent::PiAgent;

    // -----------------------------------------------------------------------
    // Helper
    // -----------------------------------------------------------------------

    fn write_vibe_session(dir: &Path, folder: &str, lines: &[&str]) -> PathBuf {
        let folder = dir.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(MESSAGES_FILE);
        std::fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    fn read_vibe(session_id: &str, lines: &[&str]) -> CanonicalSession {
        read_with_metadata(session_id, None, lines)
    }

    fn read_with_metadata(
        folder: &str,
        metadata: Option<&str>,
        lines: &[&str],
    ) -> CanonicalSession {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_vibe_session(tmp.path(), folder, lines);
        if let Some(metadata) = metadata {
            std::fs::write(path.with_file_name(METADATA_FILE), metadata).unwrap();
        }
        Vibe.read_session(&path).expect("read_session failed")
    }

    fn read_lines(lines: &[Value]) -> CanonicalSession {
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        read_vibe(
            "sess",
            &lines.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }

    fn message(role: MessageRole, content: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx: 0,
            role,
            content: content.to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({}),
        }
    }

    fn call(id: Option<&str>, name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.map(String::from),
            name: name.to_string(),
            arguments,
        }
    }

    fn result(id: Option<&str>, content: &str, is_error: bool) -> ToolResult {
        ToolResult {
            call_id: id.map(String::from),
            content: content.to_string(),
            is_error,
        }
    }

    fn session(messages: Vec<CanonicalMessage>) -> CanonicalSession {
        CanonicalSession {
            session_id: "source-id".to_string(),
            provider_slug: "claude-code".to_string(),
            workspace: Some(PathBuf::from("/data/projects/app")),
            title: Some("Fix the bug".to_string()),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_500_000),
            messages,
            metadata: json!({}),
            source_path: PathBuf::from("source.jsonl"),
            model_name: None,
        }
    }

    // -----------------------------------------------------------------------
    // Reader: lines of earlier casr versions, and other names for the fields
    // -----------------------------------------------------------------------

    #[test]
    fn reader_basic_exchange() {
        let session = read_vibe(
            "sess-1",
            &[
                r#"{"role":"user","content":"Hello","timestamp":"2025-01-27T03:30:00.000Z"}"#,
                r#"{"role":"assistant","content":"Hi!","timestamp":"2025-01-27T03:30:05.000Z"}"#,
            ],
        );

        assert_eq!(session.provider_slug, "vibe");
        assert_eq!(session.session_id, "sess-1");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.started_at, Some(1_737_948_600_000));
        assert_eq!(session.ended_at, Some(1_737_948_605_000));
        assert_eq!(session.workspace, None);
        assert_eq!(read_warnings_from_metadata(&session.metadata).len(), 0);
    }

    #[test]
    fn reader_flexible_role_field() {
        // Test "speaker" as role field name.
        let session = read_vibe(
            "sess-2",
            &[
                r#"{"speaker":"user","content":"Hello"}"#,
                r#"{"speaker":"assistant","content":"Hi!"}"#,
            ],
        );
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
    }

    #[test]
    fn reader_nested_message_role() {
        let session = read_vibe(
            "sess-3",
            &[
                r#"{"message":{"role":"user","content":"Hello"}}"#,
                r#"{"message":{"role":"assistant","content":"Hi!"}}"#,
            ],
        );
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello");
    }

    #[test]
    fn reader_text_field_as_content() {
        let session = read_vibe(
            "sess-4",
            &[r#"{"role":"user","text":"Hello via text field"}"#],
        );
        assert_eq!(session.messages[0].content, "Hello via text field");
    }

    #[test]
    fn reader_flexible_timestamp_fields() {
        let session = read_vibe(
            "sess-5",
            &[
                r#"{"role":"user","content":"A","created_at":"2025-01-27T03:30:00.000Z"}"#,
                r#"{"role":"user","content":"B","createdAt":"2025-01-27T03:31:00.000Z"}"#,
                r#"{"role":"user","content":"C","time":"2025-01-27T03:32:00.000Z"}"#,
                r#"{"role":"user","content":"D","ts":"2025-01-27T03:33:00.000Z"}"#,
            ],
        );
        assert_eq!(session.messages.len(), 4);
        assert!(session.messages.iter().all(|m| m.timestamp.is_some()));
    }

    #[test]
    fn reader_skips_empty_content() {
        let session = read_vibe(
            "sess-6",
            &[
                r#"{"role":"user","content":"Valid"}"#,
                r#"{"role":"assistant","content":""}"#,
                r#"{"role":"assistant","content":"  "}"#,
            ],
        );
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn reader_skips_invalid_json() {
        let session = read_vibe(
            "sess-7",
            &["", "not-json", r#"{"role":"user","content":"Valid"}"#],
        );
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_vibe(
            "sess-8",
            &[
                r#"{"role":"assistant","content":"Welcome"}"#,
                r#"{"role":"user","content":"Plan mode is active","injected":true}"#,
                r#"{"role":"user","content":"Refactor the auth module"}"#,
            ],
        );
        assert_eq!(session.title.as_deref(), Some("Refactor the auth module"));
    }

    #[test]
    fn reader_empty_file() {
        let session = read_vibe("empty", &[]);
        assert_eq!(session.messages.len(), 0);
        assert!(session.title.is_none());
    }

    #[test]
    fn reader_reindexes_messages() {
        let session = read_vibe(
            "sess-10",
            &[
                r#"{"role":"user","content":"A"}"#,
                r#"{"role":"assistant","content":"B"}"#,
                r#"{"role":"user","content":"C"}"#,
            ],
        );
        let indexes: Vec<usize> = session.messages.iter().map(|m| m.idx).collect();
        assert_eq!(indexes, [0, 1, 2]);
        assert_eq!(session.metadata["source"], "vibe");
    }

    // -----------------------------------------------------------------------
    // Reader: Vibe's own sessions
    // -----------------------------------------------------------------------

    #[test]
    fn metadata_says_what_the_messages_do_not() {
        let metadata = json!({
            "session_id": "21c78d65-08d1-5ba9-2f1d-4d6bc8be4417",
            "parent_session_id": "11c78d65-08d1-5ba9-2f1d-4d6bc8be4417",
            "start_time": "2026-12-23T01:09:56.647681+00:00",
            "end_time": "2026-12-23T01:09:57.827610+00:00",
            "git_commit": null,
            "git_branch": "main",
            "environment": {"working_directory": "/data/projects/moved"},
            "origin_directory": "/data/projects/app",
            "title": "Read a note",
            "title_source": "manual",
            "config": {
                "active_model": "medium",
                "models": [
                    {"name": "small-latest", "alias": "small"},
                    {"name": "medium-latest", "alias": "medium"},
                ],
            },
        });
        let read = |metadata: &Value| {
            read_with_metadata(
                "session_20261223_010956_21c78d65",
                Some(&metadata.to_string()),
                &[r#"{"role":"user","content":"Read the note, please."}"#],
            )
        };

        let session = read(&metadata);
        assert_eq!(session.session_id, "21c78d65-08d1-5ba9-2f1d-4d6bc8be4417");
        assert_eq!(
            session.workspace.as_deref(),
            Some(Path::new("/data/projects/moved"))
        );
        assert_eq!(session.title.as_deref(), Some("Read a note"));
        assert_eq!(session.started_at, Some(1_797_988_196_647));
        assert_eq!(session.ended_at, Some(1_797_988_197_827));
        assert_eq!(session.model_name.as_deref(), Some("medium-latest"));
        assert_eq!(session.metadata[NATIVE_NAME_META_KEY], "Read a note");
        assert_eq!(session.metadata["git_branch"], "main");
        assert_eq!(session.metadata.get("git_commit"), None);

        let mut sparse = metadata;
        sparse["title"] = Value::Null;
        sparse["environment"] = json!({});
        sparse["config"] = json!({"active_model": "medium"});
        let session = read(&sparse);
        assert_eq!(session.title.as_deref(), Some("Read the note, please."));
        assert_eq!(
            session.workspace.as_deref(),
            Some(Path::new("/data/projects/app"))
        );
        assert_eq!(session.model_name.as_deref(), Some("medium"));
        assert_eq!(session.metadata.get(NATIVE_NAME_META_KEY), None);
    }

    #[test]
    fn damaged_metadata_is_a_warning() {
        for damaged in ["{\"session_id\": \"21c7", "[]", ""] {
            let session = read_with_metadata(
                "session_20261223_010956_21c78d65",
                Some(damaged),
                &[r#"{"role":"user","content":"Hello"}"#],
            );
            assert_eq!(session.session_id, "session_20261223_010956_21c78d65");
            assert_eq!(session.messages.len(), 1);
            let warnings = read_warnings_from_metadata(&session.metadata);
            assert_eq!(warnings.len(), 1, "{damaged:?}: {warnings:?}");
            assert!(warnings[0].contains(METADATA_FILE), "{warnings:?}");
        }
    }

    #[test]
    fn calls_results_and_thinking_are_read_apart_from_the_text() {
        let session = read_vibe(
            "sess",
            &[
                r#"{"role":"user","content":"Read the note, please.","injected":false}"#,
                r#"{"role":"assistant","content":"Reading.","reasoning_content":"I should read it.","tool_calls":[{"id":"call00001","index":0,"function":{"name":"read_file","arguments":"{\"path\":\"note.txt\"}"},"type":"function"},{"id":"call00002","index":1,"function":{"name":"bash","arguments":"not json"},"type":"function"}]}"#,
                r#"{"role":"tool","content":"<tool_error>File not found</tool_error>","name":"bash","tool_call_id":"call00002"}"#,
                r#"{"role":"tool","content":"a note","name":"read_file","tool_call_id":"call00001","tool_result":{"output":{},"cancelled":false}}"#,
                r#"{"role":"tool","content":"<user_cancellation>Stopped</user_cancellation>","name":"bash","tool_call_id":"call00003"}"#,
            ],
        );
        let texts: Vec<_> = session
            .messages
            .iter()
            .map(|m| (&m.role, m.author.as_deref(), m.content.as_str()))
            .collect();
        assert_eq!(
            texts,
            [
                (&MessageRole::User, None, "Read the note, please."),
                (
                    &MessageRole::Assistant,
                    Some("reasoning"),
                    "I should read it."
                ),
                (&MessageRole::Assistant, None, "Reading."),
                (&MessageRole::Tool, None, ""),
                (&MessageRole::Tool, None, ""),
                (&MessageRole::Tool, None, ""),
            ]
        );
        assert_eq!(
            session.messages[2].tool_calls,
            [
                call(Some("call00001"), "read_file", json!({"path": "note.txt"})),
                call(Some("call00002"), "bash", json!("not json")),
            ]
        );
        let results: Vec<_> = session
            .messages
            .iter()
            .flat_map(|m| m.tool_results.clone())
            .collect();
        assert_eq!(
            results,
            [
                result(Some("call00002"), "File not found", true),
                result(Some("call00001"), "a note", false),
                result(Some("call00003"), "Stopped", true),
            ]
        );
    }

    #[test]
    fn what_vibe_injected_is_context_for_other_tools() {
        let shell = json!({
            "operation_id": "1", "command": "git status", "cwd": "/data", "stdout": "clean\n",
            "stderr": "", "output_text": "", "exit_code": 0, "created_at": 1
        });
        let mut session = read_lines(&[
            json!({"role": "user", "injected": true, "content":
                "<vibe_warning>Plan mode is active. You MUST NOT make any edits.</vibe_warning>"}),
            json!({"role": "user", "content": "Do it"}),
            json!({"role": "user", "injected": true, "manual_shell": shell, "content":
                "Manual `!` command result from the user."}),
            json!({"role": "user", "injected": true, "content":
                "<vibe_warning>The user has manually updated the plan file.</vibe_warning>"}),
            json!({"role": "user", "injected": true, "context_boundary": "compaction", "content":
                "You are continuing a trajectory after a context compaction."}),
            json!({"role": "user", "injected": true, "content":
                "<vibe_warning>You have used 50% of your context budget</vibe_warning>"}),
            json!({"role": "user", "content": "You have used a loop"}),
        ]);
        assert_eq!(session.messages.len(), 7);
        assert_eq!(session.messages[4].author.as_deref(), Some("summary"));

        Vibe.translate_harness_records(&mut session, &PiAgent);
        let messages: Vec<_> = session
            .messages
            .iter()
            .map(|m| (m.idx, m.content.as_str(), is_synthetic_context(m)))
            .collect();
        assert_eq!(
            messages,
            [
                (0, "Do it", false),
                (
                    1,
                    "The user ran a shell command themselves (not a request):\n$ git status\nclean",
                    true
                ),
                (2, "The user has manually updated the plan file.", true),
                (
                    3,
                    "You are continuing a trajectory after a context compaction.",
                    true
                ),
                (4, "You have used a loop", false),
            ]
        );
    }

    // -----------------------------------------------------------------------
    // Writer
    // -----------------------------------------------------------------------

    /// The lines without the IDs that are different every time.
    fn stable_lines(session: &CanonicalSession) -> Vec<Value> {
        let mut lines = message_lines(session);
        for line in &mut lines {
            let line = line.as_object_mut().unwrap();
            let is_result = line["role"] == "tool";
            assert_eq!(line.remove("message_id").is_some(), !is_result);
            assert_eq!(
                line.remove("reasoning_message_id").is_some(),
                line.contains_key("reasoning_content")
            );
        }
        lines
    }

    fn sample() -> CanonicalSession {
        let mut thinking = message(MessageRole::Assistant, "I should read it.");
        thinking.author = Some("reasoning".to_string());
        let mut answer = message(MessageRole::Assistant, "Reading.");
        answer.timestamp = Some(1_700_000_001_000);
        answer.tool_calls = vec![
            call(
                Some("toolu_01A"),
                "Read",
                json!({"file_path": "src/lib.rs"}),
            ),
            call(None, "Bash", json!("ls")),
        ];
        let mut results = message(MessageRole::User, "And now?");
        results.tool_results = vec![
            result(Some("toolu_01A"), "fn main() {}", false),
            result(None, "No such file", true),
        ];
        session(vec![
            message(MessageRole::System, "Be kind."),
            message(MessageRole::User, "Fix the bug"),
            thinking.clone(),
            answer,
            results,
            thinking.clone(),
            thinking,
        ])
    }

    #[test]
    fn messages_are_written_in_vibes_own_form() {
        let thinking_only = json!({
            "role": "assistant", "content": "", "injected": false,
            "reasoning_content": "I should read it.",
        });
        let made_up = mistral_call_id("casr_2_1");
        assert_eq!(
            stable_lines(&sample()),
            [
                json!({"role": "user", "content": "Be kind.", "injected": true, "casr_role": "system"}),
                json!({"role": "user", "content": "Fix the bug", "injected": false}),
                json!({
                    "role": "assistant", "content": "Reading.", "injected": false,
                    "reasoning_content": "I should read it.",
                    "tool_calls": [
                        {
                            "id": mistral_call_id("toolu_01A"), "index": 0, "type": "function",
                            "casr_call_id": "toolu_01A",
                            "function": {"name": "Read", "arguments": "{\"file_path\":\"src/lib.rs\"}"},
                        },
                        {
                            "id": made_up, "index": 1, "type": "function",
                            "function": {"name": "Bash", "arguments": "{\"value\":\"ls\"}"},
                        },
                    ],
                    "timestamp": "2023-11-14T22:13:21Z",
                }),
                json!({
                    "role": "tool", "content": "fn main() {}", "injected": false, "name": "Read",
                    "tool_call_id": mistral_call_id("toolu_01A"), "casr_call_id": "toolu_01A",
                    "casr_role": "user",
                }),
                json!({
                    "role": "tool", "content": "<tool_error>No such file</tool_error>",
                    "injected": false, "name": "Bash", "tool_call_id": made_up,
                    "casr_continues": true,
                }),
                json!({
                    "role": "user", "content": "And now?", "injected": false,
                    "casr_continues": true,
                }),
                thinking_only.clone(),
                thinking_only,
            ]
        );
    }

    #[test]
    fn written_messages_are_read_back_as_they_were() {
        let original = sample();
        let readback = read_lines(&message_lines(&original));
        assert_eq!(readback.messages.len(), original.messages.len());
        for (wrote, read) in original.messages.iter().zip(&readback.messages) {
            assert_eq!(read.role, wrote.role);
            assert_eq!(read.content, wrote.content);
            assert_eq!(read.author, wrote.author);
            assert_eq!(read.tool_calls.len(), wrote.tool_calls.len());
            assert_eq!(read.tool_results.len(), wrote.tool_results.len());
        }
        let results = &readback.messages[4].tool_results;
        assert!(!results[0].is_error && results[1].is_error);
        assert_eq!(results[1].content, "No such file");
        let calls = &readback.messages[3].tool_calls;
        assert_eq!(results[1].call_id, calls[1].id);
        for id in [&calls[0].id, &results[0].call_id] {
            assert_eq!(id.as_deref(), Some("toolu_01A"));
        }
    }

    #[test]
    fn thinking_without_an_answer_keeps_its_place() {
        let mut thinking = message(MessageRole::Assistant, "Hmm.");
        thinking.author = Some("reasoning".to_string());
        let mut only_results = message(MessageRole::Assistant, "");
        only_results.tool_results = vec![result(Some("call00001"), "done", false)];
        let original = session(vec![
            thinking.clone(),
            message(MessageRole::User, "Go on"),
            thinking,
            only_results,
        ]);
        let lines = stable_lines(&original);
        let contents: Vec<_> = lines
            .iter()
            .map(|l| (l["reasoning_content"].as_str(), l["content"].as_str()))
            .collect();
        assert_eq!(
            contents,
            [
                (Some("Hmm."), Some("")),
                (None, Some("Go on")),
                (Some("Hmm."), Some("")),
                (None, Some("done")),
            ]
        );
        assert_eq!(read_lines(&lines).messages.len(), 4);
    }

    #[test]
    fn vibes_own_notes_stay_what_they_are_within_vibe() {
        let shell = json!({"command": "ls", "stdout": "a"});
        let line = json!({
            "role": "user", "content": "Manual `!` command", "injected": true,
            "manual_shell": shell, "context_boundary": "compaction",
        });
        let mut session = read_lines(std::slice::from_ref(&line));
        assert_eq!(stable_lines(&session), [line]);

        // The same names may mean something else in another tool's records.
        session.provider_slug = "other".to_string();
        assert_eq!(
            stable_lines(&session),
            [json!({"role": "user", "content": "Manual `!` command", "injected": false})]
        );
    }

    #[test]
    fn ids_of_calls_are_nine_letters_and_digits() {
        for id in ["", "toolu_01ABCdefGHI", "call-0001", "käse56789"] {
            let mapped = mistral_call_id(id);
            assert_eq!(mapped.len(), 9, "{id}: {mapped}");
            assert!(mapped.bytes().all(|b| b.is_ascii_alphanumeric()));
            assert_eq!(mapped, mistral_call_id(id));
            assert_eq!(mapped, mistral_call_id(&mapped));
        }
        assert_eq!(mistral_call_id("Ab3456789"), "Ab3456789");
        assert_ne!(mistral_call_id("toolu_01"), mistral_call_id("toolu_02"));
    }

    #[test]
    fn metadata_has_every_field_vibe_wants() {
        let mut session = sample();
        let metadata = session_metadata(&session, "21c78d65-08d1", 8);
        assert_eq!(
            metadata,
            json!({
                "session_id": "21c78d65-08d1",
                "start_time": "2023-11-14T22:13:20Z",
                "end_time": "2023-11-14T22:21:40Z",
                "git_commit": null,
                "git_branch": null,
                "environment": {"working_directory": "/data/projects/app"},
                "username": "unknown",
                "parent_session_id": null,
                "origin_directory": "/data/projects/app",
                "title": "Fix the bug",
                "title_source": "auto",
                "total_messages": 8,
                "casr_source_provider": "claude-code",
                "casr_source_session_id": "source-id",
            })
        );

        session.metadata = json!({NATIVE_NAME_META_KEY: "My session"});
        session.started_at = None;
        session.ended_at = None;
        let metadata = session_metadata(&session, "21c78d65-08d1", 8);
        assert_eq!(metadata["title"], "My session");
        assert_eq!(metadata["title_source"], "manual");
        assert_eq!(metadata["start_time"], "2023-11-14T22:13:21Z");
        assert_eq!(metadata["end_time"], "2023-11-14T22:13:21Z");
    }

    #[test]
    fn rollback_leaves_no_folder_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_vibe_session(tmp.path(), "session_20261223_010956_21c78d65", &["{}"]);
        let metadata = path.with_file_name(METADATA_FILE);
        std::fs::write(&metadata, "{}").unwrap();
        let written = WrittenSession {
            paths: vec![path.clone(), metadata],
            session_id: "21c78d65".to_string(),
            resume_command: String::new(),
            backup_path: None,
            warnings: vec![],
        };
        Vibe.rollback_write(&written).unwrap();
        assert!(!path.parent().unwrap().exists());
        assert!(tmp.path().exists());
    }

    #[test]
    fn writer_resume_command() {
        assert_eq!(
            Vibe.resume_command("my-session"),
            "vibe --resume my-session"
        );
    }

    // -----------------------------------------------------------------------
    // Provider metadata
    // -----------------------------------------------------------------------

    #[test]
    fn provider_metadata() {
        let provider = Vibe;
        assert_eq!(provider.name(), "Vibe");
        assert_eq!(provider.slug(), "vibe");
        assert_eq!(provider.cli_alias(), "vib");
        assert!(provider.capabilities().resume_by_id);
    }
}
