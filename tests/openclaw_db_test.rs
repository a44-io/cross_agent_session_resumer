//! OpenClaw's own databases as a source: every agent's sessions through `list`,
//! `info` and `resume`, compressed and archived entries, older and damaged
//! databases, and why conversions into such an install are refused.
//!
//! The databases are made here, with the tables of OpenClaw 2026.12.18 (schema
//! version 48) that casr reads. Constraints and unused columns are left out.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;

const SCHEMA: &str = "
CREATE TABLE schema_meta (meta_key TEXT PRIMARY KEY, schema_version INTEGER, agent_id TEXT);
CREATE TABLE session_nodes (
  session_key TEXT PRIMARY KEY, current_session_id TEXT NOT NULL, entry_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL, label TEXT, display_name TEXT
);
CREATE TABLE session_windows (
  session_id TEXT PRIMARY KEY, session_key TEXT NOT NULL, created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE transcript_events (
  session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT, created_at INTEGER NOT NULL,
  event_zstd BLOB, event_utf8_bytes INTEGER, navigation_json TEXT, PRIMARY KEY (session_id, seq)
);
CREATE TABLE session_transcript_cold_archives (
  session_id TEXT PRIMARY KEY, archive_name TEXT NOT NULL UNIQUE, storage TEXT NOT NULL,
  archive_blob BLOB
);
CREATE TABLE session_transcript_cold_archive_chunks (
  session_id TEXT NOT NULL, chunk_index INTEGER NOT NULL, archive_name TEXT NOT NULL UNIQUE,
  archive_blob BLOB, PRIMARY KEY (session_id, chunk_index)
);
INSERT INTO schema_meta VALUES ('agent', 48, 'made-up');
";

/// A home folder in which OpenClaw has been used.
struct Install {
    tmp: TempDir,
}

impl Install {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
        }
    }

    fn agent_dir(&self, name: &str) -> PathBuf {
        self.tmp.path().join(".openclaw/agents").join(name)
    }

    fn agent(&self, name: &str) -> Agent {
        let dir = self.agent_dir(name);
        fs::create_dir_all(dir.join("agent")).unwrap();
        let conn = Connection::open(dir.join("agent/openclaw-agent.sqlite")).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Agent { dir, conn }
    }

    /// casr without any variable but the home folder.
    fn command(&self, args: &[&str]) -> Command {
        #[allow(deprecated)]
        let mut command = Command::cargo_bin("casr").unwrap();
        command.env_clear().env("HOME", self.tmp.path()).args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(&[&["--json"], args].concat());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "casr {args:?}: {stderr}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// The error of a command that fails.
    fn error(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(!output.status.success(), "casr {args:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// The listed sessions as (ID, title, messages).
    fn list(&self) -> Vec<(String, String, u64)> {
        let listed = self.json(&["list", "--all", "--provider", "openclaw"]);
        let items = listed["items"].as_array().unwrap().iter();
        items
            .map(|item| {
                let text = |name: &str| item[name].as_str().unwrap_or_default().to_string();
                let messages = item["messages"].as_u64().unwrap();
                (text("session_id"), text("title"), messages)
            })
            .collect()
    }

    /// Convert to Claude Code. Returns the messages as (role, text), and the
    /// warnings as one text. Calls and results are in the text as JSON.
    fn convert(&self, session: &str) -> (Vec<(String, String)>, String) {
        let done = self.json(&["resume", "cc", session, "--source", "ocl"]);
        let written = fs::read_to_string(done["written_paths"][0].as_str().unwrap()).unwrap();
        let messages = written
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|record| record["message"].is_object())
            .map(|record| {
                let message = &record["message"];
                let text_of = |block: &Value| match block["text"].as_str() {
                    Some(text) => text.to_string(),
                    None => block.to_string(),
                };
                let text = match &message["content"] {
                    Value::Array(blocks) => {
                        let texts: Vec<String> = blocks.iter().map(text_of).collect();
                        texts.join("\n")
                    }
                    content => content.as_str().unwrap().to_string(),
                };
                (message["role"].as_str().unwrap().to_string(), text)
            })
            .collect();
        (messages, done["warnings"].to_string())
    }
}

struct Agent {
    dir: PathBuf,
    conn: Connection,
}

impl Agent {
    /// Add a session that was used last at `updated_at`, with its entries.
    fn session(&self, key: &str, id: &str, updated_at: i64, entries: &[Value]) -> &Self {
        self.conn
            .execute(
                "INSERT INTO session_windows VALUES (?1, ?2, ?3, ?3)",
                params![id, key, updated_at],
            )
            .unwrap();
        self.conn
            .execute(
                "INSERT INTO session_nodes VALUES (?1, ?2, '{}', ?3, NULL, NULL)
                 ON CONFLICT (session_key) DO UPDATE SET current_session_id = ?2",
                params![key, id, updated_at],
            )
            .unwrap();
        for (seq, entry) in (0_i64..).zip(entries) {
            self.conn
                .execute(
                    "INSERT INTO transcript_events (session_id, seq, event_json, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, seq, entry.to_string(), updated_at],
                )
                .unwrap();
        }
        self
    }

    /// Move the entries of a session into cold storage, in the given number of
    /// files or blobs.
    fn archive(&self, id: &str, entries: &[Value], pieces: usize, storage: &str) {
        self.conn
            .execute(
                "UPDATE transcript_events
                 SET event_json = NULL, event_zstd = NULL, navigation_json = '{}'
                 WHERE session_id = ?1",
                [id],
            )
            .unwrap();
        let folder = self.dir.join("sessions/cold");
        fs::create_dir_all(&folder).unwrap();
        let numbered: Vec<(usize, &Value)> = entries.iter().enumerate().collect();
        let size = numbered.len().div_ceil(pieces);
        let add = |table: &str, index: Option<usize>, name: &str, blob: Option<&[u8]>| {
            let columns = "session_id, archive_name, archive_blob";
            let (column, value) = match index {
                Some(index) => ("chunk_index", index.to_string()),
                None => ("storage", format!("'{storage}'")),
            };
            self.conn
                .execute(
                    &format!(
                        "INSERT INTO {table} ({columns}, {column}) VALUES (?1, ?2, ?3, {value})"
                    ),
                    params![id, name, blob],
                )
                .unwrap();
        };
        for (index, piece) in numbered.chunks(size).enumerate() {
            let mut lines = vec![json!({"kind": "header", "version": 1, "sessionId": id})];
            for (seq, entry) in piece {
                let row = json!({"seq": seq, "event_json": entry.to_string(), "created_at": 1});
                lines.push(json!({"kind": "event", "row": row}));
            }
            lines.push(json!({"kind": "fts", "row": {"text": "not an entry"}}));
            let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
            let packed = zstd::encode_all(lines.as_bytes(), 3).unwrap();
            let name = format!("{id}-{index}.jsonl.zst");
            let blob = (storage == "sqlite").then_some(packed.as_slice());
            if blob.is_none() {
                fs::write(folder.join(&name), &packed).unwrap();
            }
            if pieces == 1 {
                add("session_transcript_cold_archives", None, &name, blob);
            } else {
                add(
                    "session_transcript_cold_archive_chunks",
                    Some(index),
                    &name,
                    blob,
                );
            }
        }
        if pieces > 1 {
            // Only sums up the others. There is no such file.
            add("session_transcript_cold_archives", None, id, None);
        }
    }
}

fn header(cwd: &str) -> Value {
    json!({"type": "session", "version": 4, "id": "ignored", "cwd": cwd,
           "timestamp": "2026-12-01T10:00:00.000Z"})
}

/// An entry that follows the one with the number before it.
fn entry(number: usize, mut fields: Value) -> Value {
    fields["id"] = format!("e{number}").into();
    fields["parentId"] = match number {
        1 => Value::Null,
        _ => format!("e{}", number - 1).into(),
    };
    fields["timestamp"] = format!("2026-12-01T10:00:{number:02}.000Z").into();
    fields
}

fn user(text: &str) -> Value {
    json!({"type": "message", "message": {"role": "user", "content": text}})
}

fn answer(blocks: Value) -> Value {
    json!({"type": "message", "message": {
        "role": "assistant", "content": blocks, "provider": "anthropic", "model": "claude-opus-5-5",
    }})
}

fn says(text: &str) -> Value {
    answer(json!([{"type": "text", "text": text}]))
}

/// A header, and the given entries one after another.
fn chain(entries: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let numbered = (1..).zip(entries).map(|(n, fields)| entry(n, fields));
    std::iter::once(header("/data/project"))
        .chain(numbered)
        .collect()
}

fn short_chat(prompt: &str) -> Vec<Value> {
    chain([user(prompt), says("Sure.")])
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let entries = walkdir::WalkDir::new(dir).sort_by_file_name();
    entries
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .collect()
}

const MAIN: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const YESTERDAY: &str = "aaaaaaaa-0000-4000-8000-000000000002";
const OTHER: &str = "bbbbbbbb-0000-4000-8000-000000000003";

fn row(id: &str, title: &str, messages: u64) -> (String, String, u64) {
    (id.to_string(), title.to_string(), messages)
}

#[test]
fn list_shows_the_sessions_of_every_agent() {
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", YESTERDAY, 1_000, &short_chat("Old"))
        .session("agent:main:main", MAIN, 2_000, &short_chat("New"))
        .session("agent:main:empty", "nothing-said", 3_000, &[])
        .session(
            "agent:main:subagent:x",
            "a-subagent",
            4_000,
            &short_chat("Task"),
        );
    let work = install.agent("work");
    work.session("agent:work:main", OTHER, 5_000, &short_chat("Third"));
    let name = "UPDATE session_nodes SET label = ?1, display_name = 'Generated'";
    work.conn.execute(name, ["Given"]).unwrap();
    // An agent that was never migrated, and a file that was left behind.
    let old = install.agent_dir("old").join("sessions");
    let left = install.agent_dir("main").join("sessions");
    for (folder, id) in [(&old, "from-a-file"), (&left, MAIN)] {
        fs::create_dir_all(folder).unwrap();
        let lines: Vec<String> = short_chat("Legacy").iter().map(Value::to_string).collect();
        fs::write(folder.join(format!("{id}.jsonl")), lines.join("\n")).unwrap();
    }

    let before = files_in(install.tmp.path());
    let mut listed = install.list();
    listed.sort();
    let expected = [
        row(MAIN, "New", 2),
        row(YESTERDAY, "Old", 2),
        row(OTHER, "Given", 2),
        row("from-a-file", "Legacy", 2),
    ];
    assert_eq!(listed, expected);
    assert_eq!(files_in(install.tmp.path()), before, "casr left files");

    // The name OpenClaw makes up comes after the user's.
    work.conn.execute(name, [None::<&str>]).unwrap();
    assert!(install.list().contains(&row(OTHER, "Generated", 2)));
}

#[test]
fn sessions_are_found_by_id_key_and_path() {
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", YESTERDAY, 1_000, &short_chat("Old"))
        .session("agent:main:main", MAIN, 2_000, &short_chat("New"));
    install
        .agent("work")
        .session("agent:work:main", OTHER, 3_000, &short_chat("Third"));

    let database = main.dir.join("agent/openclaw-agent.sqlite");
    let path = database.join(OTHER.replace("bbbbbbbb", "aaaaaaaa"));
    let info = install.json(&["info", MAIN]);
    assert_eq!(info["source_path"], database.join(MAIN).to_str().unwrap());
    assert_eq!(info["workspace"], "/data/project");
    // A key names its current session.
    assert_eq!(
        install.json(&["info", "agent:main:main"])["session_id"],
        MAIN
    );
    assert_eq!(install.json(&["info", "bbbbbbbb"])["session_id"], OTHER);
    assert!(
        install
            .error(&["info", "bbbbbbbb-0000-4000-8000-00000000000f"])
            .contains("not found")
    );

    let by_path = database.join(YESTERDAY);
    let args = [
        "resume",
        "cc",
        YESTERDAY,
        "--source",
        by_path.to_str().unwrap(),
    ];
    assert_eq!(install.json(&args)["source_session_id"], YESTERDAY);
    let args = ["resume", "cc", "x", "--source", path.to_str().unwrap()];
    assert!(install.error(&args).contains("no readable entries"));
}

#[test]
fn a_conversation_keeps_its_calls_and_loses_openclaws_notes() {
    let install = Install::new();
    let call = json!([
        {"type": "thinking", "thinking": "PRIVATE"},
        {"type": "toolCall", "id": "c1", "name": "read", "arguments": {"path": "a.txt"}},
    ]);
    let result = json!({"type": "message", "message": {
        "role": "toolResult", "toolCallId": "c1", "toolName": "read", "isError": true,
        "content": [{"type": "text", "text": "no such file"}],
    }});
    let note = |kind: &str, text: &str| json!({"type": "custom_message", "customType": kind, "content": text, "display": false});
    install.agent("main").session(
        "agent:main:main",
        MAIN,
        1,
        &chain([
            json!({"type": "model_change", "provider": "anthropic", "modelId": "claude-opus-5-5"}),
            json!({"type": "compaction", "summary": "What came before", "firstKeptEntryId": "e1"}),
            user("Read it."),
            note("openclaw.runtime-context", "TOOLS YOU HAVE"),
            answer(call),
            result,
            note("my-plugin", "A plugin's note"),
            json!({"type": "custom", "customType": "openclaw.system-prompt", "data": {}}),
            says("There is no such file."),
        ]),
    );

    let (messages, warnings) = install.convert(MAIN);
    let has = |n: usize, role: &str, text: &str| {
        assert_eq!(messages[n].0, role, "{messages:#?}");
        assert!(messages[n].1.contains(text), "{n}: {messages:#?}");
    };
    assert_eq!(messages.len(), 6, "{messages:#?}");
    has(0, "user", "What came before");
    has(1, "user", "Read it.");
    has(2, "assistant", r#""name":"read""#);
    has(3, "user", r#""is_error":true"#);
    has(4, "user", "A plugin's note");
    has(5, "assistant", "There is no such file.");
    let all = format!("{messages:?}");
    assert!(!all.contains("PRIVATE") && !all.contains("TOOLS YOU HAVE"));
    assert!(
        warnings.contains("Dropped 1 source reasoning"),
        "{warnings}"
    );
}

#[test]
fn a_session_starts_at_its_last_reset() {
    let install = Install::new();
    let entries = chain([
        user("Before"),
        says("Old answer"),
        json!({"type": "reset", "reason": "new"}),
        user("After"),
        says("New answer"),
    ]);
    let main = install.agent("main");
    main.session("agent:main:main", MAIN, 1, &entries);
    assert_eq!(install.list(), [row(MAIN, "After", 2)]);
    let (messages, warnings) = install.convert(MAIN);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(warnings.contains("2 message(s) from before"), "{warnings}");
}

#[test]
fn compressed_and_archived_entries_are_read() {
    let entries = chain([user("One"), says("Two"), user("Three"), says("Four")]);
    let texts = ["One", "Two", "Three", "Four"];
    for case in [
        "zstd",
        "file",
        "file in pieces",
        "blob",
        "blob in pieces",
        "rows gone",
    ] {
        let install = Install::new();
        let main = install.agent("main");
        main.session("agent:main:main", MAIN, 1, &entries);
        match case {
            "zstd" => {
                let packed = zstd::encode_all(entries[2].to_string().as_bytes(), 3).unwrap();
                let set = "UPDATE transcript_events SET event_json = NULL, event_zstd = ?1
                           WHERE seq = 2";
                main.conn.execute(set, [packed]).unwrap();
            }
            "file" => main.archive(MAIN, &entries, 1, "file"),
            "file in pieces" => main.archive(MAIN, &entries, 2, "file"),
            "blob" => main.archive(MAIN, &entries, 1, "sqlite"),
            "blob in pieces" => main.archive(MAIN, &entries, 3, "sqlite"),
            // Older versions removed the rows of an archived session.
            _ => {
                main.archive(MAIN, &entries, 1, "file");
                main.conn
                    .execute("DELETE FROM transcript_events", [])
                    .unwrap();
            }
        }
        assert_eq!(install.list(), [row(MAIN, "One", 4)], "{case}");
        let (messages, warnings) = install.convert(MAIN);
        let read: Vec<&str> = messages.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(read, texts, "{case}");
        assert!(
            !warnings.contains("could not be read"),
            "{case}: {warnings}"
        );
    }
}

#[test]
fn missing_entries_are_reported() {
    let entries = chain([user("One"), says("Two"), user("Three"), says("Four")]);
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", MAIN, 1, &entries);
    main.archive(MAIN, &entries, 2, "file");
    let folder = main.dir.join("sessions/cold");
    fs::remove_file(folder.join(format!("{MAIN}-1.jsonl.zst"))).unwrap();
    let error = install.error(&["resume", "cc", MAIN]);
    assert!(error.contains("no readable entries"), "{error}");
    assert!(error.contains(&format!("{MAIN}-1.jsonl.zst")), "{error}");

    // The archive is cut off, but the first entries are still in the database.
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", MAIN, 1, &entries);
    main.archive(MAIN, &entries, 1, "file");
    let archive = main.dir.join(format!("sessions/cold/{MAIN}-0.jsonl.zst"));
    let bytes = fs::read(&archive).unwrap();
    fs::write(&archive, &bytes[..bytes.len() / 2]).unwrap();
    for (seq, entry) in (0_i64..3).zip(&entries) {
        let set = "UPDATE transcript_events SET event_json = ?1 WHERE seq = ?2";
        main.conn
            .execute(set, params![entry.to_string(), seq])
            .unwrap();
    }
    let (messages, warnings) = install.convert(MAIN);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(
        warnings.contains("2 entries of the session could not be read"),
        "{warnings}"
    );
    assert!(warnings.contains("is damaged"), "{warnings}");
}

#[test]
fn older_layouts_are_read_or_refused_by_name() {
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", MAIN, 1, &short_chat("Hi"));
    main.conn
        .execute_batch(
            "ALTER TABLE transcript_events DROP COLUMN event_zstd;
             DROP TABLE session_transcript_cold_archives;
             DROP TABLE session_transcript_cold_archive_chunks;",
        )
        .unwrap();
    assert_eq!(install.list(), [row(MAIN, "Hi", 2)]);

    main.conn
        .execute_batch("DROP TABLE session_windows; UPDATE schema_meta SET schema_version = 9;")
        .unwrap();
    let path = main.dir.join("agent/openclaw-agent.sqlite").join(MAIN);
    let error = install.error(&["resume", "cc", MAIN, "--source", path.to_str().unwrap()]);
    assert!(error.contains("no table session_windows"), "{error}");
    assert!(error.contains("schema version 9"), "{error}");
}

#[test]
fn a_damaged_database_does_not_hide_other_agents() {
    let install = Install::new();
    install
        .agent("work")
        .session("agent:work:main", OTHER, 1, &short_chat("Hi"));
    let broken = install.agent_dir("broken").join("agent");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join("openclaw-agent.sqlite"), "this is no database").unwrap();

    assert_eq!(install.list(), [row(OTHER, "Hi", 2)]);
    let args = ["--verbose", "list", "--all", "--provider", "ocl"];
    let output = install.run(&args);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("skipping an OpenClaw database"), "{log}");
    assert!(log.contains("in_database=1"), "{log}");
    install.json(&["resume", "cc", OTHER]);
}

#[test]
fn conversions_into_a_database_are_refused() {
    let install = Install::new();
    let main = install.agent("main");
    main.session("agent:main:main", MAIN, 1, &short_chat("Hi"));
    install.json(&["resume", "cc", MAIN]);

    let providers = install.json(&["providers"]);
    let openclaw = providers.as_array().unwrap().iter();
    let openclaw = openclaw.clone().find(|p| p["slug"] == "openclaw").unwrap();
    assert_eq!(openclaw["capabilities"]["read"], true);
    assert_eq!(openclaw["capabilities"]["write"], false);

    let before = files_in(&install.tmp.path().join(".openclaw"));
    for flags in [&["--dry-run"][..], &[]] {
        let args = [&["resume", "ocl", MAIN, "--enrich"], flags].concat();
        let error = install.error(&args);
        assert!(
            error.contains("keeps its sessions in a database"),
            "{error}"
        );
    }
    assert_eq!(files_in(&install.tmp.path().join(".openclaw")), before);

    // Without a database, the session goes where that version looks for it.
    drop(main);
    fs::remove_dir_all(install.agent_dir("main").join("agent")).unwrap();
    let claude = install.json(&["list", "--all", "--provider", "cc"]);
    let id = claude["items"][0]["session_id"].as_str().unwrap();
    let written = install.json(&["resume", "ocl", id]);
    let path = PathBuf::from(written["written_paths"][0].as_str().unwrap());
    let folder = install.agent_dir("main").join("sessions");
    assert_eq!(path.parent(), Some(folder.as_path()));
}
