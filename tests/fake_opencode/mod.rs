//! A stand-in for `opencode` 2.x.
//!
//! casr adds sessions through `opencode session import`, and tests must never
//! run the developer's own `opencode`. The script `opencode` in this folder
//! goes on `PATH` ahead of it. It answers failures itself
//! (`FAKE_OPENCODE_MODE`) and runs the test binary again for the rest, since
//! that has SQLite. [`acts_as_opencode`] then checks the document like the
//! real import and stores it in a database with OpenCode's 2.x tables.
//!
//! Variables, apart from the ones OpenCode reads:
//!
//! - `FAKE_OPENCODE_MODE`: `conflict`, `fail`, `hang`, `old` (no `session
//!   import`), `late` (stores the session, then fails) or `mangle` (stores
//!   other text than it was given). Anything else imports.
//! - `FAKE_OPENCODE_LOG`: a file for the arguments and environment of each
//!   call. The last imported document goes to `<file>.document.json`.
//!
//! Shapes and messages follow OpenCode 2.6.6.

#![allow(dead_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::Value;

/// The environment that puts the stand-in ahead of any real `opencode`.
pub fn env() -> [(&'static str, OsString); 2] {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_opencode");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(folder).chain(std::env::split_paths(&path)));
    [
        ("PATH", path.expect("PATH entries")),
        (
            "FAKE_OPENCODE_EXE",
            std::env::current_exe().expect("test binary").into(),
        ),
    ]
}

/// Create a database with the layout of the archived Go version.
pub fn create_legacy_db(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("create the folder");
    Connection::open(path)
        .expect("create the database")
        .execute_batch(include_str!("../fixtures/opencode/legacy_schema.sql"))
        .expect("create the legacy tables");
}

/// Not a test of its own: does nothing unless the script runs it.
#[test]
fn acts_as_opencode() {
    let Ok(args) = std::env::var("FAKE_OPENCODE_ARGS") else {
        return;
    };
    // Failed checks end up in casr's message, like errors of the real thing.
    std::panic::set_hook(Box::new(|panic| {
        let reason = panic.payload_as_str().unwrap_or("unknown");
        eprintln!("Error: {}", reason.replace('\n', " "));
    }));
    let args: Vec<&str> = args.lines().collect();
    let reply = match args.as_slice() {
        [
            "session",
            "import",
            file,
            "--directory",
            directory,
            "--standalone",
        ] => import(Path::new(file), Path::new(directory)),
        ["session", "delete", id, "--standalone"] => delete(id),
        other => panic!("casr ran `opencode {other:?}`"),
    };
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/3")
        .expect("the script's stdout");
    writeln!(out, "{reply}").expect("reply");
}

fn database() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME").map_or_else(
        || Path::new(&std::env::var_os("HOME").expect("HOME")).join(".local/share"),
        PathBuf::from,
    );
    let data = data.join("opencode");
    // OpenCode creates this folder, but not the one of an `OPENCODE_DB`
    // somewhere else.
    std::fs::create_dir_all(&data).expect("create the data folder");
    data.join(std::env::var_os("OPENCODE_DB").unwrap_or("opencode.db".into()))
}

fn import(file: &Path, directory: &Path) -> String {
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(file).expect("read the document"))
            .expect("the document is JSON");
    check_document(&document);
    assert!(
        directory.is_dir(),
        "LocationNotFoundError: Location not found: {}",
        directory.display()
    );

    let mut conn = Connection::open(database()).expect("open the database");
    conn.execute_batch(V2_TABLES).expect("create the tables");
    let tx = conn.transaction().expect("begin");
    let info = &document["info"];
    let session_id = text(&info["id"]);
    tx.execute(
        "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, cost,
            tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write,
            time_created, time_updated)
         VALUES (?1, 'global', 'fake', ?2, ?3, '2.6.6', 0, 0, 0, 0, 0, 0, ?4, ?5)",
        rusqlite::params![
            session_id,
            directory.display().to_string(),
            info["title"].as_str(),
            info["time"]["created"].as_i64(),
            info["time"]["updated"].as_i64(),
        ],
    )
    .expect("insert the session");

    let mut seq = 0;
    for message in document["messages"].as_array().expect("messages") {
        // The import leaves out turns that never finished.
        if message["type"] == "assistant" && !message["time"]["completed"].is_i64() {
            continue;
        }
        seq += 1;
        let mut data = message.as_object().expect("message").clone();
        let id = data.remove("id").expect("id");
        let kind = data.remove("type").expect("type");
        if std::env::var("FAKE_OPENCODE_MODE").is_ok_and(|mode| mode == "mangle")
            && data.contains_key("text")
        {
            data.insert("text".to_string(), "mangled".into());
        }
        tx.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            rusqlite::params![
                text(&id),
                session_id,
                text(&kind),
                seq,
                message["time"]["created"].as_i64(),
                Value::Object(data).to_string(),
            ],
        )
        .expect("message ids are unique");
    }
    tx.commit().expect("commit");
    format!("Imported session: {session_id}")
}

fn delete(id: &str) -> String {
    let conn = Connection::open(database()).expect("open the database");
    conn.execute("DELETE FROM session_message WHERE session_id = ?1", [id])
        .expect("delete messages");
    let deleted = conn
        .execute("DELETE FROM session_v2 WHERE id = ?1", [id])
        .expect("delete the session");
    assert_eq!(deleted, 1, "Session not found: {id}");
    format!("Session {id} deleted")
}

// ---------------------------------------------------------------------------
// What the import requires of a document
// ---------------------------------------------------------------------------

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected a string, got {value}"))
}

fn check_time(time: &Value, fields: &[&str]) {
    for field in fields {
        assert!(time[*field].is_i64(), "time.{field} is missing: {time}");
    }
}

fn check_id(id: &Value, prefix: &str) {
    let rest = text(id)
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("{id} does not start with {prefix}"));
    // OpenCode only checks the prefix, but all its own ids look like this.
    assert_eq!(rest.len(), 26, "{id}");
    let (clock, random) = rest.split_at(12);
    let is_hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    assert!(clock.chars().all(is_hex), "{id}");
    assert!(random.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
}

fn check_document(document: &Value) {
    let info = &document["info"];
    check_id(&info["id"], "ses_");
    text(&info["projectID"]);
    assert!(info["cost"].is_number());
    for count in ["input", "output", "reasoning"] {
        assert!(info["tokens"][count].is_number(), "tokens.{count}");
    }
    for count in ["read", "write"] {
        assert!(info["tokens"]["cache"][count].is_number(), "cache.{count}");
    }
    check_time(&info["time"], &["created", "updated"]);
    assert!(Path::new(text(&info["location"]["directory"])).is_absolute());
    assert!(info["title"].is_null() || info["title"].is_string());

    for message in document["messages"].as_array().expect("messages") {
        check_id(&message["id"], "msg_");
        check_time(&message["time"], &["created"]);
        match text(&message["type"]) {
            "user" => {
                text(&message["text"]);
            }
            "synthetic" | "system" => {
                text(&message["text"]);
                let description = &message["description"];
                assert!(description.is_null() || description.is_string());
            }
            "assistant" => {
                text(&message["agent"]);
                text(&message["model"]["id"]);
                text(&message["model"]["providerID"]);
                assert!(["stop", "tool-calls"].contains(&text(&message["finish"])));
                for part in message["content"].as_array().expect("content") {
                    check_part(part);
                }
            }
            other => panic!("casr should not write `{other}` entries"),
        }
    }
}

fn check_part(part: &Value) {
    match text(&part["type"]) {
        "text" | "reasoning" => {
            text(&part["text"]);
        }
        "tool" => {
            text(&part["id"]);
            text(&part["name"]);
            check_time(&part["time"], &["created", "ran", "completed"]);
            let state = &part["state"];
            assert!(state["input"].is_object(), "{state}");
            match text(&state["status"]) {
                "completed" => {
                    let content = state["content"].as_array().expect("content");
                    assert!(!content.is_empty(), "content must not be empty");
                    for item in content {
                        assert_eq!(item["type"], "text");
                        assert!(!text(&item["text"]).trim().is_empty(), "blank output");
                    }
                }
                "error" => {
                    text(&state["error"]["type"]);
                    text(&state["error"]["message"]);
                }
                other => panic!("a stored call can't be `{other}`"),
            }
        }
        other => panic!("unknown part `{other}`"),
    }
}

/// The columns of OpenCode's tables that matter to casr.
const V2_TABLES: &str = "
CREATE TABLE IF NOT EXISTS project (id TEXT PRIMARY KEY, worktree TEXT, name TEXT);
INSERT OR IGNORE INTO project (id, worktree) VALUES ('global', '/');
CREATE TABLE IF NOT EXISTS session_v2 (
    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
    slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT, version TEXT NOT NULL,
    cost REAL NOT NULL, tokens_input INTEGER NOT NULL, tokens_output INTEGER NOT NULL,
    tokens_reasoning INTEGER NOT NULL, tokens_cache_read INTEGER NOT NULL,
    tokens_cache_write INTEGER NOT NULL, agent TEXT, model TEXT,
    time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS session_message (
    id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL,
    time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL,
    UNIQUE (session_id, seq)
);
";
