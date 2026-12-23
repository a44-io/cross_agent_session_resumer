//! Adding sessions to OpenClaw's database through its own import.
//!
//! OpenClaw derives several tables from the entries of a session, so casr never
//! inserts any rows. `openclaw doctor --session-sqlite import` moves the
//! session files of older versions into the database. casr puts the session
//! where such a version would have it, and lets OpenClaw take it from there.
//!
//! What the import does, as of OpenClaw 2026.12.18 (`docs/cli/doctor/` and
//! `docs/gateway/gateway-lock.md` in its package):
//! - It reads `sessions.json` in the agent's `sessions` folder. For one in any
//!   other folder it makes a new database there.
//! - It takes along every other `*.jsonl` in the folder, and moves all of them
//!   into an archive. So casr stays away from a folder that has some.
//! - It only runs while nothing else uses the state folder, such as OpenClaw's
//!   Gateway.
//! - Only a running Gateway can delete a session again.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::debug;

use super::store::Store;
use crate::private_files;
use crate::subprocess::{self, PrivateFile};

/// Overrides how many seconds casr waits for the import.
const TIMEOUT_VAR: &str = "CASR_OPENCLAW_TIMEOUT";
/// An import takes about two seconds. The first start after an update of
/// OpenClaw can take much longer, since it migrates the database.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// OpenClaw renews its lock every few seconds, and takes one for abandoned
/// after this time.
const LOCK_EXPIRY: Duration = Duration::from_secs(90);

const LABEL: &str = "`openclaw doctor --session-sqlite import`";

/// The session key of a session casr adds. OpenClaw makes the same one for a
/// session that is started with an ID.
pub(super) fn session_key(agent: &str, session_id: &str) -> String {
    format!("agent:{agent}:explicit:{session_id}")
}

/// Whether `openclaw` is on `PATH`.
pub(super) fn is_installed() -> bool {
    which::which("openclaw").is_ok()
}

/// What keeps OpenClaw's state folder in use, if something does: the `role` in
/// its lock, which is `gateway` for the Gateway.
pub(super) fn state_owner(state: &Path) -> Option<String> {
    let folders = std::fs::read_dir(state.join("tmp")).ok()?.flatten();
    folders
        .filter(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("openclaw")
        })
        .filter_map(|entry| std::fs::read_dir(entry.path()).ok())
        .flat_map(Iterator::flatten)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "lock"))
        .find_map(|path| {
            // A time in the future is not an old one.
            let age = path.metadata().ok()?.modified().ok()?.elapsed();
            if age.unwrap_or_default() > LOCK_EXPIRY {
                return None;
            }
            let lock: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            debug!(lock = %path.display(), pid = %lock["pid"], role = %lock["role"], "OpenClaw is running");
            Some(lock["role"].as_str().unwrap_or("unknown").to_string())
        })
}

/// OpenClaw's import for one agent.
pub(super) struct Import<'a> {
    pub store: &'a Store,
    pub state: &'a Path,
    pub agent: &'a str,
}

impl Import<'_> {
    /// Say why an import can't work at the moment, if there is a reason.
    pub fn check(&self) -> Result<(), String> {
        if !is_installed() {
            return Err(
                "`openclaw` is not on PATH. This OpenClaw keeps its sessions in a database, and \
                 casr adds to it through OpenClaw's own import"
                    .to_string(),
            );
        }
        if self.store.has_legacy_files() {
            return Err(format!(
                "{} has session files that are not in OpenClaw's database yet, and an import \
                 would take them along. Import them first: `openclaw doctor --session-sqlite \
                 import --session-sqlite-agent {}`",
                self.store.sessions.display(),
                self.agent
            ));
        }
        match state_owner(self.state).as_deref() {
            None => Ok(()),
            Some("gateway") => Err(
                "OpenClaw's Gateway is running, and OpenClaw only imports sessions while it is \
                 stopped. Run `openclaw gateway stop`, convert the session, and start the Gateway \
                 again with `openclaw gateway start`"
                    .to_string(),
            ),
            Some(_) => Err(
                "OpenClaw is running, and only imports sessions while nothing else uses its \
                 state folder. Close it and try again"
                    .to_string(),
            ),
        }
    }

    /// Add a session. `entries` are the lines of its file, and `now` is the
    /// current time in epoch milliseconds. Returns the path of the session in
    /// the database, and a warning if the import had a problem.
    pub fn run(
        &self,
        session_id: &str,
        title: Option<&str>,
        entries: &[Value],
        now: i64,
    ) -> Result<(PathBuf, Option<String>), String> {
        let folder = &self.store.sessions;
        let staging_error =
            |e| format!("could not write the session for OpenClaw to {folder:?}: {e}");
        private_files::create_dir(folder).map_err(staging_error)?;

        let mut lines = String::new();
        for entry in entries {
            lines.push_str(&entry.to_string());
            lines.push('\n');
        }
        let transcript = folder.join(format!("{session_id}.jsonl"));
        let mut row = json!({
            "sessionId": session_id,
            "sessionFile": transcript,
            // By its last message, an old session would be archived when the
            // Gateway starts.
            "updatedAt": now,
        });
        if let Some(title) = title {
            // Not a `label`: OpenClaw wants those to be unique.
            row["displayName"] = title.into();
        }
        let index = json!({ session_key(self.agent, session_id): row });

        // OpenClaw moves both files away. What is still there in the end is
        // deleted, as a Gateway doesn't start while there are any.
        let transcript =
            PrivateFile::create(transcript, lines.as_bytes()).map_err(staging_error)?;
        let index = PrivateFile::create(folder.join("sessions.json"), index.to_string().as_bytes())
            .map_err(staging_error)?;
        debug!(
            transcript = %transcript.path().display(),
            bytes = lines.len(),
            index = %index.path().display(),
            "wrote session files for OpenClaw's import"
        );

        let result = self.run_import(index.path());
        // The report can't tell alone: a command that was stopped may have
        // stored the session before.
        let stored = self.store.find_in_database(session_id);
        debug!(stored = ?stored, "looked for the imported session");
        match (stored, result) {
            (Some(path), result) => Ok((path, result.err())),
            (None, Err(problem)) => Err(problem),
            (None, Ok(())) => Err(format!("{LABEL} did not add the session")),
        }
    }

    fn run_import(&self, index: &Path) -> Result<(), String> {
        let timeout = subprocess::timeout_from_env(TIMEOUT_VAR, DEFAULT_TIMEOUT);
        // ubs:ignore -- `openclaw` from the user's own PATH, run without a shell
        let mut command = Command::new("openclaw");
        command
            .args(["doctor", "--session-sqlite", "import", "--json"])
            .args(["--session-sqlite-agent", self.agent])
            .arg("--session-sqlite-store")
            .arg(index)
            // casr may have found the folder in a way OpenClaw doesn't know.
            .env("OPENCLAW_STATE_DIR", self.state);
        debug!(
            command = ?command.get_args().collect::<Vec<_>>(),
            state = %self.state.display(),
            "running openclaw"
        );
        let started = std::time::Instant::now();
        let output = subprocess::run(&mut command, LABEL, timeout)?;
        debug!(
            status = %output.status,
            elapsed_ms = started.elapsed().as_millis(),
            stdout = %String::from_utf8_lossy(&output.stdout).trim(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "openclaw finished"
        );
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "{LABEL} failed ({}): {}",
            output.status,
            subprocess::failure_reason(&output)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn lock(state: &Path, folder: &str, name: &str, text: &str) -> std::fs::File {
        let folder = state.join("tmp").join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(name), text).unwrap();
        std::fs::File::options()
            .write(true)
            .open(folder.join(name))
            .unwrap()
    }

    #[test]
    fn a_fresh_lock_names_the_owner() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(state_owner(tmp.path()), None);

        // Other folders, other files and damaged locks mean nothing.
        lock(tmp.path(), "other", "gateway.state.lock", "{\"pid\":1}");
        lock(tmp.path(), "openclaw-1000", "notes.json", "{\"pid\":1}");
        lock(tmp.path(), "openclaw-1000", "broken.lock", "{\"pid\"");
        assert_eq!(state_owner(tmp.path()), None);

        // OpenClaw pads its locks with white space.
        let text = "{\"pid\": 1, \"role\": \"gateway\"}\n\t \t\t \n";
        let file = lock(tmp.path(), "openclaw-1000", "gateway.state.lock", text);
        assert_eq!(state_owner(tmp.path()).as_deref(), Some("gateway"));

        let old = SystemTime::now() - LOCK_EXPIRY - Duration::from_secs(5);
        file.set_modified(old).unwrap();
        assert_eq!(state_owner(tmp.path()), None);
    }
}
