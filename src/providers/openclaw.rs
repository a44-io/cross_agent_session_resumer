//! OpenClaw provider — reads sessions from OpenClaw's databases and older
//! versions' JSONL files. It writes the files, and adds sessions to a database
//! through OpenClaw's own [`import`].
//!
//! Each agent has its own sessions, in `~/.openclaw/agents/<agent>/`: in the
//! database `agent/openclaw-agent.sqlite`, and in old versions in
//! `sessions/<id>.jsonl`. See [`store`] for the database and for the variables
//! that move the folder.
//!
//! ## Entries
//!
//! Both stores have the same entries, one for each line or row. OpenClaw took
//! them over from Pi, so [`Conversation`] reads them, and `docs/reference/`
//! `session-management-compaction/` in OpenClaw's own files describes them. On
//! top of Pi's there are:
//! - `reset`, where the user started over with `/new` or `/reset`
//! - `leaf`, which moves the position in the conversation. See [`tree`]
//! - `custom_message` with a `customType` that starts with `openclaw`. That is
//!   what OpenClaw tells its model about itself, such as the tools it has.
//!   casr leaves it out
//!
//! ## Session ID scheme
//!
//! A session has the ID of its row in the database, or the filename stem (e.g.
//! `abc123` from `abc123.jsonl`). OpenClaw's own commands use session keys such
//! as `agent:main:main` instead, and casr accepts those for sessions in a
//! database. The path of such a session is `<database>/<session-id>`.

mod import;
mod store;
mod tree;

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::{Context, bail};
use serde_json::Value;
use tracing::{debug, info, trace};

use crate::discovery::DetectionResult;
use crate::error::CasrError;
use crate::model::{
    CanonicalSession, MessageRole, NATIVE_NAME_META_KEY, effective_workspace, truncate_title,
};
use crate::pipeline::is_synthetic_context;
use crate::providers::json_lines::JsonLines;
use crate::providers::opencode::{OpenCode, shell_word};
use crate::providers::pi_agent::{
    Conversation, openai_provider, session_entries, translate_context_entries,
};
use crate::providers::{Provider, ProviderCapabilities, WriteOptions, WrittenSession, env_path};
use import::Import;
use store::{Database, Home, Place, SessionName, Store, StoredEntries};

/// Marks an entry casr wrote as part of the message before it. OpenClaw and Pi
/// have one entry for each tool result, and other tools can have several in a
/// message.
pub(crate) const CASR_CONTINUES_FIELD: &str = "casr_continues";

/// OpenClaw provider implementation.
pub struct OpenClaw;

impl OpenClaw {
    fn home() -> Home {
        static REPORT: Once = Once::new();

        let home = Home::resolve(env_path, &dirs::home_dir().unwrap_or_default());
        REPORT.call_once(|| {
            debug!(
                place = ?home.place,
                chosen_by = home.chosen_by.unwrap_or("default"),
                "OpenClaw folder"
            );
        });
        home
    }

    /// Build a session from its entries.
    fn session(
        session_id: String,
        path: &Path,
        entries: Vec<Value>,
        name: SessionName,
    ) -> CanonicalSession {
        // The name of a session in a file is an entry.
        let named = entries.iter().rfind(|e| e["type"] == "session_info");
        let given = name
            .given
            .or_else(|| named?["name"].as_str().map(String::from))
            .filter(|name| !name.trim().is_empty());

        let live = tree::live_entries(&entries);
        debug!(
            entries = entries.len(),
            live = live.entries.len(),
            messages_before_reset = live.messages_before_reset,
            "followed OpenClaw's entry tree"
        );
        let mut entries: Vec<Option<Value>> = entries.into_iter().map(Some).collect();
        let live_entries = live.entries.into_iter().filter_map(|n| entries[n].take());
        let conversation = Conversation::from_entries(
            live_entries
                .filter(|entry| !is_about_openclaw(entry))
                .collect(),
        );

        let title = given
            .as_deref()
            .or(name.generated.as_deref())
            .or_else(|| conversation.first_prompt())
            .map(|title| truncate_title(title, 100));
        let mut metadata = serde_json::json!({
            "source": "openclaw",
            "cwd": conversation.cwd,
        });
        if let Some(name) = given {
            metadata[NATIVE_NAME_META_KEY] = name.into();
        }

        let mut session = CanonicalSession {
            session_id,
            provider_slug: "openclaw".to_string(),
            workspace: conversation.cwd.map(PathBuf::from),
            title,
            started_at: conversation.started_at,
            ended_at: conversation.ended_at,
            messages: conversation.messages,
            metadata,
            source_path: path.to_path_buf(),
            model_name: conversation.model_id,
        };
        if live.messages_before_reset > 0 {
            session.add_read_warning(format!(
                "The session was started over in OpenClaw with /new or /reset. {} message(s) from \
                 before that were left out, as OpenClaw's model doesn't get them either.",
                live.messages_before_reset
            ));
        }
        session
    }
}

/// Adding sessions to a database. Without one, [`Provider::write_session`]
/// writes a file.
impl OpenClaw {
    /// OpenClaw's import for `store`, unless its sessions are files. A state
    /// folder without any sessions tells nothing about the version, so there
    /// the installed OpenClaw counts.
    fn import_into(store: &Store) -> Option<Import<'_>> {
        let (state, agent) = store.agent()?;
        let has_database = store.database().is_some();
        (has_database || (!store.has_legacy_files() && import::is_installed())).then_some(Import {
            store,
            state,
            agent,
        })
    }

    fn import_session(
        session: &CanonicalSession,
        session_id: String,
        import: &Import,
    ) -> anyhow::Result<WrittenSession> {
        let write_error = |detail: String| CasrError::SessionWriteError {
            path: import.store.sessions.clone(),
            provider: "openclaw".to_string(),
            detail,
        };
        // This is public through `write_session`, so it can't count on the
        // pipeline to have asked.
        import.check().map_err(write_error)?;

        let workspace = effective_workspace(session);
        let openai = openai_provider(None, &session.provider_slug);
        let entries = session_entries(session, &session_id, &workspace, openai);
        let title = session.title.clone().or_else(|| {
            let mut prompts = session.messages.iter().filter(|m| !is_synthetic_context(m));
            let task = prompts.find(|m| m.role == MessageRole::User)?;
            Some(truncate_title(&task.content, 80))
        });
        let title = title.filter(|title| !title.trim().is_empty());
        let now = jiff::Timestamp::now().as_millisecond();
        let (path, problem) = import
            .run(&session_id, title.as_deref(), &entries, now)
            .map_err(write_error)?;

        info!(
            session_id,
            path = %path.display(),
            messages = session.messages.len(),
            "OpenClaw imported the session"
        );
        let mut warnings = Vec::new();
        if let Some(problem) = problem {
            warnings.push(format!(
                "OpenClaw stored the session, but its import reported a problem: {problem}"
            ));
        }
        if let Some(workspace) = &session.workspace {
            warnings.push(format!(
                "OpenClaw works in its agent's own workspace folder, not in {}. Name that folder \
                 in your next message if the work goes on there.",
                workspace.display()
            ));
        }
        let key = import::session_key(import.agent, &session_id);
        Ok(WrittenSession {
            paths: vec![path],
            resume_command: Self::open_command(import.state, &key),
            session_id,
            backup_path: None,
            warnings,
        })
    }

    /// The command that opens a session. Without `--local` it needs a running
    /// Gateway, and with it there must be none.
    fn open_command(state: &Path, key: &str) -> String {
        let runs_gateway = import::state_owner(state).as_deref() == Some("gateway");
        let local = if runs_gateway { "" } else { " --local" };
        format!(
            "openclaw tui{local} --session {}",
            shell_word(Path::new(key))
        )
    }
}

/// Whether an entry only tells OpenClaw's model about OpenClaw.
fn is_about_openclaw(entry: &Value) -> bool {
    let kind = entry["customType"].as_str().unwrap_or_default();
    entry["type"] == "custom_message" && kind.starts_with("openclaw")
}

impl Provider for OpenClaw {
    fn name(&self) -> &str {
        "OpenClaw"
    }

    fn slug(&self) -> &str {
        "openclaw"
    }

    fn cli_alias(&self) -> &str {
        "ocl"
    }

    fn detect(&self) -> DetectionResult {
        let home = Self::home();
        let installed = home.dir().is_dir();
        let evidence = if installed {
            let kind = match home.place {
                Place::State(_) => "state folder",
                Place::Sessions(_) => "sessions folder",
            };
            vec![format!("{kind} found: {}", home.dir().display())]
        } else {
            vec![]
        };
        trace!(provider = "openclaw", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        let home = Self::home();
        let root = match home.place {
            Place::State(state) => state.join("agents"),
            Place::Sessions(sessions) => sessions,
        };
        if root.is_dir() { vec![root] } else { vec![] }
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let stores = Self::home().stores();
        stores.iter().find_map(|store| store.find(session_id))
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let stores = Self::home().stores();
        Some(stores.iter().flat_map(Store::list).collect())
    }

    fn store_problems(&self) -> Vec<String> {
        let stores = Self::home().stores();
        stores.iter().filter_map(Store::problem).collect()
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading OpenClaw session");

        let session = if let Some((db_path, session_id)) = OpenCode::parse_virtual_path(path) {
            let database = Database::open(&db_path)?;
            let StoredEntries {
                entries,
                unreadable,
                archive_error,
            } = database.entries(&session_id)?;
            let reason = archive_error.map_or_else(String::new, |error| format!(" ({error})"));
            if entries.is_empty() {
                bail!(
                    "{} has no readable entries of session {session_id}{reason}",
                    db_path.display()
                );
            }
            let name = database.name(&session_id);
            let mut session = Self::session(session_id, path, entries, name);
            if unreadable > 0 {
                session.add_read_warning(format!(
                    "{unreadable} entries of the session could not be read from OpenClaw's \
                     database and are missing{reason}."
                ));
            }
            session
        } else {
            let file = std::fs::File::open(path)
                .with_context(|| format!("failed to open {}", path.display()))?;
            let mut reader = BufReader::new(file);
            let start = reader.fill_buf().unwrap_or_default();
            if start.starts_with(b"SQLite format 3\0") {
                bail!(
                    "{0} is a database with many sessions. Name one of them as {0}/<session-id>",
                    path.display()
                );
            }
            let mut lines = JsonLines::new(reader, path);
            let entries = lines.by_ref().collect();
            let session_id = path.file_stem().and_then(|s| s.to_str());
            let session_id = session_id.unwrap_or("unknown").to_string();
            lines.finish(Self::session(
                session_id,
                path,
                entries,
                SessionName::default(),
            ))?
        };

        info!(
            session_id = session.session_id,
            messages = session.messages.len(),
            "OpenClaw session parsed"
        );
        Ok(session)
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let store = Self::home().target();
        if let Some(import) = Self::import_into(&store) {
            return Self::import_session(session, session_id, &import);
        }

        let target_path = store.sessions.join(format!("{session_id}.jsonl"));

        debug!(
            session_id,
            path = %target_path.display(),
            messages = session.messages.len(),
            "writing OpenClaw session"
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
            "version": "0.1.0",
            "casr_source_provider": session.provider_slug,
            "casr_source_session_id": session.session_id,
        });
        lines.push(serde_json::to_string(&header)?);

        let tool_names: HashMap<&str, &str> = session
            .messages
            .iter()
            .flat_map(|msg| &msg.tool_calls)
            .filter_map(|call| Some((call.id.as_deref()?, call.name.as_str())))
            .collect();

        // Messages.
        let mut next_id = 1;
        for msg in &session.messages {
            let role_str = match &msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
                MessageRole::Tool => "tool",
                MessageRole::Other(r) => r.as_str(),
            };

            // Build content blocks array.
            let mut blocks = Vec::new();

            // Main text content.
            if !msg.content.is_empty() {
                blocks.push(serde_json::json!({
                    "type": "text",
                    "text": msg.content,
                }));
            }

            // Tool call blocks.
            for tc in &msg.tool_calls {
                blocks.push(serde_json::json!({
                    "type": "toolCall",
                    "id": tc.id.as_deref().unwrap_or(""),
                    "name": tc.name,
                    "arguments": tc.arguments,
                }));
            }

            let only_results = blocks.is_empty() && !msg.tool_results.is_empty();
            let content: serde_json::Value = if blocks.len() == 1
                && blocks[0].get("type").and_then(|t| t.as_str()) == Some("text")
            {
                // Single text block — use plain string for compactness.
                serde_json::Value::String(msg.content.clone())
            } else {
                serde_json::Value::Array(blocks)
            };

            let mut inner = serde_json::json!({
                "role": role_str,
                "content": content,
            });
            if let Some(ref author) = msg.author {
                inner["model"] = serde_json::Value::String(author.clone());
            }

            let ts_str = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string());

            let mut parts: Vec<_> = msg
                .tool_results
                .iter()
                .map(|result| {
                    let id = result.call_id.as_deref().unwrap_or("");
                    serde_json::json!({
                        "role": "toolResult",
                        "toolCallId": id,
                        "toolName": tool_names.get(id).unwrap_or(&"unknown"),
                        "content": [{"type": "text", "text": result.content}],
                        "isError": result.is_error,
                    })
                })
                .collect();
            if !only_results {
                // Results come right after the turn with the calls, so ahead of
                // what the user wrote with them.
                let at = if msg.role == MessageRole::Assistant {
                    0
                } else {
                    parts.len()
                };
                parts.insert(at, inner);
            }

            for (n, part) in parts.into_iter().enumerate() {
                let mut entry = serde_json::json!({
                    "type": "message",
                    "id": format!("m{next_id}"),
                    "timestamp": ts_str,
                    "message": part,
                });
                if n > 0 {
                    entry[CASR_CONTINUES_FIELD] = true.into();
                }
                next_id += 1;
                lines.push(serde_json::to_string(&entry)?);
            }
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
            "OpenClaw session written"
        );

        Ok(WrittenSession {
            paths: vec![outcome.target_path],
            session_id: session_id.clone(),
            resume_command: self.resume_command(&session_id),
            backup_path: outcome.backup_path,
            warnings: Vec::new(),
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        let stores = Self::home().stores();
        let found = stores
            .iter()
            .find_map(|store| Some((store.agent()?.0, store.key_of(session_id)?)));
        // Older sessions of a key, and those in files, can't be opened by name.
        let Some((state, key)) = found else {
            return "openclaw tui".to_string();
        };
        Self::open_command(state, &key)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        if Self::import_into(&Self::home().target()).is_some() {
            return ProviderCapabilities {
                notes: Some(
                    "Needs openclaw on PATH, and its Gateway has to be stopped while casr adds a \
                     session",
                ),
                ..ProviderCapabilities::FULL
            };
        }
        ProviderCapabilities::without_resume_by_id(
            "Without a database, casr writes the session files of older versions, and the command \
             only opens OpenClaw",
        )
    }

    fn check_target(&self) -> Result<(), CasrError> {
        let store = Self::home().target();
        let Some(import) = Self::import_into(&store) else {
            return Ok(());
        };
        import
            .check()
            .map_err(|reason| CasrError::ProviderUnavailable {
                provider: "openclaw".to_string(),
                reason,
                evidence: Vec::new(),
            })
    }

    fn rollback_write(&self, written: &WrittenSession) -> Result<(), CasrError> {
        let path = written.paths.first();
        let Some(path) = path.filter(|path| OpenCode::parse_virtual_path(path).is_some()) else {
            return crate::pipeline::rollback_written_files(self.slug(), written);
        };
        let store = Self::home().target();
        let agent = store.agent().map_or("main", |(_, agent)| agent);
        let key = import::session_key(agent, &written.session_id);
        Err(CasrError::SessionWriteError {
            path: path.clone(),
            provider: "openclaw".to_string(),
            detail: format!(
                "only OpenClaw can delete the unverified session. Start its Gateway and run \
                 `openclaw sessions delete {}`",
                shell_word(Path::new(&key))
            ),
        })
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        translate_context_entries(session, target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CanonicalMessage, ToolCall, ToolResult, read_warnings_from_metadata};
    use serde_json::json;

    // -----------------------------------------------------------------------
    // Helper
    // -----------------------------------------------------------------------

    fn write_jsonl(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    fn read_openclaw(lines: &[&str]) -> CanonicalSession {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_jsonl(tmp.path(), "test.jsonl", lines);
        let provider = OpenClaw;
        provider.read_session(&path).expect("read_session failed")
    }

    // -----------------------------------------------------------------------
    // Reader tests
    // -----------------------------------------------------------------------

    #[test]
    fn reader_wrapped_messages() {
        let session = read_openclaw(&[
            r#"{"type":"session","id":"abc","timestamp":"2026-02-01T16:00:00.000Z","cwd":"/home/user/project","version":"0.1.0"}"#,
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00.828Z","message":{"role":"user","content":[{"type":"text","text":"Hello OpenClaw"}]}}"#,
            r#"{"type":"message","id":"m2","timestamp":"2026-02-01T16:00:06.672Z","message":{"role":"assistant","content":[{"type":"text","text":"Hi there!"},{"type":"toolCall","id":"tc1","name":"exec","arguments":{}}],"model":"claude-opus-4-5"}}"#,
        ]);

        assert_eq!(session.provider_slug, "openclaw");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello OpenClaw");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi there!");
        assert_eq!(session.messages[1].tool_calls[0].name, "exec");
        assert_eq!(
            session.messages[1].author,
            Some("claude-opus-4-5".to_string())
        );
        assert_eq!(session.workspace, Some(PathBuf::from("/home/user/project")));
        assert!(session.started_at.is_some());
    }

    #[test]
    fn reader_tool_calls_extracted() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"assistant","content":[{"type":"text","text":"Let me check."},{"type":"toolCall","id":"tc1","name":"read_file","arguments":{"path":"/test.rs"}}]}}"#,
        ]);

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].tool_calls.len(), 1);
        assert_eq!(session.messages[0].tool_calls[0].name, "read_file");
        assert_eq!(
            session.messages[0].tool_calls[0].id,
            Some("tc1".to_string())
        );
    }

    #[test]
    fn reader_skips_non_message_types() {
        let session = read_openclaw(&[
            r#"{"type":"session","id":"s1","timestamp":"2026-02-01T16:00:00.000Z","cwd":"/"}"#,
            r#"{"type":"model_change","modelId":"gpt-5"}"#,
            r#"{"type":"thinking_level_change","level":"high"}"#,
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:01.000Z","message":{"role":"user","content":"Only message"}}"#,
            r#"{"type":"custom","data":"something"}"#,
        ]);

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content, "Only message");
    }

    #[test]
    fn reader_handles_empty_and_invalid_lines() {
        let session = read_openclaw(&[
            "",
            "not-json",
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00.000Z","message":{"role":"user","content":"Valid"}}"#,
            r#"{"type":"message","id":"m2","message":{"role":"assistant","content":""}}"#,
        ]);

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content, "Valid");
        let warnings = read_warnings_from_metadata(&session.metadata);
        assert!(warnings[0].contains("Skipped 1 line(s)"), "{warnings:?}");
    }

    #[test]
    fn reader_thinking_content_blocks() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"assistant","content":[{"type":"thinking","text":"Let me reason..."},{"type":"text","text":"Here's my answer."}]}}"#,
        ]);

        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].content, "Let me reason...");
        assert_eq!(session.messages[0].author.as_deref(), Some("reasoning"));
        assert_eq!(session.messages[1].content, "Here's my answer.");
    }

    #[test]
    fn reader_plain_string_content() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"user","content":"Plain string, no blocks"}}"#,
        ]);

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content, "Plain string, no blocks");
    }

    #[test]
    fn reader_session_id_from_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_jsonl(
            tmp.path(),
            "my-openclaw-session.jsonl",
            &[
                r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"user","content":"test"}}"#,
            ],
        );
        let provider = OpenClaw;
        let session = provider.read_session(&path).unwrap();
        assert_eq!(session.session_id, "my-openclaw-session");
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"assistant","content":"Welcome"}}"#,
            r#"{"type":"message","id":"m2","timestamp":"2026-02-01T16:00:01Z","message":{"role":"user","content":"Refactor the auth module"}}"#,
        ]);
        assert_eq!(session.title.as_deref(), Some("Refactor the auth module"));
    }

    #[test]
    fn reader_empty_file() {
        let session = read_openclaw(&[]);
        assert!(session.messages.is_empty());
        assert!(session.title.is_none());
    }

    #[test]
    fn reader_model_change_tracked() {
        let session = read_openclaw(&[
            r#"{"type":"model_change","modelId":"gpt-5"}"#,
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"user","content":"test"}}"#,
        ]);
        assert_eq!(session.model_name, Some("gpt-5".to_string()));
    }

    #[test]
    fn reader_timestamps_parsed() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00.000Z","message":{"role":"user","content":"First"}}"#,
            r#"{"type":"message","id":"m2","timestamp":"2026-02-01T17:00:00.000Z","message":{"role":"assistant","content":"Second"}}"#,
        ]);
        assert!(session.started_at.is_some());
        assert!(session.ended_at.is_some());
        assert!(session.started_at.unwrap() < session.ended_at.unwrap());
    }

    #[test]
    fn reader_wrapper_timestamp_preferred() {
        // Wrapper timestamp is ISO string, inner is epoch millis.
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00.828Z","message":{"role":"user","content":"test","timestamp":1769961600827}}"#,
        ]);
        assert!(session.messages[0].timestamp.is_some());
    }

    #[test]
    fn reader_reindexes_messages() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"user","content":"A"}}"#,
            r#"{"type":"message","id":"m2","timestamp":"2026-02-01T16:00:01Z","message":{"role":"assistant","content":"B"}}"#,
        ]);
        assert_eq!(session.messages[0].idx, 0);
        assert_eq!(session.messages[1].idx, 1);
    }

    #[test]
    fn reader_message_without_inner_message_skipped() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z"}"#,
            r#"{"type":"message","id":"m2","timestamp":"2026-02-01T16:00:01Z","message":{"role":"user","content":"Valid"}}"#,
        ]);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content, "Valid");
    }

    #[test]
    fn reader_metadata_has_source() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00Z","message":{"role":"user","content":"test"}}"#,
        ]);
        assert_eq!(session.metadata["source"], "openclaw");
    }

    // -----------------------------------------------------------------------
    // Writer tests
    // -----------------------------------------------------------------------

    fn write_and_read_back(session: &CanonicalSession) -> CanonicalSession {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join(format!("{}.jsonl", session.session_id));
        let provider = OpenClaw;

        // Build content and write manually to avoid env var issues.
        let mut lines: Vec<String> = Vec::new();

        let workspace = session
            .workspace
            .as_ref()
            .and_then(|w| w.to_str())
            .unwrap_or("/tmp");
        let header = json!({
            "type": "session",
            "id": session.session_id,
            "timestamp": session.started_at
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string()),
            "cwd": workspace,
        });
        lines.push(serde_json::to_string(&header).unwrap());

        for (i, msg) in session.messages.iter().enumerate() {
            let role_str = match &msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
                MessageRole::Tool => "tool",
                MessageRole::Other(r) => r.as_str(),
            };
            let ts_str = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|dt| dt.to_string())
                .unwrap_or_else(|| jiff::Timestamp::now().to_string());

            let content: serde_json::Value = if msg.tool_calls.is_empty() {
                serde_json::Value::String(msg.content.clone())
            } else {
                let mut blocks = vec![json!({"type": "text", "text": msg.content})];
                for tc in &msg.tool_calls {
                    blocks.push(json!({
                        "type": "toolCall",
                        "id": tc.id.as_deref().unwrap_or(""),
                        "name": tc.name,
                        "arguments": tc.arguments,
                    }));
                }
                serde_json::Value::Array(blocks)
            };

            let mut inner = json!({"role": role_str, "content": content});
            if let Some(ref author) = msg.author {
                inner["model"] = serde_json::Value::String(author.clone());
            }

            let entry = json!({
                "type": "message",
                "id": format!("m{}", i + 1),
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
            session_id: "roundtrip-test".to_string(),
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
        assert_eq!(
            readback.workspace,
            Some(PathBuf::from("/home/user/project"))
        );
    }

    #[test]
    fn reader_tool_results_are_structured() {
        let session = read_openclaw(&[
            r#"{"type":"message","id":"m1","message":{"role":"assistant","content":[{"type":"toolCall","id":"t1","name":"exec","arguments":{}}]}}"#,
            r#"{"type":"message","id":"m2","message":{"role":"toolResult","toolCallId":"t1","toolName":"exec","content":[{"type":"text","text":"denied"}],"isError":true}}"#,
        ]);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].content, "");
        let result = &session.messages[1];
        assert_eq!(result.role, MessageRole::Tool);
        assert_eq!(result.content, "");
        assert_eq!(
            result.tool_results,
            [ToolResult {
                call_id: Some("t1".to_string()),
                content: "denied".to_string(),
                is_error: true,
            }]
        );
    }

    #[test]
    fn writer_tool_calls_preserved() {
        let original = CanonicalSession {
            session_id: "tc-test".to_string(),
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
                    id: Some("tc1".to_string()),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "/test.rs"}),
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
        assert_eq!(readback.messages[0].tool_calls[0].name, "read_file");
    }

    #[test]
    fn writer_resume_command() {
        let provider = OpenClaw;
        assert_eq!(provider.resume_command("my-session"), "openclaw tui");
    }

    // -----------------------------------------------------------------------
    // Provider metadata
    // -----------------------------------------------------------------------

    #[test]
    fn provider_metadata() {
        let provider = OpenClaw;
        assert_eq!(provider.name(), "OpenClaw");
        assert_eq!(provider.slug(), "openclaw");
        assert_eq!(provider.cli_alias(), "ocl");
    }
}
