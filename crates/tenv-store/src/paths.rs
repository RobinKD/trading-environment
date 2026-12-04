//! Where the database lives.
//!
//! Default: `$XDG_DATA_HOME/trading-environment/tenv.db`, falling back to
//! `~/.local/share/trading-environment/tenv.db` when `XDG_DATA_HOME` is unset, empty or relative
//! (the XDG spec says relative paths must be ignored). The app's `--data-dir <DIR>` replaces the
//! directory.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Result, StoreError};

/// Directory name under the XDG data home.
pub const APP_DIR_NAME: &str = "trading-environment";
/// File name of the database inside the data directory.
pub const DB_FILE_NAME: &str = "tenv.db";

/// Why no data directory could be determined.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DataDirError {
    #[error("the data directory must not be empty")]
    Empty,
    #[error("neither XDG_DATA_HOME nor HOME is set to an absolute path; use --data-dir")]
    NoHome,
}

/// Resolves the data directory from an explicit override and the environment values of
/// `XDG_DATA_HOME` and `HOME` (passed in, so this is testable). Does not touch the file system.
pub fn resolve_data_dir(
    override_dir: Option<&Path>,
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, DataDirError> {
    if let Some(dir) = override_dir {
        if dir.as_os_str().is_empty() {
            return Err(DataDirError::Empty);
        }
        return Ok(dir.to_owned());
    }
    let absolute = |v: Option<OsString>| {
        v.map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
    };
    if let Some(xdg) = absolute(xdg_data_home) {
        return Ok(xdg.join(APP_DIR_NAME));
    }
    match absolute(home) {
        Some(home) => Ok(home.join(".local").join("share").join(APP_DIR_NAME)),
        None => Err(DataDirError::NoHome),
    }
}

/// [`resolve_data_dir`] with the process environment.
pub fn data_dir(override_dir: Option<&Path>) -> Result<PathBuf, DataDirError> {
    resolve_data_dir(
        override_dir,
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Creates `dir` (and its parents) if missing; new directories are owner-only (0700) on Unix.
/// Fails if `dir` exists but is not a directory, or (Unix) is writable by group or others.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    let io = |source| StoreError::Io {
        path: dir.to_owned(),
        source,
    };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(io)?;
    let meta = fs::metadata(dir).map_err(io)?;
    if !meta.is_dir() {
        return Err(io(std::io::Error::other("not a directory")));
    }
    // A directory other users can write to lets them plant `tenv.db-wal` (which SQLite replays
    // into the database on open) or swap the database file. New directories are 0700; only an
    // existing (e.g. `--data-dir`) directory can fail this.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(io(std::io::Error::other(
                "the directory is writable by other users; use a private directory \
                 (chmod go-w) or another --data-dir",
            )));
        }
    }
    Ok(())
}

/// Creates the database file with owner-only permissions (0600 on Unix) if it does not exist,
/// and tightens the permissions of an existing one. Refuses anything that is not a regular file,
/// including a symbolic link (which would otherwise make us chmod, and SQLite write to, the
/// link's target).
pub(crate) fn create_private_file(path: &Path) -> Result<()> {
    let io = |source| StoreError::Io {
        path: path.to_owned(),
        source,
    };
    let not_regular = || io(std::io::Error::other("not a regular file"));
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // `symlink_metadata` does not follow links, so a link (even a dangling one) is refused here.
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(not_regular());
        }
    }
    let file = opts.open(path).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata().map_err(io)?;
        // Close the race between the check above and `open`: the path must still be a regular
        // file (not a link) and must be the file we opened.
        let now = fs::symlink_metadata(path).map_err(io)?;
        if !now.is_file() || now.dev() != meta.dev() || now.ino() != meta.ino() {
            return Err(not_regular());
        }
        if meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(io)?;
        }
    }
    drop(file);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    #[test]
    fn data_dir_resolution() {
        assert_eq!(
            resolve_data_dir(None, os("/x/data"), os("/home/u")),
            Ok(PathBuf::from("/x/data/trading-environment"))
        );
        // Unset, empty or relative XDG_DATA_HOME falls back to ~/.local/share.
        for xdg in [None, os(""), os("relative/dir")] {
            assert_eq!(
                resolve_data_dir(None, xdg, os("/home/u")),
                Ok(PathBuf::from("/home/u/.local/share/trading-environment"))
            );
        }
        assert_eq!(
            resolve_data_dir(None, None, None),
            Err(DataDirError::NoHome)
        );
        assert_eq!(
            resolve_data_dir(None, None, os("not/absolute")),
            Err(DataDirError::NoHome)
        );
        // The override wins and is used as given (relative paths are relative to the cwd).
        assert_eq!(
            resolve_data_dir(Some(Path::new("my data")), os("/x"), os("/h")),
            Ok(PathBuf::from("my data"))
        );
        assert_eq!(
            resolve_data_dir(Some(Path::new("")), os("/x"), os("/h")),
            Err(DataDirError::Empty)
        );
    }
}
