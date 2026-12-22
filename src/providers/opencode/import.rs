//! Adding sessions to current OpenCode through its own `session import`.
//!
//! OpenCode's rows are a projection of its event log, so casr never inserts
//! any (see `DbSchema::write_refusal_reason`). It hands OpenCode a document in
//! the format of `opencode session export` instead, and OpenCode checks and
//! stores it.
//!
//! Upstream sources, as of 2.6.6: `packages/schema/src/session.ts` and
//! `session-message.ts` (the document), `packages/core/src/session/transfer.ts`
//! (the import), `core/src/session/runner/to-llm-message.ts` (what the model
//! sees of each entry) and `packages/schema/src/identifier.ts` (ids).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::debug;

use crate::model::{
    CanonicalMessage, CanonicalSession, MessageRole, ToolCall, ToolResult, truncate_title,
};
use crate::pipeline::is_synthetic_context;
use crate::subprocess;

/// What OpenCode's own tools say when they have nothing to show. Some model
/// APIs reject an empty text.
const NO_OUTPUT: &str = "(no output)";

// ---------------------------------------------------------------------------
// The document
// ---------------------------------------------------------------------------

/// A session in the format of `opencode session export`.
pub(super) struct ImportDocument {
    pub session_id: String,
    pub json: Value,
}

impl ImportDocument {
    /// `directory` is the folder OpenCode opens the session in, and `now` the
    /// current time in epoch milliseconds.
    pub fn new(session: &CanonicalSession, directory: &Path, now: i64) -> Self {
        let first = session.messages.iter().find_map(|m| m.timestamp);
        let last = session.messages.iter().rev().find_map(|m| m.timestamp);
        let created = session.started_at.or(first).unwrap_or(now);
        let updated = session.ended_at.or(last).unwrap_or(now).max(created);

        let session_id = opencode_id("ses_", !id_clock(now, 0));
        let mut time = created;
        let messages: Vec<Value> = (1..)
            .zip(&session.messages)
            .map(|(count, msg)| {
                time = msg.timestamp.unwrap_or(time);
                let id = opencode_id("msg_", id_clock(now, count));
                message_entry(msg, &id, time, session.model_name.as_deref())
            })
            .collect();

        let title = session
            .title
            .clone()
            .or_else(|| {
                let task = session
                    .messages
                    .iter()
                    .find(|m| m.role == MessageRole::User && !is_synthetic_context(m))?;
                Some(truncate_title(&task.content, 80))
            })
            .filter(|title| !title.trim().is_empty());

        let mut info = json!({
            "id": session_id,
            // OpenCode works out the project from the directory.
            "projectID": "global",
            "cost": 0,
            "tokens": {
                "input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}
            },
            "time": {"created": created, "updated": updated},
            "location": {"directory": directory.display().to_string()},
        });
        if let Some(title) = title {
            info["title"] = title.into();
        }

        Self {
            session_id,
            json: json!({"info": info, "messages": messages}),
        }
    }
}

/// The time part of an OpenCode id. Ids made in the same millisecond differ in
/// `count`, which keeps them in order.
fn id_clock(now: i64, count: u64) -> u64 {
    u64::try_from(now)
        .unwrap_or_default()
        .wrapping_mul(0x1000)
        .wrapping_add(count)
}

/// An id as OpenCode makes them: 48 bits of the clock in hex, then 14 random
/// characters. Session ids have the bits of the clock inverted, so that the
/// newest one sorts first.
fn opencode_id(prefix: &str, clock: u64) -> String {
    const CHARS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let random: String = uuid::Uuid::new_v4()
        .as_bytes()
        .iter()
        .enumerate()
        // These two bytes hold the version and variant of the UUID.
        .filter(|(i, _)| !matches!(i, 6 | 8))
        .map(|(_, byte)| char::from(CHARS[usize::from(byte % 62)]))
        .collect();
    format!("{prefix}{:012x}{random}", clock & 0xffff_ffff_ffff)
}

/// One transcript entry.
///
/// OpenCode replays `synthetic` entries to the model as user messages. It
/// shows only their description, and nothing if they have none, so context
/// that nobody typed stays out of the transcript.
fn message_entry(
    msg: &CanonicalMessage,
    id: &str,
    time: i64,
    session_model: Option<&str>,
) -> Value {
    let text = &msg.content;
    let created = json!({"created": time});
    match msg.role {
        MessageRole::Assistant => json!({
            "id": id,
            "type": "assistant",
            "agent": "build",
            "model": model_ref(msg.author.as_deref().filter(|a| *a != "reasoning").or(session_model)),
            "content": assistant_content(msg, time),
            // Without this, OpenCode takes the turn for one that was cut off
            // and leaves parts of it out.
            "finish": if msg.tool_calls.is_empty() { "stop" } else { "tool-calls" },
            // The import skips assistant messages that are not completed.
            "time": {"created": time, "completed": time},
        }),
        _ if is_synthetic_context(msg) => {
            json!({"id": id, "type": "synthetic", "text": text, "time": created})
        }
        MessageRole::User => json!({"id": id, "type": "user", "text": text, "time": created}),
        MessageRole::System | MessageRole::Tool | MessageRole::Other(_) => {
            let kind = if msg.role == MessageRole::System {
                "system"
            } else {
                "synthetic"
            };
            json!({
                "id": id,
                "type": kind,
                "text": text,
                "description": truncate_title(text, 80),
                "time": created,
            })
        }
    }
}

/// A model needs a provider in OpenCode. The name tells which one for the
/// large families. It is only shown: the session continues with the model that
/// is set in OpenCode.
fn model_ref(name: Option<&str>) -> Value {
    let name = name.filter(|n| !n.trim().is_empty()).unwrap_or("unknown");
    let lower = name.to_ascii_lowercase();
    let provider = [
        ("claude", "anthropic"),
        ("gpt", "openai"),
        ("codex", "openai"),
        ("gemini", "google"),
        ("grok", "xai"),
    ]
    .into_iter()
    .find_map(|(family, provider)| lower.contains(family).then_some(provider))
    .unwrap_or("unknown");
    json!({"id": name, "providerID": provider})
}

fn assistant_content(msg: &CanonicalMessage, time: i64) -> Vec<Value> {
    let mut content = Vec::with_capacity(1 + msg.tool_calls.len());
    if !msg.content.is_empty() {
        let kind = if msg.author.as_deref() == Some("reasoning") {
            "reasoning"
        } else {
            "text"
        };
        content.push(json!({"type": kind, "text": msg.content}));
    }

    let mut results: Vec<&ToolResult> = msg.tool_results.iter().collect();
    for (i, call) in msg.tool_calls.iter().enumerate() {
        // Calls can share an id, or have none. Each gets one result in order,
        // and the last one all that are left.
        let is_last = msg.tool_calls[i + 1..].iter().all(|c| c.id != call.id);
        let mut own: Vec<&ToolResult> = Vec::new();
        results.retain(|result| {
            let take = result.call_id == call.id && (is_last || own.is_empty());
            if take {
                own.push(result);
            }
            !take
        });
        content.push(tool_part(call, &own, time));
    }
    content
}

fn tool_part(call: &ToolCall, results: &[&ToolResult], time: i64) -> Value {
    // OpenCode only takes an object here.
    let input = match &call.arguments {
        Value::Object(_) => call.arguments.clone(),
        Value::Null => json!({}),
        other => json!({"input": other}),
    };
    let output = |result: &ToolResult| {
        if result.content.trim().is_empty() {
            NO_OUTPUT.to_string()
        } else {
            result.content.clone()
        }
    };

    let state = if results.is_empty() {
        json!({
            "status": "error",
            "input": input,
            "error": {"type": "aborted", "message": "No result was recorded for this call."},
        })
    } else if results.iter().any(|result| result.is_error) {
        let message: Vec<String> = results.iter().map(|r| output(r)).collect();
        json!({
            "status": "error",
            "input": input,
            "error": {"type": "tool.execution", "message": message.join("\n")},
        })
    } else {
        let content: Vec<Value> = results
            .iter()
            .map(|result| json!({"type": "text", "text": output(result)}))
            .collect();
        json!({"status": "completed", "input": input, "content": content})
    };

    let id = call
        .id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
    let name = if call.name.is_empty() {
        "tool"
    } else {
        &call.name
    };
    json!({
        "type": "tool",
        "id": id,
        "name": name,
        "state": state,
        "time": {"created": time, "ran": time, "completed": time},
    })
}

// ---------------------------------------------------------------------------
// The CLI
// ---------------------------------------------------------------------------

/// Overrides how many seconds casr waits for one `opencode` command.
const TIMEOUT_VAR: &str = "CASR_OPENCODE_TIMEOUT";
/// An import takes under a second. The first start after an OpenCode update can
/// take much longer, since it migrates the database.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The installed `opencode`.
pub(super) struct OpenCodeCli {
    binary: PathBuf,
    /// The database to use in place of the one OpenCode would pick.
    db: Option<PathBuf>,
    timeout: Duration,
}

impl OpenCodeCli {
    /// `None` when there is no `opencode` on `PATH`.
    pub fn find(db: Option<PathBuf>) -> Option<Self> {
        let timeout = std::env::var(TIMEOUT_VAR)
            .ok()
            .and_then(|seconds| seconds.trim().parse().ok())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(DEFAULT_TIMEOUT);
        Some(Self {
            binary: which::which("opencode").ok()?,
            db,
            timeout,
        })
    }

    /// Import `document` for `directory`. Returns the id of the new session,
    /// or what went wrong.
    pub fn import(&self, document: &ImportDocument, directory: &Path) -> Result<String, String> {
        let file = PrivateTempFile::create(&document.json)
            .map_err(|e| format!("could not write the session for OpenCode to a file: {e}"))?;
        debug!(
            file = %file.0.display(),
            bytes = std::fs::metadata(&file.0).map_or(0, |m| m.len()),
            "wrote OpenCode import document"
        );

        let label = "`opencode session import`";
        let output = self.run(
            self.session_command("import")
                .arg(&file.0)
                .arg("--directory")
                .arg(directory),
            label,
        )?;

        // The exit status can't tell: OpenCode also exits with 0 when it
        // already has a session with this id.
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(id) = stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix("Imported session: "))
        {
            return Ok(id.to_string());
        }
        Err(format!(
            "{label} failed ({}): {}",
            output.status,
            subprocess::failure_reason(&output)
        ))
    }

    pub fn delete(&self, session_id: &str) -> Result<(), String> {
        let label = "`opencode session delete`";
        let output = self.run(self.session_command("delete").arg(session_id), label)?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "{label} failed ({}): {}",
            output.status,
            subprocess::failure_reason(&output)
        ))
    }

    fn session_command(&self, name: &str) -> Command {
        // ubs:ignore -- `opencode` from the user's own PATH, run without a shell
        let mut command = Command::new(&self.binary);
        command.args(["session", name]);
        command
    }

    fn run(&self, command: &mut Command, label: &str) -> Result<std::process::Output, String> {
        command
            // A server of its own that ends with the command, so that none is
            // left running and a running one is not needed.
            .arg("--standalone")
            // Scheduled automations run in any OpenCode server. This one would
            // stop in the middle of them.
            .env("OPENCODE_CONFIG_CONTENT", r#"{"automations":false}"#)
            .env("OPENCODE_DISABLE_MODELS_FETCH", "1");
        if let Some(db) = &self.db {
            command.env("OPENCODE_DB", db);
        }
        debug!(
            command = ?command.get_args().collect::<Vec<_>>(),
            db = ?self.db,
            "running opencode"
        );
        let output = subprocess::run(command, label, self.timeout)?;
        debug!(
            status = %output.status,
            stdout = %String::from_utf8_lossy(&output.stdout).trim(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "opencode finished"
        );
        Ok(output)
    }
}

/// A file only the user can read, since it holds a whole conversation. It is
/// deleted when this is dropped.
struct PrivateTempFile(PathBuf);

impl PrivateTempFile {
    fn create(json: &Value) -> std::io::Result<Self> {
        let name = format!("casr-opencode-{}.json", uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path)?;
        let guard = Self(path);
        let mut writer = std::io::BufWriter::new(file);
        serde_json::to_writer(&mut writer, json)?;
        writer.flush()?;
        Ok(guard)
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

// `tests/opencode_import_test.rs` covers running the CLI, and compares whole
// documents with `tests/fixtures/opencode/`.
#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;

    fn message(role: MessageRole, content: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx: 0,
            role,
            content: content.to_string(),
            timestamp: None,
            author: None,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            extra: Value::Null,
        }
    }

    fn session(messages: Vec<CanonicalMessage>) -> CanonicalSession {
        CanonicalSession {
            session_id: "source".to_string(),
            provider_slug: "test".to_string(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages,
            metadata: Value::Null,
            source_path: PathBuf::from("/source"),
            model_name: None,
        }
    }

    fn document(session: &CanonicalSession) -> ImportDocument {
        ImportDocument::new(session, Path::new("/work"), NOW)
    }

    fn call(id: Option<&str>, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.map(str::to_string),
            name: "Read".to_string(),
            arguments,
        }
    }

    fn result(id: Option<&str>, content: &str, is_error: bool) -> ToolResult {
        ToolResult {
            call_id: id.map(str::to_string),
            content: content.to_string(),
            is_error,
        }
    }

    /// The content parts of an assistant message with these calls and results.
    fn parts(calls: Vec<ToolCall>, results: Vec<ToolResult>) -> Vec<Value> {
        let mut msg = message(MessageRole::Assistant, "");
        msg.tool_calls = calls;
        msg.tool_results = results;
        assistant_content(&msg, NOW)
    }

    #[test]
    fn ids_have_the_shape_opencode_gives_them() {
        // From `create` in OpenCode's `identifier.ts`, for the same time.
        let session = opencode_id("ses_", !id_clock(NOW, 1));
        assert!(session.starts_with("ses_4301a97ffffe"), "{session}");
        let message = opencode_id("msg_", id_clock(NOW, 3));
        assert!(message.starts_with("msg_bcfe56800003"), "{message}");

        for id in [&session, &message] {
            assert_eq!(id.len(), 30, "{id}");
            assert!(id[4..].chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
        }
        assert_ne!(session, opencode_id("ses_", !id_clock(NOW, 1)));
    }

    #[test]
    fn newer_sessions_sort_first_and_later_messages_last() {
        let id = |now| opencode_id("ses_", !id_clock(now, 0));
        assert!(id(NOW + 1) < id(NOW));

        // More messages than there are counts in one millisecond.
        let messages = vec![message(MessageRole::User, "x"); 5000];
        let json = document(&session(messages)).json;
        let ids: Vec<&str> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.is_sorted_by(|a, b| a < b));
    }

    #[test]
    fn each_role_becomes_an_entry_the_model_sees_as_such() {
        let mut context = message(MessageRole::User, "Working directory: /work");
        context.extra = json!({"synthetic": true});
        let json = document(&session(vec![
            context,
            message(MessageRole::User, "Question"),
            message(MessageRole::System, "Rule"),
            message(MessageRole::Tool, "Output"),
            message(MessageRole::Other("note".to_string()), "Note"),
            message(MessageRole::Assistant, "Answer"),
        ]))
        .json;

        let entries: Vec<_> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["type"].as_str().unwrap(), m["description"].as_str()))
            .collect();
        assert_eq!(
            entries,
            [
                // Without a description, the transcript doesn't show it.
                ("synthetic", None),
                ("user", None),
                ("system", Some("Rule")),
                ("synthetic", Some("Output")),
                ("synthetic", Some("Note")),
                ("assistant", None),
            ]
        );
        // Context nobody typed is no title either.
        assert_eq!(json["info"]["title"], "Question");
    }

    #[test]
    fn missing_times_come_from_the_messages_before() {
        let mut messages = vec![message(MessageRole::Assistant, "x"); 4];
        messages[1].timestamp = Some(NOW - 5000);
        messages[2].timestamp = Some(NOW - 4000);
        let mut source = session(messages);

        let created = |json: &Value| -> Vec<i64> {
            let messages = json["messages"].as_array().unwrap().iter();
            messages
                .map(|m| {
                    assert_eq!(m["time"]["created"], m["time"]["completed"]);
                    m["time"]["created"].as_i64().unwrap()
                })
                .collect()
        };
        let json = document(&source).json;
        assert_eq!(
            created(&json),
            [NOW - 5000, NOW - 5000, NOW - 4000, NOW - 4000]
        );
        let session_time = json!({"created": NOW - 5000, "updated": NOW - 4000});
        assert_eq!(json["info"]["time"], session_time);

        for msg in &mut source.messages {
            msg.timestamp = None;
        }
        assert_eq!(created(&document(&source).json), [NOW; 4]);
    }

    #[test]
    fn an_empty_session_has_no_title() {
        let json = document(&session(Vec::new())).json;
        assert_eq!(json["info"].get("title"), None);
        assert_eq!(json["info"]["location"]["directory"], "/work");
        assert_eq!(json["messages"], json!([]));
    }

    #[test]
    fn reasoning_is_kept_apart_from_the_answer() {
        let mut msg = message(MessageRole::Assistant, "Hm.");
        msg.author = Some("reasoning".to_string());
        assert_eq!(
            assistant_content(&msg, NOW),
            [json!({"type": "reasoning", "text": "Hm."})]
        );
        let entry = message_entry(&msg, "msg_1", NOW, Some("gpt-5.2-codex"));
        assert_eq!(
            entry["model"],
            json!({"id": "gpt-5.2-codex", "providerID": "openai"})
        );
    }

    #[test]
    fn a_model_always_has_a_provider() {
        for (name, provider) in [
            ("claude-opus-4-6", "anthropic"),
            ("models/gemini-3-pro", "google"),
            ("Grok-4", "xai"),
            ("llama3", "unknown"),
        ] {
            assert_eq!(
                model_ref(Some(name)),
                json!({"id": name, "providerID": provider})
            );
        }
        let unknown = json!({"id": "unknown", "providerID": "unknown"});
        assert_eq!(model_ref(None), unknown);
        assert_eq!(model_ref(Some(" ")), unknown);
    }

    #[test]
    fn a_call_carries_its_result() {
        let parts = parts(
            vec![
                call(Some("a"), json!({"path": "x"})),
                call(Some("b"), json!("text")),
                call(Some("c"), Value::Null),
                call(Some("d"), json!({})),
            ],
            vec![
                result(Some("b"), " \n", false),
                result(Some("a"), "one", false),
                result(Some("c"), "no such file", true),
            ],
        );
        let states: Vec<&Value> = parts.iter().map(|part| &part["state"]).collect();
        assert_eq!(
            states,
            [
                &json!({"status": "completed", "input": {"path": "x"},
                        "content": [{"type": "text", "text": "one"}]}),
                &json!({"status": "completed", "input": {"input": "text"},
                        "content": [{"type": "text", "text": "(no output)"}]}),
                &json!({"status": "error", "input": {},
                        "error": {"type": "tool.execution", "message": "no such file"}}),
                &json!({"status": "error", "input": {},
                        "error": {"type": "aborted",
                                  "message": "No result was recorded for this call."}}),
            ]
        );
    }

    #[test]
    fn calls_that_share_an_id_or_have_none_get_their_results_in_order() {
        for id in [Some("same"), None] {
            let parts = parts(
                vec![call(id, json!({})), call(id, json!({}))],
                vec![
                    result(id, "one", false),
                    result(id, "two", false),
                    result(id, "three", false),
                ],
            );
            let texts: Vec<Vec<&str>> = parts
                .iter()
                .map(|part| {
                    let content = part["state"]["content"].as_array().unwrap().iter();
                    content.map(|c| c["text"].as_str().unwrap()).collect()
                })
                .collect();
            assert_eq!(texts, [vec!["one"], vec!["two", "three"]], "{id:?}");
            assert!(!parts[0]["id"].as_str().unwrap().is_empty(), "{id:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_and_deleted_after_use() {
        use std::os::unix::fs::PermissionsExt;

        let file = PrivateTempFile::create(&json!({"a": 1})).unwrap();
        let path = file.0.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"a":1}"#);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(file);
        assert!(!path.exists());
    }
}
