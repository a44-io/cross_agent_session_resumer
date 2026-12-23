//! Generates the synthetic Antigravity (`agy`) conversations in
//! `tests/fixtures/antigravity/antigravity-cli/` and checks that the committed
//! files are what the generator writes.
//!
//! Real agy data holds private prompts and paths, so nothing here is copied
//! from it. Only the layout is real: tables, field numbers, step shapes and the
//! way long texts are cut. To change the fixture, edit [`conversations`], then
//!
//! ```text
//! cargo test --test antigravity_fixture_test -- --ignored --nocapture write_fixture
//! ```
//!
//! Known differences from agy's own files: pages are 4 KB instead of 32 KB, to
//! keep the files small, and what casr has no use for is left out (`gen_metadata`
//! and `executor_metadata` rows, the payloads of user, system, error and
//! checkpoint steps, most of the step metadata).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use casr::model::MessageRole;
use casr::providers::Provider;
use casr::providers::antigravity::Antigravity;
use casr::providers::antigravity::schema::{metadata, payload, step_status, step_type};
use serde_json::{Value, json};

// The ids start with a 7 because `protoc --decode_raw` shows many other ids as
// nested messages instead of text.
/// A conversation the user started, with one step of every kind.
const TOP: &str = "7a910000-0000-4000-8000-000000000001";
/// A subagent of [`TOP`].
const SUBAGENT: &str = "7a910000-0000-4000-8000-000000000002";
/// agy was started, but nothing was typed.
const EMPTY: &str = "7a910000-0000-4000-8000-000000000003";

const WORKSPACE_URI: &str = "file:///tmp/casr-fixture/agy%20project";
/// 2026-03-01T10:00:00Z. A minute passes every two steps. agy's transcript has
/// whole seconds, so the results of parallel calls often have the same time.
const START: i64 = 1_772_359_200;
/// agy keeps this many bytes of a long text at either end.
const KEPT: usize = 2048;

// ---------------------------------------------------------------------------
// Protobuf
// ---------------------------------------------------------------------------

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

fn int(field: u32, value: i64) -> Vec<u8> {
    let mut out = varint(u64::from(field) << 3);
    out.extend(varint(u64::try_from(value).expect("only positive numbers")));
    out
}

/// A string, bytes or message field.
fn bytes(field: u32, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    let mut out = varint(u64::from(field) << 3 | 2);
    out.extend(varint(value.len() as u64));
    out.extend(value);
    out
}

/// `value` as a field below nested messages, such as `[140, 2, 1]`.
fn nested(path: &[u32], value: impl AsRef<[u8]>) -> Vec<u8> {
    let (first, rest) = path.split_first().expect("a path");
    if rest.is_empty() {
        bytes(*first, value)
    } else {
        bytes(*first, nested(rest, value))
    }
}

/// All values at `path`. A decoder of its own, so that a mistake in the
/// encoder doesn't go unnoticed.
fn decode<'a>(message: &'a [u8], path: &[u32]) -> Vec<&'a [u8]> {
    fn varint(rest: &mut &[u8]) -> u64 {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (byte, tail) = rest.split_first().expect("a complete varint");
            *rest = tail;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
        }
        value
    }

    let (first, deeper) = path.split_first().expect("a path");
    let mut found = Vec::new();
    let mut rest = message;
    while !rest.is_empty() {
        let tag = varint(&mut rest);
        match tag & 7 {
            0 => drop(varint(&mut rest)),
            2 => {
                let length = usize::try_from(varint(&mut rest)).unwrap();
                let (value, tail) = rest.split_at(length);
                rest = tail;
                if tag >> 3 == u64::from(*first) {
                    if deeper.is_empty() {
                        found.push(value);
                    } else {
                        found.extend(decode(value, deeper));
                    }
                }
            }
            wire_type => panic!("the fixture has no wire type {wire_type}"),
        }
    }
    found
}

fn decode_text(message: &[u8], path: &[u32]) -> Vec<String> {
    decode(message, path)
        .into_iter()
        .map(|value| String::from_utf8(value.to_vec()).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

fn seconds_at(idx: i64) -> i64 {
    START + idx / 2 * 60
}

fn time_at(idx: i64) -> String {
    jiff::Timestamp::from_second(seconds_at(idx))
        .unwrap()
        .to_string()
}

/// `text` as agy's transcript has it: long ones lose their middle.
/// The cuts never split a character.
fn cut(text: &str) -> (String, bool) {
    if text.len() <= 2 * KEPT {
        return (text.to_string(), false);
    }
    let head = text.floor_char_boundary(KEPT);
    let tail = text.ceil_char_boundary(text.len() - KEPT);
    let cut = format!(
        "{}\n<truncated {} bytes>\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    );
    (cut, true)
}

/// The argument `value` of a tool call as agy's transcript has it: JSON in a
/// string. A long one loses its end.
fn argument(value: &Value) -> (String, bool) {
    let json = value.to_string();
    if json.len() <= KEPT {
        return (json, false);
    }
    let head = json.floor_char_boundary(KEPT);
    let cut = format!("{}\n<truncated {} bytes>", &json[..head], json.len() - head);
    (cut, true)
}

/// More than 8 KB, with characters of one to four bytes and no line twice.
fn long_text(subject: &str) -> String {
    (1..=160)
        .map(|n| format!("{subject}, line {n:03}: naïve → ok, 測試 {n}, 🙂 end of line."))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One step, as a row of `steps` and as a line of the transcript.
struct Step {
    idx: i64,
    step_type: i64,
    status: i64,
    /// What comes after type, status and metadata in the payload.
    payload: Vec<u8>,
    line: Value,
}

impl Step {
    fn new(idx: i64, step_type: i64, status: i64) -> Self {
        let (source, name) = match step_type {
            step_type::USER_INPUT => ("USER_EXPLICIT", "USER_INPUT"),
            step_type::PLANNER_RESPONSE => ("MODEL", "PLANNER_RESPONSE"),
            step_type::GENERIC => ("MODEL", "GENERIC"),
            step_type::SYSTEM_MESSAGE => ("SYSTEM", "SYSTEM_MESSAGE"),
            step_type::CHECKPOINT => ("SYSTEM", "CHECKPOINT"),
            step_type::ERROR_MESSAGE => ("SYSTEM", "ERROR_MESSAGE"),
            other => panic!("no name for step type {other}"),
        };
        let status_name = match status {
            step_status::DONE | step_status::CLEARED => "DONE",
            step_status::CANCELED => "CANCELED",
            step_status::ERROR => "ERROR",
            other => panic!("no name for status {other}"),
        };
        Self {
            idx,
            step_type,
            status,
            payload: Vec::new(),
            line: json!({
                "step_index": idx,
                "source": source,
                "type": name,
                "status": status_name,
                "created_at": time_at(idx),
            }),
        }
    }

    fn set(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.line[key] = value.into();
        self
    }

    /// A text field of the transcript, cut if it is long.
    fn text(mut self, key: &str, text: &str) -> Self {
        let (text, was_cut) = cut(text);
        if was_cut {
            self.mark_cut(key);
        }
        self.set(key, text)
    }

    fn mark_cut(&mut self, key: &str) {
        match self.line["truncated_fields"].as_array_mut() {
            Some(fields) => fields.push(key.into()),
            None => self.line["truncated_fields"] = json!([key]),
        }
    }

    fn user(idx: i64, prompt: &str) -> Self {
        let time = time_at(idx);
        Self::new(idx, step_type::USER_INPUT, step_status::DONE).text(
            "content",
            &format!(
                "<USER_REQUEST>\n{prompt}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n\
                 The current local time is: {time}.\n</ADDITIONAL_METADATA>"
            ),
        )
    }

    /// A step of the model. agy leaves out what is empty. The database has the
    /// calls, too, except in cleared steps.
    fn planner(
        idx: i64,
        status: i64,
        reply: &str,
        thinking: &str,
        calls: &[(&str, Value)],
    ) -> Self {
        let mut step = Self::new(idx, step_type::PLANNER_RESPONSE, status)
            .set("model", "gemini-4-neon-xhigh")
            .set("input_tokens", 1200 + idx)
            .set("cache_read_tokens", 800 + idx)
            .set("output_tokens", 40 + idx);
        if !reply.is_empty() {
            step.payload.extend(nested(&payload::REPLY, reply));
            step = step.text("content", reply);
        }
        if !thinking.is_empty() {
            step.payload.extend(nested(&payload::THINKING, thinking));
            step = step.text("thinking", thinking);
        }
        let mut lines = Vec::new();
        let mut was_cut = false;
        for (n, (name, args)) in calls.iter().enumerate() {
            if status != step_status::CLEARED {
                let mut call = bytes(payload::TOOL_CALL_ID, format!("call-{idx}-{n}"));
                call.extend(bytes(payload::TOOL_CALL_NAME, name));
                call.extend(bytes(payload::TOOL_CALL_ARGUMENTS, args.to_string()));
                step.payload.extend(nested(&payload::TOOL_CALLS, call));
            }
            let args: serde_json::Map<String, Value> = args
                .as_object()
                .expect("arguments have names")
                .iter()
                .map(|(key, value)| {
                    let (value, cut) = argument(value);
                    was_cut |= cut;
                    (key.clone(), value.into())
                })
                .collect();
            lines.push(json!({"name": name, "args": args}));
        }
        if !reply.is_empty() {
            step.payload.extend(nested(&payload::REPLY_COPY, reply));
        }
        if !lines.is_empty() {
            step = step.set("tool_calls", lines);
        }
        if was_cut {
            step.mark_cut("tool_calls");
        }
        step
    }

    /// The result of a tool call. The transcript puts the times ahead of the
    /// output; `stored_at` is where the database keeps it, if it does.
    fn result(idx: i64, status: i64, output: &str, stored_at: &[&[u32]]) -> Self {
        let time = time_at(idx);
        let mut step = Self::new(idx, step_type::GENERIC, status).text(
            "content",
            &format!("Created At: {time}\nCompleted At: {time}\n{output}"),
        );
        for path in stored_at {
            step.payload.extend(nested(path, output));
        }
        step
    }

    fn system(idx: i64, step_type: i64, content: &str) -> Self {
        Self::new(idx, step_type, step_status::DONE).text("content", content)
    }

    /// What another conversation or a task tells the model, in agy's wrapper.
    fn message(idx: i64, sender: &str, text: &str) -> Self {
        let time = time_at(idx);
        Self::system(
            idx,
            step_type::SYSTEM_MESSAGE,
            &format!(
                "The following is a <SYSTEM_MESSAGE> not actually sent by the user. \
                 It is provided by the system as important information to pay attention to.\n\n\
                 <SYSTEM_MESSAGE>\n\
                 [Message] timestamp={time} sender={sender} priority=MESSAGE_PRIORITY_HIGH content={text}\n\
                 </SYSTEM_MESSAGE>"
            ),
        )
    }

    /// `steps.metadata`: `{1: {1: seconds, 2: nanoseconds}}`.
    fn metadata(&self) -> Vec<u8> {
        let mut time = int(1, seconds_at(self.idx));
        time.extend(int(2, 500_000_000));
        bytes(1, time)
    }

    fn full_payload(&self) -> Vec<u8> {
        let mut out = int(payload::STEP_TYPE, self.step_type);
        out.extend(int(payload::STATUS, self.status));
        out.extend(bytes(payload::METADATA, self.metadata()));
        out.extend(&self.payload);
        out
    }
}

// ---------------------------------------------------------------------------
// Conversations
// ---------------------------------------------------------------------------

struct Conversation {
    uuid: &'static str,
    parent: Option<&'static str>,
    steps: Vec<Step>,
}

fn conversations() -> Vec<Conversation> {
    let read = |path: &str| {
        let uri = format!("/tmp/casr-fixture/agy project/{path}");
        ("read_file", json!({"AbsolutePath": uri}))
    };
    let run = |command: &str| ("run_command", json!({"CommandLine": command}));
    let everywhere: &[&[u32]] = &[&payload::TOOL_OUTPUT, &payload::TOOL_OUTPUT_COPY];

    let top = vec![
        Step::user(0, "Compare both config files, then run the checks."),
        // Two calls in one round, answered in order. The second one fails.
        Step::planner(
            1,
            step_status::DONE,
            "",
            "I need both files before I can compare them.",
            &[read("a.toml"), read("b.toml")],
        ),
        Step::result(2, step_status::DONE, "retries = 3\n", everywhere),
        Step::result(
            3,
            step_status::ERROR,
            "Encountered error in step execution: b.toml does not exist",
            &[&payload::TOOL_OUTPUT],
        )
        .set("error", "b.toml does not exist"),
        // An output that is cut in the transcript and whole in the database.
        Step::planner(
            4,
            step_status::DONE,
            "Only a.toml exists. Running the checks now.",
            "",
            &[run("make check")],
        ),
        Step::result(
            5,
            step_status::DONE,
            &long_text("check output"),
            &[&payload::TOOL_OUTPUT],
        )
        .set("exit_code", 0),
        // Cleared steps: the output is left in the copy, or nowhere. The calls
        // are gone, and with them the end of the last command.
        Step::planner(
            6,
            step_status::CLEARED,
            "",
            "",
            &[
                read("copy.log"),
                read("gone.log"),
                run(&long_text("make serve")),
            ],
        ),
        Step::result(
            7,
            step_status::CLEARED,
            &long_text("copy.log"),
            &[&payload::TOOL_OUTPUT_COPY],
        ),
        Step::result(8, step_status::CLEARED, &long_text("gone.log"), &[]),
        // A background task has no completion time and stays RUNNING in the
        // transcript, although the database has it as done.
        Step::result(9, step_status::DONE, "", &[])
            .set("status", "RUNNING")
            .set(
                "content",
                format!(
                    "Created At: {}\nTool is running as a background task with task id: task-1",
                    time_at(9)
                ),
            ),
        // The stream broke off: step 11, the result, was never written. The
        // argument is cut in the transcript and whole in the database.
        Step::planner(
            10,
            step_status::DONE,
            "",
            "",
            &[(
                "write_file",
                json!({"Path": "deploy.sh", "Overwrite": true, "Content": long_text("deploy")}),
            )],
        ),
        Step::system(
            12,
            step_type::ERROR_MESSAGE,
            "The stream was interrupted before the tool returned.",
        )
        .set("error", "stream interrupted"),
        Step::system(
            13,
            step_type::CHECKPOINT,
            "Summary so far: a.toml sets retries to 3, b.toml does not exist.",
        )
        .set("input_tokens", 5000)
        .set("cache_read_tokens", 0)
        .set("output_tokens", 300),
        Step::message(14, "task-1", "Background task task-1 has finished."),
        // The user pressed escape while the model was thinking.
        Step::planner(
            15,
            step_status::CANCELED,
            "",
            "Maybe I should also look at",
            &[],
        ),
        Step::user(16, "Skip the deployment and write the report."),
        // The final answer, cut in the transcript like its reasoning.
        Step::planner(
            17,
            step_status::DONE,
            &long_text("report"),
            &long_text("reasoning"),
            &[],
        ),
    ];

    // A subagent gets its task as a system message, not as user input.
    let subagent = vec![
        Step::message(
            0,
            TOP,
            "Find every place that reads a.toml.\nReport file and line.",
        ),
        Step::planner(1, step_status::DONE, "Only main.c reads a.toml.", "", &[]),
    ];

    vec![
        Conversation {
            uuid: TOP,
            parent: None,
            steps: top,
        },
        Conversation {
            uuid: SUBAGENT,
            parent: Some(TOP),
            steps: subagent,
        },
        Conversation {
            uuid: EMPTY,
            parent: None,
            steps: Vec::new(),
        },
    ]
}

impl Conversation {
    /// `CortexTrajectoryMetadata`.
    fn metadata(&self) -> Vec<u8> {
        let mut repository = bytes(1, "example/agy-project");
        repository.extend(bytes(2, "https://example.invalid/agy-project.git"));
        let mut workspace = bytes(metadata::WORKSPACE_FOLDER_URI, WORKSPACE_URI);
        workspace.extend(bytes(metadata::WORKSPACE_GIT_ROOT_URI, WORKSPACE_URI));
        workspace.extend(bytes(metadata::WORKSPACE_REPOSITORY, repository));

        let mut out = bytes(metadata::WORKSPACES, workspace);
        out.extend(bytes(metadata::CREATED_AT, int(1, START)));
        if let Some(parent) = self.parent {
            out.extend(bytes(metadata::PARENT_CONVERSATION_ID, parent));
        }
        let root = self.parent.unwrap_or(self.uuid);
        out.extend(bytes(metadata::ROOT_CONVERSATION_ID, root));
        out.extend(bytes(metadata::WORKSPACE_URIS, WORKSPACE_URI));
        if self.parent.is_some() {
            // Only its presence matters to casr; the content is made up.
            out.extend(bytes(metadata::SUBAGENT_SPEC, bytes(1, "explorer")));
            out.extend(int(metadata::NESTING_DEPTH, 1));
        }
        out.extend(bytes(metadata::PROJECT_ID, "default-cli-project"));
        out
    }

    fn write_database(&self, path: &Path) {
        let mut db = rusqlite::Connection::open(path).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.pragma_update(None, "user_version", 1).unwrap();
        // The schema as agy creates it.
        db.execute_batch(
            r#"
            CREATE TABLE `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
            CREATE TABLE `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
            CREATE INDEX `idx_steps_status` ON `steps`(`status`);
            CREATE INDEX `idx_steps_step_type` ON `steps`(`step_type`);
            CREATE TABLE `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
            CREATE TABLE `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            CREATE TABLE `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            CREATE TABLE `trajectory_metadata_blob` (`id` text DEFAULT "main",`data` blob,PRIMARY KEY (`id`));
            CREATE TABLE `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            "#,
        )
        .unwrap();

        let tx = db.transaction().unwrap();
        // The file is named after `cascade_id`; the trajectory has its own id.
        let trajectory_id = self.uuid.replacen("7a910000", "7a920000", 1);
        tx.execute(
            "INSERT INTO trajectory_meta VALUES (?1, ?2, 4, 17)",
            [trajectory_id.as_str(), self.uuid],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
            [self.metadata()],
        )
        .unwrap();
        for step in &self.steps {
            let error = step.line["error"].as_str().map(|text| bytes(1, text));
            tx.execute(
                "INSERT INTO steps (idx, step_type, status, metadata, error_details, step_payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    step.idx,
                    step.step_type,
                    step.status,
                    step.metadata(),
                    error,
                    step.full_payload()
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        // Closing the last connection moves the WAL into the database and
        // removes the `-wal` and `-shm` files.
        db.close().unwrap();
    }
}

/// `cache/conversation_metadata.json`. Subagents have no summary.
fn cache(conversations: &[Conversation]) -> Value {
    let entries: serde_json::Map<String, Value> = conversations
        .iter()
        .map(|conversation| {
            let uuid = conversation.uuid;
            let last = conversation.steps.last().map_or(0, |step| step.idx);
            let entry = if conversation.parent.is_some() {
                json!({"is_internal": true, "last_modified_time": time_at(last)})
            } else {
                let title = if conversation.steps.is_empty() {
                    ""
                } else {
                    "Comparing Config Files"
                };
                json!({
                    "last_modified_time": time_at(last),
                    "summary": {
                        "AgentMode": 0,
                        "AgentName": "",
                        "AppDataDir": "antigravity-cli",
                        "CloudProject": {"ID": "", "Name": ""},
                        "GroupID": "",
                        "ID": uuid,
                        "Loaded": false,
                        "NumSteps": conversation.steps.len(),
                        "PermissionPreset": 0,
                        "Preview": title,
                        "ProjectID": "default-cli-project",
                        "Title": title,
                        "UpdatedAt": time_at(last),
                        "WorkspaceURIs": [WORKSPACE_URI],
                    }
                })
            };
            (uuid.to_string(), entry)
        })
        .collect();
    json!({"conversations": entries})
}

/// Write the whole fixture below `cli_dir`. Returns the paths relative to it.
fn generate(cli_dir: &Path) -> Vec<PathBuf> {
    let conversations = conversations();
    let mut written = Vec::new();
    let mut place = |relative: String| {
        let path = cli_dir.join(&relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // SQLite would add to an existing database.
        let _ = fs::remove_file(&path);
        written.push(PathBuf::from(relative));
        path
    };

    for conversation in &conversations {
        let uuid = conversation.uuid;
        conversation.write_database(&place(format!("conversations/{uuid}.db")));
        if conversation.steps.is_empty() {
            // agy makes an empty folder, which git can't hold.
            fs::write(place(format!("brain/{uuid}/scratch/.gitkeep")), "").unwrap();
            continue;
        }
        let transcript: String = conversation
            .steps
            .iter()
            .map(|step| format!("{}\n", step.line))
            .collect();
        let path = place(format!(
            "brain/{uuid}/.system_generated/logs/transcript.jsonl"
        ));
        fs::write(path, transcript).unwrap();
    }

    let mut cache = serde_json::to_string_pretty(&cache(&conversations)).unwrap();
    cache.push('\n');
    fs::write(place("cache/conversation_metadata.json".to_string()), cache).unwrap();
    written
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn committed() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity/antigravity-cli")
}

/// Open a copy: opening a WAL database can leave files next to it.
fn open_copy(path: &Path) -> (tempfile::TempDir, rusqlite::Connection) {
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("copy.db");
    fs::copy(path, &copy).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let db = rusqlite::Connection::open(&copy).unwrap();
    (tmp, db)
}

/// Schema, version and all rows of a database, as text. Two files with the same
/// dump are the same to a reader, whichever SQLite version wrote them.
fn dump(path: &Path) -> BTreeMap<String, Vec<String>> {
    let header = fs::read(path).unwrap();
    assert_eq!(&header[..16], b"SQLite format 3\0", "{}", path.display());
    let (_tmp, db) = open_copy(path);
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    let mut out = BTreeMap::from([(
        "header".to_string(),
        // Bytes 18 and 19 are 2 for a WAL database.
        vec![format!(
            "user_version {version}, journal {:?}",
            &header[18..20]
        )],
    )]);
    let tables: Vec<(String, Option<String>)> = db
        .prepare("SELECT name, sql FROM sqlite_schema ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for (name, sql) in tables {
        let mut lines = vec![format!("{sql:?}")];
        if sql.is_some_and(|sql| sql.starts_with("CREATE TABLE")) {
            let mut rows = db
                .prepare(&format!("SELECT * FROM `{name}` ORDER BY 1"))
                .unwrap();
            let columns = rows.column_count();
            let rows: Vec<String> = rows
                .query_map([], |row| {
                    let values: Result<Vec<rusqlite::types::Value>, _> =
                        (0..columns).map(|column| row.get(column)).collect();
                    values.map(|values| format!("{values:?}"))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            lines.extend(rows);
        }
        out.insert(name, lines);
    }
    out
}

/// Writes the committed files. Not a test; see the top of this file.
#[test]
#[ignore = "writes into tests/fixtures"]
fn write_fixture() {
    let root = committed();
    for path in generate(&root) {
        let size = fs::metadata(root.join(&path)).unwrap().len();
        println!("{size:>7} {}", path.display());
    }
}

#[test]
fn committed_fixture_is_what_the_generator_writes() {
    let tmp = tempfile::tempdir().unwrap();
    for path in generate(tmp.path()) {
        let (fresh, committed) = (tmp.path().join(&path), committed().join(&path));
        let hint = format!(
            "{} is out of date; see the top of this file for how to write it",
            path.display()
        );
        if path.extension().is_some_and(|extension| extension == "db") {
            // Not `assert_eq!`: it would print every payload.
            assert!(dump(&fresh) == dump(&committed), "{hint}");
        } else {
            let read = |path: &Path| fs::read(path).unwrap_or_else(|e| panic!("{hint}: {e}"));
            assert!(read(&fresh) == read(&committed), "{hint}");
        }
    }
}

#[test]
fn fixture_reads_without_errors() {
    for conversation in conversations() {
        let uuid = conversation.uuid;
        let path = committed().join(format!("conversations/{uuid}.db"));
        let session = Antigravity
            .read_session(&path)
            .unwrap_or_else(|e| panic!("{uuid}: {e:#}"));
        assert_eq!(session.session_id, uuid);
        assert_eq!(
            session.messages.is_empty(),
            conversation.steps.is_empty(),
            "{uuid}"
        );
        let user_prompts = conversation
            .steps
            .iter()
            .filter(|step| step.step_type == step_type::USER_INPUT);
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| message.role == MessageRole::User)
                .count(),
            user_prompts.count(),
            "{uuid}"
        );
    }
}

/// The numbers are written out here on purpose. If one in `schema` changes, the
/// generator changes with it, and only this test still knows what agy uses.
#[test]
fn metadata_has_the_field_numbers_agy_uses() {
    let read = |uuid: &str| -> Vec<u8> {
        let (_tmp, db) = open_copy(&committed().join(format!("conversations/{uuid}.db")));
        db.query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };

    let top = read(TOP);
    assert_eq!(decode_text(&top, &[1, 1]), [WORKSPACE_URI]);
    assert_eq!(decode_text(&top, &[1, 2]), [WORKSPACE_URI]);
    assert_eq!(decode_text(&top, &[1, 3, 1]), ["example/agy-project"]);
    assert_eq!(decode_text(&top, &[6]), [TOP]);
    assert_eq!(decode_text(&top, &[7]), [WORKSPACE_URI]);
    assert_eq!(decode_text(&top, &[18]), ["default-cli-project"]);
    assert!(decode(&top, &[5]).is_empty() && decode(&top, &[8]).is_empty());

    let subagent = read(SUBAGENT);
    assert_eq!(decode_text(&subagent, &[5]), [TOP]);
    assert_eq!(decode_text(&subagent, &[6]), [TOP]);
    assert_eq!(decode(&subagent, &[8]).len(), 1);
}

/// Long texts are cut in the transcript, and the database has them whole at the
/// places where agy keeps them. Field numbers are written out, see above.
#[test]
fn cut_texts_are_whole_in_the_database() {
    let (_tmp, db) = open_copy(&committed().join(format!("conversations/{TOP}.db")));
    let payload_of = |idx: i64| -> (i64, Vec<u8>) {
        db.query_row(
            "SELECT status, step_payload FROM steps WHERE idx = ?1",
            [idx],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let transcript = fs::read_to_string(committed().join(format!(
        "brain/{TOP}/.system_generated/logs/transcript.jsonl"
    )))
    .unwrap();
    let lines: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    let places: [(i64, &str, &[&[u32]]); 5] = [
        (5, "content", &[&[140, 2, 1]]),
        (7, "content", &[&[140, 2, 3, 10, 3, 4]]),
        (8, "content", &[]),
        (17, "content", &[&[20, 1], &[20, 8]]),
        (17, "thinking", &[&[20, 3]]),
    ];
    let is_cut = |line: &Value, field: &str| {
        let fields = line["truncated_fields"].as_array();
        fields.is_some_and(|fields| fields.contains(&field.into()))
    };
    let cut_texts = lines
        .iter()
        .flat_map(|line| ["content", "thinking"].map(|field| is_cut(line, field)))
        .filter(|is_cut| *is_cut);
    assert_eq!(cut_texts.count(), places.len());

    // Arguments are JSON in a string, and lose their end.
    let with_cut_calls: Vec<&Value> = lines
        .iter()
        .filter(|line| is_cut(line, "tool_calls"))
        .collect();
    assert_eq!(with_cut_calls.len(), 2);
    for (line, (idx, call, key)) in with_cut_calls
        .into_iter()
        .zip([(6, 2, "CommandLine"), (10, 0, "Content")])
    {
        assert_eq!(line["step_index"], idx);
        let argument = line["tool_calls"][call]["args"][key].as_str().unwrap();
        let (head, removed) = argument.split_once("\n<truncated ").expect("a marker");
        let removed: usize = removed.strip_suffix(" bytes>").unwrap().parse().unwrap();
        assert!((KEPT - 3..=KEPT).contains(&head.len()), "{idx}");

        let stored = decode_text(&payload_of(idx).1, &[20, 7, 3]);
        if idx == 6 {
            assert!(stored.is_empty(), "a cleared step has no calls");
            continue;
        }
        let stored: Value = serde_json::from_str(&stored[call]).unwrap();
        let full = stored[key].to_string();
        assert!(full.starts_with(head));
        assert_eq!(full.len(), head.len() + removed);
    }

    for (idx, field, paths) in places {
        let line = lines.iter().find(|line| line["step_index"] == idx).unwrap();
        let text = line[field].as_str().unwrap();
        let (head, rest) = text.split_once("\n<truncated ").expect("a marker");
        let (removed, tail) = rest.split_once(" bytes>\n").expect("a marker");
        let removed: usize = removed.parse().unwrap();
        assert!((KEPT - 3..=KEPT).contains(&head.len()), "{idx} {field}");
        assert!((KEPT - 3..=KEPT).contains(&tail.len()), "{idx} {field}");

        let (status, payload) = payload_of(idx);
        // Tool results start with two lines the database doesn't have.
        let header = if head.starts_with("Created At: ") {
            head.match_indices('\n').nth(1).unwrap().0 + 1
        } else {
            0
        };
        for path in paths {
            let [full] = decode_text(&payload, path).try_into().unwrap();
            assert!(full.len() > 8192, "{idx} {field}");
            assert!(full.starts_with(&head[header..]), "{idx} {field}");
            assert!(full.ends_with(tail), "{idx} {field}");
            assert_eq!(
                header + full.len(),
                head.len() + removed + tail.len(),
                "{idx} {field}"
            );
        }
        if [7, 8].contains(&idx) {
            assert_eq!(status, 5, "cleared");
            assert!(decode(&payload, &[140, 2, 1]).is_empty(), "{idx}");
        }
        if paths.is_empty() {
            assert!(decode(&payload, &[140]).is_empty(), "{idx}");
        }
    }
}
