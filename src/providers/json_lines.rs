//! Reading session files that have a JSON value on each line.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Lines};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::Value;
use tracing::debug;

use crate::model::CanonicalSession;

/// The values in a session file, in order.
///
/// A line that is not UTF-8 or not JSON is skipped, as tools can be stopped in
/// the middle of one. It ends where the file can't be read any further, such
/// as on a failing disk: every further attempt would fail as well.
/// [`JsonLines::finish`] tells the user about both.
pub(crate) struct JsonLines<R> {
    lines: Lines<R>,
    path: PathBuf,
    /// The number of the last line, from 1.
    line: usize,
    skipped: usize,
    /// Why the rest of the file can't be read.
    error: Option<std::io::Error>,
}

impl JsonLines<BufReader<File>> {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let file =
            File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        Ok(Self::new(BufReader::new(file), path))
    }
}

impl<R: BufRead> JsonLines<R> {
    /// `path` is only for messages.
    pub fn new(reader: R, path: &Path) -> Self {
        Self {
            lines: reader.lines(),
            path: path.to_path_buf(),
            line: 0,
            skipped: 0,
            error: None,
        }
    }

    /// The number of the line the last value was on.
    pub const fn line(&self) -> usize {
        self.line
    }

    /// Whether everything so far could be read.
    pub const fn is_intact(&self) -> bool {
        self.skipped == 0 && self.error.is_none()
    }

    /// Add what could not be read to the warnings of the session these lines
    /// are. An error if that left no messages.
    pub fn finish(self, mut session: CanonicalSession) -> anyhow::Result<CanonicalSession> {
        session.warn_of_skipped_lines(self.skipped);
        let Some(error) = self.error else {
            return Ok(session);
        };
        if session.messages.is_empty() {
            return Err(error).with_context(|| format!("failed to read {}", self.path.display()));
        }
        session.add_read_warning(format!(
            "The session file could not be read to its end, so the last messages may be missing: \
             {error}."
        ));
        Ok(session)
    }

    fn skip(&mut self, reason: &dyn std::fmt::Display) {
        self.skipped += 1;
        // No warning: if the format of a file is unknown, every reader tries it.
        debug!(path = %self.path.display(), line = self.line, error = %reason, "skipping malformed JSON line");
    }
}

impl<R: BufRead> Iterator for JsonLines<R> {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        while self.error.is_none() {
            let line = self.lines.next()?;
            self.line += 1;
            match line {
                Ok(line) if line.trim().is_empty() => {}
                Ok(line) => match serde_json::from_str(&line) {
                    Ok(value) => return Some(value),
                    Err(error) => self.skip(&error),
                },
                // Not UTF-8.
                Err(error) if error.kind() == ErrorKind::InvalidData => self.skip(&error),
                Err(error) => {
                    debug!(path = %self.path.display(), line = self.line, %error, "stopped reading a session file");
                    self.error = Some(error);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CanonicalMessage, MessageRole, read_warnings_from_metadata};
    use std::io::Read;

    /// Reads `text`, and then fails every time.
    struct Failing<'a>(&'a [u8]);

    impl Read for Failing<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Err(std::io::Error::other("the disk is gone"));
            }
            self.0.read(buf)
        }
    }

    fn session(messages: usize) -> CanonicalSession {
        let message = CanonicalMessage {
            idx: 0,
            role: MessageRole::User,
            content: "Hi".to_string(),
            timestamp: None,
            author: None,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            extra: Value::Null,
        };
        CanonicalSession {
            session_id: "s".to_string(),
            provider_slug: "test".to_string(),
            workspace: None,
            title: None,
            started_at: None,
            ended_at: None,
            messages: vec![message; messages],
            metadata: Value::Null,
            source_path: PathBuf::from("/s"),
            model_name: None,
        }
    }

    #[test]
    fn unreadable_lines_are_skipped_and_counted() {
        let text = b"1\n\n \xff\xfe\n{\"cut\": \n 2 \r\n3";
        let mut lines = JsonLines::new(&text[..], Path::new("/s"));
        assert_eq!(lines.next(), Some(1.into()));
        assert!(lines.is_intact());
        assert_eq!(lines.next(), Some(2.into()));
        assert_eq!(lines.line(), 5);
        assert_eq!(lines.next(), Some(3.into()));
        assert_eq!(lines.next(), None);
        assert!(!lines.is_intact());
        // Without messages the pipeline has its own error.
        let session = lines.finish(session(0)).unwrap();
        let warnings = read_warnings_from_metadata(&session.metadata);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("Skipped 2 line(s)"), "{warnings:?}");
    }

    #[test]
    fn it_ends_where_the_file_does_not_go_on() {
        let read = || {
            let reader = BufReader::new(Failing(b"1\n2\n{\"half"));
            let mut lines = JsonLines::new(reader, Path::new("/s"));
            assert_eq!(lines.by_ref().collect::<Vec<_>>(), [1, 2]);
            assert_eq!(lines.next(), None);
            assert!(!lines.is_intact());
            lines
        };
        let kept = read().finish(session(1)).unwrap();
        let warnings = read_warnings_from_metadata(&kept.metadata);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("the disk is gone"), "{warnings:?}");

        let error = format!("{:#}", read().finish(session(0)).unwrap_err());
        assert_eq!(error, "failed to read /s: the disk is gone");
    }
}
