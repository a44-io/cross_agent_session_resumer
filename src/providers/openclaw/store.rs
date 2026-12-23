//! Where OpenClaw keeps its sessions, and how to read them from its database.
//!
//! OpenClaw's state folder has a folder for each agent. Current versions keep
//! an agent's sessions in `agent/openclaw-agent.sqlite`, and older ones in
//! `sessions/<id>.jsonl`. The entries are the same in both.
//!
//! The database, as of schema version 48 (OpenClaw 2026.12.18):
//! - `session_windows`: one row for each session, with the `session_key` it
//!   belongs to. A key such as `agent:main:main` names a conversation, and gets
//!   a new session when OpenClaw starts it over after a day or an idle time
//! - `session_nodes`: one row for each key, with its name and current session
//! - `transcript_events`: the entries by `seq`, as text in `event_json` or
//!   compressed in `event_zstd`. Both are empty if the entry is in cold storage
//! - `session_transcript_cold_archives`: sessions that OpenClaw moved into a
//!   compressed file in `sessions/cold/`, by default after 30 idle days, or
//!   into `archive_blob`. If the session has rows in
//!   `session_transcript_cold_archive_chunks`, it is in several, one for each

use std::collections::{BTreeMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension};
use tracing::{debug, trace, warn};

use crate::providers::antigravity::open_db;
use crate::providers::json_lines::JsonLines;
use crate::providers::opencode::OpenCode;

/// The agent OpenClaw sets up first.
const DEFAULT_AGENT: &str = "main";

// ---------------------------------------------------------------------------
// Folders
// ---------------------------------------------------------------------------

/// Where to look for sessions, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Home {
    pub place: Place,
    /// The variable that chose it. `None` stands for the default.
    pub chosen_by: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    /// OpenClaw's state folder.
    State(PathBuf),
    /// A folder with session files. That is what `OPENCLAW_HOME` means to casr
    /// if it is no home of OpenClaw.
    Sessions(PathBuf),
}

impl Home {
    /// Find the folder by OpenClaw's own rules, and casr's for `OPENCLAW_HOME`.
    ///
    /// To OpenClaw, `OPENCLAW_HOME` stands in for the user's home folder.
    /// casr used the name for a sessions folder before it knew that. It may
    /// name the state folder as well.
    pub fn resolve(variable: impl Fn(&str) -> Option<PathBuf>, user_home: &Path) -> Self {
        let place = |path: PathBuf| match path.strip_prefix("~") {
            Ok(rest) => user_home.join(rest),
            Err(_) => path,
        };
        if let Some(state) = variable("OPENCLAW_STATE_DIR").map(place) {
            return Self {
                place: Place::State(state),
                chosen_by: Some("OPENCLAW_STATE_DIR"),
            };
        }

        let profile = variable("OPENCLAW_PROFILE").filter(|name| name.as_os_str() != "default");
        let folder = match &profile {
            Some(name) => format!(".openclaw-{}", name.display()),
            None => ".openclaw".to_string(),
        };
        if let Some(home) = variable("OPENCLAW_HOME").map(place) {
            let state = home.join(folder);
            let place = if state.is_dir() {
                Place::State(state)
            } else if home.join("agents").is_dir() {
                Place::State(home)
            } else {
                Place::Sessions(home)
            };
            return Self {
                place,
                chosen_by: Some("OPENCLAW_HOME"),
            };
        }
        Self {
            place: Place::State(user_home.join(folder)),
            chosen_by: profile.map(|_| "OPENCLAW_PROFILE"),
        }
    }

    /// The folder itself.
    pub fn dir(&self) -> &Path {
        match &self.place {
            Place::State(dir) | Place::Sessions(dir) => dir,
        }
    }

    /// Every agent's stores, in the order of their names.
    pub fn stores(&self) -> Vec<Store> {
        let state = match &self.place {
            Place::Sessions(dir) => return vec![Store::files_only(dir.clone())],
            Place::State(state) => state,
        };
        let agents = std::fs::read_dir(state.join("agents"));
        let mut stores: Vec<Store> = agents
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| Store::of_agent(&entry.path()))
            .collect();
        stores.sort_by(|a, b| a.sessions.cmp(&b.sessions));
        stores
    }

    /// Where a new session goes: to OpenClaw's first agent, or to the only
    /// other one there is.
    pub fn target(&self) -> Store {
        let state = match &self.place {
            Place::Sessions(dir) => return Store::files_only(dir.clone()),
            Place::State(state) => state,
        };
        let default = state.join("agents").join(DEFAULT_AGENT);
        let mut stores = self.stores();
        if !default.is_dir() && stores.len() == 1 {
            return stores.remove(0);
        }
        Store::of_agent(&default)
    }
}

/// The places one agent has its sessions in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Store {
    /// Where older versions keep a file for each session.
    pub sessions: PathBuf,
    database: Option<PathBuf>,
}

impl Store {
    const fn files_only(sessions: PathBuf) -> Self {
        Self {
            sessions,
            database: None,
        }
    }

    fn of_agent(agent: &Path) -> Self {
        Self {
            sessions: agent.join("sessions"),
            database: Some(agent.join("agent").join("openclaw-agent.sqlite")),
        }
    }

    /// The agent's database, if it has one.
    pub fn database(&self) -> Option<&Path> {
        self.database.as_deref().filter(|path| path.is_file())
    }

    /// OpenClaw's state folder, and the name of the agent in it. `None` for a
    /// plain folder with session files.
    pub fn agent(&self) -> Option<(&Path, &str)> {
        let agent = self.database.as_ref()?.parent()?.parent()?;
        let state = agent.parent()?.parent()?;
        Some((state, agent.file_name()?.to_str()?))
    }

    /// Whether there are files of an older version that OpenClaw would import
    /// into its database: an index, or sessions next to it.
    pub fn has_legacy_files(&self) -> bool {
        std::fs::read_dir(&self.sessions)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .any(|path| {
                path.ends_with("sessions.json") || path.extension() == Some("jsonl".as_ref())
            })
    }

    /// The path of a session in the agent's database, by its ID.
    pub fn find_in_database(&self, session_id: &str) -> Option<PathBuf> {
        let database = self.open_database()?;
        let found = database.find(session_id).ok()??;
        Some(OpenCode::virtual_session_path(&database.path, &found))
    }

    /// The session key that opens a session: the one it is the current session
    /// of.
    pub fn key_of(&self, session_id: &str) -> Option<String> {
        let database = self.open_database()?;
        database
            .conn
            .query_row(
                "SELECT session_key FROM session_nodes WHERE current_session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()
            .ok()?
    }

    /// Open the agent's database. A problem with it is reported here, since it
    /// must not hide the sessions of other agents.
    fn open_database(&self) -> Option<Database> {
        let path = self.database()?;
        Database::open(path)
            .inspect_err(|error| {
                warn!(
                    db = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping an OpenClaw database that casr can't read"
                );
            })
            .ok()
    }

    /// Why casr can't read the sessions in the agent's database, if it can't.
    pub fn problem(&self) -> Option<String> {
        let path = self.database()?;
        let listed = Database::open(path).and_then(|database| {
            database
                .session_ids()
                .with_context(|| format!("failed to read OpenClaw database {}", path.display()))
        });
        listed.err().map(|error| format!("{error:#}"))
    }

    /// The agent's session files.
    fn files(&self) -> impl Iterator<Item = (String, PathBuf)> + use<> {
        walkdir::WalkDir::new(&self.sessions)
            .sort_by_file_name()
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .map(walkdir::DirEntry::into_path)
            .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|path| Some((path.file_stem()?.to_str()?.to_string(), path)))
    }

    /// Every session the user started, with its path. Those in the database
    /// come first, the newest at the top.
    pub fn list(&self) -> Vec<(String, PathBuf)> {
        let mut listed = Vec::new();
        if let Some(database) = self.open_database() {
            match database.session_ids() {
                Ok(ids) => {
                    listed.extend(ids.into_iter().map(|id| {
                        let path = OpenCode::virtual_session_path(&database.path, &id);
                        (id, path)
                    }));
                }
                Err(error) => {
                    warn!(db = %database.path.display(), %error, "could not list OpenClaw sessions");
                }
            }
        }
        let in_database = listed.len();
        let known: HashSet<String> = listed.iter().map(|(id, _)| id.clone()).collect();
        listed.extend(self.files().filter(|(id, _)| !known.contains(id)));
        debug!(
            sessions = %self.sessions.display(),
            in_database,
            in_files = listed.len() - in_database,
            "listed an OpenClaw agent's sessions"
        );
        listed
    }

    /// Find a session by its ID, or the current one of a session key.
    pub fn find(&self, id_or_key: &str) -> Option<PathBuf> {
        if let Some(database) = self.open_database() {
            match database.find(id_or_key) {
                Ok(Some(id)) => {
                    let path = OpenCode::virtual_session_path(&database.path, &id);
                    debug!(path = %path.display(), id_or_key, store = "database", "found OpenClaw session");
                    return Some(path);
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(db = %database.path.display(), %error, "could not search OpenClaw sessions");
                }
            }
        }
        let direct = self.sessions.join(format!("{id_or_key}.jsonl"));
        let path = if direct.is_file() {
            direct
        } else {
            self.files().find(|(id, _)| id == id_or_key)?.1
        };
        debug!(path = %path.display(), id_or_key, store = "file", "found OpenClaw session");
        Some(path)
    }
}

// ---------------------------------------------------------------------------
// The database
// ---------------------------------------------------------------------------

/// An agent's database, opened for reading.
pub(super) struct Database {
    conn: Connection,
    path: PathBuf,
}

/// The entries of a session in the database.
#[derive(Debug, Default)]
pub(super) struct StoredEntries {
    pub entries: Vec<serde_json::Value>,
    /// How many entries are in the database without a readable text.
    pub unreadable: usize,
    /// Why a cold archive could not be read, if one couldn't.
    pub archive_error: Option<String>,
}

impl Database {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = open_db(path)
            .with_context(|| format!("failed to open OpenClaw database {}", path.display()))?;
        let this = Self {
            conn,
            path: path.to_path_buf(),
        };
        for table in ["session_windows", "session_nodes", "transcript_events"] {
            if this
                .has_table(table)
                .with_context(|| format!("failed to read OpenClaw database {}", path.display()))?
            {
                continue;
            }
            let version = this
                .schema_version()
                .map_or_else(|| "unknown".to_string(), |v| v.to_string());
            bail!(
                "{} has no table {table}, so its layout (schema version {version}) is not one casr \
                 knows. casr reads version 14 and later. OpenClaw updates an older database when it \
                 starts",
                path.display()
            );
        }
        trace!(
            db = %path.display(),
            schema_version = this.schema_version(),
            "opened OpenClaw database"
        );
        Ok(this)
    }

    fn has_table(&self, name: &str) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
    }

    fn schema_version(&self) -> Option<i64> {
        self.conn
            .query_row("SELECT max(schema_version) FROM schema_meta", [], |row| {
                row.get(0)
            })
            .ok()
    }

    /// The sessions the user started, the newest first. Subagents are left out,
    /// and so are sessions without a transcript.
    fn session_ids(&self) -> rusqlite::Result<Vec<String>> {
        // Up to schema version 38, a session in cold storage has no rows left
        // in `transcript_events`.
        let archived = if self.has_table("session_transcript_cold_archives")? {
            "OR EXISTS (SELECT 1 FROM session_transcript_cold_archives a
                        WHERE a.session_id = w.session_id)"
        } else {
            ""
        };
        self.conn
            .prepare(&format!(
                "SELECT w.session_id FROM session_windows w
                 WHERE instr(w.session_key, ':subagent:') = 0
                   AND (EXISTS (SELECT 1 FROM transcript_events e
                                WHERE e.session_id = w.session_id) {archived})
                 ORDER BY w.updated_at DESC, w.session_id"
            ))?
            .query_map([], |row| row.get(0))?
            .collect()
    }

    fn find(&self, id_or_key: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT session_id FROM session_windows WHERE session_id = ?1
                 UNION ALL
                 SELECT current_session_id FROM session_nodes WHERE session_key = ?1
                 LIMIT 1",
                [id_or_key],
                |row| row.get(0),
            )
            .optional()
    }

    /// The name of a session: the one the user gave it, or OpenClaw's own.
    /// Only the current session of a key has it.
    pub fn name(&self, session_id: &str) -> SessionName {
        self.conn
            .query_row(
                "SELECT label, display_name FROM session_nodes WHERE current_session_id = ?1",
                [session_id],
                |row| {
                    Ok(SessionName {
                        given: row.get(0)?,
                        generated: row.get(1)?,
                    })
                },
            )
            .optional()
            .unwrap_or_else(|error| {
                debug!(session_id, %error, "no name for the OpenClaw session");
                None
            })
            .unwrap_or_default()
    }

    /// The entries of a session in order, from wherever OpenClaw has them.
    pub fn entries(&self, session_id: &str) -> anyhow::Result<StoredEntries> {
        // Compressed entries came with schema version 23.
        let compressed = self
            .conn
            .prepare("SELECT event_zstd FROM transcript_events LIMIT 0")
            .map_or("NULL", |_| "event_zstd");
        let mut statement = self.conn.prepare(&format!(
            "SELECT seq, event_json, {compressed} FROM transcript_events
             WHERE session_id = ?1 ORDER BY seq"
        ))?;
        // `None` is an entry whose text is somewhere else, or damaged.
        let mut entries: BTreeMap<i64, Option<serde_json::Value>> = BTreeMap::new();
        let mut rows = statement.query([session_id])?;
        let mut from_zstd = 0;
        while let Some(row) = rows.next()? {
            let text: Option<String> = row.get(1)?;
            let packed: Option<Vec<u8>> = row.get(2)?;
            let entry = match (text, packed) {
                (Some(text), _) => serde_json::from_str(&text).ok(),
                (None, Some(packed)) => {
                    from_zstd += 1;
                    zstd::decode_all(packed.as_slice())
                        .ok()
                        .and_then(|text| serde_json::from_slice(&text).ok())
                }
                (None, None) => None,
            };
            entries.insert(row.get(0)?, entry);
        }

        let mut archive_error = None;
        let mut from_archive = 0;
        if entries.is_empty() || entries.values().any(Option::is_none) {
            match self.archived_entries(session_id) {
                Ok(archived) => {
                    from_archive = archived.len();
                    for (seq, entry) in archived {
                        let stored = entries.entry(seq).or_default();
                        if stored.is_none() {
                            *stored = Some(entry);
                        }
                    }
                }
                Err(error) => archive_error = Some(format!("{error:#}")),
            }
        }

        debug!(
            session_id,
            entries = entries.len(),
            from_zstd,
            from_archive,
            archive_error,
            "read the entries of an OpenClaw session"
        );
        let total = entries.len();
        let entries: Vec<serde_json::Value> = entries.into_values().flatten().collect();
        Ok(StoredEntries {
            unreadable: total - entries.len(),
            entries,
            archive_error,
        })
    }

    /// The entries of a session in cold storage, by `seq`.
    fn archived_entries(&self, session_id: &str) -> anyhow::Result<Vec<(i64, serde_json::Value)>> {
        if !self.has_table("session_transcript_cold_archives")? {
            return Ok(Vec::new());
        }
        // The row of a session in several chunks only sums them up.
        let mut archives: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        if self.has_table("session_transcript_cold_archive_chunks")? {
            archives = self.archives(
                "SELECT archive_name, archive_blob FROM session_transcript_cold_archive_chunks
                 WHERE session_id = ?1 ORDER BY chunk_index",
                session_id,
            )?;
        }
        if archives.is_empty() {
            archives = self.archives(
                "SELECT archive_name, archive_blob FROM session_transcript_cold_archives
                 WHERE session_id = ?1",
                session_id,
            )?;
        }

        let mut entries = Vec::new();
        for (name, blob) in archives {
            let packed = match blob {
                Some(blob) => blob,
                None => {
                    let path = self.archive_path(&name)?;
                    std::fs::read(&path)
                        .with_context(|| format!("could not read {}", path.display()))?
                }
            };
            let decoder = zstd::stream::read::Decoder::new(packed.as_slice())
                .with_context(|| format!("could not decompress {name}"))?;
            let mut lines = JsonLines::new(BufReader::new(decoder), Path::new(&name));
            let records: Vec<serde_json::Value> = lines.by_ref().collect();
            if !lines.is_intact() {
                bail!("{name} is damaged");
            }
            for record in records.iter().filter(|r| r["kind"] == "event") {
                let row = &record["row"];
                let entry = row["event_json"]
                    .as_str()
                    .and_then(|text| serde_json::from_str(text).ok());
                if let (Some(seq), Some(entry)) = (row["seq"].as_i64(), entry) {
                    entries.push((seq, entry));
                }
            }
        }
        Ok(entries)
    }

    fn archives(
        &self,
        query: &str,
        session_id: &str,
    ) -> rusqlite::Result<Vec<(String, Option<Vec<u8>>)>> {
        self.conn
            .prepare(query)?
            .query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    /// The path of an archive: `agent/openclaw-agent.sqlite` and
    /// `sessions/cold/` are in the same folder.
    fn archive_path(&self, name: &str) -> anyhow::Result<PathBuf> {
        // The name is from the database. It must not lead anywhere else.
        if Path::new(name).file_name() != Some(name.as_ref()) {
            bail!("the database names an archive {name:?}, which is no file name");
        }
        let agent = self.path.parent().and_then(Path::parent);
        let agent = agent.context("the database is in no agent's folder")?;
        Ok(agent.join("sessions").join("cold").join(name))
    }
}

#[derive(Debug, Default)]
pub(super) struct SessionName {
    /// By the user.
    pub given: Option<String>,
    /// By OpenClaw.
    pub generated: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_home_follows_openclaws_rules_and_casrs() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        // A replaced home, a state folder, a folder for casr, and a profile.
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let files = tmp.path().join("files");
        for dir in [
            home.join(".openclaw"),
            home.join(".openclaw-work"),
            state.join("agents"),
            files.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let resolve = |variables: &[(&str, &Path)]| {
            let found = Home::resolve(
                |name| {
                    let set = variables.iter().find(|(set, _)| *set == name);
                    set.map(|(_, value)| value.to_path_buf())
                },
                &user,
            );
            (found.place, found.chosen_by)
        };
        let at = |dir: PathBuf| Place::State(dir);

        assert_eq!(resolve(&[]), (at(user.join(".openclaw")), None));
        let work = ("OPENCLAW_PROFILE", Path::new("work"));
        let profile = (at(user.join(".openclaw-work")), Some("OPENCLAW_PROFILE"));
        assert_eq!(resolve(&[work]), profile);
        let default = ("OPENCLAW_PROFILE", Path::new("default"));
        assert_eq!(resolve(&[default]), (at(user.join(".openclaw")), None));

        let by_home = Some("OPENCLAW_HOME");
        let named = |dir: &Path| resolve(&[("OPENCLAW_HOME", dir)]);
        assert_eq!(named(&home), (at(home.join(".openclaw")), by_home));
        assert_eq!(named(&state), (at(state.clone()), by_home));
        assert_eq!(named(&files), (Place::Sessions(files.clone()), by_home));
        let both = resolve(&[("OPENCLAW_HOME", &home), work]);
        assert_eq!(both, (at(home.join(".openclaw-work")), by_home));

        let by_state = Some("OPENCLAW_STATE_DIR");
        let wins = resolve(&[
            ("OPENCLAW_HOME", &home),
            ("OPENCLAW_STATE_DIR", Path::new("~/oc")),
        ]);
        assert_eq!(wins, (at(user.join("oc")), by_state));
    }

    #[test]
    fn new_sessions_go_to_the_first_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Home {
            place: Place::State(tmp.path().to_path_buf()),
            chosen_by: None,
        };
        let agents = tmp.path().join("agents");
        let target = || home.target().sessions;
        assert_eq!(target(), agents.join("main/sessions"));
        std::fs::create_dir_all(agents.join("ops")).unwrap();
        assert_eq!(target(), agents.join("ops/sessions"));
        std::fs::create_dir_all(agents.join("dev")).unwrap();
        assert_eq!(target(), agents.join("main/sessions"));
        std::fs::create_dir_all(agents.join("main")).unwrap();
        assert_eq!(target(), agents.join("main/sessions"));
        assert_eq!(home.stores().len(), 3);
        assert_eq!(home.target().agent(), Some((tmp.path(), "main")));
        assert_eq!(Store::files_only(agents).agent(), None);
    }

    #[test]
    fn legacy_files_are_an_index_and_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::of_agent(tmp.path());
        assert!(!store.has_legacy_files());
        let cold = store.sessions.join("cold");
        std::fs::create_dir_all(&cold).unwrap();
        // OpenClaw's import leaves these where they are.
        for name in ["a.jsonl.deleted.1", "sessions.json.bak", "cold/b.jsonl"] {
            std::fs::write(store.sessions.join(name), "").unwrap();
        }
        assert!(!store.has_legacy_files());
        for name in ["sessions.json", "a.trajectory.jsonl", "a.jsonl"] {
            let path = store.sessions.join(name);
            std::fs::write(&path, "").unwrap();
            assert!(store.has_legacy_files(), "{name}");
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn archives_are_only_looked_for_in_their_folder() {
        let database = Database {
            conn: Connection::open_in_memory().unwrap(),
            path: PathBuf::from("/data/agents/main/agent/openclaw-agent.sqlite"),
        };
        let good = database.archive_path("ab.jsonl.zst").unwrap();
        let folder = Path::new("/data/agents/main/sessions/cold");
        assert_eq!(good, folder.join("ab.jsonl.zst"));
        for bad in ["../ab", "/etc/passwd", "a/b", "..", ""] {
            assert!(database.archive_path(bad).is_err(), "{bad:?}");
        }
    }
}
