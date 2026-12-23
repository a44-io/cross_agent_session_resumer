//! Conversion pipeline orchestrator.
//!
//! Ties detection, reading, validation, writing, and verification into a
//! single `convert()` call. Generic over the [`Provider`](crate::providers::Provider)
//! trait — concrete providers are wired in via the registry.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use tracing::{debug, info, warn};

use crate::discovery::{ProviderRegistry, SourceHint};
use crate::error::CasrError;
use crate::model::{
    CanonicalMessage, CanonicalSession, HarnessContext, MessageRole, reindex_messages,
};
use crate::private_files;
use crate::providers::{Provider, WriteOptions, WrittenSession};

/// Top-level orchestrator for session conversion.
pub struct ConversionPipeline {
    pub registry: ProviderRegistry,
}

/// Options passed through the pipeline from CLI flags.
#[derive(Debug, Clone)]
pub struct ConvertOptions {
    pub dry_run: bool,
    pub force: bool,
    pub verbose: bool,
    pub enrich: bool,
    pub source_hint: Option<String>,
    /// Cap the transferred history at roughly this many tokens (0 = unlimited).
    /// Applied only to cross-provider conversions; mirrors the source agent's
    /// live context rather than its full archive.
    pub max_context_tokens: usize,
    /// Truncate each tool result/observation to this many characters (0 = unlimited).
    pub max_tool_output: usize,
    /// Keep source-agent reasoning traces (dropped by default for cross-agent
    /// handoffs since the target agent cannot use another agent's hidden reasoning).
    pub keep_reasoning: bool,
    /// Explicit workspace/project directory for the target session. Overrides
    /// whatever the source session recorded (or failed to record). Cwd-keyed
    /// providers (e.g. Claude Code) resolve sessions by matching the resume
    /// command's cwd against the session's workspace bucket, so getting this
    /// right is what makes `--resume` actually find the session.
    pub workspace_override: Option<std::path::PathBuf>,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        // No-op budgeting by default; the CLI layer supplies the smart caps.
        ConvertOptions {
            dry_run: false,
            force: false,
            verbose: false,
            enrich: false,
            source_hint: None,
            max_context_tokens: 0,
            max_tool_output: 0,
            keep_reasoning: true,
            workspace_override: None,
        }
    }
}

/// Outcome of a successful (or dry-run) conversion.
#[derive(Debug)]
pub struct ConversionResult {
    pub source_provider: String,
    pub target_provider: String,
    pub canonical_session: CanonicalSession,
    pub written: Option<WrittenSession>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Session validation
// ---------------------------------------------------------------------------

/// Result of validating a canonical session.
#[derive(Debug, Clone, Default)]
pub struct ValidationResult {
    /// Fatal issues — pipeline must stop.
    pub errors: Vec<String>,
    /// Non-fatal issues — surfaced in UX/JSON but conversion continues.
    pub warnings: Vec<String>,
    /// Informational notes — shown in verbose/trace mode.
    pub info: Vec<String>,
}

impl ValidationResult {
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Make a user-supplied workspace path absolute.
///
/// Cwd-keyed providers (Claude Code) turn the workspace into a path-encoded
/// bucket name and `--resume` only finds sessions whose bucket matches the
/// invoking cwd — which is always absolute. A relative `--workspace ./foo`
/// would therefore write a bucket nothing can match. Existing directories are
/// canonicalized (resolving `..` and symlinks the same way a shell's cwd is);
/// anything else is joined onto the current directory and returned as-is.
pub fn absolutize_workspace(ws: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(ws) {
        return canonical;
    }
    if ws.is_absolute() {
        return ws.to_path_buf();
    }
    std::env::current_dir().map_or_else(|_| ws.to_path_buf(), |cwd| cwd.join(ws))
}

/// Validate a canonical session for completeness and quality.
///
/// Returns errors (fatal), warnings (non-fatal), and info notes.
pub fn validate_session(session: &CanonicalSession) -> ValidationResult {
    let mut result = ValidationResult::default();

    // ERRORS — pipeline stops.
    if session.messages.is_empty() {
        result.errors.push("Session has no messages.".to_string());
        return result; // No point checking further.
    }

    let has_user = session.messages.iter().any(|m| m.role == MessageRole::User);
    let has_assistant = session
        .messages
        .iter()
        .any(|m| m.role == MessageRole::Assistant);

    if !has_user || !has_assistant {
        result.errors.push(
            "Session must have at least one user message and one assistant message.".to_string(),
        );
    }

    // WARNINGS — conversion continues.
    if session.workspace.is_none() {
        result.warnings.push(
            "Session has no workspace. Target agent may not know which project to work in, \
and cwd-keyed providers (e.g. Claude Code) will only find the session when resumed from \
the directory stamped into it. Use --workspace <path> to set it explicitly."
                .to_string(),
        );
    }

    let has_timestamps = session.messages.iter().any(|m| m.timestamp.is_some());
    if !has_timestamps {
        result
            .warnings
            .push("Session has no timestamps. Message ordering may be unreliable.".to_string());
    }

    if session.messages.len() < 3 {
        result.warnings.push(
            "Very short session (<3 messages). May not provide enough context for resumption."
                .to_string(),
        );
    }

    // INFO — verbose/trace only.
    let has_tool_calls = session.messages.iter().any(|m| !m.tool_calls.is_empty());
    if has_tool_calls {
        result.info.push(
            "Session contains tool calls. Tool semantics may not translate perfectly between providers."
                .to_string(),
        );
    }

    let mut known_tool_call_ids: HashSet<&str> = HashSet::new();
    for msg in &session.messages {
        for call in &msg.tool_calls {
            if let Some(call_id) = call.id.as_deref() {
                known_tool_call_ids.insert(call_id);
            }
        }
    }

    for msg in &session.messages {
        for tool_result in &msg.tool_results {
            if let Some(call_id) = tool_result.call_id.as_deref()
                && !known_tool_call_ids.contains(call_id)
            {
                result.info.push(format!(
                    "Tool result at message index {} references unknown tool call id '{call_id}'.",
                    msg.idx
                ));
                break;
            }
        }
    }

    result
}

fn prepend_enrichment_messages(
    session: &mut CanonicalSession,
    source_provider: &str,
    target_provider: &str,
    source_session_id: &str,
) -> usize {
    let first_timestamp = session.messages.iter().filter_map(|m| m.timestamp).min();
    let notice_timestamp = first_timestamp.map(|ts| ts.saturating_sub(2));
    let summary_timestamp = notice_timestamp.map(|ts| ts.saturating_add(1));

    let mut notice_lines = vec![
        "[casr synthetic context]".to_string(),
        format!(
            "This session was originally created in {source_provider} and converted to {target_provider} format by casr."
        ),
        format!("Original session ID: {source_session_id}."),
        "Some provider-specific context may have been lost in conversion.".to_string(),
        format!("Original message count: {}.", session.messages.len()),
    ];
    if let Some(workspace) = &session.workspace {
        notice_lines.push(format!("Workspace: {}", workspace.display()));
    }

    let (summary_count, summary_lines) = build_recent_summary(session, 4, 180);
    let summary_body = format!(
        "[casr synthetic context]\nRecent conversation snapshot (last {summary_count} message(s)):\n{summary_lines}"
    );

    let notice = CanonicalMessage {
        idx: 0,
        role: MessageRole::System,
        content: notice_lines.join("\n"),
        timestamp: notice_timestamp,
        author: Some("casr-enrichment".to_string()),
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        extra: serde_json::json!({
            "casr_enrichment": true,
            "synthetic": true,
            "enrichment_type": "conversion_notice",
            "source_provider": source_provider,
            "target_provider": target_provider,
            "source_session_id": source_session_id,
        }),
    };

    let summary = CanonicalMessage {
        idx: 1,
        role: MessageRole::System,
        content: summary_body,
        timestamp: summary_timestamp,
        author: Some("casr-enrichment".to_string()),
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        extra: serde_json::json!({
            "casr_enrichment": true,
            "synthetic": true,
            "enrichment_type": "recent_summary",
            "source_provider": source_provider,
            "target_provider": target_provider,
            "source_session_id": source_session_id,
            "summary_message_count": summary_count,
        }),
    };

    let inserted = 2;
    session.messages.insert(0, summary);
    session.messages.insert(0, notice);
    reindex_messages(&mut session.messages);
    inserted
}

fn build_recent_summary(
    session: &CanonicalSession,
    max_messages: usize,
    max_chars_per_message: usize,
) -> (usize, String) {
    let start = session.messages.len().saturating_sub(max_messages);
    let mut lines: Vec<String> = Vec::new();

    for msg in &session.messages[start..] {
        let role = message_role_label(&msg.role);
        let compact_content = compact_summary_text(&msg.content, max_chars_per_message);
        lines.push(format!("- {role}: {compact_content}"));
    }

    if lines.is_empty() {
        lines.push("- (no messages)".to_string());
    }

    (lines.len(), lines.join("\n"))
}

fn compact_summary_text(text: &str, max_chars: usize) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "[empty]".to_string();
    }

    let compact_len = compact.chars().count();
    if compact_len <= max_chars {
        return compact;
    }

    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }

    let mut truncated = String::new();
    for ch in compact.chars().take(max_chars - 3) {
        truncated.push(ch);
    }
    truncated.push_str("...");
    truncated
}

fn message_role_label(role: &MessageRole) -> String {
    match role {
        MessageRole::User => "user".to_string(),
        MessageRole::Assistant => "assistant".to_string(),
        MessageRole::Tool => "tool".to_string(),
        MessageRole::System => "system".to_string(),
        MessageRole::Other(other) => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// Pipeline orchestrator
// ---------------------------------------------------------------------------

impl ConversionPipeline {
    /// Run the full detect → read → validate → write → verify pipeline.
    pub fn convert(
        &self,
        target_alias: &str,
        session_id: &str,
        opts: ConvertOptions,
    ) -> anyhow::Result<ConversionResult> {
        // 1. Resolve target provider.
        let target_provider = self.registry.find_by_alias(target_alias).ok_or_else(|| {
            CasrError::UnknownProviderAlias {
                alias: target_alias.to_string(),
                known_aliases: self.registry.known_aliases(),
            }
        })?;

        info!(
            target = target_provider.name(),
            session_id, "starting conversion"
        );

        let target_detection = target_provider.detect();
        debug!(
            target = target_provider.name(),
            installed = target_detection.installed,
            "target provider detection"
        );
        let mut all_warnings: Vec<String> = Vec::new();
        if !target_detection.installed {
            warn!(
                target = target_provider.name(),
                "target provider CLI not detected; conversion will continue with filesystem-only checks"
            );
            all_warnings.push(format!(
                "Target provider '{}' is not detected as installed. Conversion can still write files, \
but resume may fail until the CLI is installed.",
                target_provider.name()
            ));
        }

        // 2. Resolve source session.
        let source_hint = opts.source_hint.as_deref().map(SourceHint::parse);
        let resolved = self
            .registry
            .resolve_session(session_id, source_hint.as_ref())?;

        debug!(
            source = resolved.provider.name(),
            path = %resolved.path.display(),
            "source session resolved"
        );
        all_warnings.extend(resolved.warnings.iter().cloned());

        // 2b. Ask the target whether it can take a session, before any work
        // and in dry runs too. A session it already has needs no writing.
        let same_provider = resolved.provider.slug() == target_provider.slug();
        let needs_write = !same_provider || opts.enrich;
        if needs_write {
            let check = target_provider.check_target();
            debug!(
                target = target_provider.name(),
                refused = check.as_ref().err().map(ToString::to_string),
                "asked the target whether it can take a session"
            );
            check?;
        }

        // 3. Read source session into canonical IR.
        let mut canonical = resolved.provider.read_session(&resolved.path)?;
        debug!(
            messages = canonical.messages.len(),
            session_id = canonical.session_id,
            "source session read"
        );
        all_warnings.extend(crate::model::read_warnings_from_metadata(
            &canonical.metadata,
        ));

        // 3b. Resolve the target workspace BEFORE validation/write.
        //
        // Cwd-keyed providers (e.g. Claude Code) bucket sessions by a
        // path-encoded workspace directory and `--resume` only finds sessions
        // whose bucket matches the invoking cwd. Silently defaulting a missing
        // workspace to `/tmp` (the old behavior) produced sessions that
        // "converted fine" but could never be resumed from the real project
        // directory (GH #20).
        if let Some(ws) = &opts.workspace_override {
            if !ws.is_dir() {
                all_warnings.push(format!(
                    "--workspace {} does not exist (or is not a directory). Using it anyway; \
create it before resuming or the target CLI may not find the session.",
                    ws.display()
                ));
            }
            // Absolutize: cwd-keyed providers encode the workspace path into a
            // bucket name and compare it against the resume command's
            // *absolute* cwd, so a relative `--workspace ./foo` would write a
            // `--foo` bucket that can never match and silently reproduce the
            // very unfindable-session bug this flag exists to fix.
            let ws = absolutize_workspace(ws);
            debug!(workspace = %ws.display(), "workspace explicitly overridden via --workspace");
            canonical.workspace = Some(ws);
        } else if canonical.workspace.is_none() {
            match std::env::current_dir() {
                Ok(cwd) => {
                    all_warnings.push(format!(
                        "Session has no recorded workspace; defaulting to the current directory \
{cwd_display}. The target CLI resolves sessions by cwd, so run the resume command FROM \
{cwd_display} — or re-run with --workspace <path> to target the real project directory.",
                        cwd_display = cwd.display()
                    ));
                    canonical.workspace = Some(cwd);
                }
                Err(err) => {
                    all_warnings.push(format!(
                        "Session has no recorded workspace and the current directory could not be \
determined ({err}). Re-run with --workspace <path>; otherwise the target CLI may not find the \
session unless your cwd matches the written workspace."
                    ));
                }
            }
        }

        // 3c. Translate the source harness's own records for another tool.
        //
        // Harnesses record notes for their model alongside the conversation
        // (Claude Code: `!` command caveats, `<system-reminder>`s, skill
        // bodies, slash-command echoes). Replayed verbatim, the target shows
        // them as things the user typed. Same-provider conversions keep them.
        if !same_provider {
            resolved
                .provider
                .translate_harness_records(&mut canonical, target_provider);
            let translated = translate_unknown_roles(&mut canonical, target_provider);
            debug!(translated, "made messages with unknown roles context");
        }

        // 3d. Give tool results the place the target expects them in. A
        // provider can have several formats (OpenCode), so this also goes for
        // an enriched copy within one.
        if needs_write {
            if target_provider.keeps_results_with_calls() {
                let joined = join_tool_results(&mut canonical);
                debug!(joined, "moved tool results to their calls");
            } else {
                let split = split_tool_results(&mut canonical);
                debug!(split, "moved tool results out of assistant messages");
            }
        }

        // 4. Validate.
        let validation = validate_session(&canonical);
        all_warnings.extend(validation.warnings.clone());

        if validation.has_errors() {
            return Err(CasrError::ValidationError {
                errors: validation.errors,
                warnings: validation.warnings,
                info: validation.info,
            }
            .into());
        }

        for note in &validation.info {
            debug!(note, "validation info");
        }

        if needs_write {
            target_provider.check_session(&canonical)?;
        }

        // 5. Optional synthetic context enrichment.
        if opts.enrich {
            let source_session_id = canonical.session_id.clone();
            let inserted = prepend_enrichment_messages(
                &mut canonical,
                resolved.provider.slug(),
                target_provider.slug(),
                &source_session_id,
            );
            info!(inserted, "applied casr enrichment");
            all_warnings.push(format!(
                "Added {inserted} synthetic context message(s) via --enrich."
            ));
        }

        // 6. Dry-run short-circuit.
        if opts.dry_run {
            info!("dry run — skipping write and verify");
            return Ok(ConversionResult {
                source_provider: resolved.provider.slug().to_string(),
                target_provider: target_provider.slug().to_string(),
                canonical_session: canonical,
                written: None,
                warnings: all_warnings,
            });
        }

        // 7. Same-provider short-circuit.
        if !needs_write {
            info!("source and target provider are the same — skipping write and verify");
            all_warnings.push(
                "Source and target provider are the same. Skipping conversion write.".to_string(),
            );
            return Ok(ConversionResult {
                source_provider: resolved.provider.slug().to_string(),
                target_provider: target_provider.slug().to_string(),
                canonical_session: canonical.clone(),
                written: Some(WrittenSession {
                    paths: Vec::new(),
                    session_id: canonical.session_id.clone(),
                    resume_command: target_provider.resume_command(&canonical.session_id),
                    backup_path: None,
                    warnings: Vec::new(),
                }),
                warnings: all_warnings,
            });
        }

        // 7a2. Context budget (cross-provider only — same-provider short-circuited above).
        //
        // The Codex reader already collapses the on-disk archive to the live
        // context (honoring compaction). This step keeps that context inside a
        // target-friendly budget: drop the source agent's hidden reasoning,
        // truncate oversized tool observations, then drop the oldest turns if
        // still over the token cap — preserving the original task message and
        // the most recent history, and never severing tool_use/tool_result pairs.
        let budget_warnings = apply_context_budget(
            &mut canonical,
            opts.max_context_tokens,
            opts.max_tool_output,
            opts.keep_reasoning,
        );
        all_warnings.extend(budget_warnings);

        // 7b. Describe tool calls and results in the text for targets that
        // store nothing else. This happens on the canonical message, so that
        // read-back compares like with like.
        //
        // Targets with a form of their own for calls and results are left out.
        // They would hold each one twice, and the Anthropic API rejects a
        // replayed history with text next to the matching `tool_result`.
        if !target_provider.stores_tool_blocks() {
            for msg in &mut canonical.messages {
                msg.describe_tools_in_text();
            }
        }

        // 7c. Fit the text to what the target can store.
        for msg in &mut canonical.messages {
            if let Some(text) = target_provider.storable_text(&msg.content) {
                msg.content = text;
            }
        }

        // 8. Write to target provider.
        let write_opts = WriteOptions { force: opts.force };
        let written = target_provider.write_session(&canonical, &write_opts)?;
        info!(
            source_session_id = canonical.session_id,
            target_session_id = written.session_id,
            resume_command = written.resume_command,
            "session written"
        );

        // Every writer mints a fresh id. A reused one would make the source id
        // ambiguous and, within one provider, replace the source session.
        if written.session_id == canonical.session_id {
            let rollback_detail = rollback_outcome(target_provider, &written);
            anyhow::bail!(
                "The {} writer reused the source session id '{}' instead of minting a new one. \
This is a bug in casr; {rollback_detail}.",
                target_provider.name(),
                canonical.session_id
            );
        }

        // Surface any non-fatal writer warnings (e.g. the target session was
        // written but could not be registered in the provider's resume index).
        all_warnings.extend(written.warnings.iter().cloned());

        // 9. Read-back verification.
        if let Some(first_path) = written.paths.first() {
            match target_provider.read_session(first_path) {
                Ok(readback) => {
                    debug!(
                        readback_messages = readback.messages.len(),
                        original_messages = canonical.messages.len(),
                        "read-back verification"
                    );
                    if let Some(detail) = readback_mismatch_detail(&canonical, &readback) {
                        warn!(detail, "read-back verification failed");
                        let rollback_detail = rollback_outcome(target_provider, &written);
                        return Err(CasrError::VerifyFailed {
                            provider: target_provider.slug().to_string(),
                            written_paths: written.paths.clone(),
                            detail: format!("{detail}; {rollback_detail}"),
                        }
                        .into());
                    }
                }
                Err(e) => {
                    warn!(error = %e, "read-back verification failed");
                    let rollback_detail = rollback_outcome(target_provider, &written);
                    return Err(CasrError::VerifyFailed {
                        provider: target_provider.slug().to_string(),
                        written_paths: written.paths.clone(),
                        detail: format!("unable to read written session: {e}; {rollback_detail}"),
                    }
                    .into());
                }
            }
        }

        // 10. Hand the verified session over to the target tool.
        all_warnings.extend(target_provider.finish_write(&written));

        Ok(ConversionResult {
            source_provider: resolved.provider.slug().to_string(),
            target_provider: target_provider.slug().to_string(),
            canonical_session: canonical,
            written: Some(written),
            warnings: all_warnings,
        })
    }
}

/// Move the results that some tools (Gemini, Grok, OpenCode) keep with their
/// calls into a [`MessageRole::Tool`] message right after, in the order of the
/// calls. The Anthropic API accepts a result nowhere else. Returns how many
/// messages had results to move.
fn split_tool_results(session: &mut CanonicalSession) -> usize {
    let mut split = 0;
    let mut messages = Vec::with_capacity(session.messages.len());
    for mut msg in std::mem::take(&mut session.messages) {
        if msg.role != MessageRole::Assistant || msg.tool_results.is_empty() {
            messages.push(msg);
            continue;
        }
        split += 1;
        let mut tool_results = std::mem::take(&mut msg.tool_results);
        tool_results.sort_by_key(|result| {
            msg.tool_calls
                .iter()
                .position(|call| call.id == result.call_id)
                .unwrap_or(usize::MAX)
        });
        let results = CanonicalMessage {
            idx: 0,
            role: MessageRole::Tool,
            content: String::new(),
            timestamp: msg.timestamp,
            author: None,
            tool_calls: Vec::new(),
            tool_results,
            extra: serde_json::Value::Null,
        };
        if !msg.content.trim().is_empty() || !msg.tool_calls.is_empty() {
            messages.push(msg);
        }
        messages.push(results);
    }
    session.messages = messages;
    reindex_messages(&mut session.messages);
    split
}

/// The reverse of [`split_tool_results`], for targets that keep a result with
/// its call. A result without a call becomes text, since such a target has no
/// other place for it. Returns how many messages had results to move.
fn join_tool_results(session: &mut CanonicalSession) -> usize {
    let mut joined = 0;
    let mut callers: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<CanonicalMessage> = Vec::with_capacity(session.messages.len());
    for mut msg in std::mem::take(&mut session.messages) {
        if msg.role == MessageRole::Assistant {
            let ids = msg.tool_calls.iter().filter_map(|call| call.id.clone());
            callers.extend(ids.map(|id| (id, messages.len())));
            messages.push(msg);
            continue;
        }
        if msg.tool_results.is_empty() {
            messages.push(msg);
            continue;
        }
        joined += 1;
        for result in std::mem::take(&mut msg.tool_results) {
            let caller = result.call_id.as_ref().and_then(|id| callers.get(id));
            match caller {
                Some(&caller) => messages[caller].tool_results.push(result),
                None => msg.tool_results.push(result),
            }
        }
        msg.describe_tools_in_text();
        msg.tool_results.clear();
        if !msg.content.trim().is_empty() {
            messages.push(msg);
        }
    }
    session.messages = messages;
    reindex_messages(&mut session.messages);
    joined
}

// ---------------------------------------------------------------------------
// Context budget helpers
// ---------------------------------------------------------------------------

/// Rough token estimate (~4 chars/token) for one message, including tool I/O.
fn estimate_message_tokens(m: &CanonicalMessage) -> usize {
    let mut chars = m.content.len();
    for tc in &m.tool_calls {
        chars += tc.name.len() + tc.arguments.to_string().len();
    }
    for tr in &m.tool_results {
        chars += tr.content.len();
    }
    chars / 4 + 1
}

/// Trim a string to ~`max` chars, keeping head and tail with an elision marker.
/// Returns `None` if no truncation was needed.
fn elide_middle(s: &str, max: usize) -> Option<String> {
    if max == 0 {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return None;
    }
    let head_len = max.saturating_mul(2) / 3;
    let tail_len = max.saturating_sub(head_len);
    let omitted = chars.len() - head_len - tail_len;
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    Some(format!("{head}\n…[casr: {omitted} chars elided]…\n{tail}"))
}

/// Remove `tool_use` blocks that lack a matching `tool_result` (and vice
/// versa), then drop messages left with no content and no tool payloads.
///
/// The Anthropic API requires paired tool calls/results. After older turns are
/// dropped by the token budget, previously-paired tool_use/tool_result entries
/// can become orphaned; this function restores validity.
fn repair_tool_pairing(session: &mut CanonicalSession) {
    let result_ids: std::collections::HashSet<String> = session
        .messages
        .iter()
        .flat_map(|m| m.tool_results.iter())
        .filter_map(|tr| tr.call_id.clone())
        .collect();
    let call_ids: std::collections::HashSet<String> = session
        .messages
        .iter()
        .flat_map(|m| m.tool_calls.iter())
        .filter_map(|tc| tc.id.clone())
        .collect();
    for m in &mut session.messages {
        m.tool_calls.retain(|tc| match tc.id.as_deref() {
            Some(id) => result_ids.contains(id),
            None => true,
        });
        m.tool_results.retain(|tr| match tr.call_id.as_deref() {
            Some(id) => call_ids.contains(id),
            None => true,
        });
    }
    session.messages.retain(|m| {
        !(m.content.trim().is_empty() && m.tool_calls.is_empty() && m.tool_results.is_empty())
    });
}

/// True for messages casr synthesized as context rather than conversation:
/// `--enrich` notices and translated harness records.
pub(crate) fn is_synthetic_context(msg: &CanonicalMessage) -> bool {
    msg.extra
        .get("synthetic")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Make messages with a role that only the source knows context for `target`.
/// No other tool knows the role. Vibe can't open a session with it, and the
/// API behind Codex refuses every request that has such a message. Returns how
/// many there were.
fn translate_unknown_roles(session: &mut CanonicalSession, target: &dyn Provider) -> usize {
    let mut translated = 0;
    for msg in &mut session.messages {
        if !matches!(msg.role, MessageRole::Other(_)) {
            continue;
        }
        msg.role = MessageRole::User;
        if !msg.content.trim().is_empty() {
            let notice = HarnessContext::Notice(std::mem::take(&mut msg.content));
            msg.content = target.render_harness_context(&notice);
        }
        if !msg.extra.is_object() {
            msg.extra = serde_json::json!({});
        }
        msg.extra["synthetic"] = true.into();
        translated += 1;
    }
    translated
}

/// Fit a (cross-provider) session into a target-friendly context budget while
/// preserving its meaning. Steps, in order:
/// 1. Drop the source agent's hidden reasoning traces (another agent can't use them).
/// 2. Truncate oversized tool observations.
/// 3. Drop the oldest turns (excluding the task message and any synthetic
///    context ahead of it) if still over budget.
/// 4. Repair orphaned tool_use/tool_result pairs that result from the dropping.
///
/// Returns human-readable notes about what was elided — never silent.
fn apply_context_budget(
    canonical: &mut CanonicalSession,
    max_tokens: usize,
    max_tool_output: usize,
    keep_reasoning: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();

    // 1. Drop source-agent reasoning traces (unusable by another agent).
    if !keep_reasoning {
        let before = canonical.messages.len();
        canonical
            .messages
            .retain(|m| m.author.as_deref() != Some("reasoning"));
        let dropped = before - canonical.messages.len();
        if dropped > 0 {
            warnings.push(format!(
                "Dropped {dropped} source reasoning trace(s); pass --keep-reasoning to retain."
            ));
        }
    }

    // 2. Truncate oversized tool observations (the dominant byte source).
    if max_tool_output > 0 {
        let mut truncated = 0usize;
        for m in &mut canonical.messages {
            for tr in &mut m.tool_results {
                if let Some(short) = elide_middle(&tr.content, max_tool_output) {
                    tr.content = short;
                    truncated += 1;
                }
            }
        }
        if truncated > 0 {
            warnings.push(format!(
                "Truncated {truncated} oversized tool result(s) to ~{max_tool_output} chars each."
            ));
        }
    }

    // 3. Enforce the token budget by dropping the oldest turns, pinning the
    //    task and keeping the most recent history. The task is the first
    //    message that is not synthetic context; context ahead of it (an
    //    enrichment notice, the folder a session started in) stays with it.
    let pinned_len = canonical
        .messages
        .iter()
        .position(|m| !is_synthetic_context(m))
        .map_or(canonical.messages.len(), |task| task + 1);
    if max_tokens > 0 && canonical.messages.len() > pinned_len {
        let total: usize = canonical.messages.iter().map(estimate_message_tokens).sum();
        if total > max_tokens {
            let pinned: usize = canonical.messages[..pinned_len]
                .iter()
                .map(estimate_message_tokens)
                .sum();
            let mut budget_left = max_tokens.saturating_sub(pinned);
            let mut keep_from = canonical.messages.len();
            for i in (pinned_len..canonical.messages.len()).rev() {
                let t = estimate_message_tokens(&canonical.messages[i]);
                if t > budget_left {
                    break;
                }
                budget_left -= t;
                keep_from = i;
            }
            if keep_from > pinned_len {
                let dropped = keep_from - pinned_len;
                let tail = canonical.messages.split_off(keep_from);
                canonical.messages.truncate(pinned_len);
                canonical.messages.extend(tail);
                warnings.push(format!(
                    "Context budget (~{max_tokens} tokens) exceeded; dropped {dropped} older \
turn(s) between the task and the most recent history."
                ));
            }
        }
    }

    // 4. Re-pair tool calls/results and drop now-empty messages.
    repair_tool_pairing(canonical);
    reindex_messages(&mut canonical.messages);

    warnings
}

/// Coarse role bucket used for read-back verification.
///
/// Some target formats (notably Claude Code JSONL) don't distinguish between
/// User, System, Tool, and Other roles — they all become `"user"` entries.
/// When we read back the written session the roles come back as `User`,
/// causing a spurious mismatch against the original `System`/`Tool`/`Other`.
///
/// This function maps every role to a small set of equivalence classes so the
/// verification comparison is tolerant of this expected lossy round-trip.
fn readback_role_bucket(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::Assistant => "assistant",
        // Everything else collapses into the "user" bucket because that is
        // the only non-assistant entry type Claude Code (and similar formats)
        // can represent.
        MessageRole::User | MessageRole::System | MessageRole::Tool | MessageRole::Other(_) => {
            "user"
        }
    }
}

fn readback_mismatch_detail(
    canonical: &CanonicalSession,
    readback: &CanonicalSession,
) -> Option<String> {
    if readback.messages.len() != canonical.messages.len() {
        return Some(format!(
            "message count mismatch: wrote {} messages, read back {}",
            canonical.messages.len(),
            readback.messages.len()
        ));
    }

    for (i, (orig, rb)) in canonical
        .messages
        .iter()
        .zip(readback.messages.iter())
        .enumerate()
    {
        if readback_role_bucket(&orig.role) != readback_role_bucket(&rb.role) {
            return Some(format!(
                "message role mismatch at idx {i}: wrote {:?}, read back {:?}",
                orig.role, rb.role
            ));
        }
        if orig.content != rb.content {
            return Some(format!(
                "message content mismatch at idx {i}: wrote {} bytes, read back {} bytes",
                orig.content.len(),
                rb.content.len()
            ));
        }
    }

    None
}

/// Roll back a written session and say how that went, for an error message.
fn rollback_outcome(target: &dyn Provider, written: &WrittenSession) -> String {
    match target.rollback_write(written) {
        Ok(()) => {
            debug!(
                target = target.name(),
                session_id = written.session_id,
                paths = ?written.paths,
                "rolled back the written session"
            );
            "rollback succeeded".to_string()
        }
        Err(error) => format!("rollback failed: {error}"),
    }
}

/// Delete the files of a written session and put its backup, if any, back in
/// place. The default for [`Provider::rollback_write`].
pub(crate) fn rollback_written_files(
    provider_slug: &str,
    written: &WrittenSession,
) -> Result<(), CasrError> {
    let target_path = written.paths.first().cloned();
    if let Some(path) = &target_path
        && let Some(backup_path) = &written.backup_path
    {
        warn!(
            backup = %backup_path.display(),
            target = %path.display(),
            "restoring backup after verification failure"
        );

        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CasrError::SessionWriteError {
                    path: path.clone(),
                    provider: provider_slug.to_string(),
                    detail: format!("failed to remove unverified output before restore: {error}"),
                });
            }
        }

        std::fs::rename(backup_path, path).map_err(|error| CasrError::SessionWriteError {
            path: path.clone(),
            provider: provider_slug.to_string(),
            detail: format!("failed to restore backup: {error}"),
        })?;
    }

    for (index, path) in written.paths.iter().enumerate() {
        if index == 0 && written.backup_path.is_some() {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CasrError::SessionWriteError {
                    path: path.clone(),
                    provider: provider_slug.to_string(),
                    detail: format!("failed to remove unverified output: {error}"),
                });
            }
        }
    }

    if target_path.is_none() && written.backup_path.is_some() {
        return Err(CasrError::SessionWriteError {
            path: written
                .backup_path
                .clone()
                .expect("checked backup_path is_some"),
            provider: provider_slug.to_string(),
            detail: "backup path present but no written target path was recorded".to_string(),
        });
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic file writing
// ---------------------------------------------------------------------------

/// Outcome of a successful atomic write operation.
#[derive(Debug, Clone)]
pub struct AtomicWriteOutcome {
    /// Final destination path.
    pub target_path: PathBuf,
    /// Temp file used during write (already renamed away).
    pub temp_path: PathBuf,
    /// Path to the `.bak` backup of a pre-existing file (if `--force` was used).
    pub backup_path: Option<PathBuf>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicWriteFailStage {
    BackupRename,
    TempFileCreate,
    WriteAll,
    Flush,
    SyncAll,
    FinalRename,
}

#[cfg(test)]
thread_local! {
    static ATOMIC_WRITE_FAIL_STAGE: std::cell::Cell<Option<AtomicWriteFailStage>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
fn set_atomic_write_fail_stage(stage: Option<AtomicWriteFailStage>) {
    ATOMIC_WRITE_FAIL_STAGE.with(|slot| slot.set(stage));
}

#[cfg(test)]
fn maybe_inject_atomic_write_failure(stage: AtomicWriteFailStage) -> std::io::Result<()> {
    let injected = ATOMIC_WRITE_FAIL_STAGE.with(|slot| slot.get() == Some(stage));
    if injected {
        return Err(std::io::Error::other(format!(
            "injected atomic_write failure at stage {stage:?}"
        )));
    }
    Ok(())
}

/// Write `content` atomically to `target_path` using temp-then-rename.
///
/// Guarantees: either the old target remains intact, or the new target is
/// fully written and fsynced. Never leaves partial writes. New files and
/// folders are private, and a file that replaces another one gets its mode.
///
/// Returns `AtomicWriteOutcome` on success, or:
/// - [`CasrError::SessionConflict`] if target exists and `force` is false.
/// - [`CasrError::SessionWriteError`] on I/O failures.
pub fn atomic_write(
    target_path: &Path,
    content: &[u8],
    force: bool,
    provider_slug: &str,
) -> Result<AtomicWriteOutcome, CasrError> {
    use std::io::Write;

    // 1. Create parent directories.
    if let Some(parent) = target_path.parent() {
        private_files::create_dir(parent).map_err(|e| CasrError::SessionWriteError {
            path: target_path.to_path_buf(),
            provider: provider_slug.to_string(),
            detail: format!("failed to create parent directories: {e}"),
        })?;
    }

    // 2. Check for existing target.
    let backup_path = if target_path.exists() {
        if !force {
            return Err(CasrError::SessionConflict {
                session_id: String::new(),
                existing_path: target_path.to_path_buf(),
            });
        }
        // Create backup with deterministic de-dupe.
        let bak = find_backup_path(target_path);
        debug!(
            target = %target_path.display(),
            backup = %bak.display(),
            "backing up existing file"
        );
        #[cfg(test)]
        maybe_inject_atomic_write_failure(AtomicWriteFailStage::BackupRename).map_err(|e| {
            CasrError::SessionWriteError {
                path: target_path.to_path_buf(),
                provider: provider_slug.to_string(),
                detail: format!("failed to create backup: {e}"),
            }
        })?;
        std::fs::rename(target_path, &bak).map_err(|e| CasrError::SessionWriteError {
            path: target_path.to_path_buf(),
            provider: provider_slug.to_string(),
            detail: format!("failed to create backup: {e}"),
        })?;
        Some(bak)
    } else {
        None
    };

    // 3. Write to temp file in the same directory.
    let temp_name = format!(".casr-tmp-{}", uuid::Uuid::new_v4().as_hyphenated());
    let temp_path = target_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(&temp_name);

    let write_result = (|| -> Result<(), std::io::Error> {
        #[cfg(test)]
        maybe_inject_atomic_write_failure(AtomicWriteFailStage::TempFileCreate)?;
        let mut file = private_files::create_file(&temp_path)?;
        #[cfg(test)]
        maybe_inject_atomic_write_failure(AtomicWriteFailStage::WriteAll)?;
        file.write_all(content)?;
        // A file that is there belongs to the tool or the user, and so does
        // who may read it.
        if let Some(replaced) = &backup_path {
            file.set_permissions(std::fs::metadata(replaced)?.permissions())?;
        }
        #[cfg(test)]
        maybe_inject_atomic_write_failure(AtomicWriteFailStage::Flush)?;
        file.flush()?;
        #[cfg(test)]
        maybe_inject_atomic_write_failure(AtomicWriteFailStage::SyncAll)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_result {
        // Cleanup temp file on write failure.
        let _ = std::fs::remove_file(&temp_path);
        // Restore backup if we made one.
        if let Some(ref bak) = backup_path {
            warn!(
                backup = %bak.display(),
                target = %target_path.display(),
                "restoring backup after write failure"
            );
            let _ = std::fs::rename(bak, target_path);
        }
        return Err(CasrError::SessionWriteError {
            path: target_path.to_path_buf(),
            provider: provider_slug.to_string(),
            detail: format!("failed to write temp file: {e}"),
        });
    }

    // 4. Atomic rename temp -> target.
    #[cfg(test)]
    if let Err(e) = maybe_inject_atomic_write_failure(AtomicWriteFailStage::FinalRename) {
        let _ = std::fs::remove_file(&temp_path);
        if let Some(ref bak) = backup_path {
            warn!(
                backup = %bak.display(),
                target = %target_path.display(),
                "restoring backup after rename failure"
            );
            let _ = std::fs::rename(bak, target_path);
        }
        return Err(CasrError::SessionWriteError {
            path: target_path.to_path_buf(),
            provider: provider_slug.to_string(),
            detail: format!("failed to rename temp file to target: {e}"),
        });
    }

    if let Err(e) = std::fs::rename(&temp_path, target_path) {
        let _ = std::fs::remove_file(&temp_path);
        if let Some(ref bak) = backup_path {
            warn!(
                backup = %bak.display(),
                target = %target_path.display(),
                "restoring backup after rename failure"
            );
            let _ = std::fs::rename(bak, target_path);
        }
        return Err(CasrError::SessionWriteError {
            path: target_path.to_path_buf(),
            provider: provider_slug.to_string(),
            detail: format!("failed to rename temp file to target: {e}"),
        });
    }

    info!(target = %target_path.display(), "atomic write complete");

    Ok(AtomicWriteOutcome {
        target_path: target_path.to_path_buf(),
        temp_path,
        backup_path,
    })
}

/// Restore a backup after a verification failure.
///
/// Removes the broken target and renames the backup back into place.
pub fn restore_backup(outcome: &AtomicWriteOutcome, provider_slug: &str) -> Result<(), CasrError> {
    if let Some(ref bak) = outcome.backup_path {
        warn!(
            backup = %bak.display(),
            target = %outcome.target_path.display(),
            "restoring backup after verification failure"
        );
        let _ = std::fs::remove_file(&outcome.target_path);
        std::fs::rename(bak, &outcome.target_path).map_err(|e| CasrError::SessionWriteError {
            path: outcome.target_path.clone(),
            provider: provider_slug.to_string(),
            detail: format!("failed to restore backup: {e}"),
        })?;
    } else {
        // No backup: just remove the broken target.
        let _ = std::fs::remove_file(&outcome.target_path);
    }
    Ok(())
}

/// Find an available backup path, deduplicating with `.bak`, `.bak.1`, `.bak.2`, etc.
fn find_backup_path(target: &Path) -> PathBuf {
    let mut filename = target.file_name().unwrap_or_default().to_os_string();
    filename.push(".bak");
    let bak = target.with_file_name(&filename);
    if !bak.exists() {
        return bak;
    }
    for i in 1..100 {
        let mut numbered = filename.clone();
        numbered.push(format!(".{i}"));
        let numbered_path = target.with_file_name(numbered);
        if !numbered_path.exists() {
            return numbered_path;
        }
    }
    // Fallback: use random suffix.
    let mut random = filename;
    random.push(format!(".{}", uuid::Uuid::new_v4().as_hyphenated()));
    target.with_file_name(random)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    fn sample_message(idx: usize, role: MessageRole, content: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx,
            role,
            content: content.to_string(),
            timestamp: Some(1_700_000_000_000 + idx as i64),
            author: None,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            extra: serde_json::Value::Null,
        }
    }

    fn sample_session() -> CanonicalSession {
        CanonicalSession {
            session_id: "src-123".to_string(),
            provider_slug: "codex".to_string(),
            workspace: Some(PathBuf::from("/tmp/workspace")),
            title: Some("Example".to_string()),
            started_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_010_000),
            messages: vec![
                sample_message(
                    0,
                    MessageRole::User,
                    "Investigate parser behavior in providers/codex.rs",
                ),
                sample_message(
                    1,
                    MessageRole::Assistant,
                    "I found a mismatch in response_item handling; I will patch it.",
                ),
                sample_message(
                    2,
                    MessageRole::User,
                    "Please also verify resume command compatibility.",
                ),
            ],
            metadata: serde_json::Value::Null,
            source_path: PathBuf::from("/tmp/source.jsonl"),
            model_name: Some("gpt-5-codex".to_string()),
        }
    }

    #[test]
    fn enrich_prepends_marked_synthetic_messages() {
        let mut session = sample_session();
        let original_len = session.messages.len();

        let inserted = prepend_enrichment_messages(&mut session, "codex", "claude-code", "src-123");

        assert_eq!(inserted, 2);
        assert_eq!(session.messages.len(), original_len + 2);
        assert_eq!(session.messages[0].role, MessageRole::System);
        assert_eq!(session.messages[1].role, MessageRole::System);
        assert!(
            session.messages[0]
                .content
                .contains("[casr synthetic context]")
        );
        assert!(
            session.messages[1]
                .content
                .contains("Recent conversation snapshot")
        );
        assert_eq!(
            session.messages[0]
                .extra
                .get("casr_enrichment")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            session.messages[1]
                .extra
                .get("enrichment_type")
                .and_then(|v| v.as_str()),
            Some("recent_summary")
        );

        for (idx, msg) in session.messages.iter().enumerate() {
            assert_eq!(msg.idx, idx);
        }
    }

    #[test]
    fn recent_summary_is_deterministic_and_compact() {
        let mut session = sample_session();
        session.messages.push(sample_message(
            3,
            MessageRole::Assistant,
            "   This    has  extra   spacing\nand line breaks that should compact cleanly.   ",
        ));

        let (count, summary) = build_recent_summary(&session, 2, 40);
        assert_eq!(count, 2);
        assert!(summary.contains("- user: Please also verify resume command"));
        assert!(summary.contains("- assistant: This has extra spacing"));
        assert!(summary.contains("..."));
    }

    struct FailStageReset;

    impl Drop for FailStageReset {
        fn drop(&mut self) {
            set_atomic_write_fail_stage(None);
        }
    }

    fn with_fail_stage(stage: AtomicWriteFailStage) -> FailStageReset {
        set_atomic_write_fail_stage(Some(stage));
        FailStageReset
    }

    fn count_temp_artifacts(dir: &Path) -> usize {
        fs::read_dir(dir)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".casr-tmp-")
            })
            .count()
    }

    fn backup_artifacts_for(target: &Path) -> Vec<PathBuf> {
        let parent = target.parent().expect("target parent");
        let prefix = format!(
            "{}.bak",
            target
                .file_name()
                .expect("target file name")
                .to_string_lossy()
        );
        fs::read_dir(parent)
            .expect("read parent")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().starts_with(&prefix))
                    .unwrap_or(false)
            })
            .collect()
    }

    #[test]
    fn atomic_write_conflict_without_force_returns_session_conflict() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("session.jsonl");
        fs::write(&target, "existing").expect("seed target");

        let err =
            atomic_write(&target, b"new content", false, "test").expect_err("should conflict");
        assert!(matches!(err, CasrError::SessionConflict { .. }));
        assert_eq!(
            fs::read_to_string(&target).expect("target should remain"),
            "existing"
        );
    }

    #[test]
    fn atomic_write_failure_matrix_restores_backup_and_cleans_temp_files() {
        for stage in [
            AtomicWriteFailStage::TempFileCreate,
            AtomicWriteFailStage::WriteAll,
            AtomicWriteFailStage::Flush,
            AtomicWriteFailStage::SyncAll,
            AtomicWriteFailStage::FinalRename,
        ] {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let target = tmp.path().join("session.jsonl");
            fs::write(&target, "original").expect("seed target");

            let _reset = with_fail_stage(stage);
            let err =
                atomic_write(&target, b"new content", true, "test").expect_err("expected failure");
            assert!(
                matches!(err, CasrError::SessionWriteError { .. }),
                "expected SessionWriteError for stage {stage:?}, got {err:?}"
            );

            assert_eq!(
                fs::read_to_string(&target).expect("target should be restored"),
                "original",
                "original content should be restored for stage {stage:?}"
            );
            assert_eq!(
                count_temp_artifacts(tmp.path()),
                0,
                "no temp artifacts should remain for stage {stage:?}"
            );
            assert!(
                backup_artifacts_for(&target).is_empty(),
                "backup artifacts should not remain for stage {stage:?}"
            );
        }
    }

    #[test]
    fn atomic_write_backup_creation_failure_preserves_original_target() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("session.jsonl");
        fs::write(&target, "original").expect("seed target");

        let _reset = with_fail_stage(AtomicWriteFailStage::BackupRename);
        let err =
            atomic_write(&target, b"new content", true, "test").expect_err("expected failure");
        let CasrError::SessionWriteError { detail, .. } = err else {
            panic!("expected SessionWriteError, got {err:?}");
        };
        assert!(
            detail.contains("failed to create backup"),
            "unexpected detail: {detail}"
        );

        assert_eq!(
            fs::read_to_string(&target).expect("target should remain"),
            "original"
        );
        assert_eq!(count_temp_artifacts(tmp.path()), 0);
        assert!(backup_artifacts_for(&target).is_empty());
    }

    #[test]
    fn atomic_write_success_force_creates_backup_and_restore_backup_recovers_original() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("session.jsonl");
        fs::write(&target, "original").expect("seed target");

        let outcome = atomic_write(&target, b"new content", true, "test")
            .expect("force write should succeed");
        assert_eq!(
            fs::read_to_string(&target).expect("target should contain new content"),
            "new content"
        );
        assert!(
            !outcome.temp_path.exists(),
            "temp file should be renamed away"
        );

        let backup = outcome.backup_path.as_ref().expect("backup should exist");
        assert_eq!(
            fs::read_to_string(backup).expect("backup should contain original"),
            "original"
        );

        restore_backup(&outcome, "test").expect("restore should succeed");
        assert_eq!(
            fs::read_to_string(&target).expect("target should be restored"),
            "original"
        );
        assert!(!backup.exists(), "backup should be consumed during restore");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_is_private_and_keeps_the_mode_of_a_replaced_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("new/session.jsonl");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        atomic_write(&target, b"one", false, "test").expect("new file");
        assert_eq!(mode(&target), 0o600);
        assert_eq!(mode(target.parent().unwrap()), 0o700);

        for shared in [0o640, 0o644] {
            fs::set_permissions(&target, fs::Permissions::from_mode(shared)).unwrap();
            let outcome = atomic_write(&target, b"two", true, "test").expect("replaced file");
            assert_eq!(mode(&target), shared);
            assert_eq!(mode(outcome.backup_path.as_ref().unwrap()), shared);
        }
    }

    #[test]
    fn restore_backup_without_backup_removes_target() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("session.jsonl");

        let outcome = atomic_write(&target, b"fresh content", false, "test")
            .expect("initial write should succeed");
        assert!(target.exists(), "target should exist after write");
        assert!(outcome.backup_path.is_none(), "no backup expected");

        restore_backup(&outcome, "test").expect("restore should succeed without backup");
        assert!(
            !target.exists(),
            "target should be removed when no backup is available"
        );
    }

    // -----------------------------------------------------------------------
    // Context budget regression tests
    // -----------------------------------------------------------------------

    fn budget_msg(role: MessageRole, content: &str) -> CanonicalMessage {
        CanonicalMessage {
            idx: 0,
            role,
            content: content.to_string(),
            timestamp: None,
            author: None,
            tool_calls: vec![],
            tool_results: vec![],
            extra: serde_json::Value::Null,
        }
    }

    fn budget_session(messages: Vec<CanonicalMessage>) -> CanonicalSession {
        CanonicalSession {
            session_id: "s".into(),
            provider_slug: "codex".into(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages,
            metadata: serde_json::Value::Null,
            source_path: PathBuf::from("/tmp/x"),
            model_name: None,
        }
    }

    #[test]
    fn budget_elide_middle_only_truncates_long_strings() {
        assert!(elide_middle("short", 100).is_none(), "no truncation needed");
        let long = "x".repeat(1000);
        let out = elide_middle(&long, 100).expect("should truncate");
        assert!(out.chars().count() < 250, "output should be much shorter");
        assert!(out.contains("elided"), "should contain elision marker");
    }

    #[test]
    fn budget_drops_reasoning_and_truncates_tool_output() {
        use crate::model::{ToolCall, ToolResult};

        let mut reasoning = budget_msg(MessageRole::Assistant, "secret thoughts");
        reasoning.author = Some("reasoning".into());

        let mut call = budget_msg(MessageRole::Assistant, "run it");
        call.tool_calls.push(ToolCall {
            id: Some("c1".into()),
            name: "Bash".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
        });

        let mut tool = budget_msg(MessageRole::Tool, "");
        tool.tool_results.push(ToolResult {
            call_id: Some("c1".into()),
            content: "y".repeat(50_000),
            is_error: false,
        });

        let task = budget_msg(MessageRole::User, "task");
        let mut s = budget_session(vec![task, call, tool, reasoning]);

        let warns = apply_context_budget(&mut s, 0, 4000, false);

        // Reasoning was dropped.
        assert!(
            !s.messages
                .iter()
                .any(|m| m.author.as_deref() == Some("reasoning")),
            "reasoning trace should be gone"
        );

        // Tool output was truncated.
        let tr_content = &s
            .messages
            .iter()
            .find(|m| !m.tool_results.is_empty())
            .expect("tool result message kept")
            .tool_results[0]
            .content;
        assert!(
            tr_content.chars().count() < 5000,
            "tool output should be truncated"
        );

        // Warnings were emitted.
        assert!(
            warns.iter().any(|w| w.contains("reasoning")),
            "should warn about dropped reasoning"
        );
        assert!(
            warns.iter().any(|w| w.contains("Truncated")),
            "should warn about truncated tool output"
        );
    }

    #[test]
    fn budget_token_cap_drops_oldest_keeps_task_and_recent() {
        let mut msgs = vec![budget_msg(MessageRole::User, "the original task")];
        for i in 0..50 {
            let role = if i % 2 == 0 {
                MessageRole::Assistant
            } else {
                MessageRole::User
            };
            msgs.push(budget_msg(role, &"word ".repeat(500)));
        }
        msgs.push(budget_msg(MessageRole::Assistant, "FINAL RECENT MESSAGE"));
        let before = msgs.len();
        let mut s = budget_session(msgs);

        let warns = apply_context_budget(&mut s, 2000, 0, true);

        assert!(s.messages.len() < before, "older turns should be dropped");
        assert_eq!(
            s.messages.first().unwrap().content,
            "the original task",
            "first (task) message must be pinned"
        );
        assert_eq!(
            s.messages.last().unwrap().content,
            "FINAL RECENT MESSAGE",
            "most recent message must be retained"
        );
        assert!(
            warns.iter().any(|w| w.contains("Context budget")),
            "should emit context-budget warning"
        );
    }

    #[test]
    fn budget_token_cap_pins_the_task_past_synthetic_context() {
        let mut context = budget_msg(
            MessageRole::User,
            "<environment_context>start</environment_context>",
        );
        context.extra = serde_json::json!({ "synthetic": true });
        let mut msgs = vec![context, budget_msg(MessageRole::User, "the original task")];
        for _ in 0..50 {
            msgs.push(budget_msg(MessageRole::Assistant, &"word ".repeat(500)));
        }
        msgs.push(budget_msg(MessageRole::Assistant, "FINAL RECENT MESSAGE"));
        let mut s = budget_session(msgs);

        apply_context_budget(&mut s, 2000, 0, true);

        let kept: Vec<&str> = s.messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            &kept[..2],
            [
                "<environment_context>start</environment_context>",
                "the original task"
            ]
        );
        assert_eq!(kept.last(), Some(&"FINAL RECENT MESSAGE"));
        assert!(kept.len() < 10, "older turns should be dropped");
    }

    #[test]
    fn unknown_roles_become_context() {
        let other = |content: &str, extra| {
            let mut msg = budget_msg(MessageRole::Other("info".to_string()), content);
            msg.extra = extra;
            msg
        };
        let mut session = budget_session(vec![
            budget_msg(MessageRole::System, "rules"),
            other("so far", serde_json::json!({"id": 1})),
            other("more", serde_json::json!("not an object")),
            other(" ", serde_json::Value::Null),
            budget_msg(MessageRole::Assistant, "done"),
        ]);
        let codex = crate::providers::codex::Codex;
        assert_eq!(translate_unknown_roles(&mut session, &codex), 3);

        let notice =
            |text: &str| codex.render_harness_context(&HarnessContext::Notice(text.to_string()));
        let messages: Vec<_> = session
            .messages
            .iter()
            .map(|m| (m.role.clone(), m.content.clone(), is_synthetic_context(m)))
            .collect();
        assert_eq!(
            messages,
            [
                (MessageRole::System, "rules".to_string(), false),
                (MessageRole::User, notice("so far"), true),
                (MessageRole::User, notice("more"), true),
                (MessageRole::User, " ".to_string(), true),
                (MessageRole::Assistant, "done".to_string(), false),
            ]
        );
        assert_eq!(session.messages[1].extra["id"], 1);
    }

    /// An assistant message with calls and results of the given ids.
    fn round_msg(content: &str, calls: &[&str], results: &[&str]) -> CanonicalMessage {
        let mut msg = budget_msg(MessageRole::Assistant, content);
        msg.tool_calls
            .extend(calls.iter().map(|id| crate::model::ToolCall {
                id: Some(id.to_string()),
                name: "Read".into(),
                arguments: serde_json::json!({}),
            }));
        msg.tool_results
            .extend(results.iter().map(|id| crate::model::ToolResult {
                call_id: Some(id.to_string()),
                content: format!("output of {id}"),
                is_error: false,
            }));
        msg
    }

    /// Role, text, ids of the calls and ids of the results of each message.
    fn tool_rows(session: &CanonicalSession) -> Vec<String> {
        let row = |m: &CanonicalMessage| {
            let calls: Vec<_> = m.tool_calls.iter().flat_map(|c| c.id.as_deref()).collect();
            let results: Vec<_> = m
                .tool_results
                .iter()
                .flat_map(|r| r.call_id.as_deref())
                .collect();
            format!(
                "{} | {} | [{}] | [{}]",
                message_role_label(&m.role),
                m.content,
                calls.join(", "),
                results.join(", ")
            )
        };
        session.messages.iter().map(row).collect()
    }

    #[test]
    fn split_moves_results_behind_their_calls() {
        let mut stray = round_msg("", &[], &["gone"]);
        stray.timestamp = Some(7);
        let mut s = budget_session(vec![
            budget_msg(MessageRole::User, "hi"),
            round_msg("Looking.", &["a", "b"], &["b", "a"]),
            round_msg("", &["c", "d"], &["d"]),
            stray,
            round_msg("Done.", &[], &[]),
        ]);
        assert_eq!(split_tool_results(&mut s), 3);

        let split = [
            "user | hi | [] | []",
            "assistant | Looking. | [a, b] | []",
            "tool |  | [] | [a, b]",
            "assistant |  | [c, d] | []",
            "tool |  | [] | [d]",
            "tool |  | [] | [gone]",
            "assistant | Done. | [] | []",
        ];
        assert_eq!(tool_rows(&s), split);
        assert_eq!(s.messages[5].timestamp, Some(7));
        assert_eq!(s.messages[6].idx, 6);

        assert_eq!(split_tool_results(&mut s), 0, "nothing left to move");
        assert_eq!(tool_rows(&s), split);
    }

    #[test]
    fn join_moves_results_to_their_calls() {
        let results = |role, content: &str, ids: &[&str]| CanonicalMessage {
            role,
            ..round_msg(content, &[], ids)
        };
        let mut s = budget_session(vec![
            budget_msg(MessageRole::User, "hi"),
            round_msg("Looking.", &["a", "b"], &[]),
            results(MessageRole::User, "", &["b"]),
            results(MessageRole::Tool, "", &["a"]),
            round_msg("", &["c"], &[]),
            results(MessageRole::User, "Then stop.", &["c"]),
            results(MessageRole::Tool, "", &["gone"]),
        ]);
        assert_eq!(join_tool_results(&mut s), 4);
        let joined = [
            "user | hi | [] | []",
            "assistant | Looking. | [a, b] | [b, a]",
            "assistant |  | [c] | [c]",
            "user | Then stop. | [] | []",
            "tool | [Tool Output] output of gone | [] | []",
        ];
        assert_eq!(tool_rows(&s), joined);
        assert_eq!(s.messages[4].idx, 4);

        assert_eq!(join_tool_results(&mut s), 0, "nothing left to move");
        assert_eq!(tool_rows(&s), joined);
    }

    #[test]
    fn budget_repairs_orphaned_tool_use_after_dropping() {
        use crate::model::ToolCall;

        let mut call = budget_msg(MessageRole::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: Some("orphan".into()),
            name: "X".into(),
            arguments: serde_json::Value::Null,
        });
        // No matching tool_result — the tool call is already orphaned.
        let mut s = budget_session(vec![budget_msg(MessageRole::User, "hi"), call]);

        apply_context_budget(&mut s, 0, 0, true);

        // Orphaned tool_use removed; now-empty assistant turn also dropped.
        assert!(
            s.messages.iter().all(|m| m.tool_calls.is_empty()),
            "orphaned tool_use should be stripped"
        );
        assert_eq!(
            s.messages.len(),
            1,
            "empty assistant turn should be dropped"
        );
    }
}
