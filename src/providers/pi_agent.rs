//! Pi-Agent provider — reads/writes JSONL sessions with typed entries and content blocks.
//!
//! Session files: `~/.pi/agent/sessions/--<path>--/<timestamp>_<uuid>.jsonl`,
//! or straight in the folder the user chose instead of `sessions`. See
//! [`resolve_sessions_dir`] for everything that moves them.
//!
//! ## JSONL format
//!
//! `docs/session-format.md` and `docs/message-types.md` in Pi's own files
//! describe it. casr writes version 3. Each line has a `type` discriminator:
//! - `"session"` — header with `version`, `id`, `timestamp`, `cwd`. Old versions
//!   of Pi and casr also had `provider` and `modelId` here
//! - `"message"` — conversation message with nested `message` object
//! - `"model_change"` — records model/provider switches
//! - `"custom_message"`, `"compaction"`, `"branch_summary"` — context that Pi
//!   sends to the model, see [`entry_context`]
//! - `"context_edit"` — changes an earlier message for the model
//! - `"session_info"` — the name of the session
//! - other types are skipped
//!
//! All but the header form a tree through `id` and `parentId`, of which casr
//! reads the branch Pi would continue ([`live_entries`]). Messages are wrapped,
//! and answers name the model that wrote them:
//! ```json
//! {"type":"message","id":"00000002","parentId":"00000001","timestamp":"...","message":{"role":"user","content":[...],"timestamp":1733234401000}}
//! {"type":"message","id":"00000003","parentId":"00000002","timestamp":"...","message":{"role":"assistant","content":[...],"api":"...","provider":"...","model":"...","usage":{...},"stopReason":"stop","timestamp":1733234402000}}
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

use std::collections::{HashMap, VecDeque};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Once;

use tracing::{debug, info, trace};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    effective_workspace, main_model, normalize_role, parse_timestamp, reindex_messages,
    truncate_title,
};
use crate::providers::antigravity::CHECKPOINT_LABEL;
use crate::providers::claude_code::coerce_tool_input;
use crate::providers::openclaw::CASR_CONTINUES_FIELD;
use crate::providers::{Provider, WriteOptions, WrittenSession, env_path};

/// Pi-Agent provider implementation.
pub struct PiAgent;

/// Version of the session format casr writes. Pi rewrites older files when it
/// opens them.
const FORMAT_VERSION: u32 = 3;

/// Stands for a provider, an API or a model that Pi has no name for. Pi reads
/// all three from every answer, and shows `undefined` for one that is missing.
const UNKNOWN: &str = "unknown";

/// The folder Pi keeps its sessions in, and the variable or setting that chose
/// it. `None` stands for the default.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionsDir {
    dir: PathBuf,
    chosen_by: Option<&'static str>,
    /// Whether each working directory has a folder of its own in `dir`. Pi only
    /// does that in its agent folder.
    grouped: bool,
    /// The folder with Pi's settings.
    agent_dir: PathBuf,
}

impl SessionsDir {
    /// Where Pi puts the sessions of a working directory, and where
    /// `pi --continue` looks for them.
    fn folder_of(&self, workspace: &Path) -> PathBuf {
        if self.grouped {
            self.dir.join(workspace_folder(workspace))
        } else {
            self.dir.clone()
        }
    }
}

/// Pi's folder name for a working directory: `/data/app` is `--data-app--`.
fn workspace_folder(workspace: &Path) -> String {
    // Like Pi, without a slash at the end.
    let path: PathBuf = workspace.components().collect();
    let path = path.to_string_lossy();
    let path = path.strip_prefix(['/', '\\']).unwrap_or(&path);
    format!("--{}--", path.replace(['/', '\\', ':'], "-"))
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
            grouped: true,
            agent_dir,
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
            grouped: false,
            agent_dir,
        }
    } else if let Some(dir) = setting(&agent_dir, "sessionDir") {
        SessionsDir {
            dir: place(dir.into()),
            chosen_by: Some("sessionDir in settings.json"),
            grouped: false,
            agent_dir,
        }
    } else {
        SessionsDir {
            dir: agent_dir.join("sessions"),
            chosen_by: moved.then_some("PI_CODING_AGENT_DIR"),
            grouped: true,
            agent_dir,
        }
    }
}

/// A text from the user's Pi settings, unless it is empty.
fn setting(agent_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(agent_dir.join("settings.json")).ok()?;
    let settings: serde_json::Value = serde_json::from_str(&text).ok()?;
    let value = settings.get(name)?.as_str()?;
    (!value.is_empty()).then(|| value.to_string())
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

    /// The text in the content of a message: a plain string, or the `text`
    /// blocks. Images are skipped. [`Self::extract_thinking`] and
    /// [`Self::extract_tool_calls`] return the rest.
    fn flatten_content(content: &serde_json::Value) -> String {
        if let Some(s) = content.as_str() {
            return s.to_string();
        }
        let blocks = content.as_array().into_iter().flatten();
        let texts: Vec<&str> = blocks
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect();
        texts.join("\n")
    }

    /// The model's reasoning in the content of a message. Old versions of
    /// OpenClaw have it under `text`.
    fn extract_thinking(content: &serde_json::Value) -> String {
        let blocks = content.as_array().into_iter().flatten();
        let thoughts: Vec<&str> = blocks
            .filter(|block| block["type"] == "thinking")
            .filter_map(|block| block["thinking"].as_str().or(block["text"].as_str()))
            .filter(|thought| !thought.trim().is_empty())
            .collect();
        thoughts.join("\n")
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
            ..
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

        let (entries, skipped) = parse_lines(reader);
        let (live, complete) = live_entries(&entries);
        let abandoned = live.iter().filter(|live| !**live).count();
        debug!(
            entries = entries.len(),
            abandoned, "followed Pi's entry tree"
        );

        // Pi shows the name the user gave the session last.
        let name = entries
            .iter()
            .rfind(|entry| entry["type"] == "session_info")
            .and_then(|entry| entry["name"].as_str())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());

        let mut entries: Vec<serde_json::Value> = entries
            .into_iter()
            .zip(live)
            .filter_map(|(entry, live)| live.then_some(entry))
            .collect();
        apply_context_edits(&mut entries);

        let conversation = Conversation::from_entries(entries);
        let title = name
            .as_deref()
            .or_else(|| conversation.first_prompt())
            .map(|title| truncate_title(title, 100));
        let Conversation {
            messages,
            started_at,
            ended_at,
            cwd,
            header_id,
            provider: provider_name,
            model_id,
        } = conversation;

        // Session ID: prefer header id, then filename stem.
        let session_id = header_id.unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });
        let workspace = cwd.map(PathBuf::from);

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

        let mut session = CanonicalSession {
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
        };
        session.warn_of_skipped_lines(skipped);
        if !complete {
            session.add_read_warning(
                "An entry of the Pi session follows one that is not in the file. Everything \
                 before it was kept, so parts you had gone back from may be among it."
                    .to_string(),
            );
        }
        Ok(session)
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let session_id = uuid::Uuid::now_v7().to_string();
        let workspace = effective_workspace(session);
        let sessions = Self::sessions_dir(Some(&workspace));
        let target_path = sessions.folder_of(&workspace).join(format!(
            "{}_{session_id}.jsonl",
            jiff::Timestamp::now().strftime("%Y-%m-%dT%H-%M-%S-%3fZ")
        ));

        let default_provider = setting(&sessions.agent_dir, "defaultProvider");
        let openai = openai_provider(default_provider.as_deref(), &session.provider_slug);
        let entries = session_entries(session, &session_id, &workspace, openai);
        debug!(
            session_id,
            path = %target_path.display(),
            messages = session.messages.len(),
            model = ?entries.iter().find(|entry| entry["type"] == "model_change"),
            "writing Pi-Agent session"
        );

        let mut file_content = String::new();
        for entry in &entries {
            file_content.push_str(&serde_json::to_string(entry)?);
            file_content.push('\n');
        }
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

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        translate_context_entries(session, target);
    }
}

/// [`Provider::translate_harness_records`] for the messages of a
/// [`Conversation`].
pub(super) fn translate_context_entries(session: &mut CanonicalSession, target: &dyn Provider) {
    let mut translated = 0;
    for msg in &mut session.messages {
        if let Some(context) = entry_context(&msg.extra) {
            msg.content = target.render_harness_context(&context);
            msg.extra["synthetic"] = true.into();
            translated += 1;
        }
    }
    debug!(
        translated,
        source = session.provider_slug,
        target = target.slug(),
        "translated context entries"
    );
}

/// The entries in the lines of a session file, and how many lines are none.
pub(super) fn parse_lines(reader: impl BufRead) -> (Vec<serde_json::Value>, usize) {
    let mut skipped = 0;
    let mut entries = Vec::new();
    for line in reader.lines() {
        match line {
            Ok(line) if line.trim().is_empty() => {}
            Ok(line) => match serde_json::from_str(&line) {
                Ok(entry) => entries.push(entry),
                Err(_) => skipped += 1,
            },
            // A line that is not UTF-8.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => skipped += 1,
            // The rest can't be read. Every further attempt would fail too.
            Err(error) => {
                debug!(%error, "stopped reading a session");
                skipped += 1;
                break;
            }
        }
    }
    (entries, skipped)
}

/// What the entries of a session say. OpenClaw stores the same kind of entries
/// as Pi.
#[derive(Debug, Default)]
pub(super) struct Conversation {
    pub messages: Vec<CanonicalMessage>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub cwd: Option<String>,
    /// The session's ID in its header.
    pub header_id: Option<String>,
    pub provider: Option<String>,
    pub model_id: Option<String>,
}

impl Conversation {
    /// `entries` are the header and what is part of the conversation, in order.
    pub fn from_entries(entries: Vec<serde_json::Value>) -> Self {
        let mut this = Self::default();
        for entry in entries {
            this.add_entry(entry);
        }
        reindex_messages(&mut this.messages);
        // casr writes no `model_change` for a model Pi doesn't have.
        this.model_id = this.model_id.or_else(|| main_model(&this.messages));
        this
    }

    /// The first text the user wrote themselves.
    pub fn first_prompt(&self) -> Option<&str> {
        self.messages
            .iter()
            .find(|m| m.role == MessageRole::User && entry_context(&m.extra).is_none())
            .map(|m| m.content.as_str())
    }

    fn add_entry(&mut self, entry: serde_json::Value) {
        let text = |name: &str| entry[name].as_str().map(String::from);

        if let Some(context) = entry_context(&entry) {
            // `!!` runs a command that the model isn't told about.
            if entry["message"]["excludeFromContext"] == true {
                return;
            }
            self.messages.push(CanonicalMessage {
                idx: 0,
                role: MessageRole::User,
                content: context.plain_text(),
                timestamp: entry.get("timestamp").and_then(parse_timestamp),
                author: None,
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
                extra: entry,
            });
            return;
        }

        match entry["type"].as_str() {
            Some("session") => {
                self.header_id = text("id");
                self.cwd = text("cwd");
                self.provider = text("provider");
                self.model_id = text("modelId");
                if let Some(ts) = entry.get("timestamp").and_then(parse_timestamp) {
                    self.started_at = Some(ts);
                }
            }
            Some("message") => self.add_message(entry),
            Some("model_change") => {
                self.provider = text("provider");
                self.model_id = text("modelId");
            }
            // Skip thinking_level_change and unknown types.
            _ => {}
        }
    }

    fn add_message(&mut self, entry: serde_json::Value) {
        let msg = &entry["message"];
        let role = match msg["role"].as_str().unwrap_or("unknown") {
            "toolResult" => MessageRole::Tool,
            other => normalize_role(other),
        };
        let mut content = PiAgent::flatten_content(&msg["content"]);
        let tool_calls = PiAgent::extract_tool_calls(&msg["content"]);
        let thinking = PiAgent::extract_thinking(&msg["content"]);

        // Up to version 0.5, casr wrote results as text, without the id of the
        // call.
        let mut tool_results = Vec::new();
        if role == MessageRole::Tool
            && let Some(id) = msg["toolCallId"].as_str()
        {
            tool_results.push(ToolResult {
                call_id: Some(id.to_string()),
                content: std::mem::take(&mut content),
                is_error: msg["isError"] == true,
            });
        }

        let is_empty =
            content.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty();
        if is_empty && thinking.is_empty() {
            return;
        }

        if entry[CASR_CONTINUES_FIELD] == true
            && let Some(message) = self.messages.last_mut()
        {
            message.content.push_str(&content);
            message.tool_results.extend(tool_results);
            return;
        }

        let time_of = |value: &serde_json::Value| value.get("timestamp").and_then(parse_timestamp);
        let timestamp = time_of(&entry).or_else(|| time_of(msg));
        self.started_at = self.started_at.or(timestamp);
        self.ended_at = timestamp.or(self.ended_at);

        if !thinking.is_empty() {
            self.messages.push(CanonicalMessage {
                idx: 0,
                role: MessageRole::Assistant,
                content: thinking,
                timestamp,
                author: Some("reasoning".to_string()),
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
                extra: serde_json::json!({}),
            });
        }
        if is_empty {
            return;
        }

        // Author: message.model first, then tracked model_id for assistants.
        let author = if role == MessageRole::Assistant {
            msg["model"]
                .as_str()
                .filter(|model| *model != UNKNOWN)
                .map(String::from)
                .or_else(|| self.model_id.clone())
        } else {
            None
        };
        self.messages.push(CanonicalMessage {
            idx: 0,
            role,
            content,
            timestamp,
            author,
            tool_calls,
            tool_results,
            extra: entry,
        });
    }
}

/// Which entries are part of the conversation as Pi would continue it, and
/// whether the file has all of them.
///
/// Every entry names the one it follows in `parentId`. When the user goes back
/// to an earlier one with `/tree`, what came after it stays in the file. Pi
/// continues from the last entry of the file, so the conversation is the path
/// from there back to an entry without a parent.
fn live_entries(entries: &[serde_json::Value]) -> (Vec<bool>, bool) {
    let is_header = |entry: &serde_json::Value| entry["type"] == "session";
    let Some(last) = entries.iter().rposition(|entry| !is_header(entry)) else {
        return (vec![true; entries.len()], true);
    };
    // Version 1 of the format had no tree. casr wrote it up to version 0.5.
    if entries[last].get("parentId").is_none() {
        return (vec![true; entries.len()], true);
    }

    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !is_header(entry))
        .filter_map(|(n, entry)| Some((entry["id"].as_str()?, n)))
        .collect();
    let mut live: Vec<bool> = entries.iter().map(is_header).collect();
    let mut current = last;
    loop {
        live[current] = true;
        let parent = &entries[current]["parentId"];
        if parent.is_null() {
            return (live, true);
        }
        match parent.as_str().and_then(|id| by_id.get(id)) {
            Some(&parent) if parent < current => current = parent,
            _ => {
                live[..current].fill(true);
                return (live, false);
            }
        }
    }
}

/// Apply `context_edit` entries. They change or leave out an earlier message
/// for the model, which is what a conversion is for.
fn apply_context_edits(entries: &mut Vec<serde_json::Value>) {
    let edits: HashMap<String, serde_json::Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "context_edit")
        .filter_map(|entry| {
            let target = entry["targetId"].as_str()?;
            Some((target.to_string(), entry["replacement"].clone()))
        })
        .collect();
    if edits.is_empty() {
        return;
    }
    entries.retain_mut(|entry| {
        let edit = entry["id"].as_str().and_then(|id| edits.get(id));
        edit.is_none_or(|replacement| apply_context_edit(entry, replacement))
    });
}

/// Returns whether anything is left of the entry.
fn apply_context_edit(entry: &mut serde_json::Value, replacement: &serde_json::Value) -> bool {
    let message = if entry["type"] == "message" {
        &mut entry["message"]
    } else {
        entry
    };
    if let Some(content) = replacement.get("content") {
        message["content"] = content.clone();
        return true;
    }
    // Calls and results need each other, so those stay without the text.
    if message["role"] == "toolResult" {
        message["content"] = "(left out in Pi)".into();
        return true;
    }
    let Some(blocks) = message["content"].as_array_mut() else {
        return false;
    };
    blocks.retain(|block| block["type"] == "toolCall");
    !blocks.is_empty()
}

/// What an entry tells the model apart from the conversation itself: a `!`
/// command, a note from an extension, or a summary by Pi.
fn entry_context(entry: &serde_json::Value) -> Option<HarnessContext> {
    let text = |value: &serde_json::Value| {
        let text = PiAgent::flatten_content(value);
        (!text.trim().is_empty()).then_some(text)
    };
    let summary = |label: &str| {
        let summary = text(&entry["summary"])?;
        Some(HarnessContext::Notice(format!("{label}\n{summary}")))
    };
    match entry["type"].as_str()? {
        "message" if entry["message"]["role"] == "bashExecution" => {
            let message = &entry["message"];
            Some(HarnessContext::ShellCommand {
                command: message["command"].as_str()?.to_string(),
                output: message["output"]
                    .as_str()
                    .unwrap_or_default()
                    .trim_end()
                    .to_string(),
            })
        }
        "custom_message" => text(&entry["content"]).map(HarnessContext::Notice),
        "compaction" => summary(CHECKPOINT_LABEL),
        "branch_summary" => {
            summary("Summary of a part of the conversation that the user went back from:")
        }
        _ => None,
    }
}

/// A model as Pi names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PiModel {
    provider: String,
    api: String,
    id: String,
}

impl PiModel {
    fn new(provider: &str, api: &str, id: &str) -> Self {
        Self {
            provider: provider.to_string(),
            api: api.to_string(),
            id: id.to_string(),
        }
    }

    /// Find a model of one of the large families by its name. Pi opens the
    /// session with it if the user is signed in to the provider. `openai` is
    /// the provider for OpenAI's models, see [`openai_provider`].
    fn from_name(name: &str, openai: &str) -> Option<Self> {
        // Some tools name the provider first, as in `anthropic/claude-…`.
        let id = name.rsplit('/').next().unwrap_or(name);
        let lower = id.to_ascii_lowercase();
        let is_any = |families: &[&str]| families.iter().any(|start| lower.starts_with(start));

        let (provider, api) = if is_any(&["claude-"]) {
            ("anthropic", "anthropic-messages")
        } else if is_any(&["gpt-oss"]) {
            // OpenAI doesn't serve its open models.
            return None;
        } else if is_any(&["gpt-", "chatgpt-", "codex-", "o1", "o3", "o4"]) {
            let api = if openai == "openai-codex" {
                "openai-codex-responses"
            } else {
                "openai-responses"
            };
            (openai, api)
        } else if is_any(&["gemini-"]) {
            ("google", "google-generative-ai")
        } else if is_any(&["grok-"]) {
            ("xai", "openai-responses")
        } else {
            return None;
        };
        Some(Self::new(provider, api, id))
    }

    /// The model in a record that is already in Pi's form.
    fn from_record(msg: &CanonicalMessage) -> Option<Self> {
        let record = msg.extra.get("message")?;
        let field = |name: &str| record.get(name)?.as_str();
        let id = field("model").filter(|id| msg.model() == Some(*id))?;
        Some(Self::new(field("provider")?, field("api")?, id))
    }
}

/// Which of Pi's two providers for OpenAI's models to name. `openai-codex` is
/// the service Codex uses with a ChatGPT plan. The user's default provider in
/// Pi decides if it is one of the two, and else where the session is from.
pub(super) fn openai_provider(default_provider: Option<&str>, source: &str) -> &'static str {
    match default_provider {
        Some("openai-codex") => "openai-codex",
        Some("openai") => "openai",
        _ if source == "codex" => "openai-codex",
        _ => "openai",
    }
}

fn iso_time(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_string()
}

/// Add an entry that continues the one before it. The header is not part of
/// that chain.
fn push_entry(entries: &mut Vec<serde_json::Value>, timestamp: i64, mut entry: serde_json::Value) {
    let id = |n: usize| format!("{n:08x}");
    let position = entries.len();
    entry["id"] = id(position).into();
    entry["parentId"] = (position > 1).then(|| id(position - 1)).into();
    entry["timestamp"] = iso_time(timestamp).into();
    entries.push(entry);
}

/// The lines of a session file, for Pi and for OpenClaw's import.
///
/// Pi wants more than casr knows about most sessions: every answer names its
/// model with provider and API, and every result its tool. Pi has one message
/// for each result, so what belongs to one message here can take several
/// entries, marked with [`CASR_CONTINUES_FIELD`] from the second on.
pub(super) fn session_entries(
    session: &CanonicalSession,
    session_id: &str,
    workspace: &Path,
    openai: &str,
) -> Vec<serde_json::Value> {
    let mut clock = session
        .started_at
        .or_else(|| session.messages.iter().find_map(|msg| msg.timestamp))
        .unwrap_or_else(|| jiff::Timestamp::now().as_millisecond());
    let mut entries = vec![serde_json::json!({
        "type": "session",
        "version": FORMAT_VERSION,
        "id": session_id,
        "timestamp": iso_time(clock),
        "cwd": workspace.to_string_lossy(),
    })];

    let session_model = session.model_name.as_deref().and_then(|name| {
        session
            .messages
            .iter()
            .filter_map(PiModel::from_record)
            .find(|model| model.id == name)
            .or_else(|| PiModel::from_name(name, openai))
    });
    if let Some(model) = &session_model {
        let change = serde_json::json!({
            "type": "model_change",
            "provider": model.provider,
            "modelId": model.id,
        });
        push_entry(&mut entries, clock, change);
    }
    let session_model = session_model.unwrap_or_else(|| {
        let name = session.model_name.as_deref().unwrap_or(UNKNOWN);
        PiModel::new(UNKNOWN, UNKNOWN, name)
    });

    let mut tool_names: HashMap<String, String> = HashMap::new();
    // Calls without an ID get one, and so do the results that follow them.
    let mut made_up_ids: VecDeque<String> = VecDeque::new();

    for msg in &session.messages {
        let has_tool_data = !msg.tool_calls.is_empty() || !msg.tool_results.is_empty();
        if msg.content.trim().is_empty() && !has_tool_data {
            continue;
        }
        clock = msg.timestamp.unwrap_or(clock);

        // Always blocks: Pi fails on an answer whose content is a string.
        let mut blocks = Vec::new();
        if !msg.content.is_empty() {
            let kind = if msg.author.as_deref() == Some("reasoning") {
                "thinking"
            } else {
                "text"
            };
            blocks.push(serde_json::json!({"type": kind, kind: msg.content}));
        }

        let spoken = if msg.role == MessageRole::Assistant {
            if !msg.tool_calls.is_empty() {
                made_up_ids.clear();
            }
            for (n, call) in msg.tool_calls.iter().enumerate() {
                let id = call.id.clone().filter(|id| !id.is_empty());
                let id = id.unwrap_or_else(|| {
                    let id = format!("casr_{}_{n}", entries.len());
                    made_up_ids.push_back(id.clone());
                    id
                });
                blocks.push(serde_json::json!({
                    "type": "toolCall",
                    "id": id,
                    "name": call.name,
                    "arguments": coerce_tool_input(&call.arguments),
                }));
                tool_names.insert(id, call.name.clone());
            }

            let model = PiModel::from_record(msg)
                .or_else(|| {
                    let name = msg.model()?;
                    let model = PiModel::from_name(name, openai);
                    Some(model.unwrap_or_else(|| PiModel::new(UNKNOWN, UNKNOWN, name)))
                })
                .unwrap_or_else(|| session_model.clone());
            let usage = msg
                .extra
                .get("message")
                .and_then(|m| m.get("usage"))
                .or_else(|| msg.extra.get("usage"));
            serde_json::json!({
                "role": "assistant",
                "content": blocks,
                "api": model.api,
                "provider": model.provider,
                "model": model.id,
                "usage": pi_usage(usage),
                "stopReason": if msg.tool_calls.is_empty() { "stop" } else { "toolUse" },
            })
        } else {
            // Pi leaves out messages with a role it doesn't know, and a
            // `toolResult` needs its call, so all other text is the user's.
            let role = if msg.role == MessageRole::System {
                "system"
            } else {
                "user"
            };
            serde_json::json!({"role": role, "content": blocks})
        };

        let mut parts: Vec<serde_json::Value> = msg
            .tool_results
            .iter()
            .map(|result| {
                let id = result.call_id.clone().filter(|id| !id.is_empty());
                let id = id.or_else(|| made_up_ids.pop_front()).unwrap_or_default();
                serde_json::json!({
                    "role": "toolResult",
                    "toolName": tool_names.get(&id).map_or(UNKNOWN, String::as_str),
                    "toolCallId": id,
                    "content": [{"type": "text", "text": result.content}],
                    "isError": result.is_error,
                })
            })
            .collect();
        if spoken["content"] != serde_json::json!([]) {
            // Results come right after the turn with the calls, so ahead of
            // what the user wrote with them.
            let at = if msg.role == MessageRole::Assistant {
                0
            } else {
                parts.len()
            };
            parts.insert(at, spoken);
        }

        for (n, mut part) in parts.into_iter().enumerate() {
            part["timestamp"] = clock.into();
            let mut entry = serde_json::json!({"type": "message", "message": part});
            if n > 0 {
                entry[CASR_CONTINUES_FIELD] = true.into();
            }
            push_entry(&mut entries, clock, entry);
        }
    }
    entries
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
    use crate::model::read_warnings_from_metadata;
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
    fn thinking_is_a_message_of_its_own_and_never_an_answer() {
        let thinking = |text: &str| json!({"type": "thinking", "thinking": text});
        let call = json!({"type": "toolCall", "id": "c1", "name": "read", "arguments": {}});
        let answers = [
            json!([thinking("Let me analyze."), {"type": "text", "text": "Here."}]),
            json!([thinking("I need the file."), call]),
            // Stopped before the answer.
            json!([thinking("Hmm.")]),
            json!([thinking("  "), {"type": "text", "text": "Done."}]),
        ];
        let lines = answers.map(|content| {
            let message = json!({"role": "assistant", "model": "m", "content": content});
            json!({"type": "message", "timestamp": "2025-12-01T10:00:00Z", "message": message})
                .to_string()
        });
        let session = read_piagent(&lines.each_ref().map(String::as_str));

        let read: Vec<_> = session
            .messages
            .iter()
            .map(|m| {
                assert!(m.timestamp.is_some());
                let author = m.author.as_deref().unwrap();
                (author, m.content.as_str(), m.tool_calls.len())
            })
            .collect();
        let expected = [
            ("reasoning", "Let me analyze.", 0),
            ("m", "Here.", 0),
            ("reasoning", "I need the file.", 0),
            ("m", "", 1),
            ("reasoning", "Hmm.", 0),
            ("m", "Done.", 0),
        ];
        assert_eq!(read, expected);

        // Pi gets it back as thinking.
        let readback = read_entries(&entries_of(&session));
        let written: Vec<_> = readback
            .messages
            .iter()
            .map(|m| (m.author.as_deref().unwrap(), m.content.as_str()))
            .collect();
        assert_eq!(
            written,
            expected.map(|(author, content, _)| (author, content))
        );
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
        let warnings = read_warnings_from_metadata(&session.metadata);
        assert!(warnings[0].contains("Skipped 1 line(s)"), "{warnings:?}");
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

    fn message(role: MessageRole, text: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx: 0,
            role,
            content: text.to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({}),
        }
    }

    fn call(id: Option<&str>, name: &str, arguments: serde_json::Value) -> ToolCall {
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

    fn session(model: Option<&str>, messages: Vec<CanonicalMessage>) -> CanonicalSession {
        CanonicalSession {
            session_id: "source".to_string(),
            provider_slug: "claude-code".to_string(),
            workspace: Some("/data/app".into()),
            title: None,
            started_at: Some(1_700_000_000_000),
            ended_at: None,
            messages,
            metadata: json!({}),
            source_path: PathBuf::new(),
            model_name: model.map(String::from),
        }
    }

    fn entries_of(session: &CanonicalSession) -> Vec<serde_json::Value> {
        session_entries(session, "new-id", Path::new("/data/app"), "openai")
    }

    fn read_entries(entries: &[serde_json::Value]) -> CanonicalSession {
        let lines: Vec<String> = entries.iter().map(ToString::to_string).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        read_piagent(&lines)
    }

    /// The whole file, as Pi's `docs/session-format.md` describes it.
    #[test]
    fn sessions_are_written_in_version_3_of_pis_format() {
        let mut calls = message(MessageRole::Assistant, "Let me look.");
        calls.timestamp = Some(1_700_000_001_000);
        calls.author = Some("claude-opus-5-5".to_string());
        calls.tool_calls = vec![
            call(Some("t1"), "Read", json!({"file_path": "a"})),
            call(Some("t2"), "shell", json!("{\"command\": \"ls\"}")),
        ];
        let mut results = message(MessageRole::User, "Stop after this.");
        results.timestamp = Some(1_700_000_002_500);
        results.tool_results = vec![
            result(Some("t1"), "one", false),
            result(Some("t2"), "no", true),
        ];
        let original = session(
            Some("claude-opus-5-5"),
            vec![message(MessageRole::User, "Fix it"), calls, results],
        );

        let start = "2023-11-14T22:13:20Z";
        let later = "2023-11-14T22:13:22.5Z";
        let entries = entries_of(&original);
        assert_eq!(
            serde_json::Value::from(entries.clone()),
            json!([
                {"type": "session", "version": 3, "id": "new-id", "timestamp": start, "cwd": "/data/app"},
                {"type": "model_change", "id": "00000001", "parentId": null, "timestamp": start,
                 "provider": "anthropic", "modelId": "claude-opus-5-5"},
                {"type": "message", "id": "00000002", "parentId": "00000001", "timestamp": start,
                 "message": {"role": "user", "content": [{"type": "text", "text": "Fix it"}],
                             "timestamp": 1_700_000_000_000_i64}},
                {"type": "message", "id": "00000003", "parentId": "00000002",
                 "timestamp": "2023-11-14T22:13:21Z",
                 "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Let me look."},
                        {"type": "toolCall", "id": "t1", "name": "Read", "arguments": {"file_path": "a"}},
                        {"type": "toolCall", "id": "t2", "name": "shell", "arguments": {"command": "ls"}},
                    ],
                    "api": "anthropic-messages", "provider": "anthropic", "model": "claude-opus-5-5",
                    "usage": pi_usage(None), "stopReason": "toolUse",
                    "timestamp": 1_700_000_001_000_i64}},
                {"type": "message", "id": "00000004", "parentId": "00000003", "timestamp": later,
                 "message": {"role": "toolResult", "toolCallId": "t1", "toolName": "Read",
                             "content": [{"type": "text", "text": "one"}], "isError": false,
                             "timestamp": 1_700_000_002_500_i64}},
                {"type": "message", "id": "00000005", "parentId": "00000004", "timestamp": later,
                 "casr_continues": true,
                 "message": {"role": "toolResult", "toolCallId": "t2", "toolName": "shell",
                             "content": [{"type": "text", "text": "no"}], "isError": true,
                             "timestamp": 1_700_000_002_500_i64}},
                {"type": "message", "id": "00000006", "parentId": "00000005", "timestamp": later,
                 "casr_continues": true,
                 "message": {"role": "user", "content": [{"type": "text", "text": "Stop after this."}],
                             "timestamp": 1_700_000_002_500_i64}},
            ])
        );

        let readback = read_entries(&entries);
        assert_eq!(readback.session_id, "new-id");
        assert_eq!(readback.workspace, original.workspace);
        assert_eq!(readback.model_name, original.model_name);
        assert_eq!(readback.started_at, original.started_at);
        assert_eq!(readback.messages.len(), 3);
        for (read, wrote) in readback.messages.iter().zip(&original.messages) {
            assert_eq!(read.content, wrote.content);
            assert_eq!(read.author, wrote.author);
            assert_eq!(read.tool_results, wrote.tool_results);
            assert_eq!(read.tool_calls.len(), wrote.tool_calls.len());
        }
    }

    /// Entries with an ID and a parent. `text` is a prompt, unless it is JSON.
    fn tree(entries: &[(&str, Option<&str>, &str)]) -> Vec<serde_json::Value> {
        let mut lines = vec![json!({"type": "session", "version": 3, "id": "s", "cwd": "/w"})];
        for (id, parent, text) in entries {
            let mut entry = serde_json::from_str(text).unwrap_or_else(
                |_| json!({"type": "message", "message": {"role": "user", "content": text}}),
            );
            entry["id"] = json!(id);
            entry["parentId"] = json!(parent);
            lines.push(entry);
        }
        lines
    }

    fn texts(session: &CanonicalSession) -> Vec<&str> {
        session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect()
    }

    #[test]
    fn reader_follows_the_branch_pi_would_continue() {
        let label = r#"{"type": "label", "targetId": "a", "label": "x"}"#;
        for (name, entries, expected) in [
            (
                "went back twice",
                vec![
                    ("a", None, "one"),
                    ("b", Some("a"), "old"),
                    ("c", Some("a"), "older"),
                    ("d", Some("c"), "older still"),
                    ("e", Some("a"), "two"),
                ],
                vec!["one", "two"],
            ),
            (
                "back on the first branch",
                vec![
                    ("a", None, "one"),
                    ("b", Some("a"), "two"),
                    ("c", Some("a"), "old"),
                    ("d", Some("b"), "three"),
                ],
                vec!["one", "two", "three"],
            ),
            (
                "went back and did nothing yet",
                vec![
                    ("a", None, "one"),
                    ("b", Some("a"), "old"),
                    ("c", Some("a"), label),
                ],
                vec!["one"],
            ),
            (
                "started over",
                vec![("a", None, "old"), ("b", None, "one")],
                vec!["one"],
            ),
            (
                "the path leads through other entries",
                vec![
                    ("a", None, "one"),
                    ("b", Some("a"), label),
                    ("c", Some("b"), "two"),
                ],
                vec!["one", "two"],
            ),
        ] {
            let session = read_entries(&tree(&entries));
            assert_eq!(texts(&session), expected, "{name}");
            assert!(read_warnings_from_metadata(&session.metadata).is_empty());
        }
    }

    #[test]
    fn reader_keeps_everything_before_a_gap_in_the_tree() {
        for (gap, warned) in [("lost", true), ("d", true), ("b", false)] {
            let session = read_entries(&tree(&[
                ("a", None, "one"),
                ("b", Some("a"), "two"),
                ("c", Some(gap), "three"),
                ("d", Some("c"), "four"),
            ]));
            assert_eq!(texts(&session), ["one", "two", "three", "four"], "{gap}");
            let warnings = read_warnings_from_metadata(&session.metadata);
            assert_eq!(warnings.len(), usize::from(warned), "{gap}: {warnings:?}");
        }
    }

    #[test]
    fn context_entries_reach_other_tools_as_context() {
        let shell = |more: &str| {
            format!(
                r#"{{"type": "message", "message": {{"role": "bashExecution",
                    "command": "ls", "output": "a.rs\n", "exitCode": 0{more}}}}}"#
            )
        };
        let (shown, hidden) = (shell(""), shell(r#", "excludeFromContext": true"#));
        let entries = tree(&[
            ("a", None, &shown),
            ("b", Some("a"), &hidden),
            (
                "c",
                Some("b"),
                r#"{"type": "custom_message", "content": "Note", "display": false}"#,
            ),
            (
                "d",
                Some("c"),
                r#"{"type": "custom_message", "content": [{"type": "text", "text": "Blocks"}]}"#,
            ),
            (
                "e",
                Some("d"),
                r#"{"type": "branch_summary", "summary": "Tried x."}"#,
            ),
            (
                "f",
                Some("e"),
                r#"{"type": "compaction", "summary": "Did y."}"#,
            ),
            (
                "g",
                Some("f"),
                r#"{"type": "custom", "data": {"content": "state"}}"#,
            ),
            ("h", Some("g"), "Go on"),
        ]);
        let mut session = read_entries(&entries);
        assert_eq!(session.title.as_deref(), Some("Go on"));
        let expected = [
            "The user ran a shell command themselves (not a request):\n$ ls\na.rs",
            "Note",
            "Blocks",
            "Summary of a part of the conversation that the user went back from:\nTried x.",
            "Summary of the conversation up to this point:\nDid y.",
            "Go on",
        ];
        assert_eq!(texts(&session), expected);

        PiAgent.translate_harness_records(&mut session, &crate::providers::claude_code::ClaudeCode);
        for (n, msg) in session.messages.iter().enumerate() {
            let is_context = n < 5;
            assert_eq!(msg.role, MessageRole::User);
            assert_eq!(crate::pipeline::is_synthetic_context(msg), is_context);
            assert_eq!(msg.content.starts_with("<system-reminder>"), is_context);
            assert!(msg.content.contains(expected[n]));
        }
    }

    #[test]
    fn reader_applies_context_edits() {
        let edit = |target: &str, replacement: &str| {
            format!(
                r#"{{"type": "context_edit", "targetId": "{target}", "replacement": {replacement}}}"#
            )
        };
        let edits = [
            edit("a", r#"{"content": "one, changed"}"#),
            edit("b", "null"),
            edit("c", "null"),
            edit("d", "null"),
        ];
        let entries = tree(&[
            ("a", None, "one"),
            ("b", Some("a"), "secret prompt"),
            (
                "c",
                Some("b"),
                r#"{"type": "message", "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "secret answer"},
                    {"type": "toolCall", "id": "t", "name": "Read", "arguments": {}}]}}"#,
            ),
            (
                "d",
                Some("c"),
                r#"{"type": "message", "message": {"role": "toolResult", "toolCallId": "t",
                    "content": [{"type": "text", "text": "secret result"}]}}"#,
            ),
            ("e", Some("d"), &edits[0]),
            ("f", Some("e"), &edits[1]),
            ("g", Some("f"), &edits[2]),
            ("h", Some("g"), &edits[3]),
        ]);
        let session = read_entries(&entries);
        assert_eq!(texts(&session), ["one, changed", "", ""]);
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(session.messages[2].tool_results.len(), 1);
        assert!(!format!("{session:?}").contains("secret"));
    }

    #[test]
    fn reader_takes_the_name_the_user_gave_last() {
        let name = |name: &str| format!(r#"{{"type": "session_info", "name": "{name}"}}"#);
        for (names, title) in [
            (["First", " Parser work "], "Parser work"),
            (["First", ""], "Prompt"),
        ] {
            let names = names.map(name);
            let session = read_entries(&tree(&[
                ("a", None, "Prompt"),
                ("b", Some("a"), &names[0]),
                ("c", Some("b"), &names[1]),
            ]));
            assert_eq!(session.title.as_deref(), Some(title));
        }
    }

    #[test]
    fn models_are_named_as_in_pi() {
        for (name, expected) in [
            (
                "claude-opus-5-5",
                Some(("anthropic", "anthropic-messages", "claude-opus-5-5")),
            ),
            (
                "anthropic/claude-haiku-5-5",
                Some(("anthropic", "anthropic-messages", "claude-haiku-5-5")),
            ),
            (
                "gpt-6.2-sol",
                Some(("openai", "openai-responses", "gpt-6.2-sol")),
            ),
            ("o3", Some(("openai", "openai-responses", "o3"))),
            (
                "models/gemini-4-neon",
                Some(("google", "google-generative-ai", "gemini-4-neon")),
            ),
            ("grok-4.7", Some(("xai", "openai-responses", "grok-4.7"))),
            ("gpt-oss:20b", None),
            ("qwen3.5:4b", None),
            ("", None),
        ] {
            let expected = expected.map(|(provider, api, id)| PiModel::new(provider, api, id));
            assert_eq!(PiModel::from_name(name, "openai"), expected, "{name}");
        }
        let codex = PiModel::from_name("gpt-6.2-sol", "openai-codex").unwrap();
        assert_eq!(codex.provider, "openai-codex");
        assert_eq!(codex.api, "openai-codex-responses");

        for (default_provider, source, expected) in [
            (None, "claude-code", "openai"),
            (None, "codex", "openai-codex"),
            (Some("ollama"), "codex", "openai-codex"),
            (Some("openai"), "codex", "openai"),
            (Some("openai-codex"), "opencode", "openai-codex"),
        ] {
            assert_eq!(
                openai_provider(default_provider, source),
                expected,
                "{default_provider:?}, {source}"
            );
        }
    }

    /// Pi opens a session with the model of the last answer, and warns about
    /// `undefined/undefined` if that answer names none.
    #[test]
    fn every_answer_names_a_model() {
        let models = |session: &CanonicalSession| -> Vec<[String; 2]> {
            entries_of(session)
                .iter()
                .filter(|entry| entry["message"]["role"] == "assistant")
                .map(|entry| {
                    assert!(entry["message"]["api"].is_string());
                    ["provider", "model"]
                        .map(|name| entry["message"][name].as_str().unwrap().to_string())
                })
                .collect()
        };
        let answer = |author: Option<&str>| {
            let mut answer = message(MessageRole::Assistant, "Hi");
            answer.author = author.map(String::from);
            answer
        };
        let answers = vec![
            answer(None),
            answer(Some("reasoning")),
            answer(Some("qwen3.5:4b")),
            answer(Some("gemini-4-neon")),
        ];

        let known = session(Some("claude-opus-5-5"), answers.clone());
        let claude = ["anthropic", "claude-opus-5-5"];
        let named = [["unknown", "qwen3.5:4b"], ["google", "gemini-4-neon"]];
        assert_eq!(models(&known), [claude, claude, named[0], named[1]]);
        for (model, shown) in [(None, "unknown"), (Some("my-model"), "my-model")] {
            let session = session(model, answers.clone());
            let unknown = ["unknown", shown];
            assert_eq!(models(&session), [unknown, unknown, named[0], named[1]]);
            let changes = |entry: &serde_json::Value| entry["type"] == "model_change";
            assert!(!entries_of(&session).iter().any(changes), "{model:?}");
        }

        // The placeholder isn't taken for a model.
        let readback = read_entries(&entries_of(&session(None, vec![answer(None)])));
        assert_eq!(readback.messages[0].author, None);
        assert_eq!(readback.model_name, None);

        // A session of Pi keeps the provider and API it has.
        let mut own = answer(Some("qwen3.5:4b"));
        own.extra = json!({"message": {
            "provider": "ollama", "api": "openai-completions", "model": "qwen3.5:4b"}});
        let entries = entries_of(&session(Some("qwen3.5:4b"), vec![own]));
        assert_eq!(entries[1]["provider"], "ollama");
        assert_eq!(entries[2]["message"]["provider"], "ollama");
        assert_eq!(entries[2]["message"]["api"], "openai-completions");
    }

    /// Pi leaves out messages with other roles, and a `toolResult` without its
    /// call breaks the history.
    #[test]
    fn text_gets_a_role_pi_sends_to_the_model() {
        for (role, expected) in [
            (MessageRole::User, "user"),
            (MessageRole::System, "system"),
            (MessageRole::Tool, "user"),
            (MessageRole::Other("info".to_string()), "user"),
        ] {
            let entries = entries_of(&session(None, vec![message(role.clone(), "Text")]));
            assert_eq!(entries[1]["message"]["role"], expected, "{role:?}");
            assert!(entries[1]["message"]["content"].is_array(), "{role:?}");
        }
    }

    #[test]
    fn calls_without_an_id_get_one_that_their_results_share() {
        let mut calls = message(MessageRole::Assistant, "");
        calls.tool_calls = vec![
            call(None, "Read", json!({})),
            call(Some(""), "Write", serde_json::Value::Null),
        ];
        let mut results = message(MessageRole::Tool, "");
        results.tool_results = vec![result(None, "one", false), result(None, "two", false)];
        let entries = entries_of(&session(None, vec![calls, results]));

        let blocks = &entries[1]["message"]["content"];
        assert_eq!(blocks[1]["arguments"], json!({}));
        assert_ne!(blocks[0]["id"], blocks[1]["id"]);
        for (n, name) in ["Read", "Write"].iter().enumerate() {
            let result = &entries[2 + n]["message"];
            assert_eq!(result["toolCallId"], blocks[n]["id"]);
            assert_eq!(result["toolName"], *name);
        }
    }

    #[test]
    fn working_directories_get_the_folders_pi_looks_in() {
        for (workspace, folder) in [
            ("/data/app", "--data-app--"),
            ("/data/app/", "--data-app--"),
            ("/data/my app/a:b", "--data-my app-a-b--"),
            ("C:\\work\\app", "--C--work-app--"),
            ("/", "----"),
        ] {
            assert_eq!(workspace_folder(Path::new(workspace)), folder);
        }

        // Pi puts everything in one folder if the user chose that folder.
        let folder_with = |name: &str| {
            let variable = |asked: &str| (asked == name).then(|| PathBuf::from("/pi"));
            resolve_sessions_dir(variable, Path::new("/nobody"), Path::new("/work"))
                .folder_of(Path::new("/work"))
        };
        for (name, folder) in [
            ("PI_AGENT_HOME", "/pi/sessions/--work--"),
            ("PI_CODING_AGENT_DIR", "/pi/sessions/--work--"),
            ("PI_CODING_AGENT_SESSION_DIR", "/pi"),
        ] {
            assert_eq!(folder_with(name), Path::new(folder), "{name}");
        }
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
