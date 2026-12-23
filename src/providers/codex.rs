//! Codex provider — reads/writes JSONL sessions under `~/.codex/sessions/`.
//!
//! Session files: `YYYY/MM/DD/rollout-<time>-<thread>.jsonl`, plus one
//! `rollout-<time>-<thread>_<segment>.jsonl` for each time the user rewound the
//! thread. The newest file continues the older ones (see `base_segments`).
//! Resume command: `codex resume <session-id>`
//!
//! ## JSONL format (modern envelope)
//!
//! Each line: `{ "type": "session_meta|response_item|event_msg", "timestamp": …, "payload": {…} }`
//!
//! - `session_meta` → workspace (`payload.cwd`), session ID (`payload.id`).
//! - `response_item` → main conversational messages (`payload.role`, `payload.content`);
//!   this is the model-visible history Codex replays on resume.
//! - `event_msg` → sub-typed: `user_message`, `agent_reasoning` (conversational);
//!   `agent_message` (UI mirror of an assistant reply, skipped on read);
//!   `token_count`, `turn_aborted` (non-conversational).
//!
//! The writer mirrors each user prompt and assistant reply into both a
//! `response_item` (what the model sees) and an `event_msg` (what the Codex UI
//! shows), and writes tool calls/results as text blocks Codex can parse. See
//! `codex_events_for_message` and `codex_response_content`. Context from
//! another agent's harness is rendered as Codex's own context records and
//! written for the model only (`render_codex_context`).
//!
//! That rollout is in Codex's legacy history format. Where Codex keeps
//! paginated history, the verified thread is moved over with Codex's own
//! `codex migrate-rollouts`, so prompts in it can be rewound and edited
//! (`move_to_paginated_history`).
//!
//! ## Legacy JSON format
//!
//! Single object: `{ "session": { "id", "cwd" }, "items": [ {role, content, timestamp} ] }`

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::Context;
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use tracing::{debug, info, trace, warn};
use walkdir::WalkDir;

use crate::discovery::DetectionResult;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
    flatten_content, most_used_model, normalize_role, parse_timestamp, reindex_messages,
    truncate_title,
};
use crate::providers::claude_code::{ClaudeCode, harness_context_message, tag_body, typed_title};
use crate::providers::{FoundSession, Provider, WriteOptions, WrittenSession};
use crate::subprocess;

/// Codex provider implementation.
pub struct Codex;

/// Field of `session_meta` for the model of the converted session. Codex
/// ignores it. In its own field for the model, Codex would try to use it.
const SOURCE_MODEL_FIELD: &str = "casr_source_model";

/// Generate the Codex rollout file path for a new session.
///
/// Convention: `~/.codex/sessions/YYYY/MM/DD/rollout-YYYY-MM-DDThh-mm-ss-<session-id>.jsonl`
///
/// The date and time are those of the clock on the wall. Codex lists threads by
/// them, so another zone would put the session between the wrong ones.
pub fn rollout_path(sessions_dir: &Path, session_id: &str, now: &jiff::ZonedDateTime) -> PathBuf {
    let date_dir = now.strftime("%Y/%m/%d").to_string();
    let ts_part = now.strftime("%Y-%m-%dT%H-%M-%S").to_string();
    let filename = format!("rollout-{ts_part}-{session_id}.jsonl");
    sessions_dir.join(date_dir).join(filename)
}

impl Codex {
    /// Root directory for Codex data.
    /// Respects `CODEX_HOME` env var override.
    fn home_dir() -> Option<PathBuf> {
        if let Ok(home) = std::env::var("CODEX_HOME") {
            return Some(PathBuf::from(home));
        }
        dirs::home_dir().map(|h| h.join(".codex"))
    }

    /// Sessions directory where rollout files live.
    fn sessions_dir() -> Option<PathBuf> {
        Self::home_dir().map(|h| h.join("sessions"))
    }
}

impl Provider for Codex {
    fn name(&self) -> &str {
        "Codex"
    }

    fn slug(&self) -> &str {
        "codex"
    }

    fn cli_alias(&self) -> &str {
        "cod"
    }

    fn detect(&self) -> DetectionResult {
        let mut evidence = Vec::new();
        let mut installed = false;

        if which::which("codex").is_ok() {
            evidence.push("codex binary found in PATH".to_string());
            installed = true;
        }

        if let Some(home) = Self::home_dir()
            && home.is_dir()
        {
            evidence.push(format!("{} exists", home.display()));
            installed = true;
        }

        trace!(provider = "codex", ?evidence, installed, "detection");
        DetectionResult {
            installed,
            version: None,
            evidence,
        }
    }

    fn session_roots(&self) -> Vec<PathBuf> {
        match Self::sessions_dir() {
            Some(dir) if dir.is_dir() => vec![dir],
            _ => vec![],
        }
    }

    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        let sessions_dir = Self::sessions_dir()?;
        if !sessions_dir.is_dir() {
            return Some(vec![]);
        }

        Some(list_threads(&sessions_dir))
    }

    fn owns_session(&self, session_id: &str) -> Option<PathBuf> {
        let sessions_dir = Self::sessions_dir()?;
        if !sessions_dir.is_dir() {
            return None;
        }

        find_rollout(&sessions_dir, session_id)
    }

    fn find_session(&self, session_id: &str) -> Option<FoundSession> {
        find_thread(&Self::sessions_dir()?, session_id)
    }

    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession> {
        debug!(path = %path.display(), "reading Codex session");

        // Try JSONL first, fall back to legacy JSON.
        let content =
            read_rollout(path).with_context(|| format!("failed to read {}", path.display()))?;

        // Detect format: try parsing the first line first (fast O(1) path for
        // JSONL and compact legacy JSON). If the first line is not a complete
        // JSON value (e.g., pretty-printed multi-line legacy JSON starting with
        // `{`), try parsing the full document as a single JSON object.
        let trimmed = content.trim_start();
        if let Some(first_line) = trimmed.lines().next() {
            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(first_line) {
                if obj.get("session").is_some() || obj.get("items").is_some() {
                    return self.read_legacy_json_value(path, obj);
                }
            } else if trimmed.starts_with('{')
                && let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed)
                && (obj.get("session").is_some() || obj.get("items").is_some())
            {
                return self.read_legacy_json_value(path, obj);
            }
        }

        self.read_jsonl(path, &content)
    }

    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession> {
        // Ordered by time, like Codex's own ids.
        let target_session_id = uuid::Uuid::now_v7().to_string();
        let now = jiff::Timestamp::now();
        // UTC if the system's time zone can't be determined.
        let local = now.to_zoned_datetime(jiff::tz::TimeZone::system());

        let sessions_dir = Self::sessions_dir()
            .ok_or_else(|| anyhow::anyhow!("cannot determine Codex sessions directory"))?;
        let target_path = rollout_path(&sessions_dir, &target_session_id, &local);

        debug!(
            target_session_id,
            utc_offset = %local.offset(),
            target_path = %target_path.display(),
            "writing Codex session"
        );

        let mut lines: Vec<String> = Vec::with_capacity(session.messages.len() + 1);

        // 1. session_meta line.
        // Missing workspace falls back to the invoking cwd (never /tmp) so the
        // resumed thread points at the directory the user actually works in.
        let cwd = crate::model::effective_workspace(session)
            .to_string_lossy()
            .to_string();

        // Current Codex readers deserialize each rollout line's top-level
        // `timestamp` as an RFC3339 *string* (not a numeric epoch). Emit the
        // string form both at the envelope level and inside the payload.
        let now_iso = format!("{now:.3}");
        let mut meta = serde_json::json!({
            "type": "session_meta",
            "timestamp": now_iso,
            "payload": {
                // Codex indexes threads by `id`; recent builds also read
                // `session_id`. Emit both so discovery works across versions.
                "id": target_session_id,
                "session_id": target_session_id,
                "cwd": cwd,
                "timestamp": now_iso,
                "originator": "casr",
                "cli_version": env!("CARGO_PKG_VERSION"),
                "source": "cli",
                "thread_source": "user",
                "model_provider": "openai",
            }
        });
        if let Some(model) = &session.model_name {
            meta["payload"][SOURCE_MODEL_FIELD] = model.as_str().into();
        }
        lines.push(serde_json::to_string(&meta)?);

        // 2. Messages. Each envelope carries an RFC3339 string timestamp.
        for msg in &session.messages {
            let msg_ts = msg
                .timestamp
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .unwrap_or(now);
            let msg_iso = format!("{msg_ts:.3}");

            for event in codex_events_for_message(msg, &msg_iso) {
                lines.push(serde_json::to_string(&event)?);
            }
        }

        let content_bytes = lines.join("\n").into_bytes();

        let outcome =
            crate::pipeline::atomic_write(&target_path, &content_bytes, opts.force, self.slug())?;

        info!(
            target_session_id,
            path = %outcome.target_path.display(),
            messages = session.messages.len(),
            "Codex session written"
        );

        // 3. Register the session in Codex's thread index so `codex resume <id>`
        //    can discover it. Codex does not resume from a bare JSONL file — it
        //    looks the id up in `~/.codex/state_*.sqlite` (`threads` table).
        //    Failure here is non-fatal: the rollout file is already written.
        let (title, first_prompt) = thread_labels(session);
        let warnings = Self::register_thread(
            &target_session_id,
            &outcome.target_path,
            &cwd,
            &title,
            &first_prompt,
            &now,
        );

        Ok(WrittenSession {
            paths: vec![outcome.target_path],
            session_id: target_session_id.clone(),
            resume_command: self.resume_command(&target_session_id),
            backup_path: outcome.backup_path,
            warnings,
        })
    }

    fn resume_command(&self, session_id: &str) -> String {
        format!("codex resume {session_id}")
    }

    fn stores_tool_blocks(&self) -> bool {
        true
    }

    fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {
        // Codex imports sessions of Claude Code with their records. They come
        // first, because Claude Code's rules would strip context that is
        // already rendered for it.
        ClaudeCode.translate_harness_records(session, target);
        let before = session.messages.len();
        translate_codex_records(session, target);
        debug!(
            before,
            after = session.messages.len(),
            target = target.slug(),
            "translated Codex harness records"
        );
    }

    fn render_harness_context(&self, context: &HarnessContext) -> String {
        render_codex_context(context)
    }

    fn finish_write(&self, written: &WrittenSession) -> Vec<String> {
        let Some(home) = Self::home_dir() else {
            return Vec::new();
        };
        let codex = which::which("codex").ok();
        move_to_paginated_history(&home, codex.as_deref(), &written.session_id)
    }
}

// ---------------------------------------------------------------------------
// Codex thread-index (state_*.sqlite) registration
//
// `codex resume <id>` does NOT scan rollout JSONL files. It looks the id up in
// `~/.codex/state_*.sqlite`, table `threads`, whose `rollout_path` column
// points back at the rollout file. Writing the JSONL alone leaves the session
// undiscoverable ("No saved session found with ID"). We therefore register the
// converted session by upserting a `threads` row after the rollout is written.
//
// Safety posture (this mutates a live Codex DB):
//   * Introspect the actual `threads` schema; only write columns that exist.
//   * Never modify or delete rows for any other session id — the id is a fresh
//     UUIDv4, so the upsert only ever touches our own new row.
//   * Refuse to write (degrade with a warning) if the schema has a required
//     column we cannot populate, or if the state DB / `threads` table is absent.
//   * All writes run inside a single transaction with a busy timeout.
// ---------------------------------------------------------------------------

impl Codex {
    /// Locate the newest Codex thread-index database under `CODEX_HOME`/`~/.codex`.
    ///
    /// Matches `state.sqlite` and `state_<N>.sqlite`, preferring the highest
    /// `<N>` (the current schema). Sidecar `-wal`/`-shm` files are ignored.
    fn latest_state_db() -> Option<PathBuf> {
        let home = Self::home_dir()?;
        let mut best: Option<(i64, PathBuf)> = None;
        for entry in std::fs::read_dir(&home).ok()?.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(version) = state_db_version(name) {
                let replace = best.as_ref().is_none_or(|(v, _)| version > *v);
                if replace {
                    best = Some((version, path));
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// Register the converted session in Codex's thread index.
    ///
    /// Returns any non-fatal warnings to surface to the user (empty on success).
    /// A rollout file that could not be registered is still on disk, so the
    /// warning includes that path as a fallback.
    fn register_thread(
        session_id: &str,
        rollout_path: &Path,
        cwd: &str,
        title: &str,
        first_prompt: &str,
        now: &jiff::Timestamp,
    ) -> Vec<String> {
        let Some(db_path) = Self::latest_state_db() else {
            debug!("no Codex state_*.sqlite found; skipping thread registration");
            let index = Self::home_dir().unwrap_or_default().join("state_*.sqlite");
            return vec![format!(
                "Codex thread index ({}) not found, so \
                 `codex resume {session_id}` may not discover this session. \
                 The rollout file was written to {}.",
                index.display(),
                rollout_path.display()
            )];
        };

        match register_thread_in_db(
            &db_path,
            session_id,
            rollout_path,
            cwd,
            title,
            first_prompt,
            now,
        ) {
            Ok(()) => {
                debug!(db = %db_path.display(), session_id, "registered Codex thread");
                Vec::new()
            }
            Err(e) => {
                warn!(db = %db_path.display(), error = %e, "failed to register Codex thread");
                vec![format!(
                    "Could not register the session in the Codex thread index \
                     ({db}): {e}. `codex resume {session_id}` may report \
                     \"No saved session found\"; the rollout file is at {path}.",
                    db = db_path.display(),
                    path = rollout_path.display(),
                )]
            }
        }
    }
}

/// Parse the schema version from a Codex state DB filename.
///
/// `state.sqlite` → 0, `state_5.sqlite` → 5. Returns `None` for anything else
/// (including the `-wal`/`-shm` sidecars).
fn state_db_version(name: &str) -> Option<i64> {
    let stem = name.strip_suffix(".sqlite")?;
    if stem == "state" {
        return Some(0);
    }
    stem.strip_prefix("state_")?.parse::<i64>().ok()
}

// ---------------------------------------------------------------------------
// Paginated thread history
//
// Current Codex keeps thread history paginated: a `thread_history_*.sqlite`
// beside the thread index, `history_mode = 'paginated'` on the thread's row,
// an `ordinal` on every rollout line and explicit turn events. The rollout
// casr writes is the legacy form. Codex resumes it, but refuses to rewind or
// edit a prompt in it ("thread/revert only supports paginated threads").
// Codex moves legacy threads over itself with `codex migrate-rollouts`, which
// keeps the model-visible history byte for byte, so casr runs that for the
// new thread instead of writing Codex's internal history database.
// ---------------------------------------------------------------------------

/// How long `codex migrate-rollouts` gets for one thread.
const MIGRATE_TIMEOUT: Duration = Duration::from_secs(60);

/// Move a newly written thread to paginated history when this Codex home
/// keeps it. Returns a warning when that was needed but did not happen.
fn move_to_paginated_history(home: &Path, codex: Option<&Path>, thread_id: &str) -> Vec<String> {
    if !keeps_paginated_history(home) {
        debug!(
            home = %home.display(),
            "Codex home keeps no paginated history; leaving the thread as written"
        );
        return Vec::new();
    }
    let problem = match codex {
        None => "`codex` is not on PATH".to_string(),
        Some(codex) => match run_migrate_rollouts(codex, home, thread_id)
            .and_then(|report| migration_problem(&report, thread_id).map_or(Ok(()), Err))
        {
            Ok(()) => {
                debug!(thread_id, "Codex moved the thread to paginated history");
                return Vec::new();
            }
            Err(problem) => problem,
        },
    };
    warn!(
        thread_id,
        problem, "thread left in Codex's legacy history format"
    );
    vec![format!(
        "Codex could not move this session to its paginated history ({problem}). \
         `codex resume {thread_id}` works, but rewinding or editing a prompt in \
         Codex fails until you run `codex migrate-rollouts --thread {thread_id} --apply`."
    )]
}

/// Whether Codex keeps paginated history in this home. It creates
/// `thread_history_*.sqlite` once it holds a paginated thread.
fn keeps_paginated_history(home: &Path) -> bool {
    std::fs::read_dir(home).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("thread_history") && name.ends_with(".sqlite"))
        })
    })
}

/// Run `codex migrate-rollouts` for one thread and return its JSON report.
fn run_migrate_rollouts(codex: &Path, home: &Path, thread_id: &str) -> Result<String, String> {
    let label = "`codex migrate-rollouts`";
    let output = subprocess::run(
        Command::new(codex)
            .args([
                "migrate-rollouts",
                "--thread",
                thread_id,
                "--apply",
                "--json",
            ])
            // The home casr wrote to, whichever account `codex` would pick.
            .env("CODEX_HOME", home),
        label,
        MIGRATE_TIMEOUT,
    )?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(format!(
        "{label} failed ({}): {}",
        output.status,
        subprocess::failure_reason(&output)
    ))
}

/// What went wrong for `thread_id` according to a `migrate-rollouts --json`
/// report, or `None` when the thread is now paginated.
fn migration_problem(report: &str, thread_id: &str) -> Option<String> {
    let Ok(report) = serde_json::from_str::<serde_json::Value>(report) else {
        return Some("its report could not be read".to_string());
    };
    let Some(outcome) = report
        .get("outcomes")
        .and_then(serde_json::Value::as_array)
        .and_then(|outcomes| {
            outcomes.iter().find(|outcome| {
                outcome.get("thread_id").and_then(serde_json::Value::as_str) == Some(thread_id)
            })
        })
    else {
        return Some("Codex did not find the thread".to_string());
    };
    let status = outcome
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    if matches!(status, "migrated" | "already_paginated") {
        return None;
    }
    let detail = outcome
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.trim().is_empty());
    Some(match detail {
        Some(message) => format!("status `{status}`: {message}"),
        None => format!("status `{status}`"),
    })
}

/// Introspected metadata for one `threads` column.
struct ColInfo {
    notnull: bool,
    has_default: bool,
}

/// Read `PRAGMA table_info(threads)` into a name → [`ColInfo`] map.
/// Returns an empty map if the table does not exist.
fn introspect_threads(conn: &Connection) -> anyhow::Result<HashMap<String, ColInfo>> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = conn.prepare("PRAGMA table_info(threads)") else {
        return Ok(map);
    };
    let rows = stmt.query_map([], |row| {
        let name: String = row.get(1)?;
        let notnull: i64 = row.get(3)?;
        let dflt: Option<String> = row.get(4)?;
        Ok((
            name,
            ColInfo {
                notnull: notnull != 0,
                has_default: dflt.is_some(),
            },
        ))
    })?;
    for row in rows {
        let (name, info) = row?;
        map.insert(name, info);
    }
    Ok(map)
}

/// Environment-shaped column defaults copied from an existing (Codex-authored)
/// `threads` row, so values like `sandbox_policy` are guaranteed to be ones
/// Codex itself wrote and can parse back. Falls back to conservative literals.
struct EnvTemplate {
    model_provider: String,
    sandbox_policy: String,
    approval_mode: String,
    memory_mode: String,
    cli_version: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

fn read_env_template(conn: &Connection, cols: &HashMap<String, ColInfo>) -> EnvTemplate {
    let mut t = EnvTemplate {
        model_provider: "openai".to_string(),
        sandbox_policy: r#"{"type":"read-only"}"#.to_string(),
        approval_mode: "on-request".to_string(),
        memory_mode: "enabled".to_string(),
        cli_version: None,
        model: None,
        reasoning_effort: None,
    };

    // Prefer real values from the most recent normal user session.
    let wanted = [
        "model_provider",
        "sandbox_policy",
        "approval_mode",
        "memory_mode",
        "cli_version",
        "model",
        "reasoning_effort",
    ];
    let sel: Vec<&str> = wanted
        .iter()
        .copied()
        .filter(|c| cols.contains_key(*c))
        .collect();
    if sel.is_empty() {
        return t;
    }
    let where_clause = if cols.contains_key("thread_source") {
        "WHERE thread_source = 'user' OR thread_source IS NULL"
    } else {
        ""
    };
    let order = if cols.contains_key("updated_at") {
        "ORDER BY updated_at DESC, rowid DESC"
    } else {
        "ORDER BY rowid DESC"
    };
    let sql = format!(
        "SELECT {} FROM threads {} {} LIMIT 1",
        sel.join(", "),
        where_clause,
        order
    );

    let got = conn.query_row(&sql, [], |row| {
        let mut vals: Vec<Option<String>> = Vec::with_capacity(sel.len());
        for i in 0..sel.len() {
            vals.push(row.get::<_, Option<String>>(i)?);
        }
        Ok(vals)
    });

    if let Ok(vals) = got {
        for (name, val) in sel.iter().zip(vals) {
            let Some(v) = val else { continue };
            if v.is_empty() {
                continue;
            }
            match *name {
                "model_provider" => t.model_provider = v,
                "sandbox_policy" => t.sandbox_policy = v,
                "approval_mode" => t.approval_mode = v,
                "memory_mode" => t.memory_mode = v,
                "cli_version" => t.cli_version = Some(v),
                "model" => t.model = Some(v),
                "reasoning_effort" => t.reasoning_effort = Some(v),
                _ => {}
            }
        }
    }
    t
}

/// Upsert one `threads` row for the converted session. See module comment above
/// for the safety posture. Only ever touches the row keyed by `session_id`.
fn register_thread_in_db(
    db_path: &Path,
    session_id: &str,
    rollout_path: &Path,
    cwd: &str,
    title: &str,
    first_prompt: &str,
    now: &jiff::Timestamp,
) -> anyhow::Result<()> {
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open Codex state DB {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;

    let cols = introspect_threads(&conn)?;
    if cols.is_empty() {
        anyhow::bail!("`threads` table is absent (unrecognized Codex schema)");
    }

    let env = read_env_template(&conn, &cols);

    // Absolute rollout path (Codex resolves the rollout by this exact value).
    let abs = if rollout_path.is_absolute() {
        rollout_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(rollout_path))
            .unwrap_or_else(|_| rollout_path.to_path_buf())
    };
    let abs_str = abs.to_string_lossy().to_string();
    let created = now.as_second();
    let created_ms = now.as_millisecond();

    // Desired (column, value) pairs. Filtered to columns that actually exist so
    // the write is resilient across Codex schema versions.
    let mut desired: Vec<(&str, Value)> = vec![
        ("id", Value::Text(session_id.to_string())),
        ("rollout_path", Value::Text(abs_str.clone())),
        ("created_at", Value::Integer(created)),
        ("updated_at", Value::Integer(created)),
        ("created_at_ms", Value::Integer(created_ms)),
        ("updated_at_ms", Value::Integer(created_ms)),
        ("recency_at", Value::Integer(created)),
        ("recency_at_ms", Value::Integer(created_ms)),
        // As in the rollout. Codex doesn't list threads of `codex exec`, so the
        // user's latest thread is no model for this one.
        ("source", Value::Text("cli".to_string())),
        ("model_provider", Value::Text(env.model_provider)),
        ("cwd", Value::Text(cwd.to_string())),
        ("title", Value::Text(title.to_string())),
        ("sandbox_policy", Value::Text(env.sandbox_policy)),
        ("approval_mode", Value::Text(env.approval_mode)),
        ("memory_mode", Value::Text(env.memory_mode)),
        ("first_user_message", Value::Text(first_prompt.to_string())),
        ("preview", Value::Text(first_prompt.to_string())),
        ("thread_source", Value::Text("user".to_string())),
        ("has_user_event", Value::Integer(1)),
        (
            "cli_version",
            Value::Text(env.cli_version.unwrap_or_default()),
        ),
    ];
    // Optional Codex-native model metadata, only when we have a real value.
    if let Some(m) = env.model {
        desired.push(("model", Value::Text(m)));
    }
    if let Some(r) = env.reasoning_effort {
        desired.push(("reasoning_effort", Value::Text(r)));
    }

    let present: Vec<(&str, Value)> = desired
        .into_iter()
        .filter(|(c, _)| cols.contains_key(*c))
        .collect();
    let provided: std::collections::HashSet<&str> = present.iter().map(|(c, _)| *c).collect();

    // Defensive: refuse to insert if the schema has a NOT NULL column with no
    // default that we do not populate (an unknown/incompatible schema version).
    let mut missing: Vec<&str> = cols
        .iter()
        .filter(|(name, info)| {
            info.notnull && !info.has_default && !provided.contains(name.as_str())
        })
        .map(|(name, _)| name.as_str())
        .collect();
    if !missing.is_empty() {
        missing.sort_unstable();
        anyhow::bail!(
            "Codex `threads` schema requires column(s) casr cannot populate: {}",
            missing.join(", ")
        );
    }

    let col_names: Vec<&str> = present.iter().map(|(c, _)| *c).collect();
    let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
    // Preserve original creation columns on conflict; refresh the rest.
    let update_set: Vec<String> = col_names
        .iter()
        .filter(|c| !matches!(**c, "id" | "created_at" | "created_at_ms"))
        .map(|c| format!("{c} = excluded.{c}"))
        .collect();
    let conflict = if update_set.is_empty() {
        "ON CONFLICT(id) DO NOTHING".to_string()
    } else {
        format!("ON CONFLICT(id) DO UPDATE SET {}", update_set.join(", "))
    };
    let sql = format!(
        "INSERT INTO threads ({}) VALUES ({}) {}",
        col_names.join(", "),
        placeholders.join(", "),
        conflict,
    );
    let params: Vec<Value> = present.into_iter().map(|(_, v)| v).collect();

    let tx = conn.transaction().context("begin transaction")?;
    tx.execute(&sql, rusqlite::params_from_iter(params.iter()))
        .context("insert thread row")?;
    tx.commit().context("commit thread row")?;

    // Verify the row landed and points at our rollout file.
    let ok = conn
        .query_row(
            "SELECT 1 FROM threads WHERE id = ?1 AND rollout_path = ?2",
            rusqlite::params![session_id, abs_str],
            |_| Ok(true),
        )
        .optional()
        .context("verify thread row")?
        .unwrap_or(false);
    if !ok {
        anyhow::bail!("post-write verification failed: thread row not found for {session_id}");
    }
    Ok(())
}

/// Openers of user messages Codex treats as context rather than as something
/// the user said: the model reads them, the UI does not list them as prompts.
/// Each [`HarnessContext`] rendering opens with one of these.
const CODEX_CONTEXT_OPENERS: [&str; 3] = [
    "<user_shell_command>",
    "<environment_context>",
    "<codex_internal_context",
];

/// `source` label on notices from another agent's harness. Codex accepts
/// `[a-z][a-z0-9_]*`.
const CODEX_CONTEXT_SOURCE: &str = "external_agent";

fn is_codex_context_text(text: &str) -> bool {
    let text = text.trim_start();
    CODEX_CONTEXT_OPENERS
        .iter()
        .any(|opener| text.starts_with(opener))
}

/// Openers of the other user messages that Codex writes itself.
const CODEX_RECORD_OPENERS: [&str; 5] = [
    "<recommended_plugins>",
    "<external_codex_apps_",
    "<skill>",
    "<turn_aborted>",
    "<subagent_notification>",
];

/// Whether Codex wrote a user message itself: context, one of its other
/// records, or the project instructions.
fn is_codex_record(text: &str) -> bool {
    let text = text.trim_start();
    is_codex_context_text(text)
        || CODEX_RECORD_OPENERS
            .iter()
            .any(|opener| text.starts_with(opener))
        || (text.starts_with("# AGENTS.md instructions") && text.contains("<INSTRUCTIONS>"))
}

/// Rewrite the records Codex wrote for its own model, for a session headed to
/// `target`. The inverse of [`render_codex_context`]:
///
/// - `<user_shell_command>` becomes a [`HarnessContext::ShellCommand`].
/// - The folder in an `<environment_context>` becomes a
///   [`HarnessContext::WorkingDirectory`] if the session moved.
/// - What casr took over as `<codex_internal_context>`, and what a subagent
///   reported, become [`HarnessContext::Notice`]s.
/// - Everything else is about Codex and is dropped: `developer` messages
///   (permissions, tools, skills), the project instructions, which the target
///   loads itself, and Codex's other records.
fn translate_codex_records(session: &mut CanonicalSession, target: &dyn Provider) {
    let is_record = |msg: &CanonicalMessage| {
        msg.role == MessageRole::User
            && msg.tool_calls.is_empty()
            && msg.tool_results.is_empty()
            && is_codex_record(&msg.content)
    };
    let mut folders = session
        .messages
        .iter()
        .filter(|msg| is_record(msg))
        .filter_map(|msg| context_folder(&msg.content));
    let session_moved = folders
        .next()
        .is_some_and(|first| folders.any(|folder| folder != first));

    let mut current: Option<PathBuf> = None;
    let mut messages = Vec::with_capacity(session.messages.len());
    for msg in std::mem::take(&mut session.messages) {
        if msg.role == MessageRole::System {
            continue;
        }
        if !is_record(&msg) {
            messages.push(msg);
            continue;
        }
        let folder = context_folder(&msg.content).filter(|_| session_moved);
        let context = if folder.is_some() && folder != current {
            current.clone_from(&folder);
            folder.map(HarnessContext::WorkingDirectory)
        } else {
            recorded_context(msg.content.trim())
        };
        if let Some(context) = context {
            messages.push(harness_context_message(
                target.render_harness_context(&context),
                msg.timestamp,
            ));
        }
    }
    reindex_messages(&mut messages);
    session.messages = messages;
}

/// The folder in an `<environment_context>`, which can follow the project
/// instructions in one message.
fn context_folder(text: &str) -> Option<PathBuf> {
    let folder = tag_body(tag_body(text, "environment_context")?, "cwd")?;
    Some(PathBuf::from(xml_unescape(folder)))
}

/// The part of a record of Codex that means something to another tool.
fn recorded_context(text: &str) -> Option<HarnessContext> {
    if text.starts_with("<user_shell_command>") {
        // Codex puts the exit code and the duration ahead of the output.
        let result = tag_body(text, "result").unwrap_or_default();
        let output = result
            .split_once("Output:\n")
            .map_or("", |(_, output)| output);
        return Some(HarnessContext::ShellCommand {
            command: tag_body(text, "command")?.trim().to_string(),
            output: output.trim_end().to_string(),
        });
    }
    let opener = format!("<codex_internal_context source=\"{CODEX_CONTEXT_SOURCE}\">");
    let notice = text
        .strip_prefix(opener.as_str())
        .and_then(|rest| rest.strip_suffix("</codex_internal_context>"))
        .or_else(|| tag_body(text, "subagent_notification"))?;
    Some(HarnessContext::Notice(notice.trim().to_string()))
}

/// Whether a message is something the user said. A user message can also be
/// context, or carry the results of the assistant turn before it.
fn is_prompt(msg: &CanonicalMessage) -> bool {
    msg.role == MessageRole::User
        && msg.tool_calls.is_empty()
        && msg.tool_results.is_empty()
        && !is_codex_context_text(&msg.content)
}

/// The title and the first prompt of a session, for Codex's thread list. Codex
/// leaves out a thread without a first prompt, so the title stands in for it.
fn thread_labels(session: &CanonicalSession) -> (String, String) {
    let is_label = |text: &&str| !text.trim().is_empty() && !is_codex_record(text);
    let prompt = session
        .messages
        .iter()
        .filter(|msg| is_prompt(msg) && !crate::pipeline::is_synthetic_context(msg))
        .map(|msg| msg.content.as_str())
        .find(is_label);
    let title = session.title.as_deref().filter(is_label).map_or_else(
        || {
            prompt.map_or_else(
                || "Resumed session (via casr)".to_string(),
                |prompt| truncate_title(prompt, 100),
            )
        },
        String::from,
    );
    let prompt = prompt.map_or_else(|| title.clone(), String::from);
    (title, prompt)
}

/// Render another harness's context the way Codex records the same thing:
///
/// - a `!` command as `<user_shell_command>`, minus the exit code and
///   duration other harnesses do not record;
/// - a folder change as an `<environment_context>` carrying the new `<cwd>`,
///   which Codex writes whenever a turn's folder changes;
/// - a notice as hidden `<codex_internal_context>`.
fn render_codex_context(context: &HarnessContext) -> String {
    match context {
        HarnessContext::ShellCommand { command, output } => format!(
            "<user_shell_command>\n<command>\n{command}\n</command>\n<result>\nOutput:\n{output}\n</result>\n</user_shell_command>"
        ),
        HarnessContext::WorkingDirectory(path) => format!(
            "<environment_context>\n  <cwd>{}</cwd>\n</environment_context>",
            xml_escape(&path.to_string_lossy())
        ),
        HarnessContext::Notice(text) => format!(
            "<codex_internal_context source=\"{CODEX_CONTEXT_SOURCE}\">\n{text}\n</codex_internal_context>"
        ),
    }
}

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Build the Codex JSONL event(s) for one canonical message.
///
/// `msg_ts` is the event timestamp as an RFC3339 string, matching the
/// top-level `timestamp` format current Codex readers expect.
///
/// Codex keeps two parallel records of a conversation, and a message written
/// to only one of them is invisible to the other side:
///
/// - `response_item`s are the model-visible history replayed on resume. A
///   prompt written only as `event_msg(user_message)` never reaches the model.
/// - `event_msg`s (`user_message`, `agent_message`) drive the UI transcript
///   (`codex resume`, app-server `thread/read`). A reply written only as a
///   `response_item` never shows up in the resumed conversation.
///
/// Conversational turns are therefore mirrored into both, in the same order
/// Codex's own external-session importer uses (UI event first, then the
/// response item). The reader collapses the mirrored user pair and ignores
/// `agent_message`, so read-back sees exactly one message per canonical
/// message.
fn codex_events_for_message(msg: &CanonicalMessage, msg_ts: &str) -> Vec<serde_json::Value> {
    if msg.role == MessageRole::Assistant && msg.author.as_deref() == Some("reasoning") {
        return vec![serde_json::json!({
            "type": "event_msg",
            "timestamp": msg_ts,
            "payload": {
                "type": "agent_reasoning",
                "text": msg.content,
            }
        })];
    }

    let content = codex_response_content(msg);
    let mut events = Vec::with_capacity(3);

    match msg.role {
        // A user turn that only carries tool payloads is the tail of the
        // previous assistant turn, not a prompt: it gets no UI entry. Neither
        // does context, which Codex keeps out of the transcript.
        MessageRole::User if is_prompt(msg) => {
            events.push(serde_json::json!({
                "type": "event_msg",
                "timestamp": msg_ts,
                "payload": {
                    "type": "user_message",
                    "message": msg.content,
                }
            }));
        }
        MessageRole::Assistant => {
            let display = codex_content_display_text(&content);
            if !display.trim().is_empty() {
                events.push(serde_json::json!({
                    "type": "event_msg",
                    "timestamp": msg_ts,
                    "payload": {
                        "type": "agent_message",
                        "message": display,
                    }
                }));
            }
        }
        _ => {}
    }

    events.push(serde_json::json!({
        "type": "response_item",
        "timestamp": msg_ts,
        "payload": {
            "type": "message",
            "role": codex_role_string(&msg.role),
            "content": content,
        }
    }));

    if msg.role != MessageRole::User
        && let Some(info) = codex_token_count_info(&msg.extra)
    {
        events.push(serde_json::json!({
            "type": "event_msg",
            "timestamp": msg_ts,
            "payload": {
                "type": "token_count",
                "info": info,
            }
        }));
    }

    events
}

/// Whether `next` is the second record of the prompt `prev`: Codex stores each
/// prompt for the model and for the UI. Tool results are stored once. Two of
/// them can have the same time and no text, and are still different messages.
fn is_mirrored_prompt(prev: &CanonicalMessage, next: &CanonicalMessage) -> bool {
    let is_prompt = |msg: &CanonicalMessage| {
        msg.role == MessageRole::User && msg.tool_calls.is_empty() && msg.tool_results.is_empty()
    };
    is_prompt(prev)
        && is_prompt(next)
        && prev.content == next.content
        && prev.timestamp == next.timestamp
}

/// The role of a `message` item. Codex sends these to the Responses API, which
/// knows user, assistant, system and developer, and rejects a request with
/// `tool`. Tool results are the user's side, as for a Claude Code source.
fn codex_role_string(role: &MessageRole) -> String {
    match role {
        MessageRole::User | MessageRole::Tool => "user".to_string(),
        MessageRole::Assistant => "assistant".to_string(),
        MessageRole::System => "developer".to_string(),
        MessageRole::Other(other) => other.clone(),
    }
}

/// Sidecar field carrying a structured tool call on a rendered text block.
const CASR_TOOL_CALL_FIELD: &str = "casr_tool_call";
/// Sidecar field carrying a structured tool result on a rendered text block.
const CASR_TOOL_RESULT_FIELD: &str = "casr_tool_result";
/// Tag Codex's own external-session importer wraps foreign tool calls in.
const EXTERNAL_AGENT_TOOL_CALL_TAG: &str = "external_agent_tool_call";
/// Tag Codex's own external-session importer wraps foreign tool results in.
const EXTERNAL_AGENT_TOOL_RESULT_TAG: &str = "external_agent_tool_result";

/// Build the `content` array of a Codex `response_item` message.
///
/// Codex deserializes message content into a closed set of block types
/// (`input_text`, `input_image`, `output_text`) with no catch-all, so a single
/// foreign block (e.g. Anthropic-style `tool_use` / `tool_result`) makes Codex
/// drop the whole message, text included. Tool calls and results are
/// therefore written as text blocks the model can read, rendered in the same
/// `[external_agent_tool_call: …]` / `[external_agent_tool_result]` tags Codex's
/// own importer uses for sessions from other agents. Each such block also
/// carries the structured call/result in a sidecar field (Codex ignores
/// unknown fields) so the reader can restore it losslessly and keep it out of
/// the message text.
fn codex_response_content(msg: &CanonicalMessage) -> serde_json::Value {
    let mut blocks: Vec<serde_json::Value> = Vec::new();

    // Codex expects "output_text" for assistant-generated content blocks,
    // "input_text" for user-supplied content blocks.
    let text_type = if msg.role == MessageRole::Assistant {
        "output_text"
    } else {
        "input_text"
    };

    if !msg.content.is_empty() {
        blocks.push(serde_json::json!({
            "type": text_type,
            "text": msg.content,
        }));
    }

    for tc in &msg.tool_calls {
        blocks.push(serde_json::json!({
            "type": text_type,
            "text": render_tool_call(tc),
            CASR_TOOL_CALL_FIELD: {
                "id": tc.id,
                "name": tc.name,
                "input": tc.arguments,
            },
        }));
    }

    for tr in &msg.tool_results {
        blocks.push(serde_json::json!({
            "type": text_type,
            "text": render_tool_result(tr),
            CASR_TOOL_RESULT_FIELD: {
                "tool_use_id": tr.call_id,
                "content": tr.content,
                "is_error": tr.is_error,
            },
        }));
    }

    // Avoid empty response payloads in provider-native output.
    if blocks.is_empty() {
        blocks.push(serde_json::json!({
            "type": text_type,
            "text": msg.content,
        }));
    }

    serde_json::Value::Array(blocks)
}

/// Render a tool call as model-readable text in Codex's importer tag format.
fn render_tool_call(tc: &ToolCall) -> String {
    let input = match &tc.arguments {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    match input {
        Some(input) if !input.is_empty() => format!(
            "[{EXTERNAL_AGENT_TOOL_CALL_TAG}: {}]\ninput: {input}\n[/{EXTERNAL_AGENT_TOOL_CALL_TAG}]",
            tc.name
        ),
        _ => format!(
            "[{EXTERNAL_AGENT_TOOL_CALL_TAG}: {}]\n[/{EXTERNAL_AGENT_TOOL_CALL_TAG}]",
            tc.name
        ),
    }
}

/// Render a tool result as model-readable text in Codex's importer tag format.
fn render_tool_result(tr: &ToolResult) -> String {
    let label = if tr.is_error {
        format!("[{EXTERNAL_AGENT_TOOL_RESULT_TAG}: error]")
    } else {
        format!("[{EXTERNAL_AGENT_TOOL_RESULT_TAG}]")
    };
    if tr.content.is_empty() {
        format!("{label}\n[/{EXTERNAL_AGENT_TOOL_RESULT_TAG}]")
    } else {
        format!(
            "{label}\n{}\n[/{EXTERNAL_AGENT_TOOL_RESULT_TAG}]",
            tr.content
        )
    }
}

/// Join every text block of a written `content` array — the message text plus
/// rendered tool calls/results — into the text shown in the Codex UI.
fn codex_content_display_text(content: &serde_json::Value) -> String {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(|v| v.as_str()))
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

fn codex_token_count_info(extra: &serde_json::Value) -> Option<serde_json::Value> {
    let mut sources: Vec<&serde_json::Value> = Vec::new();
    sources.push(extra);
    if let Some(payload) = extra.get("payload") {
        sources.push(payload);
    }

    let mut candidates: Vec<&serde_json::Value> = Vec::new();
    for source in sources {
        if let Some(usage) = source.get("usage") {
            candidates.push(usage);
        }
        if let Some(token_count) = source.get("token_count") {
            if let Some(info) = token_count.get("info") {
                candidates.push(info);
            }
            candidates.push(token_count);
        }
        candidates.push(source);
    }

    for candidate in candidates {
        let Some(obj) = candidate.as_object() else {
            continue;
        };

        let mut info = serde_json::Map::new();
        insert_token_count(&mut info, obj, "input_tokens", "inputTokens");
        insert_token_count(&mut info, obj, "output_tokens", "outputTokens");
        insert_token_count(&mut info, obj, "total_tokens", "totalTokens");
        insert_token_count(&mut info, obj, "cached_input_tokens", "cachedInputTokens");
        insert_token_count(&mut info, obj, "reasoning_tokens", "reasoningTokens");

        if !info.is_empty() {
            return Some(serde_json::Value::Object(info));
        }
    }

    None
}

fn insert_token_count(
    out: &mut serde_json::Map<String, serde_json::Value>,
    obj: &serde_json::Map<String, serde_json::Value>,
    snake: &str,
    camel: &str,
) {
    if let Some(value) = obj.get(snake).or_else(|| obj.get(camel))
        && let Some(num) = token_count_number(value)
    {
        out.insert(snake.to_string(), serde_json::Value::Number(num.into()));
    }
}

fn token_count_number(value: &serde_json::Value) -> Option<i64> {
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    if let Some(u) = value.as_u64() {
        return i64::try_from(u).ok();
    }
    value.as_str().and_then(|s| s.parse::<i64>().ok())
}

// ---------------------------------------------------------------------------
// JSONL / legacy JSON parsing
// ---------------------------------------------------------------------------

impl Codex {
    /// Parse modern JSONL envelope format.
    fn read_jsonl(&self, path: &Path, content: &str) -> anyhow::Result<CanonicalSession> {
        // This file's own id and folder win over those of the files it continues.
        let meta = find_session_meta(content.lines());
        let mut session_id: Option<String> = meta.as_ref().and_then(meta_id).map(String::from);
        let mut workspace: Option<PathBuf> = meta
            .as_ref()
            .and_then(|m| m.pointer("/payload/cwd"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let (bases, missing_base) = meta
            .as_ref()
            .map_or_else(|| (Vec::new(), None), |meta| base_segments(path, meta));

        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;
        let mut messages: Vec<CanonicalMessage> = Vec::new();
        let mut models: Vec<String> = Vec::new();
        let mut source_model: Option<String> = None;
        let mut skipped: usize = 0;

        // Each line comes with the first ordinal its file no longer contributes.
        let lines = bases
            .iter()
            .map(|base| (base.content.as_str(), base.end_ordinal))
            .chain(std::iter::once((content, u64::MAX)))
            .flat_map(|(content, end)| (1_usize..).zip(content.lines()).map(move |l| (l, end)));

        for ((line_num, line), end_ordinal) in lines {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let envelope: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    warn!(line = line_num, error = %e, "skipping malformed JSON line");
                    skipped += 1;
                    continue;
                }
            };

            // The user rewound past this record.
            if envelope
                .get("ordinal")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|ordinal| ordinal >= end_ordinal)
            {
                continue;
            }

            let event_type = envelope.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let payload = envelope.get("payload");

            // Extract timestamp from envelope level.
            let ts = envelope.get("timestamp").and_then(parse_timestamp);
            if let Some(t) = ts {
                started_at = Some(started_at.map_or(t, |s: i64| s.min(t)));
                ended_at = Some(ended_at.map_or(t, |e: i64| e.max(t)));
            }

            match event_type {
                "session_meta" => {
                    if let Some(p) = payload {
                        if session_id.is_none() {
                            session_id = p.get("id").and_then(|v| v.as_str()).map(String::from);
                        }
                        if workspace.is_none() {
                            workspace = p.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from);
                        }
                        if source_model.is_none() {
                            source_model = p[SOURCE_MODEL_FIELD].as_str().map(String::from);
                        }
                    }
                }
                // Codex writes one for each turn.
                "turn_context" => {
                    models.extend(envelope["payload"]["model"].as_str().map(String::from));
                }
                "response_item" => {
                    if let Some(p) = payload {
                        // `function_call_output` / `custom_tool_call_output` events
                        // carry no `role` field and would otherwise default to
                        // "assistant". The Anthropic API (and Claude Code resume)
                        // require tool results to live in *user* turns, so we
                        // classify them as Tool — target writers map Tool → user side.
                        let payload_type =
                            p.get("type").and_then(|v| v.as_str()).unwrap_or_default();
                        let role = if matches!(
                            payload_type,
                            "function_call_output" | "custom_tool_call_output"
                        ) {
                            MessageRole::Tool
                        } else {
                            let role_str = p
                                .get("role")
                                .and_then(|v| v.as_str())
                                .unwrap_or("assistant");
                            normalize_role(role_str)
                        };

                        let content_val = p.get("content");
                        let text = codex_extract_text_content(content_val);
                        let mut tool_calls = codex_extract_tool_calls(content_val);
                        tool_calls.extend(codex_extract_payload_tool_calls(p));
                        let mut tool_results = codex_extract_tool_results(content_val);
                        tool_results.extend(codex_extract_payload_tool_results(p));

                        if text.trim().is_empty()
                            && tool_calls.is_empty()
                            && tool_results.is_empty()
                        {
                            trace!(line = line_num, "skipping empty response_item");
                            continue;
                        }

                        let next_message = CanonicalMessage {
                            idx: 0,
                            role,
                            content: text,
                            timestamp: ts,
                            author: None,
                            tool_calls,
                            tool_results,
                            extra: envelope,
                        };

                        // Some Codex files mirror user turns in both
                        // `response_item(message:user)` and `event_msg(user_message)`.
                        // Drop exact adjacent duplicates to preserve clean alternation.
                        if messages
                            .last()
                            .is_some_and(|prev| is_mirrored_prompt(prev, &next_message))
                        {
                            trace!(line = line_num, "skipping duplicate user response_item");
                            continue;
                        }

                        messages.push(next_message);
                    }
                }
                "event_msg" => {
                    if let Some(p) = payload {
                        let sub_type = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match sub_type {
                            "user_message" => {
                                let text = p
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if !text.trim().is_empty() {
                                    let next_message = CanonicalMessage {
                                        idx: 0,
                                        role: MessageRole::User,
                                        content: text,
                                        timestamp: ts,
                                        author: None,
                                        tool_calls: vec![],
                                        tool_results: vec![],
                                        extra: envelope,
                                    };

                                    if messages
                                        .last()
                                        .is_some_and(|prev| is_mirrored_prompt(prev, &next_message))
                                    {
                                        trace!(
                                            line = line_num,
                                            "skipping duplicate user event_msg"
                                        );
                                        continue;
                                    }

                                    messages.push(next_message);
                                }
                            }
                            "agent_reasoning" => {
                                let text = p
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if !text.trim().is_empty() {
                                    messages.push(CanonicalMessage {
                                        idx: 0,
                                        role: MessageRole::Assistant,
                                        content: text,
                                        timestamp: ts,
                                        author: Some("reasoning".to_string()),
                                        tool_calls: vec![],
                                        tool_results: vec![],
                                        extra: envelope,
                                    });
                                }
                            }
                            _ => {
                                trace!(
                                    line = line_num,
                                    sub_type, "skipping non-conversational event_msg"
                                );
                            }
                        }
                    }
                }
                "compacted" => {
                    // A compaction event replaces all accumulated history with a
                    // condensed `replacement_history` snapshot — the source
                    // agent's live context at that point. Resetting here means
                    // the converted session mirrors the *live* context rather than
                    // replaying the full on-disk archive (a session can compact
                    // dozens of times; only the final snapshot plus post-compaction
                    // events are actually in context).
                    if let Some(p) = payload {
                        let mut replacement: Vec<CanonicalMessage> = Vec::new();
                        if let Some(items) = p.get("replacement_history").and_then(|v| v.as_array())
                        {
                            for item in items {
                                let item_type = item
                                    .get("type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                let role = if matches!(
                                    item_type,
                                    "function_call_output" | "custom_tool_call_output"
                                ) {
                                    MessageRole::Tool
                                } else {
                                    let role_str = item
                                        .get("role")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("assistant");
                                    normalize_role(role_str)
                                };
                                let content_val = item.get("content");
                                let text = codex_extract_text_content(content_val);
                                let mut tool_calls = codex_extract_tool_calls(content_val);
                                tool_calls.extend(codex_extract_payload_tool_calls(item));
                                let mut tool_results = codex_extract_tool_results(content_val);
                                tool_results.extend(codex_extract_payload_tool_results(item));
                                if text.trim().is_empty()
                                    && tool_calls.is_empty()
                                    && tool_results.is_empty()
                                {
                                    continue;
                                }
                                replacement.push(CanonicalMessage {
                                    idx: 0,
                                    role,
                                    content: text,
                                    timestamp: ts,
                                    author: None,
                                    tool_calls,
                                    tool_results,
                                    extra: serde_json::Value::Null,
                                });
                            }
                        }
                        // An optional free-text summary accompanying the compaction.
                        if let Some(summary) = p.get("message").and_then(|v| v.as_str())
                            && !summary.trim().is_empty()
                        {
                            replacement.push(CanonicalMessage {
                                idx: 0,
                                role: MessageRole::Assistant,
                                content: summary.to_string(),
                                timestamp: ts,
                                author: Some("summary".to_string()),
                                tool_calls: vec![],
                                tool_results: vec![],
                                extra: serde_json::Value::Null,
                            });
                        }
                        debug!(
                            line = line_num,
                            replaced = messages.len(),
                            kept = replacement.len(),
                            "codex compaction: resetting history to replacement_history"
                        );
                        messages = replacement;
                    }
                }
                _ => {
                    trace!(line = line_num, event_type, "skipping unknown event type");
                }
            }
        }

        reindex_messages(&mut messages);
        let mut session = self.build_session(
            path, session_id, workspace, started_at, ended_at, messages, skipped,
        )?;
        session.model_name = most_used_model(models.iter().map(String::as_str)).or(source_model);
        session.warn_of_skipped_lines(skipped);
        if let Some(segment) = missing_base {
            warn!(path = %path.display(), segment, "start of the Codex session not found");
            session.add_read_warning(format!(
                "The start of this Codex session is missing. It continues an earlier \
                 rollout ({segment}) that casr could not find or read. Only the later part \
                 was converted."
            ));
        }
        Ok(session)
    }

    /// Parse legacy single-JSON format: `{ "session": {…}, "items": […] }`.
    #[cfg(test)]
    fn read_legacy_json(&self, path: &Path, content: &str) -> anyhow::Result<CanonicalSession> {
        let root: serde_json::Value = serde_json::from_str(content)
            .with_context(|| format!("failed to parse legacy JSON {}", path.display()))?;
        self.read_legacy_json_value(path, root)
    }

    /// Parse an already-decoded legacy single-JSON value without re-parsing.
    fn read_legacy_json_value(
        &self,
        path: &Path,
        root: serde_json::Value,
    ) -> anyhow::Result<CanonicalSession> {
        let session_obj = root.get("session");
        let session_id = session_obj
            .and_then(|s| s.get("id"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let workspace = session_obj
            .and_then(|s| s.get("cwd"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from);

        let items = root
            .get("items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut messages = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;

        for item in &items {
            let role_str = item
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("assistant");
            let role = normalize_role(role_str);

            let text = item.get("content").map(flatten_content).unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }

            let ts = item.get("timestamp").and_then(parse_timestamp);
            if let Some(t) = ts {
                started_at = Some(started_at.map_or(t, |s: i64| s.min(t)));
                ended_at = Some(ended_at.map_or(t, |e: i64| e.max(t)));
            }

            messages.push(CanonicalMessage {
                idx: 0,
                role,
                content: text,
                timestamp: ts,
                author: None,
                tool_calls: vec![],
                tool_results: vec![],
                extra: item.clone(),
            });
        }

        reindex_messages(&mut messages);
        self.build_session(
            path, session_id, workspace, started_at, ended_at, messages, 0,
        )
    }

    /// Assemble the final `CanonicalSession` from parsed data.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal builder; clarity > refactoring"
    )]
    fn build_session(
        &self,
        path: &Path,
        session_id: Option<String>,
        workspace: Option<PathBuf>,
        started_at: Option<i64>,
        ended_at: Option<i64>,
        messages: Vec<CanonicalMessage>,
        skipped: usize,
    ) -> anyhow::Result<CanonicalSession> {
        // Derive session ID from relative path if not in content.
        let session_id = session_id.unwrap_or_else(|| {
            let plain = is_compressed(path).then(|| other_name(path));
            let path = plain.as_deref().unwrap_or(path);
            if let Some(sessions_dir) = Self::sessions_dir()
                && let Ok(rel) = path.strip_prefix(&sessions_dir)
            {
                return rel.with_extension("").to_string_lossy().to_string();
            }
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
        });

        let title = typed_title(&messages, is_codex_record);

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "source".into(),
            serde_json::Value::String("codex".to_string()),
        );

        debug!(
            session_id,
            messages = messages.len(),
            skipped,
            "Codex session parsed"
        );

        Ok(CanonicalSession {
            session_id,
            provider_slug: "codex".to_string(),
            workspace,
            title,
            started_at,
            ended_at,
            messages,
            metadata: serde_json::Value::Object(metadata),
            source_path: path.to_path_buf(),
            model_name: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Extract only plain assistant/user text from Codex content blocks.
///
/// We intentionally ignore `tool_use` and `tool_result` blocks here because
/// those are parsed into structured `tool_calls` / `tool_results` separately.
/// Including tool blocks in flattened text causes read-back content inflation
/// and spurious verification mismatches.
fn codex_extract_text_content(content: Option<&serde_json::Value>) -> String {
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
                        // Rendered tool call/result blocks are restored as
                        // structured tool payloads, not message text.
                        if obj.contains_key(CASR_TOOL_CALL_FIELD)
                            || obj.contains_key(CASR_TOOL_RESULT_FIELD)
                        {
                            continue;
                        }
                        let block_type = obj.get("type").and_then(|v| v.as_str());
                        if (matches!(
                            block_type,
                            Some("text") | Some("input_text") | Some("output_text")
                        ) || block_type.is_none())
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

/// Extract tool calls from Codex content blocks.
///
/// Recognizes both Anthropic-style `tool_use` blocks and the rendered text
/// blocks casr writes, whose structured call lives in [`CASR_TOOL_CALL_FIELD`].
fn codex_extract_tool_calls(content: Option<&serde_json::Value>) -> Vec<ToolCall> {
    let Some(serde_json::Value::Array(blocks)) = content else {
        return vec![];
    };
    blocks
        .iter()
        .filter_map(|block| {
            let obj = block.as_object()?;
            let call = match obj.get(CASR_TOOL_CALL_FIELD) {
                Some(sidecar) => sidecar.as_object()?,
                None if obj.get("type")?.as_str()? == "tool_use" => obj,
                None => return None,
            };
            Some(ToolCall {
                id: call.get("id").and_then(|v| v.as_str()).map(String::from),
                name: call
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                arguments: call
                    .get("input")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            })
        })
        .collect()
}

/// Extract tool results from Codex content blocks.
///
/// Recognizes both Anthropic-style `tool_result` blocks and the rendered text
/// blocks casr writes, whose structured result lives in
/// [`CASR_TOOL_RESULT_FIELD`].
fn codex_extract_tool_results(content: Option<&serde_json::Value>) -> Vec<ToolResult> {
    let Some(serde_json::Value::Array(blocks)) = content else {
        return vec![];
    };
    blocks
        .iter()
        .filter_map(|block| {
            let obj = block.as_object()?;
            let obj = match obj.get(CASR_TOOL_RESULT_FIELD) {
                Some(sidecar) => sidecar.as_object()?,
                None if obj.get("type")?.as_str()? == "tool_result" => obj,
                None => return None,
            };
            Some(ToolResult {
                call_id: obj
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                content: obj
                    .get("content")
                    .and_then(|v| v.as_str())
                    .or_else(|| obj.get("output").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string(),
                is_error: obj
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            })
        })
        .collect()
}

fn codex_extract_payload_tool_calls(payload: &serde_json::Value) -> Vec<ToolCall> {
    let payload_type = payload
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !matches!(payload_type, "function_call" | "custom_tool_call") {
        return vec![];
    }

    let arguments = payload
        .get("arguments")
        .or_else(|| payload.get("input"))
        .or_else(|| payload.get("args"))
        .map(codex_parse_arguments_value)
        .unwrap_or(serde_json::Value::Null);

    vec![ToolCall {
        id: payload
            .get("call_id")
            .or_else(|| payload.get("id"))
            .or_else(|| payload.get("tool_use_id"))
            .and_then(|v| v.as_str())
            .map(String::from),
        name: payload
            .get("name")
            .or_else(|| payload.pointer("/function/name"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        arguments,
    }]
}

fn codex_extract_payload_tool_results(payload: &serde_json::Value) -> Vec<ToolResult> {
    let payload_type = payload
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !matches!(
        payload_type,
        "function_call_output" | "custom_tool_call_output"
    ) {
        return vec![];
    }

    let content = payload
        .get("output")
        .or_else(|| payload.get("content"))
        .or_else(|| payload.get("result"))
        .map(flatten_content)
        .unwrap_or_default();
    let is_error = payload
        .get("is_error")
        .and_then(|v| v.as_bool())
        .or_else(|| {
            payload
                .get("status")
                .and_then(|v| v.as_str())
                .map(|status| status == "error")
        })
        .unwrap_or(false);

    vec![ToolResult {
        call_id: payload
            .get("call_id")
            .or_else(|| payload.get("tool_use_id"))
            .or_else(|| payload.get("id"))
            .and_then(|v| v.as_str())
            .map(String::from),
        content,
        is_error,
    }]
}

fn codex_parse_arguments_value(value: &serde_json::Value) -> serde_json::Value {
    if let Some(text) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) {
            parsed
        } else {
            serde_json::Value::String(text.to_string())
        }
    } else {
        value.clone()
    }
}

// ---------------------------------------------------------------------------
// Rollout files, threads and segments
//
// A thread can span several rollout files. When the user rewinds a paginated
// thread, Codex leaves its file alone and continues in a new one, named
// `rollout-<time>-<thread>_<segment>.jsonl`. The `session_meta` of that file
// says where it branches off: `history_base` names a segment (the first file's
// segment id is the thread id) and the first ordinal that is no longer part of
// the conversation. A fork uses the same field to point at another thread.
// ---------------------------------------------------------------------------

/// The ids in a rollout file name,
/// `rollout-<YYYY-MM-DDThh-mm-ss>-<thread>[_<segment>]`.
#[derive(Debug, PartialEq, Eq)]
struct RolloutName<'a> {
    thread: &'a str,
    segment: &'a str,
}

impl<'a> RolloutName<'a> {
    fn parse(stem: &'a str) -> Option<Self> {
        const TIME: &[u8] = b"0000-00-00T00-00-00";
        let (time, ids) = stem
            .strip_prefix("rollout-")?
            .split_at_checked(TIME.len())?;
        let is_time = time.bytes().zip(TIME).all(|(byte, &shape)| match shape {
            b'0' => byte.is_ascii_digit(),
            _ => byte == shape,
        });
        let ids = ids.strip_prefix('-').filter(|ids| !ids.is_empty())?;
        if !is_time {
            return None;
        }
        Some(match ids.split_once('_') {
            Some((thread, segment)) if uuid::Uuid::try_parse(segment).is_ok() => {
                Self { thread, segment }
            }
            _ => Self {
                thread: ids,
                segment: ids,
            },
        })
    }

    fn of(path: &'a Path) -> Option<Self> {
        Self::parse(rollout_stem(path)?)
    }
}

/// How rollout file names end. Codex compresses older rollouts in place, from
/// `.jsonl` to `.jsonl.zst`. `.json` is the legacy format.
const ROLLOUT_ENDINGS: [&str; 3] = [".jsonl", ".jsonl.zst", ".json"];

/// The name of a rollout file without its ending.
fn rollout_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    if !name.starts_with("rollout-") {
        return None;
    }
    ROLLOUT_ENDINGS
        .iter()
        .find_map(|ending| name.strip_suffix(ending))
}

fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

/// The name a rollout has after Codex compresses it, or had before.
fn other_name(path: &Path) -> PathBuf {
    if is_compressed(path) {
        return path.with_extension("");
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".zst");
    PathBuf::from(name)
}

/// Open a rollout, decompressing it on the way if needed.
///
/// Codex can compress a file after casr found it, so a path that is gone is
/// tried once under its other name.
fn open_rollout(path: &Path) -> std::io::Result<Box<dyn BufRead>> {
    let (file, compressed) = match std::fs::File::open(path) {
        Ok(file) => (file, is_compressed(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::File::open(other_name(path)) {
                Ok(file) => (file, !is_compressed(path)),
                Err(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    if compressed {
        trace!(path = %path.display(), "reading a compressed Codex rollout");
        let decoder = zstd::stream::read::Decoder::new(file)?;
        return Ok(Box::new(BufReader::new(decoder)));
    }
    Ok(Box::new(BufReader::new(file)))
}

/// Read a whole rollout, decompressed.
fn read_rollout(path: &Path) -> std::io::Result<String> {
    let mut content = String::new();
    open_rollout(path)?.read_to_string(&mut content)?;
    Ok(content)
}

/// Every rollout file in a Codex sessions folder. A rollout that is there both
/// plain and compressed is returned once, plain.
fn rollout_files(dir: &Path, max_depth: usize) -> impl Iterator<Item = PathBuf> + use<> {
    WalkDir::new(dir)
        .max_depth(max_depth)
        .into_iter()
        .filter_map(Result::ok)
        .map(walkdir::DirEntry::into_path)
        .filter(|path| rollout_stem(path).is_some() && path.is_file())
        .filter(|path| !(is_compressed(path) && other_name(path).is_file()))
}

/// Folder depth of `sessions/YYYY/MM/DD/<rollout>`, with one level to spare.
const SESSIONS_DEPTH: usize = 5;

/// The path that [`find_thread`] finds.
fn find_rollout(sessions_dir: &Path, session_id: &str) -> Option<PathBuf> {
    find_thread(sessions_dir, session_id).map(|found| found.path)
}

/// Find the rollout for a session id: a path relative to the sessions folder,
/// a rollout file name, or a whole thread id. Part of an id matches nothing.
///
/// When several files belong to the thread, the newest one is returned. If they
/// are copies, and not parts of it, there is a warning.
fn find_thread(sessions_dir: &Path, session_id: &str) -> Option<FoundSession> {
    // An absolute path would replace the sessions folder in `join`, and `..`
    // would leave it.
    if session_id.is_empty()
        || !Path::new(session_id)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }

    for ext in ["", ".jsonl", ".jsonl.zst", ".zst", ".json"] {
        let candidate = sessions_dir.join(format!("{session_id}{ext}"));
        if candidate.is_file() {
            debug!(path = %candidate.display(), rule = "relative path", "found Codex session");
            return Some(candidate.into());
        }
    }

    let files: Vec<PathBuf> = rollout_files(sessions_dir, SESSIONS_DEPTH).collect();
    let mut rule = "file name";
    let mut found: Vec<PathBuf> = files
        .iter()
        .filter(|path| {
            let named = |path: &Path| path.file_name().is_some_and(|name| name == session_id);
            rollout_stem(path) == Some(session_id)
                || named(path)
                || named(&other_name(path))
                || RolloutName::of(path)
                    .is_some_and(|name| name.thread.eq_ignore_ascii_case(session_id))
        })
        .cloned()
        .collect();
    if found.is_empty() {
        rule = "session_meta";
        found = files
            .into_iter()
            .filter(|path| {
                session_meta(path)
                    .as_ref()
                    .and_then(meta_id)
                    .is_some_and(|id| id.eq_ignore_ascii_case(session_id))
            })
            .collect();
    }

    let newest = found
        .iter()
        .max_by_key(|path| (session_meta(path).as_ref().and_then(meta_time), *path))?
        .clone();
    debug!(path = %newest.display(), rule, files = found.len(), "found Codex session");

    let segment = |path| RolloutName::of(path).map(|name| name.segment);
    let copies = found
        .iter()
        .filter(|path| segment(path) == segment(&newest))
        .count();
    let mut warnings = Vec::new();
    if copies > 1 {
        warn!(
            session_id,
            copies,
            path = %newest.display(),
            "several copies of this Codex session exist; using the newest"
        );
        warnings.push(format!(
            "There are {copies} copies of this Codex session. casr read the newest one: {}",
            newest.display()
        ));
    }
    Some(FoundSession {
        path: newest,
        warnings,
    })
}

/// Every thread in the sessions folder, with the file that holds its current
/// conversation. Files without a thread id are listed under their file name.
fn list_threads(sessions_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut threads: HashMap<String, (Option<i64>, PathBuf)> = HashMap::new();
    let mut unnamed: Vec<(String, PathBuf)> = Vec::new();

    for path in rollout_files(sessions_dir, SESSIONS_DEPTH) {
        let meta = session_meta(&path);
        let Some(id) = meta.as_ref().and_then(meta_id) else {
            if let Some(stem) = rollout_stem(&path).map(String::from) {
                unnamed.push((stem, path));
            }
            continue;
        };
        let candidate = (meta.as_ref().and_then(meta_time), path);
        match threads.entry(id.to_string()) {
            Entry::Vacant(entry) => {
                entry.insert(candidate);
            }
            Entry::Occupied(mut entry) => {
                if candidate > *entry.get() {
                    entry.insert(candidate);
                }
            }
        }
    }

    threads
        .into_iter()
        .map(|(id, (_, path))| (id, path))
        .chain(unnamed)
        .collect()
}

/// The `session_meta` record near the start of a rollout file. Only the start
/// is read and decompressed.
fn session_meta(path: &Path) -> Option<serde_json::Value> {
    find_session_meta(open_rollout(path).ok()?.lines().map_while(Result::ok))
}

fn find_session_meta(lines: impl Iterator<Item = impl AsRef<str>>) -> Option<serde_json::Value> {
    lines
        .take(64)
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.as_ref().trim()).ok())
        .find(|record| record.get("type").and_then(|v| v.as_str()) == Some("session_meta"))
}

/// The thread id in a `session_meta` record.
fn meta_id(meta: &serde_json::Value) -> Option<&str> {
    meta.pointer("/payload/id")?.as_str()
}

/// When a rollout file was started. The time in the file name does not order
/// files: it can be local time or UTC.
fn meta_time(meta: &serde_json::Value) -> Option<i64> {
    meta.get("timestamp").and_then(parse_timestamp)
}

/// The segment a rollout continues, and the first ordinal it leaves out.
fn history_base(meta: &serde_json::Value) -> Option<(String, u64)> {
    let base = meta.pointer("/payload/history_base")?;
    // Codex calls the field `thread_id`, but it holds a segment id.
    let segment = base.get("thread_id")?.as_str()?;
    let end_ordinal = base.get("end_ordinal_exclusive")?.as_u64()?;
    Some((segment.to_string(), end_ordinal))
}

/// An earlier rollout that is part of a conversation, up to `end_ordinal`.
struct BaseSegment {
    content: String,
    end_ordinal: u64,
}

/// Collect the rollouts that the one at `path` continues, oldest first.
///
/// Also returns the id of a segment that could not be read. The conversation
/// is then missing everything up to that point.
fn base_segments(path: &Path, meta: &serde_json::Value) -> (Vec<BaseSegment>, Option<String>) {
    let mut bases: Vec<BaseSegment> = Vec::new();
    let mut missing = None;
    let mut next = history_base(meta);
    if next.is_none() {
        return (bases, missing);
    }

    let files = sibling_rollouts(path);
    let mut seen: HashSet<String> = HashSet::new();
    let mut end = u64::MAX;
    while let Some((segment, end_ordinal)) = next {
        let content = files
            .iter()
            .filter(|file| {
                RolloutName::of(file)
                    .is_some_and(|name| name.segment.eq_ignore_ascii_case(&segment))
            })
            .max()
            .filter(|file| file.as_path() != path && seen.insert(segment.clone()))
            .and_then(|file| read_rollout(file).ok());
        let Some(content) = content else {
            missing = Some(segment);
            break;
        };
        // A later segment can branch off before an earlier one did.
        end = end.min(end_ordinal);
        debug!(
            segment,
            end_ordinal = end,
            "Codex session continues an earlier rollout"
        );
        next = find_session_meta(content.lines())
            .as_ref()
            .and_then(history_base);
        bases.push(BaseSegment {
            content,
            end_ordinal: end,
        });
    }
    bases.reverse();
    (bases, missing)
}

/// The rollouts that can hold a base of the one at `path`: everything in the
/// same Codex home, archived threads included, or the files next to it when it
/// is not in a Codex home.
fn sibling_rollouts(path: &Path) -> Vec<PathBuf> {
    const FOLDERS: [&str; 2] = ["sessions", "archived_sessions"];
    let home = path
        .ancestors()
        .skip(1)
        .take(SESSIONS_DEPTH)
        .find(|dir| FOLDERS.iter().any(|name| dir.ends_with(name)))
        .and_then(Path::parent);
    match (home, path.parent()) {
        (Some(home), _) => FOLDERS
            .iter()
            .flat_map(|name| rollout_files(&home.join(name), SESSIONS_DEPTH))
            .collect(),
        (None, Some(dir)) => rollout_files(dir, 1).collect(),
        (None, None) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CASR_TOOL_CALL_FIELD, CASR_TOOL_RESULT_FIELD, Codex, codex_events_for_message,
        render_tool_call, render_tool_result, rollout_path, thread_labels,
    };
    use serde_json::json;
    use std::path::Path;

    use crate::model::{
        CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, ToolCall, ToolResult,
        read_warnings_from_metadata,
    };
    use crate::providers::Provider;

    const THREAD_A: &str = "4d566b2c-0000-4000-8000-00000000000a";
    const THREAD_B: &str = "50e976ec-0000-4000-8000-00000000000b";
    const SEGMENT_1: &str = "01a2516d-0000-7000-8000-000000000001";
    const SEGMENT_2: &str = "01a25173-0000-7000-8000-000000000002";

    /// A sandboxed Codex home.
    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::TempDir::new().expect("tempdir"))
        }

        fn sessions(&self) -> std::path::PathBuf {
            self.0.path().join("sessions")
        }

        /// Write a rollout whose records are user turns with these ordinals.
        /// `minute` is when Codex started the file.
        fn rollout(
            &self,
            folder: &str,
            ids: &str,
            minute: u32,
            base: Option<(&str, u64)>,
            turns: std::ops::Range<u64>,
            label: &str,
        ) -> std::path::PathBuf {
            let thread = ids.split('_').next().expect("thread id");
            let started = format!("2026-12-07T16:{minute:02}:00.000Z");
            let mut payload =
                json!({"id": thread, "cwd": format!("/data/{label}"), "timestamp": started});
            if let Some((segment, end)) = base {
                payload["history_base"] = json!({
                    "thread_id": segment, "end_ordinal_exclusive": end, "end_byte_offset": 1
                });
            }
            let mut lines = vec![
                json!({"type": "session_meta", "timestamp": started, "ordinal": turns.start,
                       "payload": payload})
                .to_string(),
            ];
            for ordinal in turns {
                lines.push(
                    json!({"type": "response_item", "timestamp": started, "ordinal": ordinal,
                           "payload": {"type": "message", "role": "user", "content": [
                               {"type": "input_text", "text": format!("{label}-{ordinal}")}]}})
                    .to_string(),
                );
            }
            // The time in the name runs backwards on purpose: it must not matter.
            let name = format!("rollout-2026-12-07T10-{:02}-00-{ids}.jsonl", 59 - minute);
            let dir = self.0.path().join(folder);
            std::fs::create_dir_all(&dir).expect("create dir");
            let path = dir.join(name);
            std::fs::write(&path, lines.join("\n")).expect("write rollout");
            path
        }
    }

    const DAY: &str = "sessions/2026/12/07";

    fn texts(path: &Path) -> Vec<String> {
        let session = Codex.read_session(path).expect("read");
        session.messages.into_iter().map(|m| m.content).collect()
    }

    #[test]
    fn rollout_name_splits_thread_and_segment() {
        let parse = super::RolloutName::parse;
        let time = "rollout-2026-12-07T10-54-24";

        let plain = format!("{time}-{THREAD_A}");
        let name = parse(&plain).expect("plain name");
        assert_eq!((name.thread, name.segment), (THREAD_A, THREAD_A));

        let rewound = format!("{time}-{THREAD_A}_{SEGMENT_1}");
        let name = parse(&rewound).expect("segment name");
        assert_eq!((name.thread, name.segment), (THREAD_A, SEGMENT_1));

        // Only a UUID after `_` is a segment id.
        let underscore = format!("{time}-my_session");
        assert_eq!(parse(&underscore).expect("name").thread, "my_session");

        for other in [
            "rollout-1",
            "rollout-",
            "notes",
            time,
            "rollout-2026-12-07T10-54-2é-x",
        ] {
            assert_eq!(parse(other), None, "{other}");
        }
    }

    #[test]
    fn find_rollout_matches_whole_ids_only() {
        let home = Home::new();
        let path = home.rollout(DAY, THREAD_A, 1, None, 0..2, "a");
        let find = |id: &str| super::find_rollout(&home.sessions(), id);

        assert_eq!(find(THREAD_A).as_ref(), Some(&path));
        assert_eq!(find(&THREAD_A.to_uppercase()).as_ref(), Some(&path));

        let stem = path.file_stem().and_then(|s| s.to_str()).expect("stem");
        assert_eq!(find(stem).as_ref(), Some(&path));
        assert_eq!(find(&format!("{stem}.jsonl")).as_ref(), Some(&path));
        assert_eq!(find(&format!("2026/12/07/{stem}")).as_ref(), Some(&path));
        assert_eq!(
            find(&format!("2026/12/07/{stem}.jsonl")).as_ref(),
            Some(&path)
        );

        for part in [
            "",
            "a",
            "0a",
            "00000000000a",
            &THREAD_A[1..],
            &THREAD_A[..8],
        ] {
            assert_eq!(find(part), None, "part of an id: {part:?}");
        }
    }

    #[test]
    fn find_rollout_stays_in_the_sessions_folder() {
        let home = Home::new();
        home.rollout(DAY, THREAD_A, 1, None, 0..2, "a");
        let outside = home.0.path().join("outside.jsonl");
        std::fs::write(&outside, "{}").expect("write");

        for id in [
            outside.to_str().expect("utf-8 path"),
            "../outside.jsonl",
            "../outside",
            "2026/../../outside",
        ] {
            assert_eq!(super::find_rollout(&home.sessions(), id), None, "{id}");
        }
    }

    #[test]
    fn find_rollout_falls_back_to_session_meta() {
        let home = Home::new();
        let named = home.rollout(DAY, THREAD_A, 1, None, 0..2, "a");
        let renamed = named.with_file_name("rollout-1.jsonl");
        std::fs::rename(&named, &renamed).expect("rename");
        assert_eq!(
            super::find_rollout(&home.sessions(), THREAD_A),
            Some(renamed)
        );
        assert_eq!(super::find_rollout(&home.sessions(), "0a"), None);
    }

    #[test]
    fn find_rollout_picks_the_newest_of_several_copies() {
        let home = Home::new();
        home.rollout(DAY, THREAD_A, 1, None, 0..2, "old");
        let newer = home.rollout("sessions/2026/12/08", THREAD_A, 2, None, 0..2, "new");
        assert_eq!(super::find_rollout(&home.sessions(), THREAD_A), Some(newer));
    }

    #[test]
    fn rewound_thread_reads_as_its_live_conversation() {
        let home = Home::new();
        let first = home.rollout(DAY, THREAD_A, 1, None, 0..5, "first");
        let rewound = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 3)),
            3..5,
            "second",
        );

        assert_eq!(
            super::find_rollout(&home.sessions(), THREAD_A).as_ref(),
            Some(&rewound)
        );
        assert_eq!(
            super::list_threads(&home.sessions()),
            vec![(THREAD_A.to_string(), rewound.clone())]
        );
        assert_eq!(
            texts(&rewound),
            ["first-0", "first-1", "first-2", "second-3", "second-4"]
        );

        let session = Codex.read_session(&rewound).expect("read");
        assert_eq!(session.session_id, THREAD_A);
        assert_eq!(
            session.workspace.as_deref(),
            Some(Path::new("/data/second"))
        );
        assert!(read_warnings_from_metadata(&session.metadata).is_empty());

        // Naming the first file still reads that file.
        assert_eq!(texts(&first).len(), 5);
    }

    #[test]
    fn thread_rewound_twice_follows_both_bases() {
        let home = Home::new();
        home.rollout(DAY, THREAD_A, 1, None, 0..5, "first");
        home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 2)),
            2..6,
            "second",
        );
        let last = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_2}"),
            3,
            Some((SEGMENT_1, 4)),
            4..5,
            "third",
        );
        assert_eq!(
            super::find_rollout(&home.sessions(), THREAD_A).as_ref(),
            Some(&last)
        );
        assert_eq!(
            texts(&last),
            ["first-0", "first-1", "second-2", "second-3", "third-4"]
        );
    }

    #[test]
    fn rewind_past_an_earlier_rewind_drops_the_middle() {
        let home = Home::new();
        home.rollout(DAY, THREAD_A, 1, None, 0..5, "first");
        home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 3)),
            3..6,
            "second",
        );
        let last = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_2}"),
            3,
            Some((SEGMENT_1, 1)),
            1..2,
            "third",
        );
        assert_eq!(texts(&last), ["first-0", "third-1"]);
    }

    #[test]
    fn fork_reads_the_other_thread_but_keeps_its_own_id_and_folder() {
        let home = Home::new();
        // The original can be archived after the fork.
        home.rollout("archived_sessions", THREAD_A, 1, None, 0..4, "original");
        let fork = home.rollout(
            DAY,
            &format!("{THREAD_B}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 2)),
            2..3,
            "fork",
        );
        assert_eq!(texts(&fork), ["original-0", "original-1", "fork-2"]);

        let session = Codex.read_session(&fork).expect("read");
        assert_eq!(session.session_id, THREAD_B);
        assert_eq!(session.workspace.as_deref(), Some(Path::new("/data/fork")));
        assert_eq!(super::find_rollout(&home.sessions(), THREAD_A), None);
    }

    #[test]
    fn missing_base_warns_and_reads_the_rest() {
        let home = Home::new();
        let path = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 3)),
            3..5,
            "second",
        );
        assert_eq!(texts(&path), ["second-3", "second-4"]);
        let session = Codex.read_session(&path).expect("read");
        let warnings = read_warnings_from_metadata(&session.metadata);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(THREAD_A), "{warnings:?}");
    }

    #[test]
    fn base_cycle_ends_with_a_warning() {
        let home = Home::new();
        home.rollout(DAY, THREAD_A, 1, Some((SEGMENT_1, 9)), 0..2, "first");
        let path = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 2)),
            2..3,
            "second",
        );
        assert_eq!(texts(&path), ["first-0", "first-1", "second-2"]);
        let session = Codex.read_session(&path).expect("read");
        assert_eq!(read_warnings_from_metadata(&session.metadata).len(), 1);
    }

    /// Replace a rollout by its compressed form, as Codex does.
    fn compress(path: &Path) -> std::path::PathBuf {
        let compressed = super::other_name(path);
        let content = std::fs::read(path).expect("read rollout");
        let bytes = zstd::encode_all(content.as_slice(), 3).expect("compress");
        std::fs::write(&compressed, bytes).expect("write compressed");
        std::fs::remove_file(path).expect("remove plain");
        compressed
    }

    #[test]
    fn compressed_rollout_is_found_and_read_like_the_plain_one() {
        let home = Home::new();
        let plain = home.rollout(DAY, THREAD_A, 1, None, 0..3, "a");
        let before = Codex.read_session(&plain).expect("read plain");
        let stem = super::rollout_stem(&plain).expect("stem").to_string();
        let compressed = compress(&plain);

        for id in [
            THREAD_A.to_string(),
            stem.clone(),
            format!("{stem}.jsonl"),
            format!("{stem}.jsonl.zst"),
            format!("2026/12/07/{stem}"),
            format!("2026/12/07/{stem}.jsonl"),
        ] {
            assert_eq!(
                super::find_rollout(&home.sessions(), &id).as_ref(),
                Some(&compressed),
                "{id}"
            );
        }
        assert_eq!(
            super::list_threads(&home.sessions()),
            vec![(THREAD_A.to_string(), compressed.clone())]
        );

        let after = Codex.read_session(&compressed).expect("read compressed");
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.workspace, before.workspace);
        assert_eq!(after.started_at, before.started_at);
        assert_eq!(
            after
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>(),
            before
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        // Found just before Codex compressed it.
        assert_eq!(texts(&plain).len(), 3);
    }

    #[test]
    fn plain_rollout_wins_over_its_compressed_copy() {
        let home = Home::new();
        let plain = home.rollout(DAY, THREAD_A, 1, None, 0..3, "a");
        let content = std::fs::read(&plain).expect("read");
        compress(&plain);
        std::fs::write(&plain, content).expect("restore plain");
        assert_eq!(
            super::list_threads(&home.sessions()),
            vec![(THREAD_A.to_string(), plain.clone())]
        );
        assert_eq!(super::find_rollout(&home.sessions(), THREAD_A), Some(plain));
    }

    #[test]
    fn compressed_base_is_followed() {
        let home = Home::new();
        let first = home.rollout(DAY, THREAD_A, 1, None, 0..5, "first");
        let last = home.rollout(
            DAY,
            &format!("{THREAD_A}_{SEGMENT_1}"),
            2,
            Some((THREAD_A, 2)),
            2..3,
            "second",
        );
        compress(&first);
        assert_eq!(texts(&last), ["first-0", "first-1", "second-2"]);
        assert_eq!(texts(&compress(&last)), ["first-0", "first-1", "second-2"]);
    }

    #[test]
    fn damaged_compressed_rollout_is_an_error_not_a_short_session() {
        let home = Home::new();
        let compressed = compress(&home.rollout(DAY, THREAD_A, 1, None, 0..200, "a"));
        let bytes = std::fs::read(&compressed).expect("read");
        for damaged in [&bytes[..bytes.len() / 2], b"not zstd".as_slice()] {
            std::fs::write(&compressed, damaged).expect("write damaged");
            let error = Codex.read_session(&compressed).expect_err("damaged file");
            assert!(format!("{error:#}").contains("failed to read"), "{error:#}");
        }
    }

    #[test]
    fn other_compressed_files_are_ignored() {
        let home = Home::new();
        let plain = home.rollout(DAY, THREAD_A, 1, None, 0..1, "a");
        std::fs::write(plain.with_file_name("notes.jsonl.zst"), "x").expect("write");
        std::fs::write(plain.with_file_name("rollout-1.txt.zst"), "x").expect("write");
        assert_eq!(super::rollout_files(&home.sessions(), 5).count(), 1);
    }

    #[test]
    fn rollout_path_has_the_local_date_and_time_and_the_id() {
        let id = "019c40fd-3c51-7621-a418-68203585f589";
        for (now, zone, expected) in [
            (
                "2026-02-09T06:07:08Z",
                "UTC",
                "2026/02/09/rollout-2026-02-09T06-07-08",
            ),
            // The evening before in Chicago, and the morning after in Tokyo.
            (
                "2026-12-13T05:30:00Z",
                "America/Chicago",
                "2026/12/12/rollout-2026-12-12T23-30-00",
            ),
            (
                "2026-12-12T23:30:00Z",
                "Asia/Tokyo",
                "2026/12/13/rollout-2026-12-13T08-30-00",
            ),
            // The hour that comes twice when summer time ends.
            (
                "2026-11-01T06:30:00Z",
                "America/Chicago",
                "2026/11/01/rollout-2026-11-01T01-30-00",
            ),
            (
                "2026-11-01T07:30:00Z",
                "America/Chicago",
                "2026/11/01/rollout-2026-11-01T01-30-00",
            ),
        ] {
            let now = now
                .parse::<jiff::Timestamp>()
                .expect("valid timestamp")
                .in_tz(zone)
                .expect("known zone");
            assert_eq!(
                rollout_path(Path::new("/codex/sessions"), id, &now),
                Path::new("/codex/sessions").join(format!("{expected}-{id}.jsonl")),
                "{now}"
            );
        }
    }

    #[test]
    fn reader_title_is_what_the_user_typed() {
        let title = |texts: &[&str]| {
            let lines: Vec<String> = texts
                .iter()
                .map(|text| {
                    json!({"type": "response_item", "payload": {
                        "type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": text}]}})
                    .to_string()
                })
                .collect();
            let session = Codex
                .read_jsonl(Path::new("/tmp/rollout-test.jsonl"), &lines.join("\n"))
                .expect("rollout should parse");
            assert_eq!(session.messages.len(), texts.len(), "all are messages");
            session.title
        };

        let [shell, folder, notice] =
            harness_contexts().map(|context| Codex.render_harness_context(&context));
        let not_typed = [
            shell.as_str(),
            &folder,
            &notice,
            "# AGENTS.md instructions for /w\n\n<INSTRUCTIONS>\nBe brief.\n</INSTRUCTIONS>",
            "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nBe brief.\n</INSTRUCTIONS>",
            "<recommended_plugins>\nx\n</recommended_plugins>",
            "<external_codex_apps_open_page url=\"x\">x</external_codex_apps_open_page>",
            "<skill>\n<name>x</name>\n</skill>",
            "<turn_aborted>\nx\n</turn_aborted>",
            "<subagent_notification>\nx\n</subagent_notification>",
            // From sessions of Claude Code that Codex imported.
            "<local-command-caveat>x</local-command-caveat>",
            "<bash-stdout>x</bash-stdout><bash-stderr></bash-stderr>",
            "<task-notification>x</task-notification>",
            "[Request interrupted by user]",
        ];
        for text in not_typed {
            assert_eq!(
                title(&[text, "Fix the parser"]).as_deref(),
                Some("Fix the parser"),
                "after {text}"
            );
        }
        // The same words in a prompt are no record.
        for prompt in [
            "# AGENTS.md instructions are ignored, why?",
            "<skills> is empty",
        ] {
            assert_eq!(title(&[prompt]).as_deref(), Some(prompt));
        }

        // Without a prompt, the first command. Without one, nothing.
        assert_eq!(title(&not_typed).as_deref(), Some("! ls"));
        let imported = "<command-name>/review</command-name>\n<command-args>it</command-args>";
        assert_eq!(title(&[&folder, imported]).as_deref(), Some("/review it"));
        assert_eq!(title(&not_typed[1..]), None);
    }

    #[test]
    fn reader_model_is_the_one_most_turns_used() {
        let model = |source: Option<&str>, turns: &[&str]| {
            let mut meta = json!({"type": "session_meta", "payload": {"id": "s", "cwd": "/w"}});
            if let Some(source) = source {
                meta["payload"]["casr_source_model"] = json!(source);
            }
            let turns = turns
                .iter()
                .map(|model| json!({"type": "turn_context", "payload": {"model": model}}));
            let lines: Vec<String> = std::iter::once(meta)
                .chain(turns)
                .map(|line| line.to_string())
                .collect();
            Codex
                .read_jsonl(Path::new("/tmp/rollout-test.jsonl"), &lines.join("\n"))
                .expect("rollout should parse")
                .model_name
        };
        assert_eq!(model(None, &[]), None);
        assert_eq!(model(None, &["a", "a", "b"]).as_deref(), Some("a"));
        // As often as each other: the one used last.
        assert_eq!(model(None, &["a", "b"]).as_deref(), Some("b"));
        // The model of the session casr converted, until Codex has a turn.
        assert_eq!(model(Some("claude"), &[]).as_deref(), Some("claude"));
        assert_eq!(model(Some("claude"), &["a"]).as_deref(), Some("a"));
    }

    #[test]
    fn thread_labels_come_from_what_the_user_typed() {
        let user = |content: &str| CanonicalMessage {
            idx: 0,
            role: MessageRole::User,
            content: content.to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({}),
        };
        let labels = |title: Option<&str>, messages: Vec<CanonicalMessage>| {
            thread_labels(&CanonicalSession {
                session_id: "s".to_string(),
                provider_slug: "claude-code".to_string(),
                workspace: None,
                title: title.map(String::from),
                started_at: None,
                ended_at: None,
                messages,
                metadata: json!({}),
                source_path: "/s".into(),
                model_name: None,
            })
        };
        let pair = |title: &str, prompt: &str| (title.to_string(), prompt.to_string());

        let mut before: Vec<CanonicalMessage> = harness_contexts()
            .iter()
            .map(|context| user(&Codex.render_harness_context(context)))
            .collect();
        before.push(CanonicalMessage {
            tool_results: vec![ToolResult {
                call_id: Some("call_1".to_string()),
                content: "a.rs".to_string(),
                is_error: false,
            }],
            ..user("a.rs")
        });
        before.push(CanonicalMessage {
            extra: json!({ "synthetic": true }),
            ..user("made by casr")
        });
        before.push(user("  "));

        let mut messages = before.clone();
        messages.extend([user("Summarise the repo"), user("Thanks")]);
        assert_eq!(
            labels(None, messages.clone()),
            pair("Summarise the repo", "Summarise the repo")
        );
        assert_eq!(
            labels(Some("Repo summary"), messages.clone()),
            pair("Repo summary", "Summarise the repo")
        );
        // A title can be context, too, and is then no title.
        let context = before[0].content.clone();
        assert_eq!(
            labels(Some(&context), messages),
            pair("Summarise the repo", "Summarise the repo")
        );

        // Nothing was typed. An empty prompt would hide the thread in Codex.
        assert_eq!(
            labels(Some("Repo summary"), before.clone()),
            pair("Repo summary", "Repo summary")
        );
        let placeholder = "Resumed session (via casr)";
        assert_eq!(labels(None, before), pair(placeholder, placeholder));
        assert_eq!(labels(Some(" "), vec![]), pair(placeholder, placeholder));
    }

    #[test]
    fn assistant_events_include_tool_calls_results_and_token_count() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "Applied the patch".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![ToolCall {
                id: Some("call-1".to_string()),
                name: "apply_patch".to_string(),
                arguments: json!({"path":"src/providers/codex.rs"}),
            }],
            tool_results: vec![ToolResult {
                call_id: Some("call-1".to_string()),
                content: "ok".to_string(),
                is_error: false,
            }],
            extra: json!({
                "usage": {
                    "input_tokens": 11,
                    "output_tokens": 22,
                    "total_tokens": 33
                }
            }),
        };

        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        assert_eq!(events.len(), 3);

        // UI mirror: the reply text plus rendered tool payloads.
        assert_eq!(events[0]["type"], "event_msg");
        assert_eq!(events[0]["payload"]["type"], "agent_message");
        let display = events[0]["payload"]["message"].as_str().unwrap();
        assert!(display.starts_with("Applied the patch"));
        assert!(display.contains("[external_agent_tool_call: apply_patch]"));
        assert!(display.contains("[external_agent_tool_result]\nok\n"));

        // Model-visible history: only block types Codex can deserialize.
        assert_eq!(events[1]["type"], "response_item");
        assert_eq!(events[1]["payload"]["type"], "message");
        let content_blocks = events[1]["payload"]["content"]
            .as_array()
            .expect("response_item content should be array");
        assert_eq!(content_blocks.len(), 3);
        assert!(content_blocks.iter().all(|b| b["type"] == "output_text"));
        assert_eq!(content_blocks[0]["text"], "Applied the patch");
        assert_eq!(
            content_blocks[1]["text"],
            "[external_agent_tool_call: apply_patch]\n\
             input: {\"path\":\"src/providers/codex.rs\"}\n\
             [/external_agent_tool_call]"
        );
        assert_eq!(content_blocks[1][CASR_TOOL_CALL_FIELD]["id"], "call-1");
        assert_eq!(
            content_blocks[2]["text"],
            "[external_agent_tool_result]\nok\n[/external_agent_tool_result]"
        );
        assert_eq!(
            content_blocks[2][CASR_TOOL_RESULT_FIELD]["tool_use_id"],
            "call-1"
        );

        assert_eq!(events[2]["type"], "event_msg");
        assert_eq!(events[2]["payload"]["type"], "token_count");
        assert_eq!(events[2]["payload"]["info"]["input_tokens"], 11);
        assert_eq!(events[2]["payload"]["info"]["output_tokens"], 22);
        assert_eq!(events[2]["payload"]["info"]["total_tokens"], 33);
    }

    #[test]
    fn user_message_with_tool_payload_is_serialized_as_response_item() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::User,
            content: String::new(),
            timestamp: None,
            author: None,
            tool_calls: vec![ToolCall {
                id: Some("call-7".to_string()),
                name: "Read".to_string(),
                arguments: json!({"file_path":"src/main.rs"}),
            }],
            tool_results: vec![ToolResult {
                call_id: Some("call-7".to_string()),
                content: "fn main() {}".to_string(),
                is_error: false,
            }],
            extra: json!({}),
        };

        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        // Tool-only user turns are not prompts: no `user_message` UI entry.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "response_item");
        assert_eq!(events[0]["payload"]["type"], "message");
        assert_eq!(events[0]["payload"]["role"], "user");
        let blocks = events[0]["payload"]["content"]
            .as_array()
            .expect("response_item content should be array");
        assert_eq!(blocks.len(), 2);
        assert!(blocks.iter().all(|b| b["type"] == "input_text"));
        assert_eq!(blocks[0][CASR_TOOL_CALL_FIELD]["name"], "Read");
        assert_eq!(blocks[1][CASR_TOOL_RESULT_FIELD]["content"], "fn main() {}");
        assert_eq!(
            blocks[1]["text"],
            "[external_agent_tool_result]\nfn main() {}\n[/external_agent_tool_result]"
        );
    }

    #[test]
    fn response_item_with_only_tool_result_is_not_dropped() {
        let file_text = serde_json::to_string(&json!({
            "type": "response_item",
            "timestamp": 1700000000.0,
            "payload": {
                "role": "assistant",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call-2",
                    "content": "lint clean",
                    "is_error": false
                }]
            }
        }))
        .expect("serializable test envelope");

        let provider = Codex;
        let session = provider
            .read_jsonl(Path::new("/tmp/rollout-test.jsonl"), &file_text)
            .expect("Codex JSONL reader should parse tool_result-only response_item");

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].tool_results.len(), 1);
        assert_eq!(session.messages[0].tool_results[0].content, "lint clean");
    }

    #[test]
    fn payload_function_call_is_parsed_as_tool_call() {
        let file_text = serde_json::to_string(&json!({
            "type": "response_item",
            "timestamp": 1700000000.0,
            "payload": {
                "type": "function_call",
                "role": "assistant",
                "call_id": "call-42",
                "name": "Read",
                "arguments": "{\"file_path\":\"src/main.rs\"}"
            }
        }))
        .expect("serializable test envelope");

        let provider = Codex;
        let session = provider
            .read_jsonl(Path::new("/tmp/rollout-fc.jsonl"), &file_text)
            .expect("Codex JSONL reader should parse payload-level function_call");

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].tool_calls.len(), 1);
        assert_eq!(session.messages[0].tool_calls[0].name, "Read");
        assert_eq!(
            session.messages[0].tool_calls[0].id.as_deref(),
            Some("call-42")
        );
        assert_eq!(
            session.messages[0].tool_calls[0].arguments["file_path"],
            "src/main.rs"
        );
    }

    #[test]
    fn payload_function_call_output_is_parsed_as_tool_result() {
        let file_text = serde_json::to_string(&json!({
            "type": "response_item",
            "timestamp": 1700000000.0,
            "payload": {
                "type": "function_call_output",
                "role": "assistant",
                "call_id": "call-42",
                "output": "done"
            }
        }))
        .expect("serializable test envelope");

        let provider = Codex;
        let session = provider
            .read_jsonl(Path::new("/tmp/rollout-fco.jsonl"), &file_text)
            .expect("Codex JSONL reader should parse payload-level function_call_output");

        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].tool_results.len(), 1);
        assert_eq!(
            session.messages[0].tool_results[0].call_id.as_deref(),
            Some("call-42")
        );
        assert_eq!(session.messages[0].tool_results[0].content, "done");
    }

    #[test]
    fn resume_command_uses_subcommand_form() {
        let provider = Codex;
        assert_eq!(
            <Codex as Provider>::resume_command(&provider, "abc123"),
            "codex resume abc123"
        );
    }

    // -----------------------------------------------------------------------
    // Reader unit tests
    // -----------------------------------------------------------------------

    /// Read Codex JSONL from an inline string.
    fn read_codex_jsonl(content: &str) -> crate::model::CanonicalSession {
        let provider = Codex;
        provider
            .read_jsonl(Path::new("/tmp/test-rollout.jsonl"), content)
            .unwrap_or_else(|e| panic!("read_jsonl failed: {e}"))
    }

    /// Read Codex legacy JSON from an inline string.
    fn read_codex_legacy(content: &str) -> crate::model::CanonicalSession {
        let provider = Codex;
        provider
            .read_legacy_json(Path::new("/tmp/test-legacy.json"), content)
            .unwrap_or_else(|e| panic!("read_legacy_json failed: {e}"))
    }

    #[test]
    fn reader_jsonl_basic_exchange() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"test-001","cwd":"/data/proj"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Hello"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Hi back"}]}}"#,
        );
        assert_eq!(session.session_id, "test-001");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Hello");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Hi back");
        assert_eq!(
            session.workspace,
            Some(std::path::PathBuf::from("/data/proj"))
        );
    }

    #[test]
    fn reader_jsonl_assistant_output_text_is_preserved() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"out-1","cwd":"/tmp"}}
{"type":"response_item","timestamp":1700000001.0,"payload":{"role":"user","content":[{"type":"input_text","text":"Ping"}]}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"output_text","text":"Pong"}]}}"#,
        );

        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Ping");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Pong");
    }

    #[test]
    fn reader_jsonl_reasoning_events() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"r1","cwd":"/tmp"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Q"}}
{"type":"event_msg","timestamp":1700000002.0,"payload":{"type":"agent_reasoning","text":"Thinking about it..."}}
{"type":"response_item","timestamp":1700000003.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Answer"}]}}"#,
        );
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].author.as_deref(), Some("reasoning"));
        assert_eq!(session.messages[1].content, "Thinking about it...");
    }

    #[test]
    fn reader_jsonl_skips_non_conversational_events() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"skip1","cwd":"/tmp"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Q"}}
{"type":"event_msg","timestamp":1700000002.0,"payload":{"type":"token_count","info":{"input_tokens":100}}}
{"type":"event_msg","timestamp":1700000003.0,"payload":{"type":"turn_aborted"}}
{"type":"response_item","timestamp":1700000004.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"A"}]}}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_jsonl_tool_calls_in_response_item() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"tc1","cwd":"/tmp"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Run it"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Running"},{"type":"tool_use","id":"call-1","name":"Bash","input":{"command":"ls"}}]}}"#,
        );
        assert_eq!(session.messages[1].content, "Running");
        assert_eq!(session.messages[1].tool_calls.len(), 1);
        assert_eq!(session.messages[1].tool_calls[0].name, "Bash");
    }

    #[test]
    fn reader_jsonl_dedupes_mirrored_user_entries() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"dup-u","cwd":"/tmp"}}
{"type":"response_item","timestamp":1700000001.0,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Same user turn"}]}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Same user turn"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Answer"}]}}"#,
        );

        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[0].content, "Same user turn");
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
        assert_eq!(session.messages[1].content, "Answer");
    }

    #[test]
    fn parallel_tool_results_with_the_same_time_are_kept() {
        let results = ["one", "two"].map(|content| CanonicalMessage {
            idx: 0,
            role: MessageRole::Tool,
            content: String::new(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![ToolResult {
                call_id: Some(format!("call-{content}")),
                content: content.to_string(),
                is_error: false,
            }],
            extra: serde_json::Value::Null,
        });
        let lines: Vec<String> = results
            .iter()
            .flat_map(|msg| codex_events_for_message(msg, "2026-02-09T06:07:08.000Z"))
            .map(|event| event.to_string())
            .collect();

        let session = read_codex_jsonl(&lines.join("\n"));
        let read: Vec<_> = session.messages.iter().map(|m| &m.tool_results).collect();
        assert_eq!(read, [&results[0].tool_results, &results[1].tool_results]);
    }

    #[test]
    fn reader_jsonl_tolerates_malformed_lines() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"mf1","cwd":"/tmp"}}
not json
{"broken
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Valid"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Also valid"}]}}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_jsonl_empty_content_skipped() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"ec1","cwd":"/tmp"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":""}}
{"type":"event_msg","timestamp":1700000002.0,"payload":{"type":"user_message","message":"   "}}
{"type":"event_msg","timestamp":1700000003.0,"payload":{"type":"user_message","message":"Valid"}}
{"type":"response_item","timestamp":1700000004.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Reply"}]}}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_jsonl_session_id_fallback() {
        let session = read_codex_jsonl(
            r#"{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"No meta"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Reply"}]}}"#,
        );
        // No session_meta → ID falls back to filename stem.
        assert!(!session.session_id.is_empty());
    }

    #[test]
    fn reader_legacy_json_basic() {
        let session = read_codex_legacy(
            r#"{"session":{"id":"legacy-1","cwd":"/home/user/proj"},"items":[
                {"role":"user","content":"Fix the bug","timestamp":1700000000},
                {"role":"assistant","content":"Fixed it","timestamp":1700000010}
            ]}"#,
        );
        assert_eq!(session.session_id, "legacy-1");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.workspace,
            Some(std::path::PathBuf::from("/home/user/proj"))
        );
        assert!(session.started_at.is_some());
    }

    #[test]
    fn reader_legacy_json_empty_items() {
        let session = read_codex_legacy(r#"{"session":{"id":"empty-1","cwd":"/tmp"},"items":[]}"#);
        assert_eq!(session.messages.len(), 0);
    }

    #[test]
    fn reader_legacy_json_skips_empty_content() {
        let session = read_codex_legacy(
            r#"{"session":{"id":"skip-1","cwd":"/tmp"},"items":[
                {"role":"user","content":"","timestamp":1700000000},
                {"role":"user","content":"Real","timestamp":1700000001},
                {"role":"assistant","content":"Reply","timestamp":1700000002}
            ]}"#,
        );
        assert_eq!(session.messages.len(), 2);
    }

    #[test]
    fn reader_title_from_first_user_message() {
        let session = read_codex_jsonl(
            r#"{"type":"session_meta","timestamp":1700000000.0,"payload":{"id":"t1","cwd":"/tmp"}}
{"type":"event_msg","timestamp":1700000001.0,"payload":{"type":"user_message","message":"Optimize the database query"}}
{"type":"response_item","timestamp":1700000002.0,"payload":{"role":"assistant","content":[{"type":"input_text","text":"Done"}]}}"#,
        );
        assert_eq!(
            session.title.as_deref(),
            Some("Optimize the database query")
        );
    }

    // -----------------------------------------------------------------------
    // Writer helper unit tests
    // -----------------------------------------------------------------------

    use super::codex_role_string;

    #[test]
    fn writer_user_prompt_is_mirrored_to_ui_event_and_model_history() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::User,
            content: "Hello from user".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({}),
        };
        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "event_msg");
        assert_eq!(events[0]["payload"]["type"], "user_message");
        assert_eq!(events[0]["payload"]["message"], "Hello from user");
        // Without the response_item the prompt never reaches the model on resume.
        assert_eq!(events[1]["type"], "response_item");
        assert_eq!(events[1]["payload"]["role"], "user");
        assert_eq!(
            events[1]["payload"]["content"],
            json!([{"type": "input_text", "text": "Hello from user"}])
        );
        assert_eq!(events[0]["timestamp"], events[1]["timestamp"]);
    }

    fn harness_contexts() -> [crate::model::HarnessContext; 3] {
        [
            HarnessContext::ShellCommand {
                command: "ls".to_string(),
                output: "a.rs".to_string(),
            },
            HarnessContext::WorkingDirectory("/w/a&b".into()),
            HarnessContext::Notice("<task-notification>done</task-notification>".to_string()),
        ]
    }

    /// What Gemini, which gets plain text, is told for these messages.
    fn translated(messages: &[(&str, &str)]) -> Vec<String> {
        let lines: Vec<String> = messages
            .iter()
            .map(|(role, text)| {
                json!({"type": "response_item", "payload": {
                    "type": "message", "role": role,
                    "content": [{"type": "input_text", "text": text}]}})
                .to_string()
            })
            .collect();
        let mut session = Codex
            .read_jsonl(Path::new("/tmp/rollout-test.jsonl"), &lines.join("\n"))
            .expect("rollout should parse");
        Codex.translate_harness_records(&mut session, &crate::providers::gemini::Gemini);
        for (idx, msg) in session.messages.iter().enumerate() {
            assert_eq!(msg.idx, idx);
        }
        session.messages.into_iter().map(|m| m.content).collect()
    }

    #[test]
    fn records_about_codex_do_not_reach_other_tools() {
        for (role, text) in [
            (
                "developer",
                "<permissions instructions>\nx\n</permissions instructions>",
            ),
            ("developer", "Approved command prefix saved"),
            (
                "user",
                "# AGENTS.md instructions for /w\n\n<INSTRUCTIONS>\nBe brief.\n</INSTRUCTIONS>",
            ),
            (
                "user",
                "<environment_context>\n  <cwd>/w</cwd>\n  <shell>zsh</shell>\n</environment_context>",
            ),
            ("user", "<recommended_plugins>\nx\n</recommended_plugins>"),
            ("user", "<skill>\n<name>x</name>\n</skill>"),
            ("user", "<turn_aborted>\nx\n</turn_aborted>"),
            (
                "user",
                "<codex_internal_context source=\"goal\">\nx\n</codex_internal_context>",
            ),
            // From a session of Claude Code that Codex imported.
            ("user", "<local-command-caveat>x</local-command-caveat>"),
        ] {
            assert_eq!(
                translated(&[(role, text), ("user", "Hi"), ("assistant", "Hello")]),
                ["Hi", "Hello"],
                "{role}: {text}"
            );
        }
    }

    #[test]
    fn records_about_the_conversation_reach_other_tools() {
        let shell = "The user ran a shell command themselves (not a request):\n$ ls";
        for (text, expected) in [
            (
                "<user_shell_command>\n<command>\nls\n</command>\n<result>\nExit code: 0\nDuration: 0.1 seconds\nOutput:\na.rs\nb.rs\n</result>\n</user_shell_command>",
                format!("{shell}\na.rs\nb.rs"),
            ),
            (
                "<user_shell_command>\n<command>\nls\n</command>\n<result>\nOutput:\n\n</result>\n</user_shell_command>",
                shell.to_string(),
            ),
            (
                "<subagent_notification>\nagent 1 is done\n</subagent_notification>",
                "agent 1 is done".to_string(),
            ),
            ("<bash-input>ls</bash-input>", shell.to_string()),
        ] {
            assert_eq!(translated(&[("user", text)]), [expected], "{text}");
        }

        // Folders count if there are several. The first can come after the
        // project instructions, in the same message.
        let folder = |path: &str| {
            format!("<environment_context>\n  <cwd>{path}</cwd>\n</environment_context>")
        };
        let first = format!(
            "# AGENTS.md instructions for /w\n\n<INSTRUCTIONS>\nx\n</INSTRUCTIONS>\n{}",
            folder("/w")
        );
        assert_eq!(
            translated(&[
                ("user", &first),
                ("user", "Hi"),
                ("user", &folder("/w")),
                ("user", &folder("/w/a&amp;b")),
                ("user", "Now here"),
            ]),
            [
                "Working directory: /w",
                "Hi",
                "Working directory: /w/a&b",
                "Now here"
            ]
        );
    }

    /// What casr renders for Codex comes back as the same context.
    #[test]
    fn codex_context_translates_back() {
        let mut contexts: Vec<HarnessContext> = harness_contexts().into();
        contexts.push(HarnessContext::WorkingDirectory("/w/<c>".into()));
        let rendered: Vec<String> = contexts
            .iter()
            .map(|context| Codex.render_harness_context(context))
            .collect();
        let messages: Vec<(&str, &str)> = rendered
            .iter()
            .map(|text| ("user", text.as_str()))
            .collect();
        let expected: Vec<String> = contexts.iter().map(HarnessContext::plain_text).collect();
        assert_eq!(translated(&messages), expected);
    }

    #[test]
    fn harness_context_renders_as_codex_context_records() {
        let rendered: Vec<String> = harness_contexts()
            .iter()
            .map(|context| Codex.render_harness_context(context))
            .collect();
        assert_eq!(
            rendered,
            [
                "<user_shell_command>\n<command>\nls\n</command>\n<result>\nOutput:\na.rs\n</result>\n</user_shell_command>",
                "<environment_context>\n  <cwd>/w/a&amp;b</cwd>\n</environment_context>",
                "<codex_internal_context source=\"external_agent\">\n<task-notification>done</task-notification>\n</codex_internal_context>",
            ]
        );
    }

    #[test]
    fn writer_keeps_harness_context_out_of_the_ui_transcript() {
        for context in harness_contexts() {
            let msg = CanonicalMessage {
                idx: 0,
                role: MessageRole::User,
                content: Codex.render_harness_context(&context),
                timestamp: None,
                author: None,
                tool_calls: vec![],
                tool_results: vec![],
                extra: json!({ "synthetic": true }),
            };
            let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
            assert_eq!(events.len(), 1, "{context:?} should be model-only");
            assert_eq!(events[0]["type"], "response_item");
            assert_eq!(events[0]["payload"]["role"], "user");
            assert_eq!(events[0]["payload"]["content"][0]["text"], msg.content);
        }
    }

    #[test]
    fn writer_reasoning_event_format() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "Deep thought".to_string(),
            timestamp: None,
            author: Some("reasoning".to_string()),
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!({}),
        };
        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "event_msg");
        assert_eq!(events[0]["payload"]["type"], "agent_reasoning");
        assert_eq!(events[0]["payload"]["text"], "Deep thought");
    }

    #[test]
    fn writer_codex_role_string_mapping() {
        assert_eq!(codex_role_string(&MessageRole::User), "user");
        assert_eq!(codex_role_string(&MessageRole::Assistant), "assistant");
        assert_eq!(codex_role_string(&MessageRole::Tool), "user");
        assert_eq!(codex_role_string(&MessageRole::System), "developer");
        assert_eq!(
            codex_role_string(&MessageRole::Other("custom".to_string())),
            "custom"
        );
    }

    #[test]
    fn writer_assistant_without_token_count_produces_ui_event_and_response_item() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: "Simple reply".to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: json!(null),
        };
        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        assert_eq!(
            events.len(),
            2,
            "Assistant without usage should produce an agent_message and a response_item"
        );
        // Without the agent_message the reply is missing from the resumed UI.
        assert_eq!(events[0]["type"], "event_msg");
        assert_eq!(events[0]["payload"]["type"], "agent_message");
        assert_eq!(events[0]["payload"]["message"], "Simple reply");
        assert_eq!(events[1]["type"], "response_item");
        assert_eq!(events[1]["payload"]["role"], "assistant");
    }

    #[test]
    fn writer_assistant_with_only_tool_calls_shows_rendered_calls_in_ui() {
        let msg = CanonicalMessage {
            idx: 0,
            role: MessageRole::Assistant,
            content: String::new(),
            timestamp: None,
            author: None,
            tool_calls: vec![ToolCall {
                id: Some("toolu_1".to_string()),
                name: "Bash".to_string(),
                arguments: json!({"command": "git status --short"}),
            }],
            tool_results: vec![],
            extra: json!(null),
        };
        let events = codex_events_for_message(&msg, "2026-02-09T06:07:08.000Z");
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0]["payload"]["message"],
            "[external_agent_tool_call: Bash]\n\
             input: {\"command\":\"git status --short\"}\n\
             [/external_agent_tool_call]"
        );
        let blocks = events[1]["payload"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1, "no empty text block before the call");
        assert_eq!(blocks[0]["type"], "output_text");
    }

    #[test]
    fn render_tool_call_handles_string_and_null_arguments() {
        let string_args = ToolCall {
            id: None,
            name: "apply_patch".to_string(),
            arguments: json!("*** Begin Patch"),
        };
        assert_eq!(
            render_tool_call(&string_args),
            "[external_agent_tool_call: apply_patch]\ninput: *** Begin Patch\n[/external_agent_tool_call]"
        );
        let null_args = ToolCall {
            id: None,
            name: "noop".to_string(),
            arguments: serde_json::Value::Null,
        };
        assert_eq!(
            render_tool_call(&null_args),
            "[external_agent_tool_call: noop]\n[/external_agent_tool_call]"
        );
    }

    #[test]
    fn render_tool_result_marks_errors_and_empty_output() {
        let failed = ToolResult {
            call_id: None,
            content: "command failed".to_string(),
            is_error: true,
        };
        assert_eq!(
            render_tool_result(&failed),
            "[external_agent_tool_result: error]\ncommand failed\n[/external_agent_tool_result]"
        );
        let empty = ToolResult {
            call_id: None,
            content: String::new(),
            is_error: false,
        };
        assert_eq!(
            render_tool_result(&empty),
            "[external_agent_tool_result]\n[/external_agent_tool_result]"
        );
    }

    #[test]
    fn written_tool_session_reads_back_losslessly_with_codex_parseable_blocks() {
        let messages = [
            CanonicalMessage {
                idx: 0,
                role: MessageRole::User,
                content: "Check the repo".to_string(),
                timestamp: Some(1_700_000_000_000),
                author: None,
                tool_calls: vec![],
                tool_results: vec![],
                extra: json!(null),
            },
            CanonicalMessage {
                idx: 1,
                role: MessageRole::Assistant,
                content: "Looking now.".to_string(),
                timestamp: Some(1_700_000_001_000),
                author: None,
                tool_calls: vec![ToolCall {
                    id: Some("toolu_1".to_string()),
                    name: "Bash".to_string(),
                    arguments: json!({"command": "git status --short"}),
                }],
                tool_results: vec![],
                extra: json!(null),
            },
            CanonicalMessage {
                idx: 2,
                role: MessageRole::User,
                content: String::new(),
                timestamp: Some(1_700_000_002_000),
                author: None,
                tool_calls: vec![],
                tool_results: vec![ToolResult {
                    call_id: Some("toolu_1".to_string()),
                    content: " M src/main.rs".to_string(),
                    is_error: true,
                }],
                extra: json!(null),
            },
            CanonicalMessage {
                idx: 3,
                role: MessageRole::Assistant,
                content: "One file is modified.".to_string(),
                timestamp: Some(1_700_000_003_000),
                author: None,
                tool_calls: vec![],
                tool_results: vec![],
                extra: json!(null),
            },
        ];

        let lines: Vec<String> = messages
            .iter()
            .flat_map(|m| {
                let ts = jiff::Timestamp::from_millisecond(m.timestamp.unwrap()).unwrap();
                codex_events_for_message(m, &format!("{ts:.3}"))
            })
            .map(|event| {
                // Every response_item block must be a type Codex can deserialize.
                if event["type"] == "response_item" {
                    for block in event["payload"]["content"].as_array().unwrap() {
                        let block_type = block["type"].as_str().unwrap();
                        assert!(
                            matches!(block_type, "input_text" | "output_text" | "input_image"),
                            "Codex cannot parse content block type {block_type}"
                        );
                    }
                }
                event.to_string()
            })
            .collect();

        let session = Codex
            .read_jsonl(Path::new("/tmp/rollout-test.jsonl"), &lines.join("\n"))
            .expect("written events should read back");

        assert_eq!(session.messages.len(), messages.len());
        for (written, read) in messages.iter().zip(&session.messages) {
            assert_eq!(read.content, written.content);
            assert_eq!(read.tool_calls.len(), written.tool_calls.len());
            assert_eq!(read.tool_results.len(), written.tool_results.len());
        }
        let call = &session.messages[1].tool_calls[0];
        assert_eq!(call.id.as_deref(), Some("toolu_1"));
        assert_eq!(call.name, "Bash");
        assert_eq!(call.arguments, json!({"command": "git status --short"}));
        let result = &session.messages[2].tool_results[0];
        assert_eq!(result.call_id.as_deref(), Some("toolu_1"));
        assert_eq!(result.content, " M src/main.rs");
        assert!(result.is_error);
    }

    // -----------------------------------------------------------------------
    // Regression tests for cross-provider conversion bugs
    // -----------------------------------------------------------------------

    #[test]
    fn reader_function_call_output_classified_as_tool_role() {
        // `function_call_output` events have no `role` field. Before the fix they
        // defaulted to "assistant", placing tool results in an assistant turn which
        // the Anthropic API rejects. They must now produce a Tool-role message.
        let content = concat!(
            r#"{"type":"session_meta","payload":{"id":"sx","cwd":"/tmp/p"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"run something"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"done"}}"#,
        );
        let session = read_codex_jsonl(content);
        let tool_msg = session
            .messages
            .iter()
            .find(|m| !m.tool_results.is_empty())
            .expect("tool result message should exist");
        assert_eq!(
            tool_msg.role,
            MessageRole::Tool,
            "function_call_output must produce Tool role, not Assistant"
        );
    }

    #[test]
    fn reader_jsonl_compaction_resets_to_replacement_history() {
        // A `compacted` event replaces all prior history with its
        // replacement_history. Only that snapshot plus post-compaction events
        // should survive — the source agent's live context, not the full archive.
        let content = concat!(
            r#"{"type":"session_meta","payload":{"id":"sx","cwd":"/tmp/p"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"PRE-COMPACTION ORIGINAL"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"pre answer"}]}}"#,
            "\n",
            r#"{"type":"compacted","payload":{"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"KEPT SUMMARY TASK"}]}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"POST answer"}]}}"#,
        );
        let session = read_codex_jsonl(content);
        let joined = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            !joined.contains("PRE-COMPACTION"),
            "pre-compaction history must be dropped; got: {joined}"
        );
        assert!(joined.contains("KEPT SUMMARY TASK"), "got: {joined}");
        assert!(joined.contains("POST answer"), "got: {joined}");
    }

    #[test]
    fn reader_reads_pretty_printed_legacy_json() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("rollout-legacy.json");
        let pretty = serde_json::to_string_pretty(&json!({
            "session": { "id": "codex-pretty-legacy-001", "cwd": "/tmp/ws" },
            "items": [
                { "role": "user", "content": "Hello from pretty JSON", "timestamp": 1_736_900_000 },
                { "role": "assistant", "content": "Hi there", "timestamp": 1_736_900_010 }
            ]
        }))
        .expect("serialize");
        std::fs::write(&path, pretty).expect("write");

        let session = Codex.read_session(&path).expect("read pretty legacy json");
        assert_eq!(session.session_id, "codex-pretty-legacy-001");
        assert_eq!(session.workspace.as_deref(), Some(Path::new("/tmp/ws")));
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].content, "Hello from pretty JSON");
        assert_eq!(session.messages[1].content, "Hi there");
    }

    // -----------------------------------------------------------------------
    // Paginated thread history
    // -----------------------------------------------------------------------

    const THREAD: &str = "019c40fd-3c51-7621-a418-68203585f589";

    fn report(status: &str, message: Option<&str>) -> String {
        json!({"outcomes": [{
            "thread_id": THREAD,
            "rollout_path": "/codex/sessions/rollout.jsonl",
            "status": status,
            "bytes_processed": 0,
            "message": message,
        }]})
        .to_string()
    }

    #[test]
    fn migration_report_migrated_or_already_paginated_is_success() {
        assert_eq!(
            super::migration_problem(&report("migrated", None), THREAD),
            None
        );
        assert_eq!(
            super::migration_problem(&report("already_paginated", None), THREAD),
            None
        );
    }

    #[test]
    fn migration_report_other_statuses_are_problems() {
        assert_eq!(
            super::migration_problem(&report("skipped_busy", Some("thread is open")), THREAD)
                .as_deref(),
            Some("status `skipped_busy`: thread is open")
        );
        assert_eq!(
            super::migration_problem(&report("eligible", None), THREAD).as_deref(),
            Some("status `eligible`")
        );
    }

    #[test]
    fn migration_report_without_the_thread_or_unreadable_is_a_problem() {
        let other = report("migrated", None).replace(THREAD, "another-thread");
        assert_eq!(
            super::migration_problem(&other, THREAD).as_deref(),
            Some("Codex did not find the thread")
        );
        assert_eq!(
            super::migration_problem(r#"{"outcomes": []}"#, THREAD).as_deref(),
            Some("Codex did not find the thread")
        );
        assert_eq!(
            super::migration_problem("not json", THREAD).as_deref(),
            Some("its report could not be read")
        );
    }

    #[test]
    fn migration_is_skipped_where_codex_keeps_no_paginated_history() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(home.path().join("state_5.sqlite"), b"").expect("write");
        assert!(!super::keeps_paginated_history(home.path()));
        // Not even a missing `codex` is worth a warning here.
        assert!(super::move_to_paginated_history(home.path(), None, THREAD).is_empty());
    }

    #[test]
    fn migration_without_codex_on_path_warns_with_the_command_to_run() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(home.path().join("thread_history_1.sqlite"), b"").expect("write");
        assert!(super::keeps_paginated_history(home.path()));
        let warnings = super::move_to_paginated_history(home.path(), None, THREAD);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("`codex` is not on PATH"));
        assert!(warnings[0].contains(&format!("codex migrate-rollouts --thread {THREAD} --apply")));
    }

    #[test]
    fn migration_reports_a_codex_that_cannot_run() {
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(home.path().join("thread_history_1.sqlite"), b"").expect("write");
        let missing = home.path().join("no-such-codex");
        let warnings = super::move_to_paginated_history(home.path(), Some(&missing), THREAD);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("could not run"));
    }
}
