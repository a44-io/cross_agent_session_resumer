//! Provider trait and concrete provider implementations.
//!
//! Each supported provider (Claude Code, Codex, Gemini CLI, Antigravity CLI,
//! Cursor, Cline, Aider, Amp, OpenCode, ChatGPT, ClawdBot, Vibe, Factory,
//! OpenClaw, Pi-Agent, Kiro, Grok Build) implements the [`Provider`] trait to
//! read/write sessions in its native format.

pub mod aider;
pub mod amp;
pub mod antigravity;
pub mod chatgpt;
pub mod claude_code;
pub mod clawdbot;
pub mod cline;
pub mod codex;
pub mod cursor;
pub mod factory;
pub mod gemini;
pub mod grok;
pub mod kiro;
pub mod openclaw;
pub mod opencode;
pub mod pi_agent;
pub mod vibe;

use std::path::{Path, PathBuf};

use crate::discovery::DetectionResult;
use crate::error::CasrError;
use crate::model::{CanonicalSession, HarnessContext};

/// A path from an environment variable, unless it is unset or blank.
pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// Options controlling how a session is written to disk.
#[derive(Debug, Clone)]
pub struct WriteOptions {
    /// Overwrite existing session file (creates `.bak` backup).
    pub force: bool,
}

/// Describes the files produced by a successful write operation.
#[derive(Debug, Clone)]
pub struct WrittenSession {
    /// Paths of files written.
    pub paths: Vec<PathBuf>,
    /// Session ID in the target provider's format.
    pub session_id: String,
    /// Ready-to-paste command to resume the session.
    pub resume_command: String,
    /// Path to the `.bak` backup, if an existing file was overwritten.
    pub backup_path: Option<PathBuf>,
    /// Non-fatal warnings produced while writing (e.g. the target session was
    /// written but could not be registered in the provider's resume index).
    /// Surfaced to the user and merged into the conversion's warning list.
    pub warnings: Vec<String>,
}

/// The core abstraction each provider implements.
///
/// Object-safe so we can store `Box<dyn Provider>` in the registry.
pub trait Provider: Send + Sync {
    /// Human-readable name (e.g. `"Claude Code"`).
    fn name(&self) -> &str;

    /// Short slug used in session metadata (e.g. `"claude-code"`).
    fn slug(&self) -> &str;

    /// CLI alias used in `casr resume <alias> …` (e.g. `"cc"`).
    fn cli_alias(&self) -> &str;

    /// Probe whether this provider is installed on the machine.
    fn detect(&self) -> DetectionResult;

    /// Root directories where this provider stores sessions.
    fn session_roots(&self) -> Vec<PathBuf>;

    /// Check if `session_id` belongs to this provider; return the file path if so.
    fn owns_session(&self, session_id: &str) -> Option<PathBuf>;

    /// Read a session from its native format into canonical IR.
    fn read_session(&self, path: &Path) -> anyhow::Result<CanonicalSession>;

    /// Write a canonical session into this provider's native format.
    fn write_session(
        &self,
        session: &CanonicalSession,
        opts: &WriteOptions,
    ) -> anyhow::Result<WrittenSession>;

    /// Build the shell command to resume a session with this provider.
    fn resume_command(&self, session_id: &str) -> String;

    /// Whether this provider writes tool calls and results in a form of their
    /// own, and reads them back apart from the text. The pipeline describes
    /// them in the text of a message without any for all others, which is the
    /// default.
    fn stores_tool_blocks(&self) -> bool {
        false
    }

    /// Whether this provider stores a tool's result with its call, in the
    /// assistant's message. The pipeline moves results into a message of their
    /// own after it for all others, which is the default.
    fn keeps_results_with_calls(&self) -> bool {
        false
    }

    /// The text of a message as this provider can store it, or `None` if it can
    /// store `text` as it is, which is the default. The pipeline applies this
    /// before writing, so that read-back compares what was meant to be stored.
    fn storable_text(&self, _text: &str) -> Option<String> {
        None
    }

    /// Enumerate all discoverable sessions for this provider.
    ///
    /// Returns `Some(vec)` of `(session_id, path)` pairs when the provider
    /// stores multiple sessions in a single file or database and directory
    /// walking alone would undercount, or when a file is not named after its
    /// session's ID. [`Provider::owns_session`] has to accept the IDs, since
    /// the start of an ID is completed from them. The default returns `None`,
    /// which tells the caller to fall back to directory walking, with file and
    /// folder names as possible IDs.
    fn list_sessions(&self) -> Option<Vec<(String, PathBuf)>> {
        None
    }

    /// Rewrite this provider's own harness records in a session read from it
    /// and headed to another provider, `target`: render what the
    /// conversation depends on with `target`'s
    /// [`Provider::render_harness_context`] and drop the rest. Replayed
    /// verbatim, these records show up in the target as things the user
    /// typed. The default leaves the session unchanged.
    fn translate_harness_records(&self, _session: &mut CanonicalSession, _target: &dyn Provider) {}

    /// Render context another provider's harness recorded, as the text of a
    /// user message in this provider's native form. The default is plain
    /// text.
    fn render_harness_context(&self, context: &HarnessContext) -> String {
        context.plain_text()
    }

    /// Undo [`Provider::write_session`] for a session that failed read-back
    /// verification. The default deletes the written files and puts a backup
    /// back in place. Providers that add to a database have to remove what
    /// they added.
    fn rollback_write(&self, written: &WrittenSession) -> Result<(), CasrError> {
        crate::pipeline::rollback_written_files(self.slug(), written)
    }

    /// Hand a written session over to the tool, once read-back verification
    /// has passed, for anything the tool does to sessions it did not write
    /// itself. Returns non-fatal warnings. The default does nothing.
    fn finish_write(&self, _written: &WrittenSession) -> Vec<String> {
        Vec::new()
    }
}
