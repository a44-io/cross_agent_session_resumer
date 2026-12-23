//! Gemini CLI provider: reads and writes sessions under `~/.gemini/tmp/`.
//!
//! Session files: `<project>/chats/session-<YYYY-MM-DDThh-mm>-<first 8 of id>`,
//! ending in `.jsonl`, or in `.json` in older versions.
//! Resume command: `gemini --resume <session-id>`, which looks only in the
//! folder of the project it runs in.
//!
//! ## Project folders
//!
//! Gemini CLI gives a project a short name and writes the project's path to
//! `.project_root` in the folder. Older versions named the folder after the
//! SHA-256 of the path. When Gemini CLI first runs in a project, it copies such
//! a folder to the new one, and never again after that.
//!
//! ## `.json`
//!
//! ```json
//! {
//!   "sessionId": "…",
//!   "projectHash": "…",
//!   "startTime": "…",
//!   "lastUpdated": "…",
//!   "messages": [
//!     { "id": "…", "type": "user"|"gemini", "content": "…"|[…], "timestamp": "…" }
//!   ]
//! }
//! ```
//!
//! Every version reads this, so it is what casr writes. Gemini CLI continues
//! such a session in a `.jsonl` next to it.
//!
//! ## `.jsonl`
//!
//! A log: the fields above without `messages`, then messages and changes to
//! what came before. See [`SessionFile::apply`].

use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::Context;
use tracing::{debug, info, trace};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    flatten_content, main_model, normalize_role, parse_timestamp, reindex_messages, truncate_title,
};
use crate::providers::claude_code::typed_title;
use crate::providers::{Provider, ProviderCapabilities, WriteOptions, WrittenSession, env_path};

/// Gemini CLI provider implementation.
pub struct Gemini;

/// Compute the Gemini project hash directory name from a workspace path.
///
/// Algorithm: `SHA256(absolute_workspace_path)` as lowercase hex.
///
/// Example: `/data/projects/foo` → `sha256(b"/data/projects/foo")` (64 hex chars)
pub fn project_hash(workspace: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(workspace.to_string_lossy().as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Generate a Gemini session filename from a session ID and timestamp.
///
/// Convention: `session-YYYY-MM-DDThh-mm-<uuid-prefix>.json`
/// where `<uuid-prefix>` is the first 8 chars of the session UUID.
pub fn session_filename(session_id: &str, now: &jiff::Timestamp) -> String {
    let ts = now.strftime("%Y-%m-%dT%H-%M").to_string();
    let prefix: String = session_id.chars().take(8).collect();
    format!("session-{ts}-{prefix}.json")
}

/// Find Gemini CLI's data folder.
///
/// `GEMINI_HOME` is casr's own override and wins. `GEMINI_CLI_HOME` is the one
/// Gemini CLI reads. Without either it is `~/.gemini`.
#[must_use]
pub fn gemini_home() -> Option<PathBuf> {
    static REPORT: Once = Once::new();

    let (dir, variable) = resolve_gemini_home(env_path, dirs::home_dir())?;
    REPORT.call_once(|| {
        debug!(
            dir = %dir.display(),
            variable = variable.unwrap_or("none"),
            "Gemini CLI folder"
        );
    });
    Some(dir)
}

/// The folder, and the variable that chose it.
fn resolve_gemini_home(
    variable: impl Fn(&str) -> Option<PathBuf>,
    user_home: Option<PathBuf>,
) -> Option<(PathBuf, Option<&'static str>)> {
    if let Some(dir) = variable("GEMINI_HOME") {
        return Some((dir, Some("GEMINI_HOME")));
    }
    // This one stands in for the home folder, not for `.gemini`.
    let (home, name) = match variable("GEMINI_CLI_HOME") {
        Some(home) => (home, Some("GEMINI_CLI_HOME")),
        None => (user_home?, None),
    };
    Some((home.join(".gemini"), name))
}

/// The file in a project's folder that holds the project's path.
const PROJECT_ROOT_FILE: &str = ".project_root";

/// The path of the project that a folder in `tmp` belongs to, if it says so.
fn project_root(folder: &Path) -> Option<PathBuf> {
    let root = std::fs::read_to_string(folder.join(PROJECT_ROOT_FILE)).ok()?;
    let root = root.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// Whether a text is a [`project_hash`], going by its form.
fn is_project_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a session file is in the folder of a project with one of these
/// paths. `None` if the folder doesn't tell.
#[must_use]
pub fn is_session_of(session_file: &Path, workspaces: &[PathBuf]) -> Option<bool> {
    // <folder>/chats/<file>
    let folder = session_file.parent()?.parent()?;
    if let Some(root) = project_root(folder) {
        return Some(workspaces.contains(&root));
    }
    let name = folder.file_name()?.to_str()?;
    is_project_hash(name).then(|| workspaces.iter().any(|ws| project_hash(ws) == name))
}

/// The folder in `tmp` where Gemini CLI looks for the sessions of a project.
fn project_folder(tmp: &Path, workspace: &Path) -> PathBuf {
    let named = std::fs::read_dir(tmp)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|folder| project_root(folder).is_some_and(|root| root == workspace));
    let used_before = named.is_some();
    // Gemini CLI takes over the sessions in this one when it first runs in the
    // project. Older versions use it as it is.
    let folder = named.unwrap_or_else(|| tmp.join(project_hash(workspace)));
    debug!(
        folder = %folder.display(),
        workspace = %workspace.display(),
        used_before,
        "chose the Gemini project folder"
    );
    folder
}

impl Gemini {
    /// The folder with a folder for each project.
    fn tmp_dir() -> Option<PathBuf> {
        gemini_home().map(|h| h.join("tmp"))
    }

    /// The sessions of the project with one of these paths. `None` if there
    /// are none, but a folder doesn't tell which project it belongs to.
    #[must_use]
    pub fn list_project_sessions(&self, workspaces: &[PathBuf]) -> Option<Vec<(String, PathBuf)>> {
        let mut unclear = false;
        let files: Vec<_> = session_files(self.session_roots())
            .filter(|(_, path)| {
                let is_theirs = is_session_of(path, workspaces);
                unclear |= is_theirs.is_none();
                is_theirs == Some(true)
            })
            .collect();
        (!files.is_empty() || !unclear).then(|| current_sessions(files))
    }
}

/// The session files in these `chats` folders, each with its name without
/// `session-` and the extension. Subagents have theirs in folders below.
fn session_files(chats_dirs: Vec<PathBuf>) -> impl Iterator<Item = (String, PathBuf)> {
    chats_dirs
        .into_iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.strip_prefix("session-")?;
            let name = name
                .strip_suffix(".jsonl")
                .or_else(|| name.strip_suffix(".json"))?;
            let name = name.to_string();
            path.is_file().then_some((name, path))
        })
}

/// What tells which file of a session is the current one. Gemini CLI continues
/// a `.json` in a `.jsonl` and leaves the first where it is, and it copies the
/// folders of older versions.
fn currentness(path: &Path) -> (bool, Option<std::time::SystemTime>) {
    let changed = path.metadata().and_then(|meta| meta.modified()).ok();
    (is_log(path), changed)
}

/// The id and the current file of each session in `files`.
fn current_sessions(files: impl IntoIterator<Item = (String, PathBuf)>) -> Vec<(String, PathBuf)> {
    let mut sessions: Vec<(String, PathBuf)> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for (name, path) in files {
        let header = FileHeader::read(&path).unwrap_or_default();
        if header.is_subagent() {
            continue;
        }
        let id = header.session_id.unwrap_or(name);
        match by_id.get(&id) {
            None => {
                by_id.insert(id.clone(), sessions.len());
                sessions.push((id, path));
            }
            Some(&known) => {
                let known = &mut sessions[known].1;
                if currentness(&path) > currentness(known) {
                    *known = path;
                }
            }
        }
    }
    sessions
}

impl Provider for Gemini {
    fn name(&self) -> &str {
        "Gemini CLI"
    }

    fn slug(&self) -> &str {
        "gemini"
    }

    fn cli_alias(&self) -> &str {
        "gmi"
    }

    fn detect(&self) -> DetectionResult {
        let mut evidence = Vec::new();
        let mut installed = false;

        if which::which("gemini").is_ok() {
            evidence.push("gemini binary found in PATH".to_string());
            installed = true;
        }

        // Antigravity CLI has its data in the folder above this one.
        if let Some(tmp) = Self::tmp_dir()
            && tmp.is_dir()
        {
            evidence.push(format!("{} exists", tmp.display()));
            installed = true;
        }

        trace!(provider = "gemini", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        let Some(tmp) = Self::tmp_dir() else {
            return vec![];
        };
        if !tmp.is_dir() {
            return vec![];
        }
        // Each project's folder under tmp/ that has a chats/ folder is a root.
        std::fs::read_dir(&tmp)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let chats = entry.path().join("chats");
                chats.is_dir().then_some(chats)
            })
            .collect()
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        Some(current_sessions(session_files(self.session_roots())))
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        // The name ends with the start of the id, or is the id in files that
        // Gemini CLI didn't name.
        let id_start: String = session_id.chars().take(8).collect();
        let ending = format!("-{}", id_start.to_ascii_lowercase());

        let found = session_files(self.session_roots())
            .filter(|(name, path)| {
                name == session_id
                    || name.to_ascii_lowercase().ends_with(&ending)
                        && FileHeader::read(path).is_some_and(|header| {
                            !header.is_subagent()
                                && header.session_id.as_deref() == Some(session_id)
                        })
            })
            .map(|(_, path)| path)
            .max_by_key(|path| currentness(path))?;
        debug!(path = %found.display(), "found Gemini session");
        Some(found)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Gemini session");

        let SessionFile {
            header,
            messages: records,
            skipped_lines,
            ..
        } = SessionFile::read(path)?;
        let text = |key: &str| {
            let value = header.get(key)?.as_str()?;
            (!value.trim().is_empty()).then(|| value.to_string())
        };

        // Session-level fields.
        let session_id = text("sessionId").unwrap_or_else(|| {
            // Derive from filename: session-<uuid>.json → <uuid>
            path.file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("session-"))
                .unwrap_or("unknown")
                .to_string()
        });
        let project_hash = text("projectHash");
        let started_at = header.get("startTime").and_then(parse_timestamp);
        let mut ended_at = header.get("lastUpdated").and_then(parse_timestamp);

        let mut messages: Vec<CanonicalMessage> = Vec::new();
        // The calls that have their result in the last answer.
        let mut answered: HashSet<String> = HashSet::new();

        for (i, msg) in records.iter().enumerate() {
            // Gemini CLI writes "gemini" for answers. casr wrote "model" up to
            // version 0.5.
            let role_str = msg
                .get("type")
                .or_else(|| msg.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("user");
            let role = normalize_role(role_str);

            // Content: string or array of content parts.
            let content_val = msg.get("content");
            let text = gemini_extract_text_content(msg, content_val);
            let tool_calls = gemini_extract_tool_calls(msg, content_val);
            let mut tool_results = gemini_extract_tool_results(msg, content_val);

            // Newer versions record results twice: with the call, and in the
            // user message that sent them to the model.
            if role == MessageRole::Assistant {
                let ids = tool_results.iter().filter_map(|r| r.call_id.clone());
                answered = ids.collect();
            } else {
                tool_results
                    .retain(|r| !r.call_id.as_ref().is_some_and(|id| answered.contains(id)));
            }

            if text.trim().is_empty() && tool_calls.is_empty() && tool_results.is_empty() {
                trace!(index = i, "skipping empty Gemini message");
                continue;
            }

            // Timestamp.
            let ts = msg.get("timestamp").and_then(parse_timestamp);
            if let Some(t) = ts {
                ended_at = Some(ended_at.map_or(t, |e: i64| e.max(t)));
            }

            let author = msg
                .get("model")
                .and_then(|v| v.as_str())
                .filter(|model| role == MessageRole::Assistant && !model.is_empty())
                .map(String::from);

            messages.push(CanonicalMessage {
                idx: 0,
                role,
                content: text,
                timestamp: ts,
                author,
                tool_calls,
                tool_results,
                extra: msg.clone(),
            });
        }

        reindex_messages(&mut messages);
        let model_name = main_model(&messages);

        // Gemini CLI's own list shows the summary, too.
        let title = text("summary")
            .map(|summary| truncate_title(&summary, 100))
            .or_else(|| typed_title(&messages, is_context_record));

        let folder = path.parent().and_then(Path::parent);
        let folder_name = folder.and_then(|folder| folder.file_name()?.to_str());
        let workspace = folder.and_then(project_root).or_else(|| {
            let hash = project_hash.as_deref().into_iter().chain(folder_name);
            extract_workspace_from_messages(
                &messages,
                hash.into_iter().find(|h| is_project_hash(h)),
            )
        });

        // Metadata.
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "source".into(),
            serde_json::Value::String("gemini".to_string()),
        );
        if let Some(ref ph) = project_hash {
            metadata.insert("project_hash".into(), serde_json::Value::String(ph.clone()));
        }

        debug!(
            session_id,
            records = records.len(),
            messages = messages.len(),
            skipped_lines,
            "Gemini session parsed"
        );

        let mut session = CanonicalSession {
            session_id,
            provider_slug: "gemini".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata: serde_json::Value::Object(metadata),
            source_path: path.to_path_buf(),
            model_name,
        };
        session.warn_of_skipped_lines(skipped_lines);
        Ok(session)
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let target_session_id = uuid::Uuid::new_v4().to_string();
        let now = jiff::Timestamp::now();

        // Determine target path.
        let tmp_dir = Self::tmp_dir()
            .ok_or_else(|| anyhow::anyhow!("cannot determine Gemini tmp directory"))?;

        // Missing workspace falls back to the invoking cwd (never /tmp) so the
        // session lands in the project folder the user will resume from.
        // Gemini CLI knows a project by its path without symlinks.
        let workspace = crate::model::effective_workspace(session);
        let workspace = workspace.canonicalize().unwrap_or(workspace);
        let hash = project_hash(&workspace);
        let chats_dir = project_folder(&tmp_dir, &workspace).join("chats");
        let filename = session_filename(&target_session_id, &now);
        let target_path = chats_dir.join(&filename);

        debug!(
            target_session_id,
            target_path = %target_path.display(),
            "writing Gemini session"
        );

        // Build the Gemini JSON structure.
        let start_ts = session
            .started_at
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .unwrap_or(now);
        let start_time = format!("{start_ts:.3}");

        let updated_ts = session
            .ended_at
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .unwrap_or(now);
        let last_updated = format!("{updated_ts:.3}");

        let mut json_messages: Vec<serde_json::Value> = Vec::with_capacity(session.messages.len());

        for msg in &session.messages {
            let msg_type = gemini_message_type(msg);

            let ts = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| format!("{dt:.3}"));

            // The raw record is in the source's format. Only Gemini's own can
            // be written back as it was.
            let native = if session.provider_slug == self.slug() {
                &msg.extra
            } else {
                &serde_json::Value::Null
            };

            let mut entry = serde_json::json!({
                "type": msg_type,
                "content": gemini_message_content(msg, native),
            });
            if let Some(ref t) = ts {
                entry["timestamp"] = serde_json::Value::String(t.clone());
            }
            // A native record has its own.
            if native.is_null() {
                if !msg.tool_calls.is_empty() {
                    entry["toolCalls"] =
                        gemini_tool_calls(msg, ts.as_deref().unwrap_or(&start_time)).into();
                }
                if msg.role == MessageRole::Assistant
                    && let Some(model) = msg.model()
                {
                    entry["model"] = model.into();
                }
            }

            merge_gemini_extra_fields(&mut entry, native);
            // Gemini CLI loses messages without an id when it goes on with the
            // session in a log.
            if !entry["id"].is_string() {
                entry["id"] = uuid::Uuid::new_v4().to_string().into();
            }
            json_messages.push(entry);
        }

        let root = serde_json::json!({
            "sessionId": target_session_id,
            "projectHash": hash,
            "startTime": start_time,
            "lastUpdated": last_updated,
            "messages": json_messages,
        });

        let content_bytes = serde_json::to_string_pretty(&root)?.into_bytes();

        let outcome =
            crate::pipeline::atomic_write(&target_path, &content_bytes, opts.force, self.slug())?;

        info!(
            target_session_id,
            path = %outcome.target_path.display(),
            messages = session.messages.len(),
            "Gemini session written"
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
        format!("gemini --resume {session_id}")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::FULL
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        let before = session.messages.len();
        session.messages.retain_mut(|msg| {
            // Messages of the program to the user. The model never sees them.
            if matches!(&msg.role, MessageRole::Other(kind) if NOTICE_TYPES.contains(&kind.as_str()))
            {
                return false;
            }
            if msg.role != MessageRole::User || !msg.tool_results.is_empty() {
                return true;
            }
            let text = msg.content.trim();
            if let Some(context) = text.strip_prefix(HOOK_CONTEXT) {
                let context = context.strip_suffix("</hook_context>").unwrap_or(context);
                let notice = format!("Context from a hook:\n{}", context.trim());
                msg.content = target.render_harness_context(&HarnessContext::Notice(notice));
                msg.extra["synthetic"] = true.into();
                return true;
            }
            // The date, the system and the files. The target adds its own.
            !text.starts_with(SESSION_CONTEXT)
        });
        reindex_messages(&mut session.messages);
        debug!(
            before,
            after = session.messages.len(),
            target = target.slug(),
            "translated Gemini harness records"
        );
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn keeps_results_with_calls(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Openers of the user messages that Gemini CLI writes itself.
const SESSION_CONTEXT: &str = "<session_context>";
const HOOK_CONTEXT: &str = "<hook_context>";

/// Types of the messages that Gemini CLI shows to the user only.
const NOTICE_TYPES: [&str; 3] = ["info", "warning", "error"];

/// Whether a user message is one that Gemini CLI wrote.
fn is_context_record(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with(SESSION_CONTEXT) || text.starts_with(HOOK_CONTEXT)
}

/// The type of a message. Gemini CLI fails to show a session with any other
/// type, and passes only `user` and `gemini` on to the model.
fn gemini_message_type(msg: &CanonicalMessage) -> &str {
    match &msg.role {
        MessageRole::Assistant => "gemini",
        MessageRole::Other(kind) if NOTICE_TYPES.contains(&kind.as_str()) => kind,
        _ => "user",
    }
}

/// Whether a session file is a log (`.jsonl`) and not one object (`.json`).
fn is_log(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

/// The lines of a log that aren't empty.
fn log_lines(reader: impl BufRead) -> impl Iterator<Item = std::io::Result<Vec<u8>>> {
    reader
        .split(b'\n')
        .filter(|line| !line.as_ref().is_ok_and(|line| line.trim_ascii().is_empty()))
}

/// What a session file says about its session, for lookups.
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileHeader {
    session_id: Option<String>,
    kind: Option<String>,
}

impl FileHeader {
    fn read(path: &Path) -> Option<Self> {
        let reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
        if !is_log(path) {
            return serde_json::from_reader(reader).ok();
        }
        // It is the first line, unless that one is damaged.
        log_lines(reader)
            .map_while(Result::ok)
            .take(8)
            .filter_map(|line| serde_json::from_slice::<Self>(&line).ok())
            .find(|header| header.session_id.is_some())
    }

    /// Gemini CLI doesn't list the sessions of subagents.
    fn is_subagent(&self) -> bool {
        self.kind.as_deref() == Some("subagent")
    }
}

/// A session file, as Gemini CLI would load it.
#[derive(Default)]
struct SessionFile {
    /// Everything but the messages.
    header: serde_json::Map<String, serde_json::Value>,
    messages: Vec<serde_json::Value>,
    /// Where the message with an id is in `messages`. Only for logs.
    by_id: HashMap<String, usize>,
    skipped_lines: usize,
}

impl SessionFile {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let reader = std::io::BufReader::new(file);
        if is_log(path) {
            let log = Self::from_log(reader)
                .with_context(|| format!("failed to read {}", path.display()))?;
            anyhow::ensure!(
                !log.header.is_empty() || !log.messages.is_empty(),
                "{} has no records of a Gemini CLI session",
                path.display()
            );
            return Ok(log);
        }

        let root: serde_json::Value = serde_json::from_reader(reader)
            .with_context(|| format!("failed to parse JSON {}", path.display()))?;
        let mut file = Self::default();
        if let serde_json::Value::Object(mut header) = root {
            if let Some(serde_json::Value::Array(messages)) = header.remove("messages") {
                file.messages = messages;
            }
            file.header = header;
        }
        Ok(file)
    }

    fn from_log(reader: impl BufRead) -> std::io::Result<Self> {
        let mut log = Self::default();
        for line in log_lines(reader) {
            match serde_json::from_slice(&line?) {
                Ok(record) => log.apply(record),
                Err(_) => log.skipped_lines += 1,
            }
        }
        Ok(log)
    }

    /// Apply one record, by the rules of `createJsonlRecordAccumulator` in
    /// Gemini CLI 0.74 (`packages/core/src/services/chatRecordingService.ts`).
    fn apply(&mut self, mut record: serde_json::Value) {
        if let Some(id) = record["$rewindTo"].as_str() {
            // The message goes, too. Everything does if there is no such one.
            let kept = self.by_id.get(id).copied().unwrap_or(0);
            self.messages.truncate(kept);
            self.by_id.retain(|_, n| *n < kept);
        } else if record["$patch"].is_object() {
            self.patch(&record["$patch"]);
        } else if record["id"].is_string() {
            self.put(record);
        } else if record["$set"].is_object() {
            self.set(record["$set"].take());
        } else if record["sessionId"].is_string() {
            self.set(record);
        }
    }

    /// Add a message, or replace the one with the same id.
    fn put(&mut self, message: serde_json::Value) {
        let id = message["id"].as_str().unwrap_or_default();
        if let Some(&n) = self.by_id.get(id) {
            self.messages[n] = message;
        } else {
            self.by_id.insert(id.to_string(), self.messages.len());
            self.messages.push(message);
        }
    }

    /// Set fields of the session, of which the messages can be one.
    fn set(&mut self, fields: serde_json::Value) {
        let serde_json::Value::Object(mut fields) = fields else {
            return;
        };
        if let Some(serde_json::Value::Array(messages)) = fields.remove("messages") {
            self.messages.clear();
            self.by_id.clear();
            for message in messages.into_iter().filter(|msg| msg["id"].is_string()) {
                self.put(message);
            }
        }
        self.header.extend(fields);
    }

    /// Change, remove and reorder messages.
    fn patch(&mut self, patch: &serde_json::Value) {
        let list = |key: &str| patch[key].as_array().into_iter().flatten();

        for change in std::iter::once(patch).chain(list("updates")) {
            let id = change["id"].as_str().unwrap_or_default();
            let Some(message) = self.by_id.get(id).map(|&n| &mut self.messages[n]) else {
                continue;
            };
            if let Some(content) = change.get("content") {
                message["content"] = content.clone();
            }
            let Some(calls) = message
                .get_mut("toolCalls")
                .and_then(serde_json::Value::as_array_mut)
            else {
                continue;
            };
            for change in change["toolCalls"].as_array().into_iter().flatten() {
                if let Some(result) = change.get("result")
                    && let Some(call) = calls.iter_mut().find(|call| call["id"] == change["id"])
                {
                    call["result"] = result.clone();
                }
            }
        }

        let removed: HashSet<&str> = list("removeIds").filter_map(|id| id.as_str()).collect();
        let order = list("orderIds").filter_map(|id| id.as_str()).enumerate();
        let order: HashMap<&str, usize> = order.map(|(n, id)| (id, n)).collect();
        if removed.is_empty() && order.is_empty() {
            return;
        }
        let id = |msg: &serde_json::Value| msg["id"].as_str().unwrap_or_default().to_string();
        self.messages
            .retain(|msg| !removed.contains(id(msg).as_str()));
        // Messages that aren't named stay in front.
        self.messages
            .sort_by_key(|msg| order.get(id(msg).as_str()).copied().map(|n| n + 1));
        self.by_id = self.messages.iter().map(id).zip(0..).collect();
    }
}

fn gemini_extract_text_content(
    message: &serde_json::Value,
    content: Option<&serde_json::Value>,
) -> String {
    let extracted = match content {
        Some(value) => match value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(parts) => {
                let mut text_parts: Vec<String> = Vec::new();
                for part in parts {
                    match part {
                        serde_json::Value::String(s) => text_parts.push(s.clone()),
                        serde_json::Value::Object(obj) => {
                            let block_type = obj.get("type").and_then(|v| v.as_str());
                            if obj.get("thought").and_then(|v| v.as_bool()) == Some(true) {
                                continue;
                            }
                            if (matches!(
                                block_type,
                                Some("text") | Some("input_text") | Some("output_text")
                            ) || block_type.is_none())
                                && let Some(text) = obj.get("text").and_then(|v| v.as_str())
                            {
                                text_parts.push(text.to_string());
                            }
                        }
                        _ => {}
                    }
                }
                text_parts.join("\n")
            }
            serde_json::Value::Object(obj) => obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        },
        None => String::new(),
    };

    if !extracted.trim().is_empty() {
        return extracted;
    }

    // Gemini often stores assistant prose in `thoughts` while keeping
    // `content` empty when messages are tool-heavy. Preserve this fallback so
    // list/info metrics and cross-provider transforms don't look artificially
    // sparse.
    message
        .get("thoughts")
        .map(gemini_extract_thoughts_text)
        .unwrap_or_default()
}

fn gemini_extract_thoughts_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) => {
            let mut parts: Vec<String> = Vec::new();
            for item in items {
                match item {
                    serde_json::Value::String(s) => {
                        if !s.trim().is_empty() {
                            parts.push(s.to_string());
                        }
                    }
                    serde_json::Value::Object(obj) => {
                        let subject = obj
                            .get("subject")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let description = obj
                            .get("description")
                            .or_else(|| obj.get("text"))
                            .or_else(|| obj.get("summary"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();

                        if !subject.is_empty() && !description.is_empty() {
                            parts.push(format!("{subject}: {description}"));
                        } else if !description.is_empty() {
                            parts.push(description.to_string());
                        } else if !subject.is_empty() {
                            parts.push(subject.to_string());
                        }
                    }
                    _ => {
                        let flat = flatten_content(item);
                        if !flat.trim().is_empty() {
                            parts.push(flat);
                        }
                    }
                }
            }
            parts.join("\n\n")
        }
        serde_json::Value::Object(obj) => obj
            .get("description")
            .or_else(|| obj.get("text"))
            .or_else(|| obj.get("summary"))
            .or_else(|| obj.get("subject"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn gemini_extract_tool_calls(
    message: &serde_json::Value,
    content: Option<&serde_json::Value>,
) -> Vec<ToolCall> {
    let mut calls: Vec<ToolCall> = Vec::new();
    let has_records = message["toolCalls"]
        .as_array()
        .is_some_and(|calls| !calls.is_empty());

    if let Some(serde_json::Value::Array(parts)) = content {
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            // The call as it went to the API. `toolCalls` has it, too.
            if let Some(call) = obj.get("functionCall")
                && !has_records
            {
                calls.push(ToolCall {
                    id: call["id"].as_str().map(ToString::to_string),
                    name: call["name"].as_str().unwrap_or("unknown").to_string(),
                    arguments: call["args"].clone(),
                });
            }
            if obj.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
                continue;
            }

            calls.push(ToolCall {
                id: obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                name: obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                arguments: obj.get("input").cloned().unwrap_or(serde_json::Value::Null),
            });
        }
    }

    if let Some(tool_calls) = message.get("toolCalls").and_then(|v| v.as_array()) {
        for call in tool_calls {
            let Some(obj) = call.as_object() else {
                continue;
            };
            calls.push(ToolCall {
                id: obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                name: obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                arguments: obj.get("args").cloned().unwrap_or(serde_json::Value::Null),
            });
        }
    }

    calls
}

fn gemini_extract_tool_results(
    message: &serde_json::Value,
    content: Option<&serde_json::Value>,
) -> Vec<ToolResult> {
    let mut results: Vec<ToolResult> = Vec::new();

    if let Some(serde_json::Value::Array(parts)) = content {
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            if let Some(response) = obj.get("functionResponse") {
                results.push(ToolResult {
                    call_id: response["id"].as_str().map(ToString::to_string),
                    content: function_response_text(response),
                    is_error: is_failed_response(response),
                });
            }
            if obj.get("type").and_then(|v| v.as_str()) != Some("tool_result") {
                continue;
            }

            let content_text = obj
                .get("content")
                .map(flatten_content)
                .or_else(|| obj.get("output").map(flatten_content))
                .unwrap_or_default();

            results.push(ToolResult {
                call_id: obj
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                content: content_text,
                is_error: obj
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            });
        }
    }

    if let Some(tool_calls) = message.get("toolCalls").and_then(|v| v.as_array()) {
        for call in tool_calls {
            let Some(obj) = call.as_object() else {
                continue;
            };

            let has_result = obj.get("result").is_some() || obj.get("resultDisplay").is_some();
            if !has_result {
                continue;
            }

            let content_text = gemini_tool_call_result_text(call);
            results.push(ToolResult {
                call_id: obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string),
                content: content_text,
                is_error: obj.get("status").and_then(|v| v.as_str()) == Some("error")
                    || call
                        .pointer("/result/0/functionResponse")
                        .is_some_and(is_failed_response),
            });
        }
    }

    results
}

/// What the model got from a tool: a `functionResponse` as the Gemini API
/// takes it.
fn function_response_text(function_response: &serde_json::Value) -> String {
    let response = &function_response["response"];
    let text = response["output"].as_str().or(response["error"].as_str());
    text.map_or_else(|| response.to_string(), ToString::to_string)
}

fn is_failed_response(function_response: &serde_json::Value) -> bool {
    let response = &function_response["response"];
    response["output"].is_null() && response["error"].is_string()
}

/// The result of a call as the model got it. `resultDisplay` is the one for
/// the user, which is often only "Found 3 matching file(s)".
fn gemini_tool_call_result_text(call: &serde_json::Value) -> String {
    let display = || call["resultDisplay"].as_str().map(ToString::to_string);
    let Some(result) = call.get("result").filter(|result| !result.is_null()) else {
        return display().unwrap_or_default();
    };

    let parts = result.as_array().map_or(&[][..], Vec::as_slice);
    let texts: Vec<String> = parts
        .iter()
        .filter_map(|part| match part.get("functionResponse") {
            Some(response) => Some(function_response_text(response)),
            None => part["text"].as_str().map(ToString::to_string),
        })
        .collect();
    if !texts.is_empty() {
        return texts.join("\n");
    }

    let flat = flatten_content(result);
    if !flat.trim().is_empty() {
        return flat;
    }
    display().unwrap_or_else(|| result.to_string())
}

/// The `content` of a message: the one from its `native` Gemini record if
/// there is one, else built from the canonical message.
fn gemini_message_content(msg: &CanonicalMessage, native: &serde_json::Value) -> serde_json::Value {
    if let Some(content) = native.get("content")
        && !content.is_null()
    {
        return content.clone();
    }

    // `toolCalls` has the results of calls in the same message. The pipeline
    // leaves no others, but a session that didn't come through it can.
    let stray_results: Vec<_> = msg
        .tool_results
        .iter()
        .filter(|result| !msg.tool_calls.iter().any(|call| call.id == result.call_id))
        .collect();
    if stray_results.is_empty() {
        return serde_json::Value::String(msg.content.clone());
    }

    let mut blocks: Vec<serde_json::Value> = Vec::new();
    if !msg.content.is_empty() {
        blocks.push(serde_json::json!({
            "type": "text",
            "text": msg.content,
        }));
    }
    for tr in stray_results {
        blocks.push(serde_json::json!({
            "type": "tool_result",
            "tool_use_id": tr.call_id.as_deref().unwrap_or(""),
            "content": tr.content,
            "is_error": tr.is_error,
        }));
    }
    serde_json::Value::Array(blocks)
}

/// The `toolCalls` of a message: each call with its result, as in Gemini CLI's
/// `ToolCallRecord` (`packages/core/src/services/chatRecordingTypes.ts`).
fn gemini_tool_calls(msg: &CanonicalMessage, timestamp: &str) -> Vec<serde_json::Value> {
    msg.tool_calls
        .iter()
        .map(|call| {
            let mut record = serde_json::json!({
                "id": call.id.as_deref().unwrap_or(""),
                "name": call.name,
                "args": call.arguments,
                "status": "cancelled",
                "timestamp": timestamp,
            });
            let result = msg.tool_results.iter().find(|r| r.call_id == call.id);
            if let Some(result) = result {
                let (status, key) = if result.is_error {
                    ("error", "error")
                } else {
                    ("success", "output")
                };
                record["status"] = status.into();
                record["result"] = serde_json::json!([{
                    "functionResponse": {
                        "id": call.id.as_deref().unwrap_or(""),
                        "name": call.name,
                        "response": { key: result.content },
                    }
                }]);
            }
            record
        })
        .collect()
}

fn merge_gemini_extra_fields(entry: &mut serde_json::Value, extra: &serde_json::Value) {
    let Some(entry_obj) = entry.as_object_mut() else {
        return;
    };
    let Some(extra_obj) = extra.as_object() else {
        return;
    };

    for (k, v) in extra_obj {
        if k == "type" || k == "content" || k == "timestamp" {
            continue;
        }
        entry_obj.entry(k.clone()).or_insert_with(|| v.clone());
    }
}

/// Try to extract a workspace path from message content.
///
/// Scans the first N messages for common path patterns:
/// - `"# AGENTS.md instructions for /data/projects/foo"`
/// - `"Working directory: /path/to/project"`
/// - Any `/data/projects/X` reference
///
/// With the project's `hash`, only the path that has it counts.
fn extract_workspace_from_messages(
    messages: &[CanonicalMessage],
    hash: Option<&str>,
) -> Option<PathBuf> {
    let scan_limit = messages.len().min(50);
    if let Some(hash) = hash {
        let ends_path = |c: char| c.is_whitespace() || "\"'`()<>,;".contains(c);
        let mut seen: HashSet<&Path> = HashSet::new();
        return messages[..scan_limit]
            .iter()
            .flat_map(|msg| msg.content.split(ends_path))
            .filter(|word| word.starts_with('/'))
            .flat_map(|word| Path::new(word.trim_end_matches(['.', ':'])).ancestors())
            .find(|dir| seen.insert(dir) && project_hash(dir) == hash)
            .map(Path::to_path_buf);
    }

    for msg in &messages[..scan_limit] {
        // Look for /data/projects/ patterns (common convention).
        if let Some(idx) = msg.content.find("/data/projects/") {
            let rest = &msg.content[idx..];
            // Extract project name (next path segment after /data/projects/).
            let project_path: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ')')
                .collect();
            // Normalize to just /data/projects/<name>
            let parts: Vec<&str> = project_path.split('/').collect();
            if parts.len() >= 4 {
                let normalized = format!("/{}/{}/{}", parts[1], parts[2], parts[3]);
                return normalize_workspace_candidate(&normalized);
            }
        }
        // Look for absolute paths on common prefixes.
        for prefix in ["/home/", "/Users/", "/root/"] {
            if let Some(idx) = msg.content.find(prefix) {
                let rest = &msg.content[idx..];
                let path: String = rest
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
                    .collect();
                if path.len() > prefix.len() + 3 {
                    return normalize_workspace_candidate(&path);
                }
            }
        }
    }
    None
}

fn normalize_workspace_candidate(raw: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(raw);
    if candidate.as_os_str().is_empty() {
        return None;
    }

    if candidate.exists() && candidate.is_file() {
        return candidate
            .parent()
            .map(Path::to_path_buf)
            .or(Some(candidate));
    }

    let looks_like_file = candidate
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.contains('.') && !name.starts_with('.'));
    if looks_like_file
        && let Some(parent) = candidate.parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent.to_path_buf());
    }

    Some(candidate)
}

#[cfg(test)]
mod tests {
    use super::{
        Gemini, PROJECT_ROOT_FILE, SessionFile, current_sessions, gemini_extract_tool_results,
        gemini_message_content, gemini_message_type, gemini_tool_call_result_text,
        gemini_tool_calls, is_session_of, merge_gemini_extra_fields, normalize_workspace_candidate,
        project_folder, project_hash, resolve_gemini_home, session_filename, session_files,
    };
    use serde_json::json;
    use std::path::{Path, PathBuf};

    use crate::model::{CanonicalMessage, MessageRole, ToolCall, ToolResult};
    use crate::providers::Provider;

    #[test]
    fn the_data_folder_follows_casrs_variable_then_geminis() {
        let resolve = |set: &[(&str, &str)]| {
            let variable = |name: &str| {
                let (_, value) = set.iter().find(|(key, _)| *key == name)?;
                Some(PathBuf::from(value))
            };
            let (dir, chosen_by) = resolve_gemini_home(variable, Some("/home/me".into())).unwrap();
            (dir.to_str().unwrap().to_string(), chosen_by)
        };
        let casrs = ("GEMINI_HOME", "/casr");
        let geminis = ("GEMINI_CLI_HOME", "/cli");
        assert_eq!(resolve(&[]), ("/home/me/.gemini".into(), None));
        assert_eq!(
            resolve(&[geminis]),
            ("/cli/.gemini".into(), Some("GEMINI_CLI_HOME"))
        );
        assert_eq!(
            resolve(&[geminis, casrs]),
            ("/casr".into(), Some("GEMINI_HOME"))
        );
        assert_eq!(resolve_gemini_home(|_| None, None), None);
    }

    #[test]
    fn project_hash_matches_observed_sha256_mapping() {
        let workspace = Path::new("/data/projects/flywheel_gateway");
        let hash = project_hash(workspace);
        assert_eq!(
            hash,
            "b7da685261f0fff76430fd68dd709a693a8abac1c72c19c49f2fd1c7424c6d4e"
        );
    }

    #[test]
    fn workspace_candidate_file_path_normalizes_to_parent_dir() {
        let got = normalize_workspace_candidate("/data/projects/foo/README.md")
            .expect("workspace should normalize");
        assert_eq!(got, Path::new("/data/projects/foo"));
    }

    #[test]
    fn workspace_candidate_hidden_directory_is_preserved() {
        let got = normalize_workspace_candidate("/home/ubuntu/.config")
            .expect("workspace should normalize");
        assert_eq!(got, Path::new("/home/ubuntu/.config"));
    }

    #[test]
    fn session_filename_uses_timestamp_and_uuid_prefix() {
        let now = "2026-01-10T02:06:44Z"
            .parse::<jiff::Timestamp>()
            .expect("valid timestamp");
        let filename = session_filename("8c1890a5-eb39-4c5c-acff-93790d35dd3f", &now);
        assert_eq!(filename, "session-2026-01-10T02-06-8c1890a5.json");
    }

    #[test]
    fn message_content_prefers_extra_content_and_preserves_blocks() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "fallback".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({
                "content": [
                    {"type": "text", "text": "primary"},
                    {"type": "grounding", "source": "doc://1"}
                ]
            }),
        };

        let content = gemini_message_content(&msg, &msg.extra);
        assert_eq!(
            content,
            json!([
                {"type": "text", "text": "primary"},
                {"type": "grounding", "source": "doc://1"}
            ])
        );
        // Another tool's record: only the canonical text counts.
        assert_eq!(
            gemini_message_content(&msg, &serde_json::Value::Null),
            json!("fallback")
        );
    }

    #[test]
    fn tool_calls_are_written_with_their_results() {
        let mut msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![ToolCall {
                id: Some("call-7".to_string()),
                name: "read_file".to_string(),
                arguments: json!({"path":"README.md"}),
            }],
            tool_results: vec![ToolResult {
                call_id: Some("call-7".to_string()),
                content: "ok".to_string(),
                is_error: false,
            }],
            extra: serde_json::Value::Null,
        };

        assert_eq!(gemini_message_content(&msg, &msg.extra), json!(""));
        let records = gemini_tool_calls(&msg, "2026-01-01T00:00:00Z");
        assert_eq!(
            records,
            [json!({
                "id": "call-7",
                "name": "read_file",
                "args": {"path": "README.md"},
                "status": "success",
                "timestamp": "2026-01-01T00:00:00Z",
                "result": [{"functionResponse": {
                    "id": "call-7",
                    "name": "read_file",
                    "response": {"output": "ok"},
                }}],
            })]
        );

        // The reader gets back what was written, also for an empty output.
        for (text, is_error) in [("ok", false), ("", false), ("broken", true)] {
            msg.tool_results[0].content = text.to_string();
            msg.tool_results[0].is_error = is_error;
            let entry = json!({"toolCalls": gemini_tool_calls(&msg, "")});
            assert_eq!(gemini_extract_tool_results(&entry, None), msg.tool_results);
        }

        // Without its call, a result stays in the content.
        msg.tool_calls.clear();
        let content = gemini_message_content(&msg, &msg.extra);
        assert_eq!(content[0]["type"], "tool_result");
        assert_eq!(content[0]["tool_use_id"], "call-7");
    }

    #[test]
    fn merge_gemini_extra_fields_keeps_annotations() {
        let mut entry = json!({
            "type": "model",
            "content": "hello"
        });
        let extra = json!({
            "groundingMetadata": {"sourceCount": 2},
            "citations": [{"uri":"doc://x"}],
            "timestamp": "should-not-overwrite",
            "content": "should-not-overwrite",
            "type": "should-not-overwrite"
        });

        merge_gemini_extra_fields(&mut entry, &extra);
        assert_eq!(entry["groundingMetadata"]["sourceCount"], 2);
        assert_eq!(entry["citations"][0]["uri"], "doc://x");
        assert_eq!(entry["type"], "model");
        assert_eq!(entry["content"], "hello");
    }

    /// Gemini CLI 0.74 crashes on a session with any other type.
    #[test]
    fn only_types_that_gemini_knows_are_written() {
        for (role, expected) in [
            (MessageRole::User, "user"),
            (MessageRole::Assistant, "gemini"),
            (MessageRole::Tool, "user"),
            (MessageRole::System, "user"),
            (MessageRole::Other("reviewer".to_string()), "user"),
            (MessageRole::Other("info".to_string()), "info"),
        ] {
            let msg = CanonicalMessage {
                idx: 0,
                role,
                content: String::new(),
                timestamp: None,
                author: None,
                tool_calls: vec![],
                tool_results: vec![],
                extra: serde_json::Value::Null,
            };
            assert_eq!(gemini_message_type(&msg), expected, "{:?}", msg.role);
        }
    }

    #[test]
    fn resume_command_uses_resume_flag() {
        let provider = Gemini;
        assert_eq!(
            <Gemini as Provider>::resume_command(&provider, "abc123"),
            "gemini --resume abc123"
        );
    }

    // -----------------------------------------------------------------------
    // Reader unit tests
    // -----------------------------------------------------------------------

    use std::io::Write as _;

    /// Write JSON content to a temp file and read it back.
    fn read_gemini_json(content: &str) -> crate::model::CanonicalSession {
        let mut tmp = tempfile::NamedTempFile::with_suffix(".json").unwrap();
        tmp.write_all(content.as_bytes()).unwrap();
        tmp.flush().unwrap();
        Gemini
            .read_session(tmp.path())
            .unwrap_or_else(|e| panic!("read_session failed: {e}"))
    }

    #[test]
    fn reader_basic_user_model_exchange() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-test-1",
                "startTime": "2026-01-01T00:00:00Z",
                "lastUpdated": "2026-01-01T00:05:00Z",
                "messages": [
                    {"type": "user", "content": "Hello", "timestamp": "2026-01-01T00:00:00Z"},
                    {"type": "model", "content": "Hi there", "timestamp": "2026-01-01T00:01:00Z"}
                ]
            }"#,
        );
        assert_eq!(session.session_id, "gmi-test-1");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi there");
        assert!(session.started_at.is_some());
    }

    #[test]
    fn reader_takes_the_model_of_each_answer() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "s",
                "messages": [
                    {"type": "user", "content": "Hello", "model": "ignored"},
                    {"type": "gemini", "content": "Hi", "model": "gemini-4-neon"},
                    {"type": "gemini", "content": "More", "model": ""},
                    {"type": "gemini", "content": "Done"}
                ]
            }"#,
        );
        let authors: Vec<_> = session
            .messages
            .iter()
            .map(|msg| msg.author.as_deref())
            .collect();
        assert_eq!(authors, [None, Some("gemini-4-neon"), None, None]);
        assert_eq!(session.model_name.as_deref(), Some("gemini-4-neon"));
    }

    #[test]
    fn reader_gemini_role_maps_to_assistant() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-role-test",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "gemini", "content": "A"}
                ]
            }"#,
        );
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
    }

    #[test]
    fn reader_array_content_blocks() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-blocks",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": [
                        {"type": "text", "text": "Main answer."},
                        {"type": "grounding", "source": "doc://ref"}
                    ]}
                ]
            }"#,
        );
        assert_eq!(session.messages[1].content, "Main answer.");
    }

    #[test]
    fn reader_falls_back_to_thoughts_when_content_empty() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-thoughts-fallback",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "gemini", "content": "", "thoughts": "Reasoned answer hidden in thoughts"}
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.messages[1].content,
            "Reasoned answer hidden in thoughts"
        );
    }

    #[test]
    fn reader_extracts_tool_blocks_while_flattening_text() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-tool-blocks",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": [
                        {"type": "text", "text": "Main answer."},
                        {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}},
                        {"type": "tool_result", "tool_use_id": "call-1", "content": "ok"}
                    ]}
                ]
            }"#,
        );
        assert_eq!(session.messages[1].content, "Main answer.");
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(session.messages[1].tool_calls[0].name, "Bash");
        assert_eq!(session.messages[1].tool_results.len(), 1);
        assert_eq!(session.messages[1].tool_results[0].content, "ok");
    }

    #[test]
    fn reader_extracts_top_level_tool_calls_and_results() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-top-toolcalls",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {
                        "type": "gemini",
                        "content": "A",
                        "toolCalls": [
                            {
                                "id": "call-1",
                                "name": "read_file",
                                "args": {"file_path": "README.md"},
                                "status": "success",
                                "resultDisplay": "file contents"
                            }
                        ]
                    }
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(session.messages[1].tool_calls[0].name, "read_file");
        assert_eq!(session.messages[1].tool_results.len(), 1);
        assert_eq!(session.messages[1].tool_results[0].content, "file contents");
    }

    #[test]
    fn reader_keeps_tool_only_messages() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-tool-only",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {
                        "type": "model",
                        "content": [
                            {"type": "tool_use", "id": "call-9", "name": "Bash", "input": {"command": "ls"}}
                        ]
                    }
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert!(session.messages[1].content.is_empty());
    }

    #[test]
    fn reader_preserves_extra_fields() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-extra",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": "A", "groundingMetadata": {"count": 3}, "citations": []}
                ]
            }"#,
        );
        assert!(session.messages[1].extra.get("groundingMetadata").is_some());
        assert!(session.messages[1].extra.get("citations").is_some());
    }

    #[test]
    fn reader_skips_empty_messages() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-empty",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": ""},
                    {"type": "model", "content": "   "},
                    {"type": "model", "content": "Valid"}
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].content, "Valid");
    }

    #[test]
    fn reader_keeps_thoughts_only_messages() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-thoughts-only",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": "", "thoughts": "Internal explanation"}
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].content, "Internal explanation");
    }

    #[test]
    fn reader_extracts_structured_thoughts_array() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-thoughts-array",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {
                        "type": "gemini",
                        "content": "",
                        "thoughts": [
                            {"subject": "Plan", "description": "Investigate parser edge cases"},
                            {"subject": "Result", "description": "Patched fallback extraction"}
                        ]
                    }
                ]
            }"#,
        );
        assert_eq!(session.messages.len(), 2);
        assert!(
            session.messages[1]
                .content
                .contains("Plan: Investigate parser edge cases")
        );
        assert!(
            session.messages[1]
                .content
                .contains("Result: Patched fallback extraction")
        );
    }

    #[test]
    fn reader_session_id_fallback_to_filename() {
        let session = read_gemini_json(
            r#"{
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": "A"}
                ]
            }"#,
        );
        // No sessionId in JSON → falls back to filename stem minus "session-" prefix.
        assert!(!session.session_id.is_empty());
    }

    #[test]
    fn reader_empty_messages_array() {
        let session = read_gemini_json(r#"{"sessionId": "gmi-empty-arr", "messages": []}"#);
        assert_eq!(session.messages.len(), 0);
    }

    #[test]
    fn reader_missing_messages_key() {
        let session = read_gemini_json(r#"{"sessionId": "gmi-no-msgs"}"#);
        assert_eq!(session.messages.len(), 0);
    }

    #[test]
    fn reader_project_hash_preserved_in_metadata() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-hash",
                "projectHash": "abc123def",
                "messages": [
                    {"type": "user", "content": "Q"},
                    {"type": "model", "content": "A"}
                ]
            }"#,
        );
        assert_eq!(session.metadata["project_hash"].as_str(), Some("abc123def"));
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-title",
                "messages": [
                    {"type": "user", "content": "Explain the architecture of this system"},
                    {"type": "model", "content": "The system uses..."}
                ]
            }"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Explain the architecture of this system")
        );
    }

    #[test]
    fn reader_timestamp_tracking() {
        let session = read_gemini_json(
            r#"{
                "sessionId": "gmi-ts",
                "startTime": "2026-01-01T00:00:00Z",
                "lastUpdated": "2026-01-01T01:00:00Z",
                "messages": [
                    {"type": "user", "content": "Q", "timestamp": "2026-01-01T00:30:00Z"},
                    {"type": "model", "content": "A", "timestamp": "2026-01-01T00:45:00Z"}
                ]
            }"#,
        );
        assert!(session.started_at.is_some());
        assert!(session.ended_at.is_some());
        // ended_at should be max of lastUpdated and message timestamps.
        assert!(session.ended_at.unwrap() >= session.started_at.unwrap());
    }

    // -----------------------------------------------------------------------
    // Writer helper unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn writer_content_plain_string_without_extra() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::User,
            content: "Simple text".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: serde_json::Value::Null,
        };
        let content = gemini_message_content(&msg, &msg.extra);
        assert!(
            content.is_string(),
            "Gemini content without extra should be plain string"
        );
        assert_eq!(content.as_str().unwrap(), "Simple text");
    }

    // -----------------------------------------------------------------------
    // Logs (`.jsonl`)
    // -----------------------------------------------------------------------

    /// The ids of the messages that are left after these records.
    fn ids_after(records: &[serde_json::Value]) -> Vec<String> {
        let mut log = SessionFile::default();
        for record in records {
            log.apply(record.clone());
            // The index has to stay right for the records after this one.
            assert_eq!(log.by_id.len(), log.messages.len(), "{record}");
            for (id, n) in &log.by_id {
                assert_eq!(log.messages[*n]["id"], **id, "{record}");
            }
        }
        let id = |msg: &serde_json::Value| msg["id"].as_str().unwrap().to_string();
        log.messages.iter().map(id).collect()
    }

    #[test]
    fn a_log_is_read_by_geminis_rules() {
        let msg = |id: &str| json!({"id": id, "type": "user", "content": id});
        let abc = [msg("a"), msg("b"), msg("c")];
        let after = |record: serde_json::Value| ids_after(&[&abc[..], &[record]].concat());

        assert_eq!(after(msg("b")), ["a", "b", "c"], "replaced, not added");
        assert_eq!(after(json!({"$rewindTo": "b"})), ["a"]);
        assert!(after(json!({"$rewindTo": "a"})).is_empty());
        assert!(after(json!({"$rewindTo": "unknown"})).is_empty());
        assert_eq!(after(json!({"$patch": {"removeIds": ["b"]}})), ["a", "c"]);
        let order = json!({"$patch": {"orderIds": ["c", "unknown", "a"]}});
        assert_eq!(after(order), ["b", "c", "a"], "the others stay in front");
        let messages = json!({"$set": {"messages": [msg("x"), {"content": "no id"}]}});
        assert_eq!(after(messages), ["x"]);
        assert_eq!(after(json!({"$set": {"summary": "s"}})), ["a", "b", "c"]);
        for unknown in [json!({"$new": 1}), json!([1]), json!("a"), json!(null)] {
            assert_eq!(after(unknown), ["a", "b", "c"]);
        }

        // A message can come again after it was taken back.
        let again = [&abc[..], &[json!({"$rewindTo": "b"}), msg("c"), msg("b")]].concat();
        assert_eq!(ids_after(&again), ["a", "c", "b"]);
    }

    #[test]
    fn a_patch_changes_contents_and_results() {
        let mut log = SessionFile::default();
        let call = |id: &str| json!({"id": id, "result": "old"});
        log.apply(json!({"id": "a", "content": "one", "toolCalls": [call("t1"), call("t2")]}));
        log.apply(json!({"id": "b", "content": "two"}));
        log.apply(json!({"$patch": {"id": "b", "content": "2"}}));
        log.apply(json!({"$patch": {"updates": [
            {"id": "a", "toolCalls": [{"id": "t2", "result": "new"}, {"id": "t1"}]},
            {"id": "b", "toolCalls": [{"id": "t1", "result": "no such call"}]},
            {"id": "unknown", "content": "3"},
        ]}}));
        assert_eq!(
            log.messages,
            [
                json!({"id": "a", "content": "one", "toolCalls": [
                    {"id": "t1", "result": "old"}, {"id": "t2", "result": "new"},
                ]}),
                json!({"id": "b", "content": "2"}),
            ]
        );
    }

    #[test]
    fn a_damaged_log_keeps_its_good_lines() {
        let log = b"{\"sessionId\": \"s\", \"projectHash\": \"h\"}\n\n\xff\xfe\n{\"id\": \"a\"}\r\n{\"id\": \"b\"";
        let log = SessionFile::from_log(&log[..]).unwrap();
        assert_eq!(log.header["sessionId"], "s");
        assert_eq!(log.messages, [json!({"id": "a"})]);
        assert_eq!(log.skipped_lines, 2);
    }

    #[test]
    fn a_log_without_any_record_of_gemini_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-x.jsonl");
        for content in ["", "garbage\n", "{\"other\": 1}\n"] {
            std::fs::write(&path, content).unwrap();
            assert!(Gemini.read_session(&path).is_err(), "{content:?}");
        }
    }

    // -----------------------------------------------------------------------
    // Tool results, context and folders
    // -----------------------------------------------------------------------

    #[test]
    fn a_result_is_what_the_model_got() {
        let text = |call: serde_json::Value| gemini_tool_call_result_text(&call);
        let output = json!([{"functionResponse": {"response": {"output": "a.rs\nb.rs"}}}]);
        assert_eq!(
            text(json!({"resultDisplay": "Found 2 matching file(s)", "result": output})),
            "a.rs\nb.rs"
        );
        let empty = json!([{"functionResponse": {"response": {"output": ""}}}]);
        assert_eq!(text(json!({"resultDisplay": "Done", "result": empty})), "");
        let several =
            json!([{"functionResponse": {"response": {"output": "one"}}}, {"text": "two"}]);
        assert_eq!(text(json!({"result": several})), "one\ntwo");
        let other = json!([{"functionResponse": {"response": {"rows": 3}}}]);
        assert_eq!(text(json!({"result": other})), r#"{"rows":3}"#);
        assert_eq!(
            text(json!({"resultDisplay": "shown", "result": null})),
            "shown"
        );
        assert_eq!(text(json!({"resultDisplay": {"fileDiff": "…"}})), "");
    }

    /// Newer versions record calls and results a second time, in the form
    /// they went to the API.
    #[test]
    fn calls_and_results_count_once() {
        let response = |id: &str, response: serde_json::Value| json!({"functionResponse": {"id": id, "name": "read", "response": response}});
        let call =
            |id: &str| json!({"functionCall": {"id": id, "name": "read", "args": {"n": id}}});
        let session = read_gemini_json(
            &json!({"sessionId": "s", "messages": [
                {"type": "user", "content": "Q"},
                {
                    "type": "gemini",
                    "content": [{"text": "secret", "thought": true}, {"text": "A"}, call("t1")],
                    "toolCalls": [{"id": "t1", "name": "read", "args": {"n": "t1"},
                                   "result": [response("t1", json!({"output": "one"}))]}],
                },
                {"type": "user", "content": [response("t1", json!({"output": "one"}))]},
                // Only in this form.
                {"type": "gemini", "content": [call("t2")]},
                {"type": "user", "content": [response("t2", json!({"error": "no"})), {"text": "More"}]},
            ]})
            .to_string(),
        );

        let summary: Vec<_> = session
            .messages
            .iter()
            .map(|msg| {
                let calls: Vec<_> = msg
                    .tool_calls
                    .iter()
                    .map(|c| c.arguments["n"].clone())
                    .collect();
                let results: Vec<_> = msg
                    .tool_results
                    .iter()
                    .map(|r| {
                        (
                            r.call_id.as_deref().unwrap(),
                            r.content.as_str(),
                            r.is_error,
                        )
                    })
                    .collect();
                (msg.content.as_str(), calls, results)
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Q", vec![], vec![]),
                ("A", vec![json!("t1")], vec![("t1", "one", false)]),
                ("", vec![json!("t2")], vec![]),
                ("More", vec![], vec![("t2", "no", true)]),
            ]
        );
    }

    #[test]
    fn the_title_is_the_summary_or_what_the_user_typed() {
        let title = |summary: &str| {
            let session = json!({"sessionId": "s", "summary": summary, "messages": [
                {"type": "user", "content": "<session_context>\nThis is the Gemini CLI."},
                {"type": "user", "content": "<hook_context>from a hook</hook_context>"},
                {"type": "user", "content": "Fix the parser"},
            ]});
            read_gemini_json(&session.to_string()).title.unwrap()
        };
        assert_eq!(title("Parser repair"), "Parser repair");
        assert_eq!(title(" "), "Fix the parser");
    }

    #[test]
    fn other_tools_get_only_what_the_model_saw_of_the_conversation() {
        let mut session = read_gemini_json(
            &json!({"sessionId": "s", "messages": [
                {"type": "user", "content": "<session_context>\nThis is the Gemini CLI."},
                {"type": "user", "content": "<hook_context>Use tabs.</hook_context>"},
                {"type": "user", "content": "Fix the parser"},
                {"type": "info", "content": "Update available"},
                {"type": "error", "content": "Quota exceeded"},
                {"type": "gemini", "content": "Done."},
            ]})
            .to_string(),
        );
        Gemini.translate_harness_records(&mut session, &crate::providers::vibe::Vibe);
        let texts: Vec<_> = session
            .messages
            .iter()
            .map(|m| (m.idx, m.content.as_str()))
            .collect();
        assert_eq!(
            texts,
            [
                (0, "Context from a hook:\nUse tabs."),
                (1, "Fix the parser"),
                (2, "Done."),
            ]
        );
    }

    #[test]
    fn the_projects_folder_is_the_one_that_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let hash_folder = tmp.join(project_hash(Path::new("/work/app")));
        assert_eq!(project_folder(tmp, Path::new("/work/app")), hash_folder);

        for (folder, root) in [("app", "/other/app\n"), ("app-1", "/work/app"), ("bin", "")] {
            std::fs::create_dir(tmp.join(folder)).unwrap();
            std::fs::write(tmp.join(folder).join(PROJECT_ROOT_FILE), root).unwrap();
        }
        assert_eq!(
            project_folder(tmp, Path::new("/work/app")),
            tmp.join("app-1")
        );

        let is_theirs = |folder: &Path| {
            is_session_of(
                &folder.join("chats/session-x.json"),
                &["/x".into(), "/work/app".into()],
            )
        };
        assert_eq!(is_theirs(&tmp.join("app-1")), Some(true));
        assert_eq!(is_theirs(&tmp.join("app")), Some(false));
        assert_eq!(is_theirs(&hash_folder), Some(true));
        assert_eq!(
            is_theirs(&tmp.join(project_hash(Path::new("/y")))),
            Some(false)
        );
        assert_eq!(is_theirs(&tmp.join("bin")), None);
    }

    #[test]
    fn the_projects_hash_tells_which_path_is_the_workspace() {
        let workspace = |hash: &str, prompt: &str| {
            let session = json!({"sessionId": "s", "projectHash": hash, "messages": [
                {"type": "user", "content": "Compare /data/projects/tool with `/data/projects/app/src/main.rs`."},
                {"type": "user", "content": prompt},
            ]});
            read_gemini_json(&session.to_string()).workspace
        };
        let hash = project_hash(Path::new("/data/projects/app"));
        assert_eq!(workspace(&hash, "Go"), Some("/data/projects/app".into()));
        // No path has this hash, so all of them are the wrong ones.
        let unknown = project_hash(Path::new("/srv/x"));
        assert_eq!(workspace(&unknown, "Go"), None);
        assert_eq!(workspace(&unknown, "See /srv/x."), Some("/srv/x".into()));
        // Nothing to check against.
        assert_eq!(workspace("abc", "Go"), Some("/data/projects/tool".into()));
    }

    #[test]
    fn a_session_in_several_files_is_listed_once() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |folder: &str, name: &str, content: &str, minute: u64| {
            let dir = tmp.path().join(folder).join("chats");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, content).unwrap();
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(minute * 60);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            path
        };
        let json = r#"{"sessionId": "one", "messages": []}"#;
        let log = r#"{"sessionId": "one", "projectHash": "h"}"#;
        file("hash", "session-1.json", json, 1);
        file("app", "session-1.json", json, 9);
        let current = file("app", "session-1.jsonl", log, 5);
        file(
            "app",
            "session-2.jsonl",
            r#"{"sessionId": "two", "kind": "subagent"}"#,
            1,
        );
        file("app", "logs.json", json, 1);
        let unnamed = file("app", "session-3.json", "{}", 1);
        file("app", "session-4.jsonl.tmp", log, 99);

        let chats = ["hash", "app"].map(|folder| tmp.path().join(folder).join("chats"));
        let mut sessions = current_sessions(session_files(chats.to_vec()));
        sessions.sort();
        assert_eq!(
            sessions,
            [("3".to_string(), unnamed), ("one".to_string(), current)]
        );
    }
}
