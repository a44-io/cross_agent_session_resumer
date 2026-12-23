//! The store that Vibe keeps its own sessions in since 2.26.
//!
//! ```text
//! unified/<session ID>/
//!   CURRENT                    names the generation that counts
//!   generations/<number>/      manifest.json and the documents it names:
//!                              checkpoint, projection-state, runtime-state
//!   chunks/<sha256>.json       parts of the long lists in those documents
//!   journal/<number>.jsonl     what changed since the generation
//!   meta.json                  like the one in Vibe's older session folders
//! ```
//!
//! With `"layout": "log"` in `CURRENT`, the generations are records of the
//! newest file in `logs/`, among the changes, and their documents are in
//! `documents/`. Vibe 3.2.8 reads that form and compressed chunks, but writes
//! neither, so both follow its source code: `vibe/_storage.py` in the package
//! `mistralai-vibe-harness` has all the rules.
//!
//! ## Two records of one conversation
//!
//! - The projection has the *entries* that Vibe shows: all of the conversation,
//!   with times, and the only one the journal keeps up to date. It lacks what
//!   the user doesn't see, such as the programs the model ran. After Vibe took
//!   a session over from an older folder, it even lacks the calls.
//! - The checkpoint has the *context*: the messages as the model gets them. It
//!   starts at the last compaction, and has no times.
//!
//! So [`Timeline`] takes the messages of the context, puts each where the
//! entries show it, and fills the rest with entries.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;

use crate::model::{
    CanonicalMessage, MessageRole, ToolCall, ToolResult, flatten_content, parse_timestamp,
};
use crate::providers::json_lines::JsonLines;

use super::{FAILURE_TAGS, SHELL_COMMAND_FIELD, folder_name, untagged};

/// The file that every stored session has, and that stands for it in casr.
pub(super) const CURRENT_FILE: &str = "CURRENT";

const STORE_FORMAT: &str = "mistral.vibe.unified-session-store/v1";

/// The newest minor version that Vibe 3.2.8 reads. Vibe only raises it for a
/// change that older versions must not try to read.
const NEWEST_MINOR: u64 = 12;

/// More than any part of a conversation. Only stops a damaged file.
const MAX_CHUNK_BYTES: u64 = 1024 * 1024 * 1024;

const SUMMARY_TAG: &str = "compaction_summary";

/// The turn of an answer that is known from the entries, to find the calls that
/// belong to it.
const TURN_FIELD: &str = "turn_id";

/// How the note starts that tells the model about a `!` command.
const SHELL_NOTE: &str = "Manual `!` command result";

/// The folders of the sessions in the store next to the older session folders
/// in `root`.
pub(super) fn folders(root: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let entries = std::fs::read_dir(root.join("unified"));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|folder| folder.join(CURRENT_FILE).is_file())
}

/// Where a session comes from.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Origin {
    /// Whether another session started it for a part of its work.
    pub is_subagent: bool,
    /// The older session that Vibe took over, and when it did.
    pub took_over: Option<(String, String)>,
}

pub(super) fn origin(folder: &Path) -> anyhow::Result<Origin> {
    #[derive(Deserialize)]
    struct Runtime {
        identity: Identity,
        import_provenance: Option<Provenance>,
    }
    #[derive(Deserialize)]
    struct Identity {
        kind: String,
    }
    #[derive(Deserialize)]
    struct Provenance {
        imported_at: String,
        source: Source,
    }
    #[derive(Deserialize)]
    struct Source {
        backend: String,
        session_id: String,
    }

    let path = Store::open(folder)?.document_path("runtime_state")?;
    let runtime: Runtime = read_json(&path)?;
    let took_over = runtime
        .import_provenance
        // Vibe calls a fork of a session an import, too.
        .filter(|provenance| provenance.source.backend == "legacy")
        .map(|provenance| (provenance.source.session_id, provenance.imported_at));
    Ok(Origin {
        is_subagent: runtime.identity.kind == "subagent",
        took_over,
    })
}

/// What a session in the store has.
pub(super) struct Contents {
    pub messages: Vec<CanonicalMessage>,
    /// What the store knows about the session, with the names that `meta.json`
    /// has for it.
    pub info: Value,
    /// What could not be read.
    pub problems: Vec<String>,
    /// The journal, read to its end.
    pub journal: Option<JsonLines<BufReader<File>>>,
}

pub(super) fn read(folder: &Path) -> anyhow::Result<Contents> {
    let store = Store::open(folder)?;
    let mut problems = Vec::new();

    let mut projection: Value = read_json(&store.document_path("projection_state")?)?;
    let mut entries = store.list(
        "projection_state",
        &mut projection,
        "/snapshot/history/entries",
        &mut problems,
    );
    let has_all_turns = problems.is_empty();
    let mut session = projection["snapshot"]["session"].take();

    let context = store
        .document_path("checkpoint")
        .and_then(|path| read_json(&path));
    let context = match context {
        Ok(mut checkpoint) => store.list(
            "checkpoint",
            &mut checkpoint,
            "/context/messages",
            &mut problems,
        ),
        Err(error) => {
            problems.push(format!("{error:#}"));
            Vec::new()
        }
    };

    let mut runtime = store
        .document_path("runtime_state")
        .and_then(|path| read_json::<Value>(&path))
        .unwrap_or_else(|error| {
            problems.push(format!("{error:#}"));
            Value::Null
        });
    let mut facts = runtime["session_metadata"].take();

    let journal = match JsonLines::open(&store.journal) {
        Ok(mut lines) => {
            for change in changes(&mut lines) {
                apply(change, &mut entries, &mut session, &mut facts);
            }
            Some(lines)
        }
        Err(error) => {
            problems.push(format!("{error:#}"));
            None
        }
    };

    debug!(
        folder = %folder.display(),
        documents = %store.documents.display(),
        entries = entries.len(),
        context = context.len(),
        "read a session from Vibe's store"
    );

    Ok(Contents {
        messages: messages(&entries, &context, has_all_turns),
        info: json!({
            "session_id": folder_name(folder),
            "environment": {"working_directory": facts["cwd"]},
            "parent_session_id": runtime["identity"]["parent_session_id"],
            "title": session["title"],
            "title_source": session["titleSource"],
            "start_time": session["createdAt"],
            "end_time": session["updatedAt"],
            "config": {"active_model": facts["active_model"]},
        }),
        problems,
        journal,
    })
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// The files of a session, as `CURRENT` says.
struct Store {
    folder: PathBuf,
    /// Where the documents of `manifest` are.
    documents: PathBuf,
    /// Names the documents, and the chunks of the lists in them.
    manifest: Value,
    /// The file with the changes since then.
    journal: PathBuf,
}

impl Store {
    fn open(folder: &Path) -> anyhow::Result<Self> {
        let path = folder.join(CURRENT_FILE);
        let current: Value = read_json(&path)?;
        let format = current["store_format"].as_str().unwrap_or("without a name");
        let minor = current["store_format_minor"].as_u64().unwrap_or(1);
        anyhow::ensure!(
            format == STORE_FORMAT && minor <= NEWEST_MINOR,
            "{} names a format that casr doesn't know: {format}, version {minor}. \
             casr knows {STORE_FORMAT} up to version {NEWEST_MINOR}",
            path.display()
        );

        if current["layout"] == "log" {
            let journal = newest_log(folder)?;
            let checkpoint = JsonLines::open(&journal)?
                .filter(|record| record["type"] == "checkpoint")
                .last()
                .with_context(|| format!("{} has no checkpoint", journal.display()))?;
            return Ok(Self {
                folder: folder.to_path_buf(),
                documents: folder.join("documents"),
                manifest: checkpoint["payload"].clone(),
                journal,
            });
        }

        let generation = current["generation"]
            .as_str()
            .with_context(|| format!("{} names no generation", path.display()))?;
        let documents = folder.join("generations").join(generation);
        let path = documents.join("manifest.json");
        let manifest: Value = read_json(&path)?;
        let journal = manifest["recovery_journal_segment"]["path"]
            .as_str()
            .with_context(|| format!("{} names no journal", path.display()))?;
        Ok(Self {
            folder: folder.to_path_buf(),
            documents,
            journal: folder.join(journal),
            manifest,
        })
    }

    fn document_path(&self, name: &str) -> anyhow::Result<PathBuf> {
        let path = self.manifest[name]["path"].as_str().with_context(|| {
            let folder = self.documents.display();
            format!("the manifest for {folder} has no {name}")
        })?;
        Ok(self.documents.join(path))
    }

    /// The list at `pointer` in a document: what is there, and the chunks that
    /// newer versions keep apart from it.
    fn list(
        &self,
        name: &str,
        document: &mut Value,
        pointer: &str,
        problems: &mut Vec<String>,
    ) -> Vec<Value> {
        let mut items = match document.pointer_mut(pointer).map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        let chunks = self.manifest[name]["chunks"].as_array();
        for digest in chunks.into_iter().flatten().filter_map(Value::as_str) {
            match self.chunk(digest) {
                Ok(chunk) => items.extend(chunk),
                Err(error) => problems.push(format!("{error:#}")),
            }
        }
        items
    }

    fn chunk(&self, digest: &str) -> anyhow::Result<Vec<Value>> {
        let path = self.folder.join("chunks").join(format!("{digest}.json"));
        let compressed = path.with_extension("json.gz");
        if !compressed.is_file() {
            return read_json(&path);
        }
        let read = || {
            let file = BufReader::new(File::open(&compressed)?);
            let mut content = Vec::new();
            flate2::read::GzDecoder::new(file)
                .take(MAX_CHUNK_BYTES)
                .read_to_end(&mut content)?;
            anyhow::Ok(serde_json::from_slice(&content)?)
        };
        read().with_context(|| format!("failed to read {}", compressed.display()))
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> anyhow::Result<T> {
    let content =
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_slice(&content).with_context(|| format!("failed to parse {}", path.display()))
}

/// The last log of a session. Its name starts with the number of its first
/// record. Compressed ones are finished, and never the last.
fn newest_log(folder: &Path) -> anyhow::Result<PathBuf> {
    let logs = folder.join("logs");
    let entries =
        std::fs::read_dir(&logs).with_context(|| format!("failed to read {}", logs.display()))?;
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .max()
        .with_context(|| format!("{} has no log", logs.display()))
}

// ---------------------------------------------------------------------------
// Changes
// ---------------------------------------------------------------------------

/// The records since the last checkpoint. A journal has no checkpoints.
fn changes(lines: &mut JsonLines<BufReader<File>>) -> Vec<Value> {
    let mut changes = Vec::new();
    for record in lines {
        if record["type"] == "checkpoint" {
            changes.clear();
        } else {
            changes.push(record);
        }
    }
    changes
}

/// Make the change that a record of the journal describes.
fn apply(mut record: Value, entries: &mut Vec<Value>, session: &mut Value, facts: &mut Value) {
    let mut payload = record["payload"].take();
    match record["type"].as_str() {
        Some("projection_advanced") => {
            let mut snapshot = payload["snapshot"].take();
            *session = snapshot["session"].take();
            if let Value::Array(all) = snapshot["history"]["entries"].take() {
                *entries = all;
            }
            return;
        }
        Some("session_relocated") => *facts = payload["metadata"].take(),
        Some("projection_delta") => {}
        _ => return,
    }

    let Value::Array(steps) = payload["delta"].take() else {
        return;
    };
    for mut step in steps {
        let entry = step["entry"].take();
        let id = &step["id"];
        match step["op"].as_str() {
            Some("append_entry") => entries.push(entry),
            Some("replace_entry") => match entries.iter_mut().rfind(|entry| entry["id"] == *id) {
                Some(old) => *old = entry,
                // In a part that is damaged.
                None => entries.push(entry),
            },
            Some("remove_entry") => entries.retain(|entry| entry["id"] != *id),
            Some("set_envelope") => *session = step["state"]["session"].take(),
            Some("set_history_entries") => {
                if let Value::Array(all) = step["entries"].take() {
                    *entries = all;
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

fn message(role: MessageRole, content: String) -> CanonicalMessage {
    CanonicalMessage {
        idx: 0,
        role,
        content,
        timestamp: None,
        author: None,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        extra: json!({}),
    }
}

/// Something Vibe told its model in the user's place.
fn note(content: String) -> CanonicalMessage {
    CanonicalMessage {
        extra: json!({ "injected": true }),
        ..message(MessageRole::User, content)
    }
}

fn reasoning(text: String) -> CanonicalMessage {
    CanonicalMessage {
        author: Some("reasoning".to_string()),
        ..message(MessageRole::Assistant, text)
    }
}

fn result_message(call_id: &str, content: String, is_error: bool) -> CanonicalMessage {
    CanonicalMessage {
        tool_results: vec![ToolResult {
            call_id: Some(call_id.to_string()),
            content,
            is_error,
        }],
        ..message(MessageRole::Tool, String::new())
    }
}

/// The text of a failed call without what Vibe wraps it in: one of its tags, or
/// `{"result":{"type":"error","error":{"message":"..."}}}`.
fn failure_text(text: &str) -> String {
    if let Some(text) = FAILURE_TAGS.iter().find_map(|tag| untagged(text, tag)) {
        return text.to_string();
    }
    let value: Value = serde_json::from_str(text).unwrap_or_default();
    let message = value["result"]["error"]["message"].as_str();
    message.unwrap_or(text).to_string()
}

/// The text in `<tag>`, wherever it is.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{tag}>"))?;
    let (inside, _) = rest.split_once(&format!("</{tag}>"))?;
    Some(inside.trim())
}

/// What an entry shows, as far as the context can have it, too.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    User,
    Assistant,
    Reasoning,
    AgentResult,
    Other,
}

fn kind(entry: &Value) -> Kind {
    if is_discarded(entry) {
        return Kind::Other;
    }
    match (entry["type"].as_str(), entry["role"].as_str()) {
        (Some("message"), Some("user")) => Kind::User,
        (Some("message"), Some("assistant")) => Kind::Assistant,
        (Some("reasoning"), _) => Kind::Reasoning,
        (Some("agent_result"), _) => Kind::AgentResult,
        _ => Kind::Other,
    }
}

/// Whether this never became a part of the conversation, such as an answer that
/// was cut off.
fn is_discarded(entry: &Value) -> bool {
    entry["outcome"]["type"] == "discarded"
}

fn is_compaction(entry: &Value) -> bool {
    entry["type"] == "checkpoint"
        && entry["kind"] == "compaction"
        // A failed one has an error instead, and one that runs has neither.
        && entry["details"]["summaryLength"].is_number()
}

fn entry_text(entry: &Value) -> String {
    match &entry["text"] {
        Value::String(text) => text.clone(),
        _ => flatten_content(&entry["content"]),
    }
}

fn entry_time(entry: &Value, name: &str) -> Option<i64> {
    parse_timestamp(&entry[name])
}

/// The ID of the call that an entry shows. A search for tools only has it in
/// its own ID.
fn call_id(entry: &Value) -> Option<&str> {
    if entry["type"] != "effect" || entry["detail"]["kind"] == "shell" {
        return None;
    }
    let id = entry["id"].as_str();
    let without_prefix = || id?.strip_prefix("effect-tool-discovery-");
    entry["toolCallId"].as_str().or_else(without_prefix).or(id)
}

/// The call of the program that made the call with this ID:
/// `typescript:<number>:<call>:<round>:tool:<number>`.
fn program_call(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("typescript:")?;
    let (rest, _) = rest.rsplit_once(":tool:")?;
    let (rest, _) = rest.rsplit_once(':')?;
    Some(rest.split_once(':')?.1)
}

/// The command the user ran, if an entry shows one.
fn shell_command(entry: &Value) -> Option<&str> {
    let detail = &entry["detail"];
    if entry["type"] != "effect" || detail["kind"] != "shell" {
        return None;
    }
    detail["input"]["command"].as_str()
}

/// The output of a call, as Vibe gives it to its model.
fn output_text(state: &Value) -> String {
    let output = &state["output"];
    let content = flatten_content(&output["content"]);
    if !content.is_empty() {
        return content;
    }
    let shown = state["outputText"].as_str().unwrap_or_default();
    let structured = output.get("structured_content").unwrap_or(output);
    match structured {
        _ if !shown.is_empty() => shown.to_string(),
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// What is known about a call only from its entry.
fn call_and_result(entry: &Value, id: &str) -> (ToolCall, Option<CanonicalMessage>) {
    let (detail, state) = (&entry["detail"], &entry["state"]);
    let name = detail["toolName"].as_str().unwrap_or("unknown");
    let call = ToolCall {
        id: Some(id.to_string()),
        // The model has the tools of this group without its name.
        name: name
            .strip_prefix("file_system.")
            .unwrap_or(name)
            .to_string(),
        arguments: detail["input"].clone(),
    };
    let failure = |text: &Value| {
        let text = text.as_str().unwrap_or("failed").to_string();
        Some(result_message(id, text, true))
    };
    let result = match state["status"].as_str() {
        Some("completed") => Some(result_message(id, output_text(state), false)),
        Some("failed") => failure(&state["error"]["message"]),
        Some("cancelled" | "skipped") => failure(&state["reason"]),
        // Not finished yet.
        _ => None,
    };
    (call, result)
}

/// Add what an entry shows, if the context doesn't have it.
fn add_entry(entry: &Value, messages: &mut Vec<CanonicalMessage>) {
    if is_discarded(entry) {
        return;
    }
    let start = messages.len();
    let text = entry_text(entry);
    if let Some(command) = shell_command(entry) {
        let state = &entry["state"];
        let mut output = output_text(state);
        let error = state["error"]["message"].as_str();
        if let Some(error) = error.or(state["reason"].as_str()) {
            output = format!("{}\n{error}", output.trim_end());
        }
        messages.push(CanonicalMessage {
            extra: json!({
                "injected": true,
                SHELL_COMMAND_FIELD: {"command": command, "output_text": output.trim()},
            }),
            ..note(format!("{SHELL_NOTE} from the user: `{command}`\n{output}"))
        });
    } else if let Some(id) = call_id(entry) {
        let (call, result) = call_and_result(entry, id);
        // The text ahead of a call is a part of the same answer, and so is
        // another call whose result wasn't there yet.
        let first_result = messages
            .iter()
            .rposition(|message| message.role != MessageRole::Tool)
            .map_or(0, |n| n + 1);
        let result_time = messages.get(first_result).and_then(|m| m.timestamp);
        let is_before_result =
            result_time.is_none_or(|time| entry_time(entry, "createdAt") < Some(time));
        let answer = first_result.checked_sub(1).map(|n| &mut messages[n]);
        let turn = entry.get("turnId");
        let is_same_turn =
            |answer: &&mut CanonicalMessage| turn.is_some() && answer.extra.get(TURN_FIELD) == turn;
        match answer.filter(is_same_turn) {
            Some(answer) if is_before_result => answer.tool_calls.push(call),
            _ => messages.push(CanonicalMessage {
                tool_calls: vec![call],
                extra: json!({ TURN_FIELD: entry["turnId"] }),
                ..message(MessageRole::Assistant, String::new())
            }),
        }
        messages.extend(result.map(|result| CanonicalMessage {
            timestamp: entry_time(entry, "updatedAt"),
            ..result
        }));
    } else if entry["type"] == "agent_result" {
        let agent = entry["agentPath"].as_str().unwrap_or("unknown");
        let outcome = entry["outcome"].as_str().unwrap_or("completed");
        let mut text = format!("Subagent {agent}: {outcome}");
        for part in [&entry["message"], &entry["output"]] {
            if let Some(part) = part.as_str() {
                text = format!("{text}\n{part}");
            }
        }
        messages.push(note(text));
    } else if !text.trim().is_empty() {
        match (entry["type"].as_str(), entry["role"].as_str()) {
            (Some("reasoning"), _) => messages.push(reasoning(text)),
            (Some("message"), Some("user")) => messages.push(message(MessageRole::User, text)),
            (Some("message"), Some("assistant")) => messages.push(CanonicalMessage {
                extra: json!({ TURN_FIELD: entry["turnId"] }),
                ..message(MessageRole::Assistant, text)
            }),
            (Some("message"), _) => messages.push(note(text)),
            _ => {}
        }
    }
    for message in &mut messages[start..] {
        let time = message.timestamp.or(entry_time(entry, "createdAt"));
        message.timestamp = time;
    }
}

/// The messages of the context, in their places among the entries.
struct Timeline<'a> {
    entries: &'a [Value],
    /// Whether all entries could be read.
    has_all_turns: bool,
    kinds: Vec<Kind>,
    texts: Vec<String>,
    /// The entries of each turn, and those without one as `""`.
    turns: HashMap<&'a str, Vec<usize>>,
    /// The entries that show a call.
    calls: HashMap<&'a str, Vec<usize>>,
    /// The entries for the calls that a program made. The model doesn't see
    /// those, only what the program returns.
    made_by_program: HashMap<&'a str, Vec<usize>>,
    /// Which entries a message of the context stands for.
    is_covered: Vec<bool>,
    /// The messages ahead of each entry, and after the last one.
    before: Vec<Vec<CanonicalMessage>>,
    /// The first entry that the next message can be.
    from: usize,
    /// Where a message goes that no entry shows.
    at: usize,
    /// When the last message was written.
    time: Option<i64>,
    /// Where the result of a call goes, and when it came.
    results: HashMap<&'a str, (usize, Option<i64>)>,
}

impl<'a> Timeline<'a> {
    fn new(entries: &'a [Value], has_all_turns: bool) -> Self {
        let mut turns: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut calls: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut made_by_program: HashMap<&str, Vec<usize>> = HashMap::new();
        for (n, entry) in entries.iter().enumerate() {
            let turn = entry["turnId"].as_str().unwrap_or_default();
            turns.entry(turn).or_default().push(n);
            if let Some(id) = call_id(entry) {
                calls.entry(id).or_default().push(n);
                if let Some(program) = program_call(id) {
                    made_by_program.entry(program).or_default().push(n);
                }
            }
        }
        Self {
            entries,
            has_all_turns,
            kinds: entries.iter().map(kind).collect(),
            texts: entries.iter().map(entry_text).collect(),
            turns,
            calls,
            made_by_program,
            is_covered: vec![false; entries.len()],
            before: vec![Vec::new(); entries.len() + 1],
            from: 0,
            at: 0,
            time: None,
            results: HashMap::new(),
        }
    }

    /// The next entry of this kind in a turn.
    fn find(&self, turn: &str, kind: Kind, is_it: impl Fn(usize) -> bool) -> Option<usize> {
        let entries = self.turns.get(turn)?;
        let start = entries.partition_point(|n| *n < self.from);
        let mut rest = entries[start..].iter().copied();
        rest.find(|n| self.kinds[*n] == kind && is_it(*n))
    }

    /// Of the entries with the ID of a call or program, those still to come.
    /// Another turn can use the same ID again.
    fn of_call(&self, entries: Option<&Vec<usize>>, turn: &str) -> Vec<usize> {
        let is_it = |n: &usize| {
            let turn_id = self.entries[*n]["turnId"].as_str();
            *n >= self.from && turn_id.unwrap_or_default() == turn
        };
        entries
            .into_iter()
            .flatten()
            .copied()
            .filter(is_it)
            .collect()
    }

    /// Put a message where the first of `covered` is.
    fn add(&mut self, mut message: CanonicalMessage, covered: &[usize]) {
        let place = covered.iter().min().copied();
        if let Some(n) = place {
            self.time = entry_time(&self.entries[n], "createdAt").or(self.time);
        }
        message.timestamp = self.time;
        self.before[place.unwrap_or(self.at)].push(message);
        for n in covered {
            self.is_covered[*n] = true;
            self.from = self.from.max(n + 1);
            self.at = self.at.max(n + 1);
        }
    }

    fn add_context(&mut self, item: &'a Value) {
        let message = &item["message"];
        let turn = item["turn_id"].as_str().unwrap_or_default();
        let parts = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        let is_injected = item["source"] == "injection"
            || message["context"] == true
            || parts
                .iter()
                .any(|part| part["_meta"]["vibe.injected"] == true);
        let is_known = turn.is_empty() || self.turns.contains_key(turn);
        if self.has_all_turns && !is_injected && !is_known {
            // The user went back to a point ahead of this turn.
            return;
        }
        match message["role"].as_str() {
            // Instructions are Vibe's own, such as what AGENTS.md says.
            Some("user") if !item["instructions"].is_null() => {}
            Some("user") if is_injected => {
                self.add_note(flatten_content(&message["content"]), turn)
            }
            Some("user") => self.add_prompt(message, parts, turn),
            Some("assistant") => self.add_answer(parts, turn),
            Some("tool") => self.add_result(message),
            _ => {}
        }
    }

    fn add_note(&mut self, text: String, turn: &str) {
        let mut commands = self.entries.iter().filter_map(shell_command);
        if text.starts_with(SHELL_NOTE)
            && commands.any(|command| text.contains(&format!("`{command}`")))
        {
            // Its entry has the time, too.
            return;
        }
        let shown = self.find(turn, Kind::AgentResult, |n| {
            let id = self.entries[n]["id"].as_str().unwrap_or_default();
            text.contains(id.trim_start_matches("agent-result-"))
        });
        if !text.trim().is_empty() {
            self.add(note(text), &Vec::from_iter(shown));
        }
    }

    fn add_prompt(&mut self, prompt: &Value, parts: &[Value], turn: &str) {
        let text = flatten_content(&prompt["content"]);
        // The user can have written something else than what a hook made of it.
        let mut ids = parts
            .iter()
            .filter_map(|part| part["_meta"]["vibe_client_message_id"].as_str());
        let id = ids.next();
        let shown = self.find(turn, Kind::User, |n| {
            (id.is_some() && self.entries[n]["id"].as_str() == id) || self.texts[n] == text
        });
        if !text.trim().is_empty() {
            self.add(message(MessageRole::User, text), &Vec::from_iter(shown));
        }
    }

    fn add_answer(&mut self, parts: &'a [Value], turn: &str) {
        let of_type = |name: &'static str| parts.iter().filter(move |part| part["type"] == name);
        let mut covered = Vec::new();

        let thoughts: Vec<(String, Option<usize>)> = of_type("reasoning")
            .map(|part| {
                let text = entry_text(part);
                let shown = self.find(turn, Kind::Reasoning, |n| self.texts[n] == text);
                (text, shown)
            })
            .filter(|(text, _)| !text.trim().is_empty())
            .collect();

        let texts: Vec<&str> = of_type("text")
            .filter_map(|part| part["text"].as_str())
            .collect();
        let text = texts.join("\n");
        covered.extend(self.find(turn, Kind::Assistant, |n| self.texts[n] == text));

        let mut calls = Vec::new();
        let mut own_entries = Vec::new();
        for part in of_type("tool_call") {
            let id = part["id"].as_str().unwrap_or_default();
            let own = self.of_call(self.calls.get(id), turn).first().copied();
            covered.extend(own);
            covered.extend(self.of_call(self.made_by_program.get(id), turn));
            own_entries.push((id, own));
            let arguments = &part["arguments"];
            calls.push(ToolCall {
                id: Some(id.to_string()),
                name: part["name"].as_str().unwrap_or("unknown").to_string(),
                arguments: match arguments.get("value") {
                    Some(value) => value.clone(),
                    None => arguments["raw"].clone(),
                },
            });
        }

        let first = covered.iter().min().copied();
        for (text, shown) in thoughts {
            let place = shown.or(first).unwrap_or(self.at);
            let time = self
                .entries
                .get(place)
                .and_then(|e| entry_time(e, "createdAt"));
            self.before[place].push(CanonicalMessage {
                timestamp: time.or(self.time),
                ..reasoning(text)
            });
            if let Some(n) = shown {
                self.is_covered[n] = true;
                self.from = self.from.max(n + 1);
                self.at = self.at.max(n + 1);
            }
        }
        if text.trim().is_empty() && calls.is_empty() {
            return;
        }
        let end = covered.iter().max().map_or(self.at, |n| n + 1);
        for (id, own) in own_entries {
            let place = own.map_or(end, |n| n + 1);
            let time = own.and_then(|n| entry_time(&self.entries[n], "updatedAt"));
            self.results.insert(id, (place, time));
        }
        let answer = CanonicalMessage {
            tool_calls: calls,
            ..message(MessageRole::Assistant, text)
        };
        self.add(answer, &covered);
    }

    fn add_result(&mut self, result: &Value) {
        let id = result["tool_call_id"].as_str().unwrap_or_default();
        let text = flatten_content(&result["content"]);
        let is_error = result["outcome"].as_str().is_some_and(|o| o != "success");
        let text = if is_error { failure_text(&text) } else { text };
        let (place, time) = self.results.get(id).copied().unwrap_or((self.at, None));
        self.time = time.or(self.time);
        self.before[place].push(CanonicalMessage {
            timestamp: self.time,
            ..result_message(id, text, is_error)
        });
    }

    fn into_messages(self) -> Vec<CanonicalMessage> {
        let mut messages = Vec::new();
        for (n, before) in self.before.into_iter().enumerate() {
            messages.extend(before);
            if self.is_covered.get(n) == Some(&false) {
                add_entry(&self.entries[n], &mut messages);
            }
        }
        messages
    }
}

fn messages(entries: &[Value], context: &[Value], has_all_turns: bool) -> Vec<CanonicalMessage> {
    let mut timeline = Timeline::new(entries, has_all_turns);

    // After a compaction, the context starts with prompts from before and the
    // summary. Then follow the last messages from before it.
    let summary = context.iter().enumerate().rev().find_map(|(n, item)| {
        let text = flatten_content(&item["message"]["content"]);
        let summary = (item["source"] == "injection").then(|| tagged(&text, SUMMARY_TAG));
        Some((n, summary??.to_string()))
    });
    let compaction = entries.iter().rposition(is_compaction);
    timeline.at = compaction.unwrap_or(0);
    let mut start = 0;
    if let Some((n, summary)) = summary {
        start = n + 1;
        let time = compaction.and_then(|n| entry_time(&entries[n], "createdAt"));
        let place = compaction.map_or(0, |n| n + 1);
        timeline.before[place].push(CanonicalMessage {
            author: Some("summary".to_string()),
            timestamp: time,
            extra: json!({ "injected": true, "context_boundary": "compaction" }),
            ..note(format!(
                "Summary of the conversation up to this point:\n{summary}"
            ))
        });
    }
    for item in &context[start..] {
        timeline.add_context(item);
    }
    timeline.into_messages()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // -----------------------------------------------------------------------
    // Entries and messages of the context
    // -----------------------------------------------------------------------

    /// Entries that are made one second after the other.
    fn timed(mut entries: Vec<Value>) -> Vec<Value> {
        for (n, entry) in (1i64..).zip(&mut entries) {
            for (name, time) in [("createdAt", n * 1000), ("updatedAt", n * 1000 + 500)] {
                if entry[name].is_null() {
                    entry[name] = (1_700_000_000_000 + time).into();
                }
            }
        }
        entries
    }

    fn shown(id: &str, turn: &str, role: &str, text: &str) -> Value {
        json!({
            "type": "message", "id": id, "turnId": turn, "role": role,
            "content": [{"type": "text", "text": text}],
        })
    }

    fn effect(call: &str, turn: &str, name: &str, state: Value) -> Value {
        json!({
            "type": "effect", "id": format!("effect-{call}"), "turnId": turn, "toolCallId": call,
            "detail": {"kind": "tool", "toolName": name, "input": {"n": call}}, "state": state,
        })
    }

    fn done(text: &str) -> Value {
        json!({"status": "completed", "output": {"type": "success", "content": [{"type": "text", "text": text}]}})
    }

    fn compaction() -> Value {
        json!({"type": "checkpoint", "id": "c", "kind": "compaction", "turnId": null, "details": {"summaryLength": 5}})
    }

    fn told(turn: &str, role: &str, content: Value) -> Value {
        json!({"source": "history", "turn_id": turn, "message": {"role": role, "content": content}})
    }

    fn text(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    fn call(id: &str, name: &str) -> Value {
        json!({"type": "tool_call", "id": id, "name": name, "arguments": {"type": "json", "raw": "{}", "value": {"n": id}}})
    }

    fn returned(turn: &str, id: &str, outcome: &str, content: &str) -> Value {
        let mut item = told(turn, "tool", json!([text(content)]));
        item["message"]["tool_call_id"] = id.into();
        item["message"]["outcome"] = outcome.into();
        item
    }

    fn injected(turn: &str, content: &str) -> Value {
        let mut item = told(turn, "user", json!([text(content)]));
        item["source"] = "injection".into();
        item
    }

    fn summary(turn: &str) -> Value {
        injected(
            turn,
            "Before.\n<compaction_summary>\nSo far.\n</compaction_summary>",
        )
    }

    /// Each message in short: who, what, calls, and results with `!` if they
    /// are failures.
    fn in_short(messages: &[CanonicalMessage]) -> Vec<String> {
        let one = |m: &CanonicalMessage| {
            let who = match (&m.role, m.author.as_deref()) {
                (_, Some(author)) => author.to_string(),
                (MessageRole::User, _) if m.extra["injected"] == true => "note".to_string(),
                (role, _) => format!("{role:?}").to_lowercase(),
            };
            let mut parts = vec![format!("{who}:")];
            if !m.content.is_empty() {
                parts.push(m.content.replace('\n', "|"));
            }
            for call in &m.tool_calls {
                parts.push(format!("{}({})", call.name, call.id.as_deref().unwrap()));
            }
            for result in &m.tool_results {
                let mark = if result.is_error { "!" } else { "=" };
                let id = result.call_id.as_deref().unwrap();
                parts.push(format!("{id}{mark}{}", result.content));
            }
            parts.join(" ")
        };
        messages.iter().map(one).collect()
    }

    fn read_as(entries: Vec<Value>, context: &[Value]) -> Vec<String> {
        in_short(&messages(&timed(entries), context, true))
    }

    #[test]
    fn entries_alone_are_a_conversation() {
        let mut parallel = effect(
            "c2",
            "t1",
            "file_system.bash",
            json!({"status": "failed", "error": {"message": "no such file"}, "output": {"content": []}}),
        );
        // Before the result of the first one.
        parallel["createdAt"] = 1_700_000_003_100_i64.into();
        let entries = vec![
            shown("u1", "t1", "user", "Go"),
            json!({"type": "reasoning", "id": "r1", "turnId": "t1", "text": "Hm."}),
            effect("c1", "t1", "file_system.read_file", done("one")),
            parallel,
            effect(
                "c3",
                "t1",
                "agents.spawn",
                json!({"status": "completed", "output": {"content": [], "structured_content": {"ok": true}}}),
            ),
            shown("a1", "t1", "assistant", "Next."),
            effect(
                "c4",
                "t1",
                "wait",
                json!({"status": "cancelled", "reason": "client interrupt", "outputText": ""}),
            ),
            effect("c5", "t1", "wait", json!({"status": "running"})),
            shown("u2", "t2", "user", "More"),
            effect(
                "c6",
                "t2",
                "todo",
                json!({"status": "skipped", "reason": "a hook said no"}),
            ),
        ];
        assert_eq!(
            read_as(entries, &[]),
            [
                "user: Go",
                "reasoning: Hm.",
                "assistant: read_file(c1) bash(c2)",
                "tool: c1=one",
                "tool: c2!no such file",
                "assistant: agents.spawn(c3)",
                "tool: c3={\"ok\":true}",
                "assistant: Next. wait(c4)",
                "tool: c4!client interrupt",
                "assistant: wait(c5)",
                "user: More",
                "assistant: todo(c6)",
                "tool: c6!a hook said no",
            ]
        );
    }

    #[test]
    fn times_come_from_the_entries() {
        let entries = timed(vec![
            shown("u1", "t1", "user", "Go"),
            shown("a1", "t1", "assistant", "On it."),
            effect("c1", "t1", "file_system.bash", done("1")),
        ]);
        let context = [
            told("t1", "user", json!([text("Go")])),
            told(
                "t1",
                "assistant",
                json!([
                    text("On it."),
                    call("c1", "bash"),
                    call("p", "run_typescript")
                ]),
            ),
            returned("t1", "c1", "success", "1"),
            returned("t1", "p", "success", "2"),
        ];
        let times = |context: &[Value]| -> Vec<i64> {
            let messages = messages(&entries, context, true);
            messages
                .iter()
                .map(|m| m.timestamp.unwrap() - 1_700_000_000_000)
                .collect()
        };
        assert_eq!(times(&[]), [1000, 2000, 3500]);
        // Nothing is known about the program, so it has the time before it.
        assert_eq!(times(&context), [1000, 2000, 3500, 3500]);
    }

    #[test]
    fn what_is_not_a_part_of_the_conversation_is_left_out() {
        let mut cut_off = shown("a1", "t1", "assistant", "I was abou");
        cut_off["outcome"] = json!({"type": "discarded", "cause": "interrupt"});
        let mut kept = shown("a2", "t1", "assistant", "Done.");
        kept["outcome"] = json!({"type": "committed"});
        let entries = vec![
            shown("u1", "t1", "user", "Go"),
            cut_off,
            kept,
            shown("a3", "t1", "assistant", "  "),
            json!({"type": "notice", "id": "n", "message": "Hook ran", "detail": {"kind": "hook_completed"}}),
            json!({"type": "checkpoint", "id": "m", "kind": "model_change", "message": "Model changed"}),
            json!({"type": "callback", "id": "q", "title": "Allow?"}),
            json!({"type": "something_new", "id": "s"}),
        ];
        assert_eq!(read_as(entries, &[]), ["user: Go", "assistant: Done."]);
    }

    #[test]
    fn the_context_has_what_the_entries_lack() {
        // As after a takeover from an older folder: no turns, and no calls.
        let entries = vec![
            shown("i1", "", "user", "Compare"),
            shown("i2", "", "assistant", "Looking."),
            shown("i5", "", "assistant", "One is missing."),
            shown("u1", "t1", "user", "Thanks"),
            shown("a1", "t1", "assistant", "Bye."),
        ];
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|mut entry| {
                if entry["turnId"] == "" {
                    entry["turnId"] = Value::Null;
                }
                entry
            })
            .collect();
        let without_turn = |mut item: Value| {
            item["turn_id"] = Value::Null;
            item
        };
        let thought = json!({"type": "reasoning", "content": [text("Two files.")]});
        let context = [
            without_turn(told("", "user", json!([text("Compare")]))),
            without_turn(told(
                "",
                "assistant",
                json!([
                    thought,
                    text("Looking."),
                    call("c1", "Read"),
                    call("c2", "Read")
                ]),
            )),
            without_turn(returned("", "c1", "success", "one")),
            without_turn(returned(
                "",
                "c2",
                "failure",
                "<tool_error>no such file</tool_error>",
            )),
            without_turn(told("", "assistant", json!([text("One is missing.")]))),
            told("t1", "user", json!([text("Thanks")])),
            told("t1", "assistant", json!([text("Bye.")])),
        ];
        assert_eq!(
            read_as(entries, &context),
            [
                "user: Compare",
                "reasoning: Two files.",
                "assistant: Looking. Read(c1) Read(c2)",
                "tool: c1=one",
                "tool: c2!no such file",
                "assistant: One is missing.",
                "user: Thanks",
                "assistant: Bye.",
            ]
        );
    }

    #[test]
    fn a_program_stands_for_the_calls_it_made() {
        let entries = || {
            vec![
                shown("u1", "t1", "user", "Go"),
                shown("a1", "t1", "assistant", "On it."),
                effect(
                    "typescript:3:c1:0:tool:0",
                    "t1",
                    "file_system.read_file",
                    done("one"),
                ),
                effect(
                    "typescript:3:c1:0:tool:1",
                    "t1",
                    "file_system.read_file",
                    done("two"),
                ),
                shown("a2", "t1", "assistant", "Done."),
            ]
        };
        let context = [
            told("t1", "user", json!([text("Go")])),
            told(
                "t1",
                "assistant",
                json!([text("On it."), call("c1", "run_typescript")]),
            ),
            returned("t1", "c1", "success", "both"),
            told("t1", "assistant", json!([text("Done.")])),
        ];
        assert_eq!(
            read_as(entries(), &context),
            [
                "user: Go",
                "assistant: On it. run_typescript(c1)",
                "tool: c1=both",
                "assistant: Done.",
            ]
        );
        // From before a compaction, only those calls are left.
        assert_eq!(
            read_as(entries(), &[])[1..3],
            [
                "assistant: On it. read_file(typescript:3:c1:0:tool:0)",
                "tool: typescript:3:c1:0:tool:0=one",
            ]
        );
    }

    #[test]
    fn a_call_id_can_be_used_again() {
        let entries = vec![
            shown("u1", "t1", "user", "Go"),
            effect("c1", "t1", "file_system.bash", done("first")),
            shown("u2", "t2", "user", "Again"),
            effect("c1", "t2", "file_system.bash", done("second")),
        ];
        let context = [
            told("t1", "user", json!([text("Go")])),
            told("t1", "assistant", json!([call("c1", "bash")])),
            returned("t1", "c1", "success", "first"),
            told("t2", "user", json!([text("Again")])),
            told("t2", "assistant", json!([call("c1", "bash")])),
            returned("t2", "c1", "success", "second"),
        ];
        assert_eq!(
            read_as(entries, &context),
            [
                "user: Go",
                "assistant: bash(c1)",
                "tool: c1=first",
                "user: Again",
                "assistant: bash(c1)",
                "tool: c1=second",
            ]
        );
    }

    #[test]
    fn a_prompt_is_found_by_its_id() {
        // A hook added to what the user wrote.
        let part = json!({"type": "text", "text": "Go, but carefully", "_meta": {"vibe_client_message_id": "u1"}});
        let entries = vec![shown("u1", "t1", "user", "Go")];
        assert_eq!(
            read_as(entries, &[told("t1", "user", json!([part]))]),
            ["user: Go, but carefully"]
        );
    }

    #[test]
    fn turns_that_were_rewound_are_left_out() {
        // The journal has the rewind, and the context is older.
        let entries = vec![shown("u1", "t1", "user", "Go")];
        let context = [
            told("t1", "user", json!([text("Go")])),
            told("t2", "user", json!([text("Forget this")])),
            told("t2", "assistant", json!([text("Too late")])),
        ];
        assert_eq!(read_as(entries, &context), ["user: Go"]);
    }

    #[test]
    fn a_compaction_leaves_its_summary_and_no_repetition() {
        let entries = |compaction: Value| {
            vec![
                shown("u1", "t1", "user", "Go"),
                shown("a1", "t1", "assistant", "Yes."),
                shown("u2", "t2", "user", "More"),
                effect("c1", "t2", "file_system.bash", done("1")),
                effect("c2", "t2", "file_system.bash", done("2")),
                compaction,
                shown("a2", "t2", "assistant", "Yes."),
                shown("u3", "t3", "user", "End"),
            ]
        };
        // It repeats the prompts, all with the turn of the compaction, and keeps
        // the last messages.
        let context = [
            injected("t2", "You are continuing. <previous_user_messages>"),
            told("t2", "user", json!([text("Go")])),
            told("t2", "user", json!([text("More")])),
            summary("t2"),
            told(
                "t2",
                "assistant",
                json!([call("c1", "bash"), call("c2", "bash")]),
            ),
            returned("t2", "c1", "success", "1"),
            returned("t2", "c2", "success", "2"),
            told("t2", "assistant", json!([text("Yes.")])),
            told("t3", "user", json!([text("End")])),
        ];
        assert_eq!(
            read_as(entries(compaction()), &context),
            [
                "user: Go",
                "assistant: Yes.",
                "user: More",
                "assistant: bash(c1) bash(c2)",
                "tool: c1=1",
                "tool: c2=2",
                "summary: Summary of the conversation up to this point:|So far.",
                "assistant: Yes.",
                "user: End",
            ]
        );

        let mut failed = compaction();
        failed["details"] = json!({"error": {"code": "compaction_replacement_too_large"}});
        let without = read_as(entries(failed), &[]);
        assert!(!without.iter().any(|m| m.contains("ummary")), "{without:?}");
        // A summary without its entry goes ahead of everything.
        let prompt = vec![shown("u1", "t1", "user", "Go")];
        assert!(read_as(prompt, &[summary("t0")])[0].ends_with("|So far."));
    }

    #[test]
    fn notes_to_the_model_are_marked() {
        let command = |command: &str, state: Value| {
            json!({
                "type": "effect", "id": "rs-1", "turnId": null, "toolCallId": null,
                "detail": {"kind": "shell", "toolName": "shell", "input": {"command": command}},
                "state": state,
            })
        };
        let entries = vec![
            command(
                "ls",
                json!({"status": "completed", "output": {"output": "a\n", "stdout": "a\n"}, "outputText": "a\n"}),
            ),
            command(
                "exit 4",
                json!({"status": "failed", "error": {"message": "Command exited with status 4"}, "outputText": ""}),
            ),
            shown("u1", "t1", "user", "Go"),
            json!({
                "type": "agent_result", "id": "agent-result-subagent:child-1:helper:1:completed", "turnId": "t1",
                "agentPath": "/root/helper", "outcome": "completed", "message": null, "output": "Fine.",
            }),
            shown("x1", "t1", "context", "From the app"),
        ];
        let alone = messages(&timed(entries.clone()), &[], true);
        assert_eq!(
            in_short(&alone),
            [
                "note: Manual `!` command result from the user: `ls`|a|",
                "note: Manual `!` command result from the user: `exit 4`||Command exited with status 4",
                "user: Go",
                "note: Subagent /root/helper: completed|Fine.",
                "note: From the app",
            ]
        );
        let commands: Vec<&Value> = alone[..2]
            .iter()
            .map(|m| &m.extra[SHELL_COMMAND_FIELD])
            .collect();
        assert_eq!(
            commands,
            [
                &json!({"command": "ls", "output_text": "a"}),
                &json!({"command": "exit 4", "output_text": "Command exited with status 4"}),
            ]
        );

        let mut instructions = injected("t1", "What AGENTS.md says");
        instructions["message"]["role"] = "user".into();
        instructions["instructions"] = json!({"kind": "agents_md"});
        let mut from_app = told("t1", "user", json!([text("From the app")]));
        from_app["message"]["context"] = true.into();
        let context = [
            injected(
                "t1",
                "Manual `!` command result from the user.\n\nCommand: `ls`",
            ),
            // One that no entry shows, as in a fork.
            injected(
                "t1",
                "Manual `!` command result from the user.\n\nCommand: `pwd`",
            ),
            instructions,
            told("t1", "user", json!([text("Go")])),
            injected(
                "t1",
                "Runtime notification:\n{\"id\":\"subagent:child-1:helper:1:completed\"}\nFine.",
            ),
            from_app,
        ];
        let merged = read_as(entries, &context);
        assert_eq!(merged.len(), 7, "{merged:?}");
        assert!(
            merged.iter().any(|m| m.ends_with("Command: `pwd`")),
            "{merged:?}"
        );
        assert!(
            merged
                .iter()
                .any(|m| m.starts_with("note: Runtime notification")),
            "{merged:?}"
        );
        assert!(
            !merged.iter().any(|m| m.contains("AGENTS.md")),
            "{merged:?}"
        );
    }

    #[test]
    fn ids_of_programs_and_searches() {
        assert_eq!(program_call("typescript:3:call1:0:tool:12"), Some("call1"));
        assert_eq!(program_call("typescript:3:a:b:0:tool:1"), Some("a:b"));
        assert_eq!(program_call("call1"), None);
        let search =
            json!({"type": "effect", "id": "effect-tool-discovery-c5", "detail": {"kind": "tool"}});
        assert_eq!(call_id(&search), Some("c5"));
        let nameless = json!({"type": "effect", "id": "effect-1", "detail": {"kind": "tool"}});
        assert_eq!(call_id(&nameless), Some("effect-1"));
        assert_eq!(call_id(&json!({"type": "message", "id": "u1"})), None);
    }

    #[test]
    fn failures_lose_what_vibe_wraps_them_in() {
        let wrapped = r#"{"result":{"type":"error","error":{"name":"Interrupted","message":"client interrupt"}}}"#;
        for (given, expected) in [
            (wrapped, "client interrupt"),
            ("<tool_error>gone</tool_error>", "gone"),
            ("run_typescript failed: {}", "run_typescript failed: {}"),
            (r#"{"result":1}"#, r#"{"result":1}"#),
        ] {
            assert_eq!(failure_text(given), expected);
        }
    }

    // -----------------------------------------------------------------------
    // Changes
    // -----------------------------------------------------------------------

    #[test]
    fn changes_are_made_in_order() {
        let mut entries = vec![
            shown("u1", "t1", "user", "Go"),
            shown("a1", "t1", "assistant", "Hm"),
        ];
        let (mut session, mut facts) = (json!({"title": null}), json!({"cwd": "/old"}));
        let mut change = |kind: &str, payload: Value| {
            let record = json!({"type": kind, "payload": payload});
            apply(record, &mut entries, &mut session, &mut facts);
            let texts: Vec<String> = entries.iter().map(entry_text).collect();
            (
                texts.join(","),
                session["title"].clone(),
                facts["cwd"].clone(),
            )
        };
        let state = |title: &str| json!({"session": {"title": title}, "history": {"entries": []}});

        let steps = json!([
            {"op": "replace_entry", "id": "a1", "entry": shown("a1", "t1", "assistant", "Yes")},
            {"op": "append_entry", "entry": shown("u2", "t2", "user", "More")},
            {"op": "set_envelope", "state": state("Named")},
        ]);
        let named = Value::from("Named");
        assert_eq!(
            change("projection_delta", json!({"delta": steps})),
            ("Go,Yes,More".to_string(), named.clone(), "/old".into())
        );
        let steps = json!([
            {"op": "remove_entry", "id": "u2"},
            {"op": "replace_entry", "id": "lost", "entry": shown("lost", "t1", "assistant", "Found")},
            {"op": "something_new"},
        ]);
        let moved = json!({"metadata": {"cwd": "/new"}, "delta": steps});
        assert_eq!(
            change("session_relocated", moved),
            ("Go,Yes,Found".to_string(), named.clone(), "/new".into())
        );
        let all = json!([shown("u9", "t9", "user", "All")]);
        let steps = json!([{"op": "set_history_entries", "entries": all}]);
        assert_eq!(change("projection_delta", json!({"delta": steps})).0, "All");
        // Other records say what the model did, which the entries show, too.
        assert_eq!(
            change(
                "core_input",
                json!({"delta": [{"op": "remove_entry", "id": "u9"}]})
            )
            .0,
            "All"
        );
        let snapshot = json!({"session": {"title": "New"}, "history": {"entries": [shown("u1", "t1", "user", "Start")]}});
        assert_eq!(
            change("projection_advanced", json!({"snapshot": snapshot})),
            ("Start".to_string(), "New".into(), "/new".into())
        );
    }

    // -----------------------------------------------------------------------
    // Files
    // -----------------------------------------------------------------------

    const FIXTURE: &str = "tests/fixtures/vibe/unified/bbbbbbbb-2222-4333-8444-555555555551";

    /// A copy of the recorded session.
    fn recorded() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("unified").join("session-1");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
        for entry in walkdir::WalkDir::new(&source) {
            let entry = entry.unwrap();
            let path = folder.join(entry.path().strip_prefix(&source).unwrap());
            if entry.file_type().is_dir() {
                std::fs::create_dir_all(path).unwrap();
            } else {
                std::fs::copy(entry.path(), path).unwrap();
            }
        }
        (tmp, folder)
    }

    fn change_json(path: &Path, change: impl Fn(&mut Value)) {
        let mut value = read_json(path).unwrap();
        change(&mut value);
        std::fs::write(path, value.to_string()).unwrap();
    }

    fn error(folder: &Path) -> String {
        format!("{:#}", read(folder).err().unwrap())
    }

    #[test]
    fn the_journal_belongs_to_the_session() {
        let (_tmp, folder) = recorded();
        let whole = in_short(&read(&folder).unwrap().messages);
        assert_eq!(whole.last().unwrap(), "assistant: Local answer 16.");

        let journal = Store::open(&folder).unwrap().journal;
        // Vibe was stopped in the middle of a line.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        file.write_all(b"{\"payload\":{\"del").unwrap();
        let contents = read(&folder).unwrap();
        assert_eq!(in_short(&contents.messages), whole);
        assert!(!contents.journal.unwrap().is_intact());

        std::fs::write(&journal, "").unwrap();
        let without = in_short(&read(&folder).unwrap().messages);
        assert_eq!(without, whole[..whole.len() - 2]);

        std::fs::remove_file(&journal).unwrap();
        let contents = read(&folder).unwrap();
        assert_eq!(in_short(&contents.messages), without);
        assert_eq!(contents.problems.len(), 1);
        assert!(
            contents.problems[0].contains("0000000000000170.jsonl"),
            "{:?}",
            contents.problems
        );
    }

    #[test]
    fn a_log_has_the_same_session() {
        let (_tmp, folder) = recorded();
        let expected = read(&folder).unwrap();
        let store = Store::open(&folder).unwrap();
        let journal = std::fs::read_to_string(&store.journal).unwrap();
        let checkpoint = json!({"type": "checkpoint", "payload": store.manifest});
        std::fs::rename(&store.documents, folder.join("documents")).unwrap();
        let logs = folder.join("logs");
        std::fs::create_dir(&logs).unwrap();
        // An earlier checkpoint doesn't count, nor do the records after it.
        let earlier =
            json!({"type": "checkpoint", "payload": {"projection_state": {"path": "gone.json"}}});
        let text =
            format!("{{\"type\":\"log_header\"}}\n{earlier}\n{journal}{checkpoint}\n{journal}");
        std::fs::write(logs.join("0000000000000168-b.jsonl"), text).unwrap();
        std::fs::write(logs.join("0000000000000001-c.jsonl"), "{}").unwrap();
        std::fs::write(logs.join("0000000000000900-a.jsonl.gz"), "").unwrap();
        change_json(&folder.join(CURRENT_FILE), |current| {
            *current =
                json!({"store_format": STORE_FORMAT, "store_format_minor": 12, "layout": "log"});
        });
        for chunk in std::fs::read_dir(folder.join("chunks")).unwrap() {
            let path = chunk.unwrap().path();
            let file = File::create(path.with_extension("json.gz")).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            encoder.write_all(&std::fs::read(&path).unwrap()).unwrap();
            encoder.finish().unwrap();
            std::fs::remove_file(path).unwrap();
        }

        let contents = read(&folder).unwrap();
        assert_eq!(contents.problems, Vec::<String>::new());
        assert_eq!(in_short(&contents.messages), in_short(&expected.messages));
        assert_eq!(contents.info, expected.info);
        assert_eq!(origin(&folder).unwrap(), Origin::default());

        std::fs::write(
            logs.join("0000000000000168-b.jsonl"),
            "{\"type\":\"log_header\"}\n",
        )
        .unwrap();
        assert!(error(&folder).ends_with("0000000000000168-b.jsonl has no checkpoint"));
        std::fs::remove_dir_all(&logs).unwrap();
        assert!(error(&folder).contains("logs"), "{}", error(&folder));
    }

    #[test]
    fn lists_can_be_in_the_documents() {
        // As in the first versions of the format.
        let (_tmp, folder) = recorded();
        let expected = in_short(&read(&folder).unwrap().messages);
        let documents = Store::open(&folder).unwrap().documents;
        let manifest: Value = read_json(&documents.join("manifest.json")).unwrap();
        for (name, pointer) in [
            ("projection_state", "/snapshot/history/entries"),
            ("checkpoint", "/context/messages"),
        ] {
            let chunk = manifest[name]["chunks"][0].as_str().unwrap();
            let items: Value = read_json(&folder.join(format!("chunks/{chunk}.json"))).unwrap();
            let path = documents.join(manifest[name]["path"].as_str().unwrap());
            change_json(&path, |document| {
                *document.pointer_mut(pointer).unwrap() = items.clone()
            });
            change_json(&documents.join("manifest.json"), |manifest| {
                manifest[name]["chunks"] = Value::Null;
            });
        }
        std::fs::remove_dir_all(folder.join("chunks")).unwrap();
        change_json(&folder.join(CURRENT_FILE), |current| {
            current
                .as_object_mut()
                .unwrap()
                .remove("store_format_minor");
        });
        assert_eq!(in_short(&read(&folder).unwrap().messages), expected);
    }

    #[test]
    fn a_damaged_part_is_named_and_the_rest_is_read() {
        let (_tmp, folder) = recorded();
        let whole = read(&folder).unwrap().messages.len();
        let store = Store::open(&folder).unwrap();
        let chunk = |name: &str| {
            let digest = store.manifest[name]["chunks"][0].as_str().unwrap();
            folder.join(format!("chunks/{digest}.json"))
        };

        // Without the entries, the context has the turns since the compaction.
        let entries = std::fs::read(chunk("projection_state")).unwrap();
        std::fs::remove_file(chunk("projection_state")).unwrap();
        let contents = read(&folder).unwrap();
        assert_eq!(contents.problems.len(), 1);
        let left = in_short(&contents.messages);
        assert!(left[0].starts_with("summary: "), "{left:?}");
        for expected in ["user: Run it", "user: Program it", "user: Going on"] {
            assert!(left.iter().any(|m| m == expected), "{expected}: {left:?}");
        }
        assert_eq!(left.last().unwrap(), "assistant: Local answer 16.");
        std::fs::write(chunk("projection_state"), entries).unwrap();

        // The entries go on without the context.
        std::fs::write(chunk("checkpoint"), "[{\"mess").unwrap();
        let contents = read(&folder).unwrap();
        assert_eq!(contents.problems.len(), 1);
        assert!(contents.problems[0].contains(chunk("checkpoint").to_str().unwrap()));
        // Only the summary is missing.
        assert_eq!(contents.messages.len(), whole - 1);
        for name in ["checkpoint", "runtime_state"] {
            std::fs::remove_file(store.document_path(name).unwrap()).unwrap();
        }
        let contents = read(&folder).unwrap();
        assert_eq!(
            (contents.problems.len(), contents.messages.len()),
            (2, whole - 1)
        );

        // What is left is in the journal.
        std::fs::remove_file(chunk("projection_state")).unwrap();
        let contents = read(&folder).unwrap();
        assert_eq!((contents.problems.len(), contents.messages.len()), (3, 2));

        std::fs::remove_file(store.document_path("projection_state").unwrap()).unwrap();
        assert!(error(&folder).contains("projection-state.json"));
        std::fs::remove_file(store.documents.join("manifest.json")).unwrap();
        assert!(error(&folder).contains("manifest.json"));
    }

    #[test]
    fn an_unknown_format_is_refused() {
        let (_tmp, folder) = recorded();
        let current = folder.join(CURRENT_FILE);
        change_json(&current, |current| {
            current["store_format_minor"] = 13.into()
        });
        let message = error(&folder);
        assert!(message.contains("version 13"), "{message}");
        assert!(message.contains(current.to_str().unwrap()), "{message}");
        change_json(&current, |current| {
            current["store_format"] = "mistral.vibe.unified-session-store/v2".into();
            current["store_format_minor"] = 1.into();
        });
        assert!(error(&folder).contains("store/v2, version 1."));
        std::fs::write(&current, "").unwrap();
        assert!(error(&folder).contains(CURRENT_FILE));
    }

    #[test]
    fn it_is_known_where_a_session_comes_from() {
        let (tmp, folder) = recorded();
        assert_eq!(origin(&folder).unwrap(), Origin::default());
        let runtime = Store::open(&folder)
            .unwrap()
            .document_path("runtime_state")
            .unwrap();
        let imported = |backend: &str| {
            let source = json!({"backend": backend, "session_id": "older"});
            json!({"imported_at": "2026-12-23T01:22:37.166Z", "source": source})
        };
        change_json(&runtime, |state| {
            state["import_provenance"] = imported("legacy")
        });
        let took_over = origin(&folder).unwrap().took_over;
        assert_eq!(
            took_over,
            Some(("older".into(), "2026-12-23T01:22:37.166Z".into()))
        );
        change_json(&runtime, |state| {
            state["import_provenance"] = imported("unified");
            state["identity"]["kind"] = "subagent".into();
        });
        assert_eq!(
            origin(&folder).unwrap(),
            Origin {
                is_subagent: true,
                took_over: None
            }
        );

        // Vibe makes other folders there before a session has anything.
        std::fs::create_dir(tmp.path().join("unified/new")).unwrap();
        assert_eq!(folders(tmp.path()).collect::<Vec<_>>(), [folder]);
        assert_eq!(folders(&tmp.path().join("none")).count(), 0);
    }
}
