//! Antigravity CLI (`agy`) provider — reads conversations under
//! `~/.gemini/antigravity-cli/`.
//!
//! `agy` is Google's Antigravity CLI, the successor to the retired Gemini CLI
//! (`gmi`). The two tools **share** the `~/.gemini` parent directory, so this
//! provider is carefully disambiguated from [`crate::providers::gemini::Gemini`]:
//!
//! - `~/.gemini/tmp/<hash>/chats/session-*.json` → **gmi** (legacy Gemini CLI)
//! - `~/.gemini/antigravity-cli/conversations/<uuid>.db` → **agy** (Antigravity)
//!
//! ## On-disk layout
//!
//! - Conversation databases: `~/.gemini/antigravity-cli/conversations/<uuid>.db`
//!   — stock SQLite (`SQLite format 3`, `user_version 1`). The `<uuid>`
//!   (filename stem) is the conversation id passed to `agy --conversation
//!   <uuid>`. The DB stores the trajectory as protobuf blobs (numbers in
//!   [`schema`]). casr reads the workspace from it, and falls back to agy's
//!   own cache, `cache/conversation_metadata.json`.
//! - Clean transcript (preferred source): `~/.gemini/antigravity-cli/brain/
//!   <uuid>/.system_generated/logs/transcript.jsonl` — one JSON object per
//!   step with `step_index`, `source`, `type`, `status`, `created_at`,
//!   `content`, and optional `thinking` / `tool_calls`. agy cuts texts of more
//!   than 4 KB here and names them in `truncated_fields`. [`Restorer`] takes
//!   the whole ones from the database.
//!
//! ## Transcript step model
//!
//! | `source`         | `type`             | role                       |
//! |------------------|--------------------|----------------------------|
//! | `USER_EXPLICIT`  |                    | [`MessageRole::User`]      |
//! | `MODEL`          | `PLANNER_RESPONSE` | [`MessageRole::Assistant`] |
//! | `MODEL`          | any other          | [`MessageRole::Tool`]      |
//! | `SYSTEM`         |                    | [`MessageRole::System`]    |
//!
//! Tool calls have no ids, and their results follow in order. [`StepReader`]
//! pairs them. For another tool, `SYSTEM` steps become harness notices.
//!
//! A model step can have `thinking` and nothing else, if the user canceled it
//! or it failed. It is skipped: nobody has seen that text, and it was never an
//! answer. Next to an answer or a call, `thinking` stays in `extra`.
//!
//! User content is wrapped in `<USER_REQUEST>…</USER_REQUEST>` tags which are
//! unwrapped for the canonical title/content. `SYSTEM` housekeeping steps
//! (`CONVERSATION_HISTORY`, `EPHEMERAL_MESSAGE`) carry no useful conversation
//! content and are skipped.
//!
//! ## Resume mechanism
//!
//! `agy --conversation <uuid>`, without `--model`: `agy` then uses the model the
//! user chose in it. It ignores a model it doesn't have (anymore), so the one
//! recorded in the conversation would be no better.
//!
//! ## Write support
//!
//! Antigravity conversations are protobuf-backed trajectories that the CLI
//! creates and owns; there is no documented, supported way to synthesize a
//! resumable conversation from foreign session history. `agy` is therefore a
//! **read/resume-only** provider: [`Provider::write_session`] returns an
//! actionable error rather than writing an un-resumable stub.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::{Connection, OpenFlags};
use tracing::{debug, trace};

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, main_model, parse_timestamp,
    reindex_messages, truncate_title,
};
use crate::providers::{Provider, ProviderCapabilities, WriteOptions, WrittenSession};

/// Numbers in agy's conversation databases, whose blobs are protobuf messages
/// without a published schema. The names come from the descriptors in the agy
/// 1.5.30 binary, the numbers were checked against real conversations.
///
/// This is the only place that lists them. The generator of the test fixture
/// (`tests/antigravity_fixture_test.rs`) uses it too.
pub mod schema {
    /// `CortexTrajectoryMetadata`: `trajectory_metadata_blob.data` where `id`
    /// is `main`.
    pub mod metadata {
        /// Repeated message. The first is the folder of the conversation.
        pub const WORKSPACES: u32 = 1;
        /// In a workspace: `file://` URI of the folder.
        pub const WORKSPACE_FOLDER_URI: u32 = 1;
        /// In a workspace: `file://` URI of the git root, if there is one.
        pub const WORKSPACE_GIT_ROOT_URI: u32 = 2;
        /// In a workspace: message `{1: "owner/name", 2: remote URL}`.
        pub const WORKSPACE_REPOSITORY: u32 = 3;
        /// In a repository.
        pub const WORKSPACE_REPOSITORY_NAME: u32 = 1;
        /// `google.protobuf.Timestamp`.
        pub const CREATED_AT: u32 = 2;
        /// Only set for subagents.
        pub const PARENT_CONVERSATION_ID: u32 = 5;
        pub const ROOT_CONVERSATION_ID: u32 = 6;
        /// Repeated string: every folder, `--add-dir` ones included.
        pub const WORKSPACE_URIS: u32 = 7;
        /// Message, only set for subagents.
        pub const SUBAGENT_SPEC: u32 = 8;
        pub const NESTING_DEPTH: u32 = 17;
        pub const PROJECT_ID: u32 = 18;
    }

    /// `steps.step_type`, with the `type` the transcript has for it.
    pub mod step_type {
        pub const USER_INPUT: i64 = 14;
        pub const PLANNER_RESPONSE: i64 = 15;
        pub const ERROR_MESSAGE: i64 = 17;
        pub const CHECKPOINT: i64 = 23;
        pub const SYSTEM_MESSAGE: i64 = 101;
        /// A tool result.
        pub const GENERIC: i64 = 132;
    }

    /// `steps.status`.
    pub mod step_status {
        pub const DONE: i64 = 3;
        /// The transcript still says `DONE`, but a tool result has lost its
        /// output: only `TOOL_OUTPUT_COPY` may be left, or nothing.
        pub const CLEARED: i64 = 5;
        pub const CANCELED: i64 = 6;
        pub const ERROR: i64 = 7;
    }

    /// `steps.step_payload`.
    pub mod payload {
        /// Same as `steps.step_type`.
        pub const STEP_TYPE: u32 = 1;
        /// Same as `steps.status`.
        pub const STATUS: u32 = 4;
        /// Same as `steps.metadata`; its field 1 is the creation time.
        pub const METADATA: u32 = 5;

        /// Full text of a reply.
        pub const REPLY: [u32; 2] = [20, 1];
        /// A second copy of [`REPLY`].
        pub const REPLY_COPY: [u32; 2] = [20, 8];
        pub const THINKING: [u32; 2] = [20, 3];
        /// Repeated message: the tool calls of a step, in the order of the
        /// transcript. Cleared steps have none.
        pub const TOOL_CALLS: [u32; 2] = [20, 7];
        /// In a call.
        pub const TOOL_CALL_ID: u32 = 1;
        pub const TOOL_CALL_NAME: u32 = 2;
        /// In a call: all its arguments, as one JSON object.
        pub const TOOL_CALL_ARGUMENTS: u32 = 3;
        /// Full output of a tool.
        pub const TOOL_OUTPUT: [u32; 3] = [140, 2, 1];
        /// Where some tools keep a second copy of [`TOOL_OUTPUT`].
        pub const TOOL_OUTPUT_COPY: [u32; 6] = [140, 2, 3, 10, 3, 4];
    }
}

/// Antigravity CLI provider implementation.
pub struct Antigravity;

impl Antigravity {
    /// Root directory for the shared Gemini family data.
    /// Respects the `GEMINI_HOME` env var override (shared with the legacy
    /// Gemini CLI provider so a single override relocates both).
    ///
    /// Not `GEMINI_CLI_HOME`, which only Gemini CLI reads. agy has no variable
    /// of its own to honour: 1.6.1 keeps its conversations in `~/.gemini`
    /// whatever `ANTIGRAVITY_GEMINI_DIR` or `ANTIGRAVITY_APP_DATA_DIR` say.
    fn home_dir() -> Option<PathBuf> {
        if let Ok(home) = std::env::var("GEMINI_HOME") {
            return Some(PathBuf::from(home));
        }
        dirs::home_dir().map(|h| h.join(".gemini"))
    }

    /// The Antigravity CLI data directory: `<home>/antigravity-cli`.
    fn cli_dir() -> Option<PathBuf> {
        Self::home_dir().map(|h| h.join("antigravity-cli"))
    }

    /// The conversations directory holding `<uuid>.db` files.
    fn conversations_dir() -> Option<PathBuf> {
        Self::cli_dir().map(|d| d.join("conversations"))
    }

    /// Path to the clean transcript JSONL for a conversation uuid.
    fn transcript_path(cli_dir: &Path, uuid: &str) -> PathBuf {
        cli_dir
            .join("brain")
            .join(uuid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl")
    }

    /// Path to the conversation database file for a uuid.
    fn db_path(conversations_dir: &Path, uuid: &str) -> PathBuf {
        conversations_dir.join(format!("{uuid}.db"))
    }

    /// Enumerate `(uuid, db_path)` for every conversation database under the
    /// configured conversations directory.
    fn list_conversations() -> Vec<(String, PathBuf)> {
        let Some(conv_dir) = Self::conversations_dir() else {
            return vec![];
        };
        list_conversations_in(&conv_dir)
    }
}

/// Enumerate `(uuid, db_path)` for every `<uuid>.db` directly under `conv_dir`.
///
/// The uuid is the filename stem. Non-`.db` files (and the sibling legacy gmi
/// `tmp/.../chats/session-*.json` layout, which never lives here) are ignored,
/// which is what keeps the agy provider disjoint from the Gemini CLI provider.
fn list_conversations_in(conv_dir: &Path) -> Vec<(String, PathBuf)> {
    if !conv_dir.is_dir() {
        return vec![];
    }

    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(conv_dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        // Only `*.db` files; the uuid is the filename stem.
        if path.extension().and_then(|e| e.to_str()) != Some("db") {
            continue;
        }
        let Some(uuid) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if uuid.is_empty() {
            continue;
        }
        out.push((uuid.to_string(), path));
    }
    out
}

impl Provider for Antigravity {
    fn name(&self) -> &str {
        "Antigravity CLI"
    }

    fn slug(&self) -> &str {
        "antigravity"
    }

    fn cli_alias(&self) -> &str {
        "agy"
    }

    fn detect(&self) -> DetectionResult {
        let mut evidence = Vec::new();
        let mut installed = false;

        if which::which("agy").is_ok() {
            evidence.push("agy binary found in PATH".to_string());
            installed = true;
        }

        if let Some(cli_dir) = Self::cli_dir()
            && cli_dir.is_dir()
        {
            evidence.push(format!("{} exists", cli_dir.display()));
            installed = true;
        }

        trace!(provider = "antigravity", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        let Some(conv_dir) = Self::conversations_dir() else {
            return vec![];
        };
        if conv_dir.is_dir() {
            vec![conv_dir]
        } else {
            vec![]
        }
    }

    /// Leaves out subagents and empty conversations. `owns_session` still finds
    /// them by id.
    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let mut conversations = Self::list_conversations();
        if let Some(cli_dir) = Self::cli_dir() {
            conversations.retain(|(uuid, path)| {
                let reason = hidden_reason(path, &cli_dir, uuid);
                if let Some(reason) = reason {
                    debug!(uuid, reason, "not listing Antigravity conversation");
                }
                reason.is_none()
            });
        }
        Some(conversations)
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let conv_dir = Self::conversations_dir()?;
        if !conv_dir.is_dir() {
            return None;
        }

        // The session id is the conversation uuid == filename stem.
        let candidate = Self::db_path(&conv_dir, session_id);
        if candidate.is_file() {
            debug!(path = %candidate.display(), session_id, "found Antigravity conversation");
            return Some(candidate);
        }

        // Case-insensitive fallback (UUIDs are conventionally lowercase, but be
        // robust to user-typed mixed case).
        let lc = session_id.to_ascii_lowercase();
        for (uuid, path) in Self::list_conversations() {
            if uuid.to_ascii_lowercase() == lc {
                debug!(path = %path.display(), session_id, "found Antigravity conversation (case-insensitive)");
                return Some(path);
            }
        }
        None
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Antigravity conversation");

        // `path` is the `<uuid>.db` file. The uuid is the filename stem.
        let uuid = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| "unknown".to_string());

        // The CLI dir is the grandparent of the db (conversations/<uuid>.db).
        let cli_dir = path
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(Self::cli_dir)
            .ok_or_else(|| anyhow::anyhow!("cannot determine Antigravity CLI directory"))?;

        let transcript = Self::transcript_path(&cli_dir, &uuid);
        let db = open_db(path)
            .inspect_err(|error| {
                debug!(uuid, error = %format!("{error:#}"), "can't open the Antigravity database");
            })
            .ok();

        let mut reader = StepReader::default();
        let mut restorer = Restorer::new(db.as_ref());

        if transcript.is_file() {
            let content = std::fs::read_to_string(&transcript)
                .with_context(|| format!("failed to read transcript {}", transcript.display()))?;

            for (i, line) in content.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(mut step): Result<serde_json::Value, _> = serde_json::from_str(line) else {
                    trace!(line = i, "skipping malformed Antigravity transcript line");
                    continue;
                };

                restorer.restore(&mut step);
                reader.push(&step);
            }
        } else {
            debug!(
                transcript = %transcript.display(),
                "no transcript.jsonl found; Antigravity conversation has no readable preview"
            );
        }

        let mut messages = reader.finish();
        reindex_messages(&mut messages);
        let times = || messages.iter().filter_map(|m| m.timestamp);
        let (started_at, ended_at) = (times().min(), times().max());

        let info = conversation_info(db.as_ref(), &cli_dir, &uuid);

        // Title from the first user message (its content is already unwrapped).
        // A subagent has none: its task is a system message.
        let title = messages
            .iter()
            .find(|m| m.role == MessageRole::User)
            .map(|m| m.content.as_str())
            .or_else(|| {
                messages
                    .iter()
                    .find(|m| info.is_subagent && m.extra["type"] == "SYSTEM_MESSAGE")
                    .map(|m| unwrap_system_message(&m.content))
            })
            .map(|text| truncate_title(text, 100));

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "source".into(),
            serde_json::Value::String("antigravity".to_string()),
        );
        metadata.insert(
            "conversation_uuid".into(),
            serde_json::Value::String(uuid.clone()),
        );
        metadata.insert(
            "transcript_path".into(),
            serde_json::Value::String(transcript.to_string_lossy().into_owned()),
        );

        let model_name = main_model(&messages);
        let workspace = info.workspace();
        if let Some(parent_id) = info.parent_id {
            metadata.insert("parent_conversation_id".into(), parent_id.into());
        }
        if !info.workspace_uris.is_empty() {
            metadata.insert("workspace_uris".into(), info.workspace_uris.into());
        }
        if let Some(git_root) = info.git_root_uri.as_deref().and_then(file_uri_to_path) {
            let git_root = git_root.to_string_lossy().into_owned();
            metadata.insert("git_root".into(), git_root.into());
        }
        if let Some(repository) = info.repository {
            metadata.insert("repository".into(), repository.into());
        }

        debug!(
            session_id = uuid,
            messages = messages.len(),
            restored = restorer.restored,
            restored_bytes = restorer.restored_bytes,
            still_cut = ?restorer.still_cut,
            "Antigravity conversation parsed"
        );

        let mut session = CanonicalSession {
            session_id: uuid,
            provider_slug: "antigravity".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata: serde_json::Value::Object(metadata),
            source_path: path.to_path_buf(),
            model_name,
        };
        if let Some(warning) = restorer.warning() {
            session.add_read_warning(warning);
        }
        Ok(session)
    }

    fn write_session(
        &self,
        _session: &CanonicalSession,
        _opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        // Antigravity conversations are protobuf-backed trajectories created and
        // owned by the `agy` runtime (the `steps`/`trajectory_meta` SQLite blobs
        // plus the sibling `brain/<uuid>/` working tree). There is no supported
        // way to synthesize a *resumable* conversation from foreign session
        // history, so we refuse rather than write an un-resumable stub. The
        // pipeline doesn't get here, since it asks `check_target` first.
        self.check_target()?;
        anyhow::bail!("casr has no writer for Antigravity")
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("agy --conversation {session_id}")
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            write: false,
            notes: Some("casr can read its sessions, but not create one that agy can resume"),
            ..ProviderCapabilities::FULL
        }
    }

    /// `SYSTEM` steps tell the model something the user didn't type: messages
    /// from tasks and other agents, summaries and errors. They become
    /// [`HarnessContext::Notice`]s. The user of a subagent is the conversation
    /// that started it, so its task, the first of them, becomes the prompt.
    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        let mut has_prompt = session.messages.iter().any(|m| m.role == MessageRole::User);
        for msg in &mut session.messages {
            let text = match msg.extra["type"].as_str() {
                Some("SYSTEM_MESSAGE") => unwrap_system_message(&msg.content).to_string(),
                Some("CHECKPOINT") => format!("{CHECKPOINT_LABEL}\n{}", msg.content),
                Some("ERROR_MESSAGE") => msg.content.clone(),
                _ => continue,
            };
            msg.role = MessageRole::User;
            if !has_prompt && msg.extra["type"] == "SYSTEM_MESSAGE" {
                has_prompt = true;
                msg.content = text;
            } else {
                msg.content = target.render_harness_context(&HarnessContext::Notice(text));
                msg.extra["synthetic"] = true.into();
            }
        }
    }
}

/// Put ahead of a tool's own summary of the conversation, so that it doesn't
/// read as something the user wrote.
pub(crate) const CHECKPOINT_LABEL: &str = "Summary of the conversation up to this point:";

// ---------------------------------------------------------------------------
// Conversation database
// ---------------------------------------------------------------------------

/// What agy records about a conversation besides its steps.
#[derive(Debug, Default, PartialEq, Eq)]
struct ConversationInfo {
    /// URIs of all folders. The first is the one the conversation works in;
    /// `agy --add-dir` adds more.
    workspace_uris: Vec<String>,
    git_root_uri: Option<String>,
    /// `owner/name`. The remote URL next to it is left alone, because it can
    /// hold an access token.
    repository: Option<String>,
    /// Another conversation started this one, not the user.
    is_subagent: bool,
    parent_id: Option<String>,
}

impl ConversationInfo {
    /// Decode a `CortexTrajectoryMetadata`. `None` if it isn't protobuf.
    fn decode(blob: &[u8]) -> Option<Self> {
        use schema::metadata as field;

        let texts = |message: &[u8], path: &[u32]| -> Option<Vec<String>> {
            let texts = proto_values(message, path)?
                .into_iter()
                .filter_map(|value| String::from_utf8(value.to_vec()).ok())
                .filter(|text| !text.is_empty());
            Some(texts.collect())
        };

        let mut info = Self::default();
        if let Some(own) = proto_values(blob, &[field::WORKSPACES])?.first() {
            let first = |path: &[u32]| Some(texts(own, path)?.into_iter().next());
            info.workspace_uris
                .extend(first(&[field::WORKSPACE_FOLDER_URI])?);
            info.git_root_uri = first(&[field::WORKSPACE_GIT_ROOT_URI])?;
            info.repository = first(&[
                field::WORKSPACE_REPOSITORY,
                field::WORKSPACE_REPOSITORY_NAME,
            ])?;
        }
        for uri in texts(blob, &[field::WORKSPACE_URIS])? {
            if !info.workspace_uris.contains(&uri) {
                info.workspace_uris.push(uri);
            }
        }
        info.parent_id = texts(blob, &[field::PARENT_CONVERSATION_ID])?
            .into_iter()
            .next();
        info.is_subagent =
            info.parent_id.is_some() || !proto_values(blob, &[field::SUBAGENT_SPEC])?.is_empty();
        Some(info)
    }

    /// The same from an entry of agy's cache, which holds less.
    fn from_cache(entry: &serde_json::Value) -> Self {
        let uris = entry["summary"]["WorkspaceURIs"].as_array();
        Self {
            workspace_uris: uris
                .into_iter()
                .flatten()
                .filter_map(|uri| uri.as_str().map(ToString::to_string))
                .collect(),
            is_subagent: entry["is_internal"] == true,
            ..Self::default()
        }
    }

    fn workspace(&self) -> Option<PathBuf> {
        self.workspace_uris
            .iter()
            .find_map(|uri| file_uri_to_path(uri))
    }
}

/// Info on a conversation: from its database, or from agy's cache if the
/// database can't be read or names no folder. The cache can lag behind and
/// has no entry for some conversations. Problems never fail the read.
fn conversation_info(db: Option<&Connection>, cli_dir: &Path, uuid: &str) -> ConversationInfo {
    let from_db = db.and_then(|db| {
        read_info(db)
            .inspect_err(|error| {
                debug!(uuid, error = %format!("{error:#}"), "can't read the Antigravity database");
            })
            .ok()
    });
    let mut info = from_db.unwrap_or_default();
    let mut source = "db";
    if info.workspace().is_none() {
        let cached = ConversationInfo::from_cache(&cache_entry(cli_dir, uuid));
        source = "none";
        if cached.workspace().is_some() {
            source = "cache";
            info.workspace_uris = cached.workspace_uris;
        }
        info.is_subagent |= cached.is_subagent;
    }
    debug!(uuid, source, workspace = ?info.workspace(), "Antigravity workspace");
    info
}

/// Why a conversation is not one the user would resume, if so: `subagent`, or
/// `empty` for one that agy created on start and nobody typed into. If neither
/// the database nor the cache can tell, it counts as a normal one.
fn hidden_reason(db_path: &Path, cli_dir: &Path, uuid: &str) -> Option<&'static str> {
    let db = open_db(db_path).ok();
    let entry = std::cell::LazyCell::new(|| cache_entry(cli_dir, uuid));

    let is_subagent = db
        .as_ref()
        .and_then(|db| read_info(db).ok())
        .unwrap_or_else(|| ConversationInfo::from_cache(&entry))
        .is_subagent;
    if is_subagent {
        return Some("subagent");
    }

    let has_steps = db
        .as_ref()
        .and_then(|db| {
            db.query_row("SELECT EXISTS (SELECT 1 FROM steps)", [], |row| row.get(0))
                .ok()
        })
        .unwrap_or_else(|| entry["summary"]["NumSteps"] != 0);
    let is_empty = !has_steps && !Antigravity::transcript_path(cli_dir, uuid).is_file();
    is_empty.then_some("empty")
}

fn read_info(db: &Connection) -> anyhow::Result<ConversationInfo> {
    let blob: Vec<u8> = db.query_row(
        "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
        [],
        |row| row.get(0),
    )?;
    ConversationInfo::decode(&blob).context("the metadata is not valid protobuf")
}

/// What agy's cache has on a conversation, or null.
fn cache_entry(cli_dir: &Path, uuid: &str) -> serde_json::Value {
    let path = cli_dir.join("cache").join("conversation_metadata.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return serde_json::Value::Null;
    };
    let mut cache: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    cache
        .pointer_mut("/conversations")
        .and_then(|conversations| conversations.get_mut(uuid))
        .map(serde_json::Value::take)
        .unwrap_or_default()
}

/// Open a database for reading, without leaving files behind.
///
/// agy and OpenClaw use WAL mode. A plain read-only connection to such a
/// database creates a `-wal` and a `-shm` file and can't remove them again. If
/// there is no `-wal` file, no change is waiting in one, and the database can
/// be opened as immutable, which creates nothing.
pub(super) fn open_db(path: &Path) -> anyhow::Result<Connection> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn = if Path::new(&wal).exists() {
        Connection::open_with_flags(path, flags)?
    } else {
        let name = path.to_str().context("the path is not valid UTF-8")?;
        let uri = format!("file:{}?immutable=1", urlencoding::encode(name));
        Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?
    };
    // agy may be writing. Listing sessions should not wait long for it.
    conn.busy_timeout(std::time::Duration::from_millis(250))?;
    Ok(conn)
}

/// Puts back what agy cut out of long texts in the transcript, and counts the
/// texts that stay cut.
///
/// The field numbers in the database were found by looking, so a text from it
/// counts only if the transcript's version is exactly what agy makes of it.
struct Restorer<'a> {
    db: Option<&'a Connection>,
    restored: usize,
    restored_bytes: usize,
    still_cut: StillCut,
}

/// Texts that reach the target without their middle or end.
#[derive(Debug, Default)]
struct StillCut {
    replies: usize,
    tool_results: usize,
    tool_calls: usize,
    system_messages: usize,
}

impl<'a> Restorer<'a> {
    fn new(db: Option<&'a Connection>) -> Self {
        Self {
            db,
            restored: 0,
            restored_bytes: 0,
            still_cut: StillCut::default(),
        }
    }

    fn restore(&mut self, step: &mut serde_json::Value) {
        let fields = step["truncated_fields"].as_array();
        let fields: Vec<String> = fields
            .into_iter()
            .flatten()
            .filter_map(|field| field.as_str().map(String::from))
            .collect();
        if fields.is_empty() {
            return;
        }

        let payload = self.payload(&step["step_index"]).unwrap_or_default();
        let mut still_cut = fields;
        still_cut.retain(|field| {
            let added = if field == "tool_calls" {
                restore_arguments(step, &payload)
            } else {
                restore_text(step, field, &payload)
            };
            let index = &step["step_index"];
            let Some(added) = added else {
                debug!(step = %index, field, "the database has no matching text, so it stays cut");
                return true;
            };
            debug!(step = %index, field, added, "restored a cut Antigravity text");
            self.restored += 1;
            self.restored_bytes += added;
            false
        });
        for field in &still_cut {
            self.still_cut.count(step, field);
        }
        step["truncated_fields"] = still_cut.into();
    }

    fn payload(&self, step_index: &serde_json::Value) -> Option<Vec<u8>> {
        self.db?
            .prepare_cached("SELECT step_payload FROM steps WHERE idx = ?1")
            .and_then(|mut query| query.query_row([step_index.as_i64()], |row| row.get(0)))
            .inspect_err(|error| debug!(%step_index, %error, "can't read an Antigravity step"))
            .ok()
    }

    /// What to tell the user about the texts that stay cut.
    fn warning(&self) -> Option<String> {
        let StillCut {
            replies,
            tool_results,
            tool_calls,
            system_messages,
        } = self.still_cut;
        let parts: Vec<String> = [
            (replies, "of the assistant's replies"),
            (tool_results, "tool result(s)"),
            (tool_calls, "step(s) with tool calls"),
            (system_messages, "system message(s)"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
        (!parts.is_empty()).then(|| {
            format!(
                "Some long texts are incomplete: {}. Antigravity's transcript has only parts of \
                 them, and casr didn't find the rest in its database.",
                parts.join(", ")
            )
        })
    }
}

impl StillCut {
    fn count(&mut self, step: &serde_json::Value, field: &str) {
        let is_reply = step["type"] == "PLANNER_RESPONSE";
        match field {
            _ if is_housekeeping_type(step["type"].as_str().unwrap_or_default()) => {}
            "tool_calls" => self.tool_calls += 1,
            "content" if is_reply => self.replies += 1,
            "content" if is_tool_result(step) => self.tool_results += 1,
            "content" => self.system_messages += 1,
            // `thinking`, which is not converted.
            _ => {}
        }
    }
}

/// What agy puts where it cut a text, up to the number of bytes it left out.
const CUT_MARKER: &str = "\n<truncated ";

/// Whether `cut` is what agy makes of the text `full`: its start, a line with
/// the number of bytes left out, and its end.
fn is_cut_from(cut: &str, full: &str) -> bool {
    cut.match_indices(CUT_MARKER).any(|(at, _)| {
        let start = &cut[..at];
        let Some((left_out, end)) = cut[at + CUT_MARKER.len()..].split_once(" bytes>\n") else {
            return false;
        };
        left_out
            .parse()
            .is_ok_and(|left_out: usize| full.len().checked_sub(left_out) == Some(at + end.len()))
            && full.starts_with(start)
            && full.ends_with(end)
    })
}

/// Restore a text field of a step. Returns how many bytes that adds, or `None`
/// if the database doesn't have the text.
fn restore_text(step: &mut serde_json::Value, field: &str, payload: &[u8]) -> Option<usize> {
    use schema::payload as at;

    let paths: &[&[u32]] = match field {
        "content" if step["type"] == "PLANNER_RESPONSE" => &[&at::REPLY, &at::REPLY_COPY],
        "content" if is_tool_result(step) => &[&at::TOOL_OUTPUT, &at::TOOL_OUTPUT_COPY],
        "thinking" => &[&at::THINKING],
        _ => return None,
    };
    let cut = step[field].as_str()?;
    // The database has the times of a result somewhere else.
    let body = if is_tool_result(step) {
        strip_result_header(cut)
    } else {
        cut
    };
    let full = paths
        .iter()
        .filter_map(|path| proto_values(payload, path))
        .flatten()
        .filter_map(|value| std::str::from_utf8(value).ok())
        .find(|full| is_cut_from(body, full))?;

    let added = full.len().saturating_sub(body.len());
    let header = &cut[..cut.len() - body.len()];
    step[field] = format!("{header}{full}").into();
    Some(added)
}

/// Restore the arguments of a step's tool calls. Returns how many bytes that
/// adds, or `None` if some of them stay cut.
fn restore_arguments(step: &mut serde_json::Value, payload: &[u8]) -> Option<usize> {
    use schema::payload as at;

    let calls = step["tool_calls"].as_array_mut()?;
    let stored = proto_values(payload, &at::TOOL_CALLS)?;
    if stored.len() != calls.len() {
        return None;
    }
    let (mut added, mut is_complete) = (0, true);
    for (call, stored) in calls.iter_mut().zip(stored) {
        let first = |field| Some(*proto_values(stored, &[field])?.first()?);
        let name = call["name"].as_str().unwrap_or_default();
        let stored: serde_json::Value = first(at::TOOL_CALL_NAME)
            .filter(|stored| *stored == name.as_bytes())
            .and_then(|_| serde_json::from_slice(first(at::TOOL_CALL_ARGUMENTS)?).ok())
            .unwrap_or_default();
        for (key, argument) in call["args"].as_object_mut().into_iter().flatten() {
            let cut = argument.as_str().and_then(split_cut_argument);
            let Some((start, left_out)) = cut else {
                continue;
            };
            // The transcript has the argument as JSON, and so has its size. An
            // object in it can have its keys in another order.
            let full = &stored[key];
            let json = full.to_string();
            if json.len() == start.len() + left_out
                && (json.starts_with(start) || !full.is_string())
            {
                added += left_out;
                *argument = json.into();
            } else {
                is_complete = false;
            }
        }
    }
    is_complete.then_some(added)
}

/// The start of a cut argument and the number of bytes left out after it. Other
/// than texts, arguments lose their end.
fn split_cut_argument(argument: &str) -> Option<(&str, usize)> {
    let (start, left_out) = argument.rsplit_once(CUT_MARKER)?;
    Some((start, left_out.strip_suffix(" bytes>")?.parse().ok()?))
}

/// The path of a local `file:///…` URI.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    uri.starts_with("file:///")
        .then(|| crate::providers::cursor::parse_workspace_uri(uri))
        .flatten()
}

/// All strings, bytes or messages at `path` in a protobuf message, where every
/// step of the path but the last is a nested message. Other fields are
/// skipped. `None` if the message is cut off or not protobuf.
fn proto_values<'a>(message: &'a [u8], path: &[u32]) -> Option<Vec<&'a [u8]>> {
    let (&wanted, deeper) = path.split_first()?;
    let mut found = Vec::new();
    let mut rest = message;
    while !rest.is_empty() {
        let tag = proto_varint(&mut rest)?;
        let size = match tag & 7 {
            0 => {
                proto_varint(&mut rest)?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(proto_varint(&mut rest)?).ok()?,
            5 => 4,
            _ => return None, // Groups, which protobuf gave up long ago.
        };
        let (value, tail) = rest.split_at_checked(size)?;
        rest = tail;
        if tag & 7 == 2 && tag >> 3 == u64::from(wanted) {
            if deeper.is_empty() {
                found.push(value);
            } else {
                found.extend(proto_values(value, deeper)?);
            }
        }
    }
    Some(found)
}

fn proto_varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, tail) = rest.split_first()?;
        *rest = tail;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Map a transcript step's `source` to a canonical role.
///
/// Returns `None` for sources we don't surface as conversation turns.
fn role_for_source(source: &str) -> Option<MessageRole> {
    match source {
        "USER_EXPLICIT" | "USER" => Some(MessageRole::User),
        "MODEL" => Some(MessageRole::Assistant),
        "SYSTEM" => Some(MessageRole::System),
        _ => None,
    }
}

/// `type` values that are pure housekeeping and carry no conversation content.
fn is_housekeeping_type(step_type: &str) -> bool {
    matches!(step_type, "CONVERSATION_HISTORY" | "EPHEMERAL_MESSAGE")
}

/// Unwrap the `<USER_REQUEST>…</USER_REQUEST>` envelope agy wraps user input in,
/// and strip the trailing `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>`
/// system annotations. Returns the inner request text, trimmed.
fn unwrap_user_request(content: &str) -> String {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let after = &content[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
    }
    // No envelope — but still drop any trailing metadata/settings annotations.
    let mut text = content;
    for marker in ["<ADDITIONAL_METADATA>", "<USER_SETTINGS_CHANGE>"] {
        if let Some(idx) = text.find(marker) {
            text = &text[..idx];
        }
    }
    text.trim().to_string()
}

/// The text of a `SYSTEM_MESSAGE` step without agy's wrapper: a sentence for
/// the model, then
/// `<SYSTEM_MESSAGE>\n[Message] timestamp=… sender=… priority=… content=TEXT\n</SYSTEM_MESSAGE>`.
fn unwrap_system_message(content: &str) -> &str {
    let text = content
        .split_once("<SYSTEM_MESSAGE>\n")
        .map_or(content, |(_, text)| text)
        .trim();
    let text = text.strip_suffix("</SYSTEM_MESSAGE>").unwrap_or(text);
    let text = match text.split_once(" content=") {
        Some((fields, text)) if fields.starts_with("[Message] ") => text,
        _ => text,
    };
    text.trim()
}

/// Extract tool calls from a transcript step's `tool_calls` array, if present.
fn extract_tool_calls(step: &serde_json::Value) -> Vec<crate::model::ToolCall> {
    let Some(arr) = step.get("tool_calls").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|call| {
            let obj = call.as_object()?;
            Some(crate::model::ToolCall {
                // agy writes none so far; see `StepReader`.
                id: obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                    .map(ToString::to_string),
                name: obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                arguments: match obj.get("args") {
                    Some(serde_json::Value::Object(args)) => args
                        .iter()
                        .map(|(key, value)| (key.clone(), decode_argument(value)))
                        .collect(),
                    args => args.cloned().unwrap_or_default(),
                },
            })
        })
        .collect()
}

/// The value of an argument. agy writes each as JSON in a string: `"3"` is a
/// number, `"\"3\""` a text. Older versions have texts as they are.
fn decode_argument(argument: &serde_json::Value) -> serde_json::Value {
    let Some(json) = argument.as_str() else {
        return argument.clone();
    };
    if let Ok(value) = serde_json::from_str(json) {
        return value;
    }
    // The start of a text. The cut can be in an escape sequence, which has up
    // to six characters.
    let decode_start = |start: &str| {
        (0..6).find_map(|n| {
            let start = start.get(..start.len().checked_sub(n)?)?;
            serde_json::from_str::<String>(&format!("{start}\"")).ok()
        })
    };
    split_cut_argument(json)
        .filter(|(start, _)| start.starts_with('"'))
        .and_then(|(start, _)| Some(decode_start(start)? + &json[start.len()..]))
        .map_or_else(|| argument.clone(), Into::into)
}

/// Turns transcript steps into messages and pairs tool calls with results.
///
/// agy writes no call ids. The results follow the `PLANNER_RESPONSE` with the
/// calls, one step each and in the same order. This makes up ids, so that every
/// call has one result and every result one call, as targets expect.
#[derive(Default)]
struct StepReader {
    messages: Vec<CanonicalMessage>,
    /// Ids of the calls still waiting for a result.
    pending: VecDeque<String>,
}

impl StepReader {
    fn push(&mut self, step: &serde_json::Value) {
        if is_tool_result(step) {
            self.push_result(step);
            return;
        }
        let Some(mut msg) = step_to_message(step) else {
            return;
        };
        self.close_round(msg.timestamp);
        for (n, call) in msg.tool_calls.iter_mut().enumerate() {
            let id = call.id.get_or_insert_with(|| call_id(step, n));
            self.pending.push_back(id.clone());
        }
        self.messages.push(msg);
    }

    fn push_result(&mut self, step: &serde_json::Value) {
        let timestamp = step.get("created_at").and_then(parse_timestamp);
        let id = self
            .pending
            .pop_front()
            .unwrap_or_else(|| self.add_missing_call(step, timestamp));
        self.messages.push(CanonicalMessage {
            extra: step.clone(),
            ..tool_message(
                id,
                strip_result_header(step_text(step)).to_string(),
                step["status"] == "ERROR",
                timestamp,
            )
        });
    }

    /// Record a call for a result that has none, on the turn it belongs to.
    /// Returns its id. Current versions of agy don't need this.
    fn add_missing_call(&mut self, step: &serde_json::Value, timestamp: Option<i64>) -> String {
        let id = call_id(step, 0);
        let step_type = step["type"].as_str().unwrap_or("unknown");
        debug!(id, step_type, "Antigravity tool result without a call");
        let call = crate::model::ToolCall {
            id: Some(id.clone()),
            // Older versions name the step after the tool: `VIEW_FILE`.
            name: step_type.to_ascii_lowercase(),
            arguments: serde_json::json!({}),
        };
        let turn = self
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.role != MessageRole::Tool);
        if let Some(turn) = turn.filter(|m| m.role == MessageRole::Assistant) {
            turn.tool_calls.push(call);
        } else {
            self.messages.push(CanonicalMessage {
                idx: 0,
                role: MessageRole::Assistant,
                content: String::new(),
                timestamp,
                author: None,
                tool_calls: vec![call],
                tool_results: Vec::new(),
                extra: serde_json::Value::Null,
            });
        }
        id
    }

    /// Answer the calls that got no result, for example because the stream
    /// broke off.
    fn close_round(&mut self, timestamp: Option<i64>) {
        for id in self.pending.drain(..) {
            debug!(id, "Antigravity tool call without a result");
            self.messages.push(tool_message(
                id,
                "No result was recorded for this tool call.".to_string(),
                true,
                timestamp,
            ));
        }
    }

    fn finish(mut self) -> Vec<CanonicalMessage> {
        let last = self.messages.last().and_then(|m| m.timestamp);
        self.close_round(last);
        self.messages
    }
}

/// The id of the `n`th call of a step: the same on every read, and made only of
/// characters that Claude's API accepts.
fn call_id(step: &serde_json::Value, n: usize) -> String {
    let index = step["step_index"].as_u64().unwrap_or_default();
    format!("agy_{index}_{n}")
}

/// The model's steps are its replies (`PLANNER_RESPONSE`) and the results of
/// its tool calls: `GENERIC`, or in older versions a type for each tool.
fn is_tool_result(step: &serde_json::Value) -> bool {
    step["source"] == "MODEL"
        && step["type"]
            .as_str()
            .is_some_and(|t| t != "PLANNER_RESPONSE")
}

fn tool_message(
    call_id: String,
    content: String,
    is_error: bool,
    timestamp: Option<i64>,
) -> CanonicalMessage {
    CanonicalMessage {
        idx: 0,
        role: MessageRole::Tool,
        content: String::new(),
        timestamp,
        author: None,
        tool_calls: Vec::new(),
        tool_results: vec![crate::model::ToolResult {
            call_id: Some(call_id),
            content,
            is_error,
        }],
        extra: serde_json::Value::Null,
    }
}

/// A result without the times agy puts ahead of it:
/// `Created At: …\nCompleted At: …\n`. A background task has only the first.
fn strip_result_header(text: &str) -> &str {
    let mut rest = text;
    for label in ["Created At: ", "Completed At: "] {
        if rest.starts_with(label) {
            rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        }
    }
    rest
}

/// The text of a step. Some errors have only an `error`.
fn step_text(step: &serde_json::Value) -> &str {
    ["content", "error"]
        .iter()
        .filter_map(|key| step[*key].as_str())
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}

/// Convert a single transcript step into a [`CanonicalMessage`], or `None` if
/// the step is not a surfaceable conversation turn.
fn step_to_message(step: &serde_json::Value) -> Option<CanonicalMessage> {
    let source = step.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let role = role_for_source(source)?;

    let step_type = step.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if is_housekeeping_type(step_type) {
        return None;
    }

    let raw_content = step.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let content = match role {
        MessageRole::User => unwrap_user_request(raw_content),
        MessageRole::System => step_text(step).trim().to_string(),
        _ => raw_content.trim().to_string(),
    };

    let tool_calls = extract_tool_calls(step);
    if content.is_empty() && tool_calls.is_empty() {
        debug!(
            step = %step["step_index"],
            step_type,
            status = %step["status"],
            "skipping an Antigravity step without content"
        );
        return None;
    }

    let timestamp = step.get("created_at").and_then(parse_timestamp);
    let model = step["model"].as_str().map(String::from);
    let author = model.filter(|_| role == MessageRole::Assistant);

    Some(CanonicalMessage {
        idx: 0,
        role,
        content,
        timestamp,
        author,
        tool_calls,
        tool_results: Vec::new(),
        extra: step.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        Antigravity, ConversationInfo, conversation_info, file_uri_to_path, hidden_reason,
        is_housekeeping_type, list_conversations_in, main_model, open_db, proto_values,
        role_for_source, step_to_message, unwrap_system_message, unwrap_user_request,
    };
    use super::{Restorer, StepReader, decode_argument, is_cut_from, schema, strip_result_header};
    use crate::model::{CanonicalMessage, MessageRole};
    use crate::providers::Provider;
    use crate::providers::codex::Codex;
    use serde_json::json;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    // -----------------------------------------------------------------------
    // Tool rounds and system steps
    // -----------------------------------------------------------------------

    fn read_steps(steps: &[serde_json::Value]) -> Vec<CanonicalMessage> {
        let mut reader = StepReader::default();
        for step in steps {
            reader.push(step);
        }
        reader.finish()
    }

    /// A model step with calls to tools of these names.
    fn calls(index: u64, names: &[&str]) -> serde_json::Value {
        let calls: Vec<_> = names
            .iter()
            .map(|name| json!({"name": name, "args": {}}))
            .collect();
        json!({"step_index": index, "source": "MODEL", "type": "PLANNER_RESPONSE",
               "status": "DONE", "content": "", "tool_calls": calls})
    }

    fn result(index: u64, status: &str, text: &str) -> serde_json::Value {
        json!({"step_index": index, "source": "MODEL", "type": "GENERIC", "status": status,
               "created_at": "2026-01-01T00:00:00Z",
               "content": format!("Created At: a\nCompleted At: b\n{text}")})
    }

    /// One line per message: calls as `name=id`, results as `id:text`, `!` for
    /// errors.
    fn outline(messages: &[CanonicalMessage]) -> Vec<String> {
        messages
            .iter()
            .map(|msg| {
                let mut parts = vec![format!("{:?}", msg.role)];
                if !msg.content.is_empty() {
                    parts.push(msg.content.clone());
                }
                for call in &msg.tool_calls {
                    parts.push(format!("{}={}", call.name, call.id.as_deref().unwrap()));
                }
                for result in &msg.tool_results {
                    let id = result.call_id.as_deref().unwrap();
                    let mark = if result.is_error { "!" } else { "" };
                    parts.push(format!("{mark}{id}:{}", result.content));
                }
                parts.join(" ")
            })
            .collect()
    }

    #[test]
    fn results_are_paired_with_calls_in_order() {
        let steps = [
            calls(1, &["read", "run"]),
            result(2, "DONE", "one"),
            result(3, "ERROR", "two"),
            calls(4, &["read"]),
            result(5, "RUNNING", "three"),
        ];
        let messages = read_steps(&steps);
        assert_eq!(
            outline(&messages),
            [
                "Assistant read=agy_1_0 run=agy_1_1",
                "Tool agy_1_0:one",
                "Tool !agy_1_1:two",
                "Assistant read=agy_4_0",
                "Tool agy_4_0:three",
            ]
        );
        assert_eq!(messages[1].extra, steps[1], "the raw step keeps its times");
        assert!(messages[1].timestamp.is_some());
    }

    #[test]
    fn calls_without_a_result_are_answered() {
        let error = json!({"step_index": 3, "source": "SYSTEM", "type": "ERROR_MESSAGE",
                           "error": "The stream broke off."});
        let housekeeping = json!({"source": "SYSTEM", "type": "EPHEMERAL_MESSAGE", "content": "x"});
        let messages = read_steps(&[
            calls(0, &["read", "run"]),
            housekeeping, // not a step of its own, so the round goes on
            result(1, "DONE", "one"),
            error,
            calls(4, &["run"]),
        ]);
        let missing = "No result was recorded for this tool call.";
        assert_eq!(
            outline(&messages),
            [
                "Assistant read=agy_0_0 run=agy_0_1".to_string(),
                "Tool agy_0_0:one".to_string(),
                format!("Tool !agy_0_1:{missing}"),
                "System The stream broke off.".to_string(),
                "Assistant run=agy_4_0".to_string(),
                format!("Tool !agy_4_0:{missing}"),
            ]
        );
    }

    #[test]
    fn results_without_a_call_get_one() {
        let named = |index: u64, name: &str| json!({"step_index": index, "source": "MODEL", "type": name, "content": "ok"});
        let prompt = json!({"step_index": 5, "source": "USER_EXPLICIT", "content": "go on"});
        let messages = read_steps(&[
            calls(1, &["view_file"]),
            named(2, "VIEW_FILE"),
            named(3, "RUN_COMMAND"),
            prompt,
            named(6, "VIEW_FILE"),
        ]);
        assert_eq!(
            outline(&messages),
            [
                "Assistant view_file=agy_1_0 run_command=agy_3_0",
                "Tool agy_1_0:ok",
                "Tool agy_3_0:ok",
                "User go on",
                "Assistant view_file=agy_6_0",
                "Tool agy_6_0:ok",
            ]
        );
    }

    #[test]
    fn an_id_from_agy_is_used() {
        let step = json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                          "tool_calls": [{"id": "real", "name": "a"}, {"id": "", "name": "b"}]});
        let messages = read_steps(&[step, result(2, "DONE", "x"), result(3, "DONE", "y")]);
        assert_eq!(
            outline(&messages),
            [
                "Assistant a=real b=agy_1_1",
                "Tool real:x",
                "Tool agy_1_1:y"
            ]
        );
    }

    #[test]
    fn only_the_leading_times_are_stripped_from_a_result() {
        assert_eq!(
            strip_result_header("Created At: a\nCompleted At: b\ntext\nCreated At: c"),
            "text\nCreated At: c"
        );
        assert_eq!(strip_result_header("Created At: a\ntext"), "text");
        assert_eq!(strip_result_header("Created At: a"), "");
        assert_eq!(strip_result_header("text"), "text");
    }

    #[test]
    fn system_steps_become_notices_for_another_tool() {
        let system = |step_type: &str, content: &str| json!({"source": "SYSTEM", "type": step_type, "content": content});
        let message = system(
            "SYSTEM_MESSAGE",
            "Note.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=t content=Task done.\n</SYSTEM_MESSAGE>",
        );
        let steps = [
            message.clone(),
            system("CHECKPOINT", "Read a file."),
            system("ERROR_MESSAGE", "Broke off."),
            message,
        ];
        let translate = |prompt: Option<serde_json::Value>| {
            let steps: Vec<_> = prompt.into_iter().chain(steps.clone()).collect();
            let mut session = Antigravity
                .read_session(Path::new("/nowhere/conversations/x.db"))
                .unwrap();
            session.messages = read_steps(&steps);
            Antigravity.translate_harness_records(&mut session, &Codex);
            assert!(session.messages.iter().all(|m| m.role == MessageRole::User));
            session.messages
        };
        let is_notice = |msg: &CanonicalMessage| {
            msg.content.starts_with("<codex_internal_context") && msg.extra["synthetic"] == true
        };

        let messages = translate(Some(json!({"source": "USER_EXPLICIT", "content": "hi"})));
        assert_eq!(messages[0].content, "hi");
        assert!(messages[1..].iter().all(is_notice));
        assert!(messages[1].content.contains("\nTask done.\n"));
        assert!(!messages[1].content.contains("timestamp="));
        assert!(
            messages[2]
                .content
                .contains("Summary of the conversation up to this point:\nRead a file.")
        );

        // A subagent: its task is the prompt, later messages are not.
        let messages = translate(None);
        assert_eq!(messages[0].content, "Task done.");
        assert!(!is_notice(&messages[0]));
        assert!(messages[1..].iter().all(is_notice));
    }

    // -----------------------------------------------------------------------
    // Conversation database
    // -----------------------------------------------------------------------

    /// A string or message field. Short ones only: tag and size are one byte.
    fn proto(field: u32, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for mut number in [field as usize * 8 + 2, value.len()] {
            while number > 127 {
                out.push(u8::try_from(number % 128).unwrap() + 128);
                number /= 128;
            }
            out.push(u8::try_from(number).unwrap());
        }
        out.extend(value);
        out
    }

    /// `value` in nested messages.
    fn proto_at(path: &[u32], value: &[u8]) -> Vec<u8> {
        path.iter()
            .rev()
            .fold(value.to_vec(), |inner, field| proto(*field, &inner))
    }

    #[test]
    fn proto_values_finds_nested_and_repeated_fields() {
        let mut message = vec![9 << 3, 0xac, 0x02]; // field 9: varint 300
        message.extend([10 << 3 | 1, 1, 2, 3, 4, 5, 6, 7, 8]); // field 10: 64 bits
        message.extend([11 << 3 | 5, 1, 2, 3, 4]); // field 11: 32 bits
        message.extend(proto(1, &[proto(1, b"a"), proto(2, b"b")].concat()));
        message.extend(proto(7, b"x"));
        message.extend([0xaa, 0x01, 1, b'?']); // field 21, a tag of two bytes
        message.extend(proto(7, b"y"));

        let text = |path: &[u32]| proto_values(&message, path).expect("valid protobuf");
        assert_eq!(text(&[1, 1]), [b"a"]);
        assert_eq!(text(&[1, 2]), [b"b"]);
        assert_eq!(text(&[7]), [b"x", b"y"]);
        assert_eq!(text(&[21]), [b"?"]);
        assert!(text(&[1, 3]).is_empty());
        // Numbers have no value here, not even when they are asked for.
        assert!(text(&[9]).is_empty() && text(&[10]).is_empty());
        assert_eq!(proto_values(b"", &[1]), Some(vec![]));
    }

    #[test]
    fn proto_values_rejects_what_is_not_protobuf() {
        // Cut off anywhere inside a field, not between two.
        let message = proto(1, &proto(1, b"file:///a"));
        for end in 1..message.len() {
            assert_eq!(proto_values(&message[..end], &[1, 1]), None, "{end} bytes");
        }
        assert_eq!(proto_values(&[0xff; 12], &[1]), None, "endless varint");
        assert_eq!(proto_values(&[1 << 3 | 3], &[1]), None, "group");
        let mut huge = vec![1 << 3 | 2];
        huge.extend([0xff; 9]);
        huge.push(1);
        assert_eq!(proto_values(&huge, &[1]), None, "size beyond the end");
    }

    #[test]
    fn metadata_lists_the_own_folder_first_and_every_folder_once() {
        let own = [
            proto(1, b"file:///work/b"),
            proto(2, b"file:///work"),
            proto(
                3,
                &[proto(1, b"o/r"), proto(2, b"https://t@h/o/r")].concat(),
            ),
        ];
        let blob = [
            proto(1, &own.concat()),
            proto(1, &proto(1, b"file:///other")),
            proto(7, b"file:///work/a"),
            proto(7, b"file:///work/b"),
        ];
        assert_eq!(
            ConversationInfo::decode(&blob.concat()),
            Some(ConversationInfo {
                workspace_uris: vec!["file:///work/b".into(), "file:///work/a".into()],
                git_root_uri: Some("file:///work".into()),
                repository: Some("o/r".into()),
                is_subagent: false,
                parent_id: None,
            })
        );

        // Only the flat list, and a folder on another machine ahead of it.
        let blob = [proto(7, b"ssh://host/a"), proto(7, b"file:///work/a")].concat();
        let info = ConversationInfo::decode(&blob).unwrap();
        assert_eq!(info.workspace(), Some(PathBuf::from("/work/a")));
        assert_eq!(ConversationInfo::decode(b"").unwrap().workspace(), None);
    }

    #[test]
    fn metadata_tells_subagents_apart() {
        let decode = |blob: &[u8]| {
            let info = ConversationInfo::decode(blob).unwrap();
            (info.is_subagent, info.parent_id)
        };
        assert_eq!(decode(&proto(6, b"root")), (false, None));
        assert_eq!(decode(&proto(5, b"")), (false, None), "an empty parent");
        assert_eq!(decode(&proto(5, b"top")), (true, Some("top".into())));
        assert_eq!(decode(&proto(8, b"")), (true, None), "only the spec");
    }

    #[test]
    fn system_messages_lose_their_wrapper() {
        let wrapped = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. Note.\n\n\
             <SYSTEM_MESSAGE>\n[Message] timestamp=t sender=s priority=p content=Find a content=b.\nThen stop.\n</SYSTEM_MESSAGE>";
        assert_eq!(
            unwrap_system_message(wrapped),
            "Find a content=b.\nThen stop."
        );
        assert_eq!(
            unwrap_system_message("<SYSTEM_MESSAGE>\nset content=b\n</SYSTEM_MESSAGE>"),
            "set content=b"
        );
        assert_eq!(unwrap_system_message("plain text"), "plain text");
    }

    // -----------------------------------------------------------------------
    // Cut texts
    // -----------------------------------------------------------------------

    const FULL: &str = "The start.\nThe middle, which is löng.\nThe end.";
    const CUT: &str = "The start.\n<truncated 29 bytes>\nThe end.";

    /// A database with one step.
    fn step_db(payload: &[u8]) -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER, step_payload BLOB)")
            .unwrap();
        db.execute("INSERT INTO steps VALUES (4, ?1)", [payload])
            .unwrap();
        db
    }

    fn cut_step(kind: &str, field: &str, value: serde_json::Value) -> serde_json::Value {
        let mut step = json!({
            "step_index": 4, "source": "MODEL", "type": kind, "truncated_fields": [field],
        });
        if kind == "SYSTEM_MESSAGE" {
            step["source"] = json!("SYSTEM");
        }
        step[field] = value;
        step
    }

    #[test]
    fn a_cut_text_has_the_start_the_end_and_the_size_of_the_whole_one() {
        assert!(is_cut_from(CUT, FULL));
        for other in [
            "",
            CUT,
            "The start.\nThe middle, which is long.\nThe end.",
            "the start.\nThe middle, which is löng.\nThe end.",
            "The start.\nThe middle, which is löng.\nThe End.",
        ] {
            assert!(!is_cut_from(CUT, other), "{other}");
        }
        for not_cut in [
            FULL,
            "",
            "The start.\n<truncated 29 bytes>",
            "The start.\n<truncated many bytes>\nThe end.",
            "The start.\n<truncated 18446744073709551615 bytes>\nThe end.",
            "The start.\n<truncated 99999999999999999999 bytes>\nThe end.",
        ] {
            assert!(!is_cut_from(not_cut, FULL), "{not_cut}");
        }
        // A text about cut texts.
        assert!(is_cut_from(
            &format!("{CUT}\n<truncated 5 bytes>\n!"),
            &format!("{CUT}12345!")
        ));
    }

    #[test]
    fn cut_texts_come_back_from_the_database_if_they_fit() {
        use schema::payload as at;
        const HEADER: &str = "Created At: t\nCompleted At: t\n";
        let other = FULL.replace("start", "START");

        for (kind, field, path, header, stored, expected) in [
            (
                "PLANNER_RESPONSE",
                "content",
                &at::REPLY[..],
                "",
                FULL,
                FULL,
            ),
            (
                "PLANNER_RESPONSE",
                "content",
                &at::REPLY_COPY,
                "",
                FULL,
                FULL,
            ),
            (
                "PLANNER_RESPONSE",
                "thinking",
                &at::THINKING,
                "",
                FULL,
                FULL,
            ),
            ("GENERIC", "content", &at::TOOL_OUTPUT, HEADER, FULL, FULL),
            (
                "GENERIC",
                "content",
                &at::TOOL_OUTPUT_COPY,
                HEADER,
                FULL,
                FULL,
            ),
            // Another text, or a text in another place.
            ("GENERIC", "content", &at::TOOL_OUTPUT, HEADER, "", CUT),
            ("PLANNER_RESPONSE", "content", &at::REPLY, "", &other, CUT),
            ("PLANNER_RESPONSE", "content", &at::THINKING, "", FULL, CUT),
            ("SYSTEM_MESSAGE", "content", &at::REPLY, "", FULL, CUT),
        ] {
            let db = step_db(&proto_at(path, stored.as_bytes()));
            let mut restorer = Restorer::new(Some(&db));
            let mut step = cut_step(kind, field, json!(format!("{header}{CUT}")));
            restorer.restore(&mut step);

            assert_eq!(
                step[field],
                format!("{header}{expected}"),
                "{kind} {path:?}"
            );
            let is_whole = expected == FULL;
            assert_eq!(restorer.restored, usize::from(is_whole), "{kind} {path:?}");
            assert_eq!(restorer.warning().is_none(), is_whole, "{kind} {path:?}");
            let fields = step["truncated_fields"].as_array().unwrap();
            assert_eq!(fields.is_empty(), is_whole, "{kind} {path:?}");
        }
    }

    #[test]
    fn cut_arguments_come_back_from_the_database_if_they_fit() {
        use schema::payload as at;
        let call = |name: &str, args: &str| {
            let mut call = proto(at::TOOL_CALL_NAME, name.as_bytes());
            call.extend(proto(at::TOOL_CALL_ARGUMENTS, args.as_bytes()));
            proto_at(&at::TOOL_CALLS, &call)
        };
        let args = r#"{"Path":"a","Text":"one \"two\" three","Edits":[{"b":1,"a":2}]}"#;
        let both = [call("look", "{}"), call("write", args)].concat();
        let cut_text = "\"one \\\"t\n<truncated 11 bytes>";
        let whole = json!({
            "Path": "\"a\"",
            "Text": r#""one \"two\" three""#,
            "Edits": json!([{"b": 1, "a": 2}]).to_string(),
        });

        for (what, payload, is_whole) in [
            ("both calls", both, true),
            ("a cleared step", Vec::new(), false),
            ("one call too few", call("write", args), false),
            (
                "another tool",
                [call("look", "{}"), call("read", args)].concat(),
                false,
            ),
            (
                "another text",
                [
                    call("look", "{}"),
                    call("write", &args.replace("three", "four")),
                ]
                .concat(),
                false,
            ),
        ] {
            let db = step_db(&payload);
            let mut restorer = Restorer::new(Some(&db));
            let mut step = cut_step(
                "PLANNER_RESPONSE",
                "tool_calls",
                json!([
                    {"name": "look", "args": {}},
                    {"name": "write", "args": {
                        "Path": "\"a\"",
                        "Text": cut_text,
                        // Not in the order that casr writes them in.
                        "Edits": "[{\"b\"\n<truncated 10 bytes>",
                    }},
                ]),
            );
            restorer.restore(&mut step);
            let args = &step["tool_calls"][1]["args"];
            if is_whole {
                assert_eq!(*args, whole, "{what}");
                assert_eq!(restorer.warning(), None, "{what}");
            } else {
                assert_eq!(args["Text"], cut_text, "{what}");
                let warning = restorer.warning().expect(what);
                assert!(warning.contains(": 1 step(s) with tool calls."), "{what}");
            }
        }
    }

    #[test]
    fn the_warning_counts_the_texts_that_reach_the_target_cut() {
        let warning = |steps: &[serde_json::Value]| {
            let mut restorer = Restorer::new(None);
            for step in steps {
                restorer.restore(&mut step.clone());
            }
            restorer.warning()
        };
        assert_eq!(warning(&[json!({"content": FULL}), json!(7)]), None);
        assert_eq!(
            warning(&[
                cut_step("PLANNER_RESPONSE", "thinking", json!(CUT)),
                cut_step("CONVERSATION_HISTORY", "content", json!(CUT)),
            ]),
            None,
            "neither is converted"
        );
        assert_eq!(
            warning(&[
                cut_step("PLANNER_RESPONSE", "content", json!(CUT)),
                cut_step("PLANNER_RESPONSE", "thinking", json!(CUT)),
                cut_step("GENERIC", "content", json!(CUT)),
                cut_step("SYSTEM_MESSAGE", "content", json!(CUT)),
            ])
            .unwrap(),
            "Some long texts are incomplete: 1 of the assistant's replies, 1 tool result(s), \
             1 system message(s). Antigravity's transcript has only parts of them, and casr \
             didn't find the rest in its database."
        );
    }

    #[test]
    fn arguments_get_the_value_that_the_model_gave() {
        for (in_transcript, value) in [
            (json!(r#""a \"b\"""#), json!("a \"b\"")),
            (json!("\"3\""), json!("3")),
            (json!("3"), json!(3)),
            (json!("true"), json!(true)),
            (json!(r#"[{"a":1}]"#), json!([{"a": 1}])),
            // As older versions have them.
            (json!("/tmp/a b"), json!("/tmp/a b")),
            (json!(["a"]), json!(["a"])),
            (json!(""), json!("")),
            // Cut texts lose their quote and stay readable otherwise, even if
            // the cut is in an escape sequence.
            (
                json!("\"a\\nb\n<truncated 9 bytes>"),
                json!("a\nb\n<truncated 9 bytes>"),
            ),
            (
                json!("\"a\\nb\\\n<truncated 9 bytes>"),
                json!("a\nb\n<truncated 9 bytes>"),
            ),
            (
                json!("\"é\\u00e\n<truncated 9 bytes>"),
                json!("é\n<truncated 9 bytes>"),
            ),
            (
                json!("[{\"a\n<truncated 9 bytes>"),
                json!("[{\"a\n<truncated 9 bytes>"),
            ),
        ] {
            assert_eq!(decode_argument(&in_transcript), value, "{in_transcript}");
        }
    }

    #[test]
    fn subagents_and_empty_conversations_are_hidden() {
        let (_guard, cli_dir) = make_agy_tree(&[("one", SAMPLE_TRANSCRIPT)]);
        let path = cli_dir.join("conversations").join("one.db");
        let transcript = Antigravity::transcript_path(&cli_dir, "one");
        let reason = || hidden_reason(&path, &cli_dir, "one");
        let write = |metadata: &[u8], steps: i64| {
            let _ = std::fs::remove_file(&path);
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE trajectory_metadata_blob (id TEXT, data BLOB);
                 CREATE TABLE steps (idx INTEGER)",
            )
            .unwrap();
            db.execute(
                "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
                [metadata],
            )
            .unwrap();
            for idx in 0..steps {
                db.execute("INSERT INTO steps VALUES (?1)", [idx]).unwrap();
            }
        };

        write(&proto(6, b"root"), 2);
        assert_eq!(reason(), None);
        write(&proto(5, b"top"), 2);
        assert_eq!(reason(), Some("subagent"));
        write(&proto(6, b"root"), 0);
        assert_eq!(reason(), None, "there is a transcript to read");
        std::fs::remove_file(&transcript).unwrap();
        assert_eq!(reason(), Some("empty"));
        write(&proto(6, b"root"), 2);
        assert_eq!(reason(), None, "steps without a transcript");

        // An unreadable database: the cache decides, and if it can't either,
        // the conversation is listed.
        std::fs::write(&path, b"SQLite format 3\x00fixture").unwrap();
        let cache = cli_dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        for (entry, expected) in [
            (r#"{"two":{"is_internal":true}}"#, None),
            (r#"{"one":{"is_internal":true}}"#, Some("subagent")),
            (r#"{"one":{"summary":{"NumSteps":0}}}"#, Some("empty")),
            (r#"{"one":{"summary":{"NumSteps":4}}}"#, None),
            (r#"{"one":{}}"#, None),
        ] {
            let text = format!(r#"{{"conversations":{entry}}}"#);
            std::fs::write(cache.join("conversation_metadata.json"), text).unwrap();
            assert_eq!(reason(), expected, "{entry}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn file_uris_become_paths() {
        let path = |uri| file_uri_to_path(uri).map(|path| path.to_string_lossy().into_owned());
        assert_eq!(path("file:///a/b").as_deref(), Some("/a/b"));
        assert_eq!(path("file:///a%20b/c").as_deref(), Some("/a b/c"));
        assert_eq!(path("file:///caf%C3%A9").as_deref(), Some("/café"));
        for other in ["", "/a/b", "https://example.invalid/a", "file://host/a"] {
            assert_eq!(path(other), None, "{other}");
        }
    }

    /// A database with a metadata row, in WAL mode like agy's.
    fn write_db(path: &Path, workspace_uri: &str) -> rusqlite::Connection {
        let _ = std::fs::remove_file(path);
        let db = rusqlite::Connection::open(path).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.execute_batch("CREATE TABLE trajectory_metadata_blob (id TEXT, data BLOB)")
            .unwrap();
        db.execute(
            "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
            [proto(1, &proto(1, workspace_uri.as_bytes()))],
        )
        .unwrap();
        db
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn workspace_comes_from_the_database_then_the_cache_then_nowhere() {
        let (_guard, cli_dir) = make_agy_tree(&[("one", SAMPLE_TRANSCRIPT)]);
        let db = cli_dir.join("conversations").join("one.db");
        let workspace =
            || conversation_info(open_db(&db).ok().as_ref(), &cli_dir, "one").workspace();
        let cache = cli_dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let write_cache = |text: &str| {
            std::fs::write(cache.join("conversation_metadata.json"), text).unwrap();
        };

        assert_eq!(workspace(), None, "a stub database and no cache");
        write_cache("{ not json");
        assert_eq!(workspace(), None, "a broken cache");
        write_cache(r#"{"conversations":{"one":{"is_internal":true}}}"#);
        assert_eq!(workspace(), None, "an entry without a summary");
        write_cache(
            r#"{"conversations":{"one":{"summary":{"WorkspaceURIs":["file:///cached"]}}}}"#,
        );
        assert_eq!(workspace(), Some(PathBuf::from("/cached")));

        write_db(&db, "file:///recorded").close().unwrap();
        assert_eq!(workspace(), Some(PathBuf::from("/recorded")));
        // A database without a folder, as if a later agy moved the field.
        write_db(&db, "").close().unwrap();
        assert_eq!(workspace(), Some(PathBuf::from("/cached")));
    }

    #[test]
    fn reading_a_database_leaves_no_files_and_sees_unwritten_changes() {
        let tmp = tempfile::tempdir().unwrap();
        // Characters that mean something in an SQLite URI.
        let dir = tmp.path().join("50% of #1?");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("one.db");
        let info = || conversation_info(open_db(&path).ok().as_ref(), &dir, "one").workspace();

        // agy is running: the row is only in the `-wal` file so far.
        let agy = write_db(&path, "file:///live");
        assert_eq!(files_in(&dir), ["one.db", "one.db-shm", "one.db-wal"]);
        assert_eq!(info(), Some(PathBuf::from("/live")));

        agy.close().unwrap();
        assert_eq!(files_in(&dir), ["one.db"]);
        assert_eq!(info(), Some(PathBuf::from("/live")));
        assert_eq!(files_in(&dir), ["one.db"]);

        // Reading never creates a database either.
        assert!(open_db(&dir.join("missing.db")).is_err());
        assert_eq!(files_in(&dir), ["one.db"]);
    }

    // -----------------------------------------------------------------------
    // Role / type mapping
    // -----------------------------------------------------------------------

    #[test]
    fn role_for_source_maps_known_sources() {
        assert_eq!(role_for_source("USER_EXPLICIT"), Some(MessageRole::User));
        assert_eq!(role_for_source("USER"), Some(MessageRole::User));
        assert_eq!(role_for_source("MODEL"), Some(MessageRole::Assistant));
        assert_eq!(role_for_source("SYSTEM"), Some(MessageRole::System));
        assert_eq!(role_for_source("UNKNOWN_THING"), None);
    }

    #[test]
    fn housekeeping_types_recognized() {
        assert!(is_housekeeping_type("CONVERSATION_HISTORY"));
        assert!(is_housekeeping_type("EPHEMERAL_MESSAGE"));
        assert!(!is_housekeeping_type("USER_INPUT"));
        assert!(!is_housekeeping_type("PLANNER_RESPONSE"));
    }

    // -----------------------------------------------------------------------
    // User-request unwrapping
    // -----------------------------------------------------------------------

    #[test]
    fn unwrap_user_request_strips_envelope() {
        let raw = "<USER_REQUEST>\nFix the bug in main.rs\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-06-11T16:14:42-04:00.\n</ADDITIONAL_METADATA>";
        assert_eq!(unwrap_user_request(raw), "Fix the bug in main.rs");
    }

    #[test]
    fn unwrap_user_request_without_envelope_strips_metadata() {
        let raw = "Just do the thing\n<USER_SETTINGS_CHANGE>\nsomething\n</USER_SETTINGS_CHANGE>";
        assert_eq!(unwrap_user_request(raw), "Just do the thing");
    }

    #[test]
    fn unwrap_user_request_plain_text_passthrough() {
        assert_eq!(unwrap_user_request("plain text"), "plain text");
    }

    // -----------------------------------------------------------------------
    // step_to_message
    // -----------------------------------------------------------------------

    #[test]
    fn step_to_message_user_input() {
        let step = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-06-11T20:14:42Z",
            "content": "<USER_REQUEST>\nHello agy\n</USER_REQUEST>"
        });
        let msg = step_to_message(&step).expect("user step should map");
        assert_eq!(msg.role, MessageRole::User);
        assert_eq!(msg.content, "Hello agy");
        assert!(msg.timestamp.is_some());
    }

    #[test]
    fn step_to_message_model_response() {
        let step = json!({
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "content": "Here is the summary of what I did."
        });
        let msg = step_to_message(&step).expect("model step should map");
        assert_eq!(msg.role, MessageRole::Assistant);
        assert_eq!(msg.content, "Here is the summary of what I did.");
    }

    #[test]
    fn step_to_message_skips_housekeeping() {
        let history = json!({"source": "SYSTEM", "type": "CONVERSATION_HISTORY"});
        let ephemeral =
            json!({"source": "SYSTEM", "type": "EPHEMERAL_MESSAGE", "content": "noise"});
        assert!(step_to_message(&history).is_none());
        assert!(step_to_message(&ephemeral).is_none());
    }

    #[test]
    fn step_to_message_skips_empty_content() {
        let step = json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "content": "   "});
        assert!(step_to_message(&step).is_none());
    }

    #[test]
    fn thinking_is_never_an_answer() {
        let step = |status: &str, content: &str, calls: serde_json::Value| {
            json!({
                "source": "MODEL", "type": "PLANNER_RESPONSE", "status": status,
                "content": content, "tool_calls": calls, "thinking": "Maybe I should look.",
            })
        };
        for status in ["CANCELED", "ERROR", "DONE"] {
            assert!(
                step_to_message(&step(status, "", json!([]))).is_none(),
                "{status}"
            );
            // What the user has seen stays, however the step ended.
            let answer = step_to_message(&step(status, "Look here.", json!([]))).expect(status);
            assert_eq!(answer.content, "Look here.");
        }

        let calls = json!([{"name": "look", "args": {}}]);
        let msg = step_to_message(&step("DONE", "", calls)).expect("a step with a call");
        assert_eq!((msg.content.as_str(), msg.tool_calls.len()), ("", 1));
        assert_eq!(msg.extra["thinking"], "Maybe I should look.");
    }

    #[test]
    fn step_to_message_extracts_tool_calls() {
        let step = json!({
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "content": "",
            "tool_calls": [
                {"name": "view_file", "args": {"AbsolutePath": "/tmp/data.txt"}}
            ]
        });
        let msg = step_to_message(&step).expect("tool-only step should map");
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].name, "view_file");
    }

    // -----------------------------------------------------------------------
    // Provider metadata + resume command
    // -----------------------------------------------------------------------

    #[test]
    fn provider_identity() {
        let p = Antigravity;
        assert_eq!(p.name(), "Antigravity CLI");
        assert_eq!(p.slug(), "antigravity");
        assert_eq!(p.cli_alias(), "agy");
    }

    #[test]
    fn resume_command_has_no_model_pin() {
        assert_eq!(
            Antigravity.resume_command("901d1db7-8590-4cb0-a7cb-35fac369d860"),
            "agy --conversation 901d1db7-8590-4cb0-a7cb-35fac369d860"
        );
    }

    #[test]
    fn each_answer_keeps_the_model_that_wrote_it() {
        let answer = |model: Option<&str>| {
            let mut step = json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "content": "ok"});
            if let Some(model) = model {
                step["model"] = json!(model);
            }
            step
        };
        for (steps, main) in [
            (vec![], None),
            (vec![answer(None)], None),
            (vec![answer(Some("neon")), answer(None)], Some("neon")),
            (
                vec![
                    answer(Some("neon")),
                    answer(Some("neon")),
                    answer(Some("carbon")),
                ],
                Some("neon"),
            ),
            // As often as each other: the one used last.
            (
                vec![answer(Some("neon")), answer(Some("carbon"))],
                Some("carbon"),
            ),
        ] {
            let messages = read_steps(&steps);
            let authors: Vec<_> = messages.iter().map(|m| m.author.as_deref()).collect();
            let recorded: Vec<_> = steps.iter().map(|s| s["model"].as_str()).collect();
            assert_eq!(authors, recorded);
            assert_eq!(main_model(&messages).as_deref(), main, "{recorded:?}");
        }

        // Only answers have an author.
        let others = read_steps(&[
            json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "hi", "model": "neon"}),
            json!({"source": "MODEL", "type": "VIEW_FILE", "content": "text", "model": "neon"}),
        ]);
        assert_eq!(
            others.last().map(|m| m.role.clone()),
            Some(MessageRole::Tool)
        );
        assert!(others.iter().all(|m| m.author.is_none()), "{others:?}");
    }

    #[test]
    fn write_session_is_refused() {
        let p = Antigravity;
        let session = crate::model::CanonicalSession {
            session_id: "x".to_string(),
            provider_slug: "claude-code".to_string(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages: vec![],
            metadata: serde_json::Value::Null,
            source_path: std::path::PathBuf::from("/tmp/x"),
            model_name: None,
        };
        let opts = crate::providers::WriteOptions { force: false };
        let err = p
            .write_session(&session, &opts)
            .expect_err("agy must refuse writes");
        assert!(matches!(
            err.downcast_ref(),
            Some(crate::error::CasrError::TargetNotWritable { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // Enumeration + read from a fixture conversations/ + brain/ layout
    //
    // The crate is `#![forbid(unsafe_code)]`, so these unit tests must NOT
    // mutate process env (which requires `unsafe`). They build a real on-disk
    // `antigravity-cli/` tree and exercise the path-pure functions directly
    // (`list_conversations_in`, `read_session`). End-to-end env-driven
    // enumeration + gmi disambiguation is covered by the integration tests in
    // `tests/fixtures_test.rs`.
    // -----------------------------------------------------------------------

    /// Build a temporary `antigravity-cli` tree with conversations + brain
    /// transcripts, plus a sibling legacy gmi `tmp/.../chats` dir (which must be
    /// invisible to the agy enumerator). Returns `(tempdir guard, cli_dir)`.
    fn make_agy_tree(
        conversations: &[(&str, &str)], // (uuid, transcript_jsonl_contents)
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let home = tmp.path();
        let cli_dir = home.join("antigravity-cli");
        let conv_dir = cli_dir.join("conversations");
        std::fs::create_dir_all(&conv_dir).expect("create conversations dir");

        for (uuid, transcript) in conversations {
            // Conversation db (content opaque; only the filename stem matters).
            let db = conv_dir.join(format!("{uuid}.db"));
            std::fs::write(&db, b"SQLite format 3\x00fixture").expect("write db");

            // Brain transcript at the canonical sibling path.
            let logs = cli_dir
                .join("brain")
                .join(uuid)
                .join(".system_generated")
                .join("logs");
            std::fs::create_dir_all(&logs).expect("create logs dir");
            let mut f = std::fs::File::create(logs.join("transcript.jsonl")).expect("transcript");
            f.write_all(transcript.as_bytes())
                .expect("write transcript");
        }

        // Legacy gmi layout under the SAME ~/.gemini parent — MUST NOT be
        // picked up by the agy enumerator (it scans only conversations/*.db).
        let gmi_chats = home.join("tmp").join("deadbeefhash").join("chats");
        std::fs::create_dir_all(&gmi_chats).expect("create gmi chats");
        std::fs::write(
            gmi_chats.join("session-gmi-legacy-001.json"),
            br#"{"sessionId":"gmi-legacy-001","messages":[]}"#,
        )
        .expect("write gmi session");

        (tmp, cli_dir)
    }

    const SAMPLE_TRANSCRIPT: &str = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-06-11T20:14:42Z","content":"<USER_REQUEST>\nRead data.txt\n</USER_REQUEST>"}"#,
        "\n",
        r#"{"step_index":1,"source":"SYSTEM","type":"CONVERSATION_HISTORY","status":"DONE","created_at":"2026-06-11T20:14:42Z"}"#,
        "\n",
        r#"{"step_index":2,"source":"SYSTEM","type":"EPHEMERAL_MESSAGE","status":"DONE","created_at":"2026-06-11T20:14:42Z","content":"noise"}"#,
        "\n",
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-06-11T20:15:10Z","content":"The answer is 1234.","thinking":"reasoned","model":"gemini-4-neon-xhigh"}"#,
    );

    #[test]
    fn list_conversations_enumerates_db_stems_only() {
        let (_guard, cli_dir) = make_agy_tree(&[
            ("901d1db7-8590-4cb0-a7cb-35fac369d860", SAMPLE_TRANSCRIPT),
            ("ad053acc-0ee5-4f9b-b8b6-20506bfd5f56", SAMPLE_TRANSCRIPT),
        ]);

        let convs = list_conversations_in(&cli_dir.join("conversations"));
        let mut ids: Vec<String> = convs.iter().map(|(id, _)| id.clone()).collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "901d1db7-8590-4cb0-a7cb-35fac369d860".to_string(),
                "ad053acc-0ee5-4f9b-b8b6-20506bfd5f56".to_string(),
            ]
        );
        // Crucially, the legacy gmi session id is NOT present.
        assert!(!ids.iter().any(|id| id.contains("gmi-legacy")));
        // Every enumerated path is a `.db` under conversations/.
        for (uuid, path) in &convs {
            assert!(path.ends_with(format!("{uuid}.db")));
        }
    }

    #[test]
    fn list_conversations_ignores_non_db_files() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let conv_dir = tmp.path().join("conversations");
        std::fs::create_dir_all(&conv_dir).expect("mkdir");
        std::fs::write(conv_dir.join("real-uuid.db"), b"SQLite format 3\x00").expect("db");
        std::fs::write(conv_dir.join("notes.txt"), b"ignore me").expect("txt");
        std::fs::write(conv_dir.join("session-x.json"), b"{}").expect("json");

        let convs = list_conversations_in(&conv_dir);
        let ids: Vec<String> = convs.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec!["real-uuid".to_string()]);
    }

    #[test]
    fn read_session_parses_transcript() {
        let (_guard, cli_dir) =
            make_agy_tree(&[("901d1db7-8590-4cb0-a7cb-35fac369d860", SAMPLE_TRANSCRIPT)]);
        let db = cli_dir
            .join("conversations")
            .join("901d1db7-8590-4cb0-a7cb-35fac369d860.db");
        let session = Antigravity.read_session(&db).expect("should read");

        assert_eq!(session.provider_slug, "antigravity");
        assert_eq!(session.session_id, "901d1db7-8590-4cb0-a7cb-35fac369d860");
        assert_eq!(session.model_name.as_deref(), Some("gemini-4-neon-xhigh"));
        // Housekeeping SYSTEM steps dropped; only user + model remain.
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Read data.txt");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "The answer is 1234.");
        assert_eq!(session.title.as_deref(), Some("Read data.txt"));
        assert!(session.started_at.is_some());
        assert!(session.ended_at.is_some());
        assert!(session.ended_at.unwrap() >= session.started_at.unwrap());
        // Sequential reindexing.
        for (i, m) in session.messages.iter().enumerate() {
            assert_eq!(m.idx, i);
        }
        // Metadata records the conversation uuid + transcript path.
        assert_eq!(
            session.metadata["conversation_uuid"].as_str(),
            Some("901d1db7-8590-4cb0-a7cb-35fac369d860")
        );
    }

    #[test]
    fn read_session_without_transcript_yields_empty_preview() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let conv_dir = tmp.path().join("antigravity-cli").join("conversations");
        std::fs::create_dir_all(&conv_dir).expect("create dirs");
        let db = conv_dir.join("no-brain-uuid.db");
        std::fs::write(&db, b"SQLite format 3\x00").expect("write db");

        let session = Antigravity.read_session(&db).expect("read should succeed");
        assert_eq!(session.session_id, "no-brain-uuid");
        assert_eq!(session.messages.len(), 0);
        assert!(session.title.is_none());
        assert!(session.model_name.is_none());
    }
}
