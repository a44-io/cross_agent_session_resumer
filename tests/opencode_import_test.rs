//! Converting sessions into OpenCode, which casr does through OpenCode's own
//! `opencode session import`.
//!
//! A stand-in takes the place of `opencode` (see `fake_opencode/mod.rs`). Every
//! run prints what casr and the stand-in did, which a failing test shows.
//!
//! The documents casr hands over are compared with the files in
//! `fixtures/opencode/`. After an intended change, a failing test says where it
//! put the new version.

#![cfg(unix)]

mod fake_opencode;

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

struct Sandbox {
    tmp: TempDir,
    /// Extra environment for casr.
    env: Vec<(&'static str, PathBuf)>,
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().expect("temp dir");
        for folder in ["work", "elsewhere", "tmp", "home"] {
            fs::create_dir(tmp.path().join(folder)).expect("create a folder");
        }
        Self {
            tmp,
            env: Vec::new(),
        }
    }

    fn with(mut self, name: &'static str, value: impl Into<PathBuf>) -> Self {
        self.env.push((name, value.into()));
        self
    }

    fn mode(self, mode: &str) -> Self {
        self.with("FAKE_OPENCODE_MODE", mode)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn work(&self) -> PathBuf {
        self.path("work")
    }

    /// The database OpenCode uses by default.
    fn own_db(&self) -> PathBuf {
        self.path("xdg-data/opencode/opencode.db")
    }

    /// Run casr from a folder that has nothing to do with the session.
    fn casr(&self, args: &[&str]) -> Run {
        #[allow(deprecated)]
        let mut cmd = Command::cargo_bin("casr").expect("casr binary should be built");
        // Under `cargo llvm-cov`, casr would leave its profile in the sandbox.
        let profile = std::env::var_os("LLVM_PROFILE_FILE");
        cmd.env_clear()
            .envs(profile.map(|file| ("LLVM_PROFILE_FILE", file)))
            .envs(fake_opencode::env())
            .env("FAKE_OPENCODE_LOG", self.path("opencode.log"))
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.path("tmp"))
            .env("XDG_CONFIG_HOME", self.path("xdg-config"))
            .env("XDG_DATA_HOME", self.path("xdg-data"))
            .env("CLAUDE_HOME", self.path("claude"))
            .env("NO_COLOR", "1")
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .current_dir(self.path("elsewhere"))
            .args(args);

        let started = std::time::Instant::now();
        let output = cmd.output().expect("casr should run");
        let run = Run {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        eprintln!(
            "--- casr {args:?}\nexit code: {:?} after {:?}\nstdout:\n{}\nstderr:\n{}\nopencode so far:\n{}\n",
            run.code,
            started.elapsed(),
            run.stdout,
            run.stderr,
            self.opencode_log(),
        );
        run
    }

    fn json(&self, args: &[&str]) -> Value {
        let run = self.casr(&[&["--json"], args].concat());
        assert_eq!(run.code, Some(0));
        serde_json::from_str(&run.stdout).expect("--json output should parse")
    }

    /// Put a Claude Code fixture into the sandbox and return its session id.
    fn claude_session(&self, fixture: &str) -> String {
        let from = fixtures().join(format!("claude_code/{fixture}.jsonl"));
        let content = fs::read_to_string(&from).expect("read the fixture");
        let first: Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
        let id = first["sessionId"].as_str().expect("session id").to_string();
        let project = self.path("claude/projects/-fixture");
        fs::create_dir_all(&project).expect("create the project folder");
        fs::write(project.join(format!("{id}.jsonl")), content).expect("write the session");
        id
    }

    /// Convert a fixture for the folder `work`.
    fn convert(&self, fixture: &str, flags: &[&str]) -> Run {
        let id = self.claude_session(fixture);
        let work = self.work();
        let folder = work.to_str().unwrap();
        let args = ["--json", "resume", "opc", &id, "--workspace", folder];
        self.casr(&[&args, flags].concat())
    }

    fn opencode_log(&self) -> String {
        fs::read_to_string(self.path("opencode.log")).unwrap_or_default()
    }

    /// The arguments of each `opencode` command, with the name of the
    /// temporary file left out.
    fn opencode_commands(&self) -> Vec<String> {
        let tmp = self.path("tmp").display().to_string();
        self.opencode_log()
            .lines()
            .filter_map(|line| line.strip_prefix("args: "))
            .map(|args| {
                let words = args.split(' ').map(|word| {
                    if word.starts_with(&tmp) {
                        "<document>"
                    } else {
                        word
                    }
                });
                words.collect::<Vec<_>>().join(" ")
            })
            .collect()
    }

    fn import_command(&self) -> String {
        let work = self.work().canonicalize().unwrap();
        format!(
            "session import <document> --directory {} --standalone",
            work.display()
        )
    }

    /// No conversation left in the temp folder, no database in the project.
    fn assert_no_leftovers(&self) {
        for folder in ["tmp", "work", "elsewhere"] {
            let left: Vec<_> = fs::read_dir(self.path(folder))
                .expect("read the folder")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            assert!(left.is_empty(), "left in {folder}: {left:?}");
        }
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn count(db: &Path, table: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM {table}");
    Connection::open(db)
        .expect("open the database")
        .query_row(&sql, [], |row| row.get(0))
        .expect("count the rows")
}

// ---------------------------------------------------------------------------
// Success
// ---------------------------------------------------------------------------

#[test]
fn a_session_goes_into_opencodes_own_database() {
    let sandbox = Sandbox::new();
    let run = sandbox.convert("cc_complex", &["--verbose"]);
    assert_eq!(run.code, Some(0));

    assert_eq!(sandbox.opencode_commands(), [sandbox.import_command()]);
    let log = sandbox.opencode_log();
    assert!(log.contains("\nOPENCODE_DB=\n"), "no override to pass on");
    assert!(log.contains(&format!(
        "\nXDG_DATA_HOME={}\n",
        sandbox.path("xdg-data").display()
    )));
    assert!(log.contains("OPENCODE_CONFIG_CONTENT={\"automations\":false}"));
    for logged in ["running opencode", "opencode finished", "Imported session"] {
        assert!(run.stderr.contains(logged), "--verbose shows: {logged}");
    }

    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    let id = json["target_session_id"].as_str().unwrap();
    assert!(id.starts_with("ses_") && id.len() == 30, "{id}");
    assert_eq!(json["resume_command"], format!("opencode --session {id}"));
    assert_eq!(
        json["written_paths"][0],
        sandbox.own_db().join(id).to_str().unwrap()
    );
    let warnings = json["warnings"].to_string();
    assert!(!warnings.contains("OPENCODE"), "{warnings}");

    let stored: String = Connection::open(sandbox.own_db())
        .unwrap()
        .query_row(
            "SELECT directory FROM session_v2 WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .expect("the session is stored");
    assert_eq!(Path::new(&stored), sandbox.work().canonicalize().unwrap());
    sandbox.assert_no_leftovers();
}

#[test]
fn the_override_is_handed_on_and_named_in_the_resume_command() {
    let sandbox = Sandbox::new();
    let db = sandbox.path("my data/custom.db");
    let sandbox = sandbox.with("OPENCODE_DB_PATH", &db);
    let run = sandbox.convert("cc_simple", &[]);
    assert_eq!(run.code, Some(0));

    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    let id = json["target_session_id"].as_str().unwrap();
    assert!(
        sandbox
            .opencode_log()
            .contains(&format!("\nOPENCODE_DB={}\n", db.display()))
    );
    assert_eq!(
        json["resume_command"],
        format!("OPENCODE_DB='{}' opencode --session {id}", db.display())
    );
    let warnings = json["warnings"].to_string();
    assert!(warnings.contains("OPENCODE_DB is set to it"), "{warnings}");
    assert_eq!(count(&db, "session_v2"), 1);
    assert!(!sandbox.own_db().exists());
    sandbox.assert_no_leftovers();
}

#[test]
fn opencodes_own_variable_needs_no_mention() {
    let sandbox = Sandbox::new().with("OPENCODE_DB", "other.db");
    let run = sandbox.convert("cc_simple", &[]);
    assert_eq!(run.code, Some(0));

    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    let id = json["target_session_id"].as_str().unwrap();
    assert_eq!(json["resume_command"], format!("opencode --session {id}"));
    // A relative path starts at OpenCode's data folder.
    assert_eq!(
        count(&sandbox.path("xdg-data/opencode/other.db"), "session_v2"),
        1
    );
}

#[test]
fn a_dry_run_does_not_start_opencode() {
    let sandbox = Sandbox::new();
    let run = sandbox.convert("cc_simple", &["--dry-run"]);
    assert_eq!(run.code, Some(0));
    assert_eq!(sandbox.opencode_log(), "");
    assert!(!sandbox.own_db().exists());
    sandbox.assert_no_leftovers();
}

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

#[test]
fn a_failed_import_is_reported_and_leaves_nothing() {
    for (mode, reason) in [
        ("conflict", "Session already exists"),
        ("fail", "Error: Failed to import session: Bad Request"),
        ("old", "Unknown subcommand \\\"import\\\""),
        ("hang", "did not finish within 0.5 seconds"),
    ] {
        let sandbox = Sandbox::new()
            .mode(mode)
            .with("CASR_OPENCODE_TIMEOUT", "0.5");
        let run = sandbox.convert("cc_simple", &[]);
        assert_eq!(run.code, Some(1), "{mode}");
        assert_eq!(run.stdout, "", "{mode}: no success report");
        for expected in [
            reason,
            "SessionWriteError",
            "`opencode session import`",
            "OpenCode 2",
        ] {
            assert!(run.stderr.contains(expected), "{mode}: {expected}");
        }
        assert_eq!(
            sandbox.opencode_commands(),
            [sandbox.import_command()],
            "{mode}"
        );
        sandbox.assert_no_leftovers();
    }
}

#[test]
fn a_session_stored_by_a_failed_import_is_removed() {
    let sandbox = Sandbox::new().mode("late");
    let run = sandbox.convert("cc_simple", &[]);
    assert_eq!(run.code, Some(1));
    assert!(run.stderr.contains("The server went away"));
    assert!(run.stderr.contains("The session was removed again"));

    let commands = sandbox.opencode_commands();
    assert_eq!(commands.len(), 2, "{commands:?}");
    assert!(commands[1].starts_with("session delete ses_"));
    assert_eq!(count(&sandbox.own_db(), "session_v2"), 0);
    sandbox.assert_no_leftovers();
}

#[test]
fn a_session_that_reads_back_differently_is_removed() {
    let sandbox = Sandbox::new();
    assert_eq!(sandbox.convert("cc_simple", &[]).code, Some(0));

    let sandbox = sandbox.mode("mangle");
    let run = sandbox.convert("cc_simple", &[]);
    assert_eq!(run.code, Some(1));
    assert!(run.stderr.contains("VerifyFailed"));

    let commands = sandbox.opencode_commands();
    assert!(commands.last().unwrap().starts_with("session delete ses_"));
    assert_eq!(count(&sandbox.own_db(), "session_v2"), 1, "the first stays");
    assert_eq!(count(&sandbox.own_db(), "session_message"), 4);
    sandbox.assert_no_leftovers();
}

#[test]
fn a_missing_opencode_is_reported() {
    let sandbox = Sandbox::new();
    let empty = sandbox.path("home");
    let sandbox = sandbox.with("PATH", empty);
    for flags in [&[][..], &["--dry-run"]] {
        let run = sandbox.convert("cc_simple", flags);
        assert_eq!(run.code, Some(1));
        assert!(run.stderr.contains("ProviderUnavailable"));
        assert!(run.stderr.contains("`opencode` is not on PATH"));
    }
    assert!(!sandbox.own_db().exists());
    sandbox.assert_no_leftovers();
}

#[test]
fn a_folder_that_does_not_exist_is_reported() {
    let sandbox = Sandbox::new();
    let id = sandbox.claude_session("cc_simple");
    for flags in [&[][..], &["--dry-run"]] {
        let run = sandbox.casr(&[&["--json", "resume", "opc", &id], flags].concat());
        assert_eq!(run.code, Some(1));
        assert!(run.stderr.contains("SessionWriteError"));
        assert!(run.stderr.contains("/data/projects/myapp does not"));
        assert!(run.stderr.contains("--workspace"));
    }
    assert_eq!(sandbox.opencode_log(), "");
    sandbox.assert_no_leftovers();
}

#[test]
fn databases_an_import_would_change_are_left_alone() {
    for (tables, reason) in [
        // OpenCode 2 would migrate it.
        (
            "CREATE TABLE session (id TEXT); CREATE TABLE message (id TEXT);
             CREATE TABLE part (id TEXT);",
            "still has the layout of OpenCode 1.x",
        ),
        // OpenCode would add its own tables.
        (
            "CREATE TABLE bookmarks (url TEXT);",
            "does not match any schema casr reads",
        ),
    ] {
        let sandbox = Sandbox::new();
        let db = sandbox.path("home/other.db");
        Connection::open(&db)
            .unwrap()
            .execute_batch(tables)
            .unwrap();
        let before = fs::read(&db).unwrap();

        let sandbox = sandbox.with("OPENCODE_DB_PATH", &db);
        for flags in [&[][..], &["--dry-run"]] {
            let run = sandbox.convert("cc_simple", flags);
            assert_eq!(run.code, Some(1), "{reason}");
            assert!(run.stderr.contains("SessionWriteError"), "{reason}");
            assert!(run.stderr.contains(reason), "{reason}");
        }
        assert_eq!(sandbox.opencode_log(), "", "{reason}");
        assert!(fs::read(&db).unwrap() == before, "{reason}: file changed");
        sandbox.assert_no_leftovers();
    }
}

// ---------------------------------------------------------------------------
// The layout of the archived Go version
// ---------------------------------------------------------------------------

#[test]
fn a_legacy_database_is_written_when_the_override_names_it() {
    let sandbox = Sandbox::new();
    let db = sandbox.path("home/legacy.db");
    fake_opencode::create_legacy_db(&db);
    let sandbox = sandbox.with("OPENCODE_DB_PATH", &db);

    let providers = sandbox.json(&["providers"]);
    let mut providers = providers.as_array().unwrap().iter();
    let entry = providers.find(|p| p["slug"] == "opencode").unwrap();
    assert_eq!(entry["capabilities"]["write"], true);
    assert_eq!(entry["capabilities"]["resume_by_id"], false);

    let run = sandbox.convert("cc_simple", &[]);
    assert_eq!(run.code, Some(0));
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(json["resume_command"], "opencode");
    let warnings = json["warnings"].to_string();
    assert!(warnings.contains("archived Go version"), "{warnings}");
    assert_eq!(sandbox.opencode_log(), "");
    assert_eq!(count(&db, "sessions"), 1);
    assert_eq!(count(&db, "messages"), 4);
}

#[test]
fn a_project_database_is_listed_from_any_folder() {
    let sandbox = Sandbox::new();
    let db = sandbox.path("home/legacy.db");
    fake_opencode::create_legacy_db(&db);
    let sandbox = sandbox.with("OPENCODE_DB_PATH", &db);
    assert_eq!(sandbox.convert("cc_simple", &[]).code, Some(0));

    // Where older versions of casr put it.
    let project = sandbox.path("work/.opencode");
    fs::create_dir(&project).unwrap();
    fs::rename(&db, project.join("opencode.db")).unwrap();
    let sandbox = Sandbox {
        env: Vec::new(),
        ..sandbox
    };
    let imported = sandbox.convert("cc_complex", &[]);
    assert_eq!(imported.code, Some(0));

    let work = sandbox.work();
    let folder = work.to_str().unwrap();
    let listed = sandbox.json(&["list", "--provider", "opencode", "--workspace", folder]);
    let mut titles: Vec<_> = listed["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        [
            "Fix the login bug in auth.rs",
            "Refactor the API handler to use async/await"
        ]
    );
}

// ---------------------------------------------------------------------------
// The document
// ---------------------------------------------------------------------------

/// Convert `fixture` and compare the document casr handed to OpenCode with
/// `fixtures/opencode/<fixture>.import.json`. Ids and the folder differ in
/// each run, so they are numbered and named instead.
fn assert_document(fixture: &str) {
    let sandbox = Sandbox::new();
    assert_eq!(sandbox.convert(fixture, &[]).code, Some(0));

    let text = fs::read_to_string(sandbox.path("opencode.log.document.json")).unwrap();
    let mut document: Value = serde_json::from_str(&text).unwrap();
    let work = sandbox.work().canonicalize().unwrap();
    assert_eq!(
        document["info"]["location"]["directory"],
        work.to_str().unwrap()
    );
    document["info"]["location"]["directory"] = "<workspace>".into();
    document["info"]["id"] = "<session>".into();
    let messages = document["messages"].as_array_mut().unwrap();
    let ids: Vec<_> = messages.iter().map(|m| m["id"].to_string()).collect();
    assert!(ids.is_sorted_by(|a, b| a < b), "ids in order: {ids:?}");
    for (n, message) in messages.iter_mut().enumerate() {
        message["id"] = format!("<message {n}>").into();
    }

    let actual = serde_json::to_string_pretty(&document).unwrap() + "\n";
    let golden = fixtures().join(format!("opencode/{fixture}.import.json"));
    if fs::read_to_string(&golden).unwrap_or_default() != actual {
        let new = Path::new(env!("CARGO_TARGET_TMPDIR")).join(golden.file_name().unwrap());
        fs::write(&new, actual).unwrap();
        panic!(
            "the document differs from {}. The new version is {}",
            golden.display(),
            new.display()
        );
    }
}

#[test]
fn the_document_for_a_session_with_tool_calls() {
    assert_document("cc_complex");
}

#[test]
fn the_document_for_a_session_with_harness_records() {
    assert_document("cc_harness_records");
}
