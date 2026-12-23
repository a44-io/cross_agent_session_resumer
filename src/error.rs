//! Actionable typed errors for casr.
//!
//! Each error variant includes enough context for the user to understand
//! what went wrong and what to do next. Internal propagation uses `anyhow`;
//! the public API exposes these `thiserror` types.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::discovery::MIN_ID_START;

/// A session the user may have meant: one of several with the same ID, or one
/// whose ID starts with what they typed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// Provider slug (e.g. `"claude-code"`).
    pub provider: String,
    /// The whole session ID.
    pub session_id: String,
    /// The session's project folder, if known.
    pub workspace: Option<PathBuf>,
    /// Resolved path to the session file.
    pub path: PathBuf,
}

impl std::fmt::Display for Candidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}", self.session_id, self.provider)?;
        if let Some(workspace) = &self.workspace {
            write!(f, ", {}", workspace.display())?;
        }
        f.write_str(")")
    }
}

fn not_found_message(
    session_id: &str,
    checked: &[String],
    candidates: &[Candidate],
    warnings: &[String],
) -> String {
    let hint = if !candidates.is_empty() {
        format!(
            "Did you mean {}? casr needs at least the first {MIN_ID_START} characters.",
            join(candidates, " or ")
        )
    } else if checked.is_empty() {
        "No installed provider to look in. Run 'casr providers' to see what casr looks for."
            .to_string()
    } else {
        format!(
            "Checked: {}. Run 'casr list --all' to see all sessions.",
            checked.join(", ")
        )
    };
    let mut message = format!("Session '{session_id}' not found. {hint}");
    for warning in warnings {
        message.push(' ');
        message.push_str(warning);
    }
    message
}

fn ambiguous_message(session_id: &str, candidates: &[Candidate]) -> String {
    let is_whole_id = candidates
        .iter()
        .all(|c| c.session_id.eq_ignore_ascii_case(session_id));
    if is_whole_id {
        let providers: Vec<&str> = candidates.iter().map(|c| c.provider.as_str()).collect();
        return format!(
            "Session '{session_id}' found in multiple providers: {}. \
             Use --source <alias> to choose.",
            providers.join(", ")
        );
    }
    // There can be more than an error should list.
    format!(
        "Several session IDs start with '{session_id}', such as {}. Type more of the ID.",
        join(candidates, ", ")
    )
}

fn join(candidates: &[Candidate], separator: &str) -> String {
    let texts: Vec<String> = candidates.iter().map(Candidate::to_string).collect();
    texts.join(separator)
}

/// Errors that casr surfaces to the user.
///
/// Every variant carries enough context to render an actionable message
/// *and* to serialize as a stable JSON `error_type` string.
#[derive(Debug, thiserror::Error)]
pub enum CasrError {
    /// Session ID not found in any installed provider.
    #[error(
        "{}",
        not_found_message(session_id, providers_checked, candidates, warnings)
    )]
    SessionNotFound {
        session_id: String,
        providers_checked: Vec<String>,
        /// Sessions whose ID starts with `session_id`, the newest first.
        candidates: Vec<Candidate>,
        /// Where casr could not look.
        warnings: Vec<String>,
    },

    /// Session ID matched in multiple providers, or is the start of several
    /// IDs — user must disambiguate.
    #[error("{}", ambiguous_message(session_id, candidates))]
    AmbiguousSessionId {
        session_id: String,
        /// The sessions that match. For the start of an ID the newest ones, of
        /// which there can be more.
        candidates: Vec<Candidate>,
    },

    /// Unknown provider alias in CLI input.
    #[error("Unknown provider alias '{alias}'. Known aliases: {}", known_aliases.join(", "))]
    UnknownProviderAlias {
        alias: String,
        known_aliases: Vec<String>,
    },

    /// Provider cannot perform the requested operation.
    ///
    /// Reasons distinguish: binary missing, no readable roots, no writable
    /// roots, permission denied. A missing binary is only a hard error for
    /// `resume` (the target must be launchable); reads/writes may still work
    /// if roots exist.
    #[error("{provider}: {reason}")]
    ProviderUnavailable {
        provider: String,
        reason: String,
        evidence: Vec<String>,
    },

    /// casr cannot write sessions for this provider, on any machine.
    #[error("{provider} cannot be a target: {reason}. Choose another one, see 'casr providers'.")]
    TargetNotWritable { provider: String, reason: String },

    /// Failed to parse a session from its native format.
    #[error("Failed to read {provider} session at {}: {detail}", path.display())]
    SessionReadError {
        path: PathBuf,
        provider: String,
        detail: String,
    },

    /// Failed to write a converted session to disk.
    #[error("Failed to write {provider} session to {}: {detail}", path.display())]
    SessionWriteError {
        path: PathBuf,
        provider: String,
        detail: String,
    },

    /// Target session file already exists and `--force` was not supplied.
    #[error(
        "Session already exists at {}. Use --force to overwrite (creates .bak backup).",
        existing_path.display()
    )]
    SessionConflict {
        session_id: String,
        existing_path: PathBuf,
    },

    /// Canonical session failed validation checks.
    ///
    /// `errors` are fatal (pipeline stops); `warnings` and `info` are
    /// surfaced in UX/JSON output but don't block conversion.
    #[error("Session validation failed: {}", errors.join("; "))]
    ValidationError {
        errors: Vec<String>,
        warnings: Vec<String>,
        info: Vec<String>,
    },

    /// Read-back verification failed after writing — this is a casr bug.
    #[error(
        "Written file(s) could not be read back ({provider}). This is a bug in casr. Detail: {detail}"
    )]
    VerifyFailed {
        provider: String,
        written_paths: Vec<PathBuf>,
        detail: String,
    },
}

impl CasrError {
    /// The sessions the user may have meant, if the error is about an ID.
    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        match self {
            Self::SessionNotFound { candidates, .. }
            | Self::AmbiguousSessionId { candidates, .. } => candidates,
            _ => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(provider: &str, session_id: &str, workspace: Option<&str>) -> Candidate {
        Candidate {
            provider: provider.to_string(),
            session_id: session_id.to_string(),
            workspace: workspace.map(PathBuf::from),
            path: PathBuf::from("/sessions").join(session_id),
        }
    }

    #[test]
    fn session_not_found_display() {
        let message = |checked: &[&str], candidates: Vec<Candidate>| {
            CasrError::SessionNotFound {
                session_id: "abc".to_string(),
                providers_checked: checked.iter().map(ToString::to_string).collect(),
                candidates,
                warnings: Vec::new(),
            }
            .to_string()
        };

        assert_eq!(
            message(&["Claude Code", "Codex"], vec![]),
            "Session 'abc' not found. Checked: Claude Code, Codex. \
             Run 'casr list --all' to see all sessions."
        );
        assert_eq!(
            message(
                &["Claude Code", "Codex"],
                vec![
                    candidate("claude-code", "abc-123", Some("/data/app")),
                    candidate("codex", "abc-456", None),
                ]
            ),
            "Session 'abc' not found. Did you mean abc-123 (claude-code, /data/app) \
             or abc-456 (codex)? casr needs at least the first 8 characters."
        );
        assert!(message(&[], vec![]).contains("casr providers"));

        let error = CasrError::SessionNotFound {
            session_id: "abc".to_string(),
            providers_checked: vec!["Cursor".to_string()],
            candidates: vec![],
            warnings: vec!["One is damaged.".to_string(), "So is another.".to_string()],
        };
        assert_eq!(
            error.to_string(),
            "Session 'abc' not found. Checked: Cursor. Run 'casr list --all' to see all \
             sessions. One is damaged. So is another."
        );
    }

    #[test]
    fn ambiguous_session_id_display() {
        let err = CasrError::AmbiguousSessionId {
            session_id: "shared-id".to_string(),
            candidates: vec![
                candidate("claude-code", "shared-id", None),
                candidate("codex", "shared-id", None),
            ],
        };
        let msg = err.to_string();
        assert!(msg.contains("shared-id"));
        assert!(msg.contains("claude-code"));
        assert!(msg.contains("codex"));
        assert!(msg.contains("--source"));
    }

    #[test]
    fn ambiguous_start_of_an_id_display() {
        let err = CasrError::AmbiguousSessionId {
            session_id: "shared-0".to_string(),
            candidates: vec![
                candidate("codex", "shared-01", Some("/data/app")),
                candidate("codex", "shared-02", None),
            ],
        };
        assert_eq!(
            err.to_string(),
            "Several session IDs start with 'shared-0', such as shared-01 (codex, /data/app), \
             shared-02 (codex). Type more of the ID."
        );
    }

    #[test]
    fn unknown_provider_alias_display() {
        let err = CasrError::UnknownProviderAlias {
            alias: "xyz".to_string(),
            known_aliases: vec!["cc".to_string(), "cod".to_string(), "gmi".to_string()],
        };
        let msg = err.to_string();
        assert!(msg.contains("xyz"));
        assert!(msg.contains("cc"));
        assert!(msg.contains("cod"));
        assert!(msg.contains("gmi"));
    }

    #[test]
    fn provider_unavailable_display() {
        let err = CasrError::ProviderUnavailable {
            provider: "gemini".to_string(),
            reason: "binary not found in PATH".to_string(),
            evidence: vec!["which gemini: not found".to_string()],
        };
        let msg = err.to_string();
        assert!(msg.contains("gemini"));
        assert!(msg.contains("binary not found"));
    }

    #[test]
    fn target_not_writable_display() {
        let err = CasrError::TargetNotWritable {
            provider: "Antigravity CLI".to_string(),
            reason: "casr can only read its sessions".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "Antigravity CLI cannot be a target: casr can only read its sessions. \
             Choose another one, see 'casr providers'."
        );
    }

    #[test]
    fn session_read_error_display() {
        let err = CasrError::SessionReadError {
            path: PathBuf::from("/home/.codex/session.jsonl"),
            provider: "codex".to_string(),
            detail: "invalid JSON at line 5".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("codex"));
        assert!(msg.contains("session.jsonl"));
        assert!(msg.contains("invalid JSON at line 5"));
    }

    #[test]
    fn session_write_error_display() {
        let err = CasrError::SessionWriteError {
            path: PathBuf::from("/home/.claude/output.jsonl"),
            provider: "claude-code".to_string(),
            detail: "permission denied".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("claude-code"));
        assert!(msg.contains("output.jsonl"));
        assert!(msg.contains("permission denied"));
    }

    #[test]
    fn session_conflict_display() {
        let err = CasrError::SessionConflict {
            session_id: "existing-id".to_string(),
            existing_path: PathBuf::from("/home/.claude/existing.jsonl"),
        };
        let msg = err.to_string();
        assert!(msg.contains("existing.jsonl"));
        assert!(msg.contains("--force"));
        assert!(msg.contains(".bak"));
    }

    #[test]
    fn validation_error_display() {
        let err = CasrError::ValidationError {
            errors: vec!["no messages".to_string(), "missing user role".to_string()],
            warnings: vec!["missing workspace".to_string()],
            info: vec!["tool calls present".to_string()],
        };
        let msg = err.to_string();
        assert!(msg.contains("no messages"));
        assert!(msg.contains("missing user role"));
        // Warnings and info are not in the Display output, only errors.
        assert!(
            !msg.contains("missing workspace"),
            "Display should only show errors, not warnings"
        );
    }

    #[test]
    fn verify_failed_display() {
        let err = CasrError::VerifyFailed {
            provider: "gemini".to_string(),
            written_paths: vec![PathBuf::from("/tmp/session.json")],
            detail: "message count mismatch: expected 10, got 8".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("gemini"));
        assert!(msg.contains("bug in casr"));
        assert!(msg.contains("message count mismatch"));
    }
}
