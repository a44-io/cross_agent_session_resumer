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
mod json_lines;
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

/// A session that a provider found by its ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundSession {
    /// Where [`Provider::read_session`] reads it.
    pub path: PathBuf,
    /// What the user should know about the choice of this path.
    pub warnings: Vec<String>,
}

impl From<PathBuf> for FoundSession {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            warnings: Vec::new(),
        }
    }
}

/// What casr can do with a provider's sessions, for users and tools that have
/// to choose a target. `casr providers --json` shows it as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ProviderCapabilities {
    /// casr can read the sessions, so the provider can be a source.
    pub read: bool,
    /// casr can write sessions, so the provider can be a target.
    pub write: bool,
    /// The resume command opens the session itself, and not only the tool.
    pub resume_by_id: bool,
    /// What to know before choosing this provider as a target. Always there if
    /// `write` or `resume_by_id` is `false`.
    pub notes: Option<&'static str>,
}

impl ProviderCapabilities {
    /// Everything works.
    pub const FULL: Self = Self {
        read: true,
        write: true,
        resume_by_id: true,
        notes: None,
    };

    /// casr writes sessions, but the resume command doesn't open them.
    #[must_use]
    pub const fn without_resume_by_id(notes: &'static str) -> Self {
        Self {
            resume_by_id: false,
            notes: Some(notes),
            ..Self::FULL
        }
    }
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

    /// What casr can do with this provider's sessions. The default is
    /// everything. `casr providers` and the help text ask every provider, so
    /// this has to be cheap.
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::FULL
    }

    /// Say why no session can be converted for this provider at the moment, if
    /// there is a reason. The pipeline asks before it reads the source, in dry
    /// runs too, so whatever [`Provider::write_session`] would refuse belongs
    /// here. The default refuses if casr can't write for this provider.
    fn check_target(&self) -> Result<(), CasrError> {
        let capabilities = self.capabilities();
        if capabilities.write {
            return Ok(());
        }
        Err(CasrError::TargetNotWritable {
            provider: self.name().to_string(),
            reason: capabilities
                .notes
                .unwrap_or("casr cannot write its sessions")
                .to_string(),
        })
    }

    /// Say why `session` in particular can't be converted for this provider,
    /// if there is a reason. The pipeline asks before it writes, and in dry
    /// runs too. The default takes every session.
    fn check_session(&self, _session: &CanonicalSession) -> Result<(), CasrError> {
        Ok(())
    }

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

    /// [`Provider::owns_session`], with what the user should know about the
    /// match. The default has nothing to say.
    fn find_session(&self, session_id: &str) -> Option<FoundSession> {
        self.owns_session(session_id).map(FoundSession::from)
    }

    /// The databases of this provider that casr can't read, as the reason for
    /// each. Neither [`Provider::list_sessions`] nor
    /// [`Provider::owns_session`] knows of the sessions in them. This opens
    /// every database again, so it is for when somebody will read the answer.
    /// The default has no databases.
    fn store_problems(&self) -> Vec<String> {
        Vec::new()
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
