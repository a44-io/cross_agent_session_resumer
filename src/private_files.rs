//! Creates files and folders that only their owner can open.
//!
//! A conversation can hold anything the agent has seen. The agents keep their
//! sessions private, so casr does the same with what it creates. On Windows,
//! the folder decides about that.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::path::Path;

/// Create a folder and its parents. Those that exist keep their mode.
pub(crate) fn create_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Create a file to write to. Never opens one that exists.
pub(crate) fn create_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Create an empty file if there is none, for SQLite, which has no option for
/// the mode of a new database. Its other files get the mode of this one.
pub(crate) fn ensure_file(path: &Path) -> std::io::Result<()> {
    match create_file(path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        created => created.map(drop),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{metadata, set_permissions};
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_what_is_new_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        set_permissions(tmp.path(), PermissionsExt::from_mode(0o755)).unwrap();
        let folder = tmp.path().join("a/b");
        create_dir(&folder).unwrap();
        create_dir(&folder).unwrap();
        assert_eq!(mode(tmp.path()), 0o755);
        assert_eq!((mode(&tmp.path().join("a")), mode(&folder)), (0o700, 0o700));

        let file = folder.join("file");
        ensure_file(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        std::fs::write(&file, "kept").unwrap();
        set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
        ensure_file(&file).unwrap();
        assert!(create_file(&file).is_err());
        assert_eq!(mode(&file), 0o644);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
        assert!(ensure_file(&folder.join("missing/file")).is_err());
    }
}
