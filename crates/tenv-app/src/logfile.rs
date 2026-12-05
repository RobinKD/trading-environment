//! Opening the `--log-tws` file.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Opens `path` for appending, creating it readable and writable by the user only.
///
/// On Unix the log may hold contract and connection details, so an existing file is accepted
/// only if it is a regular file owned by the user, and it is made private (`0600`) too: a
/// symbolic link is refused (another user could point it at one of the user's files), and so is
/// a file the user does not own (its owner could read the log), a FIFO or a device.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        // O_NONBLOCK: opening a FIFO without a reader fails instead of blocking start-up.
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(path).map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                io::Error::other("is a symbolic link")
            } else {
                e
            }
        })?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        // Fails for a file owned by another user.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| io::Error::new(e.kind(), format!("cannot make it private: {e}")))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        options.open(path)
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tenv-logfile-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_private_file_and_appends() {
        let dir = temp_dir("new");
        let path = dir.join("tws.log");
        open_private_append(&path)
            .unwrap()
            .write_all(b"a\n")
            .unwrap();
        open_private_append(&path)
            .unwrap()
            .write_all(b"b\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn existing_world_readable_file_is_made_private() {
        let dir = temp_dir("existing");
        let path = dir.join("tws.log");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_private_append(&path)
            .unwrap()
            .write_all(b"new\n")
            .unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\nnew\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn symlinks_and_non_files_are_refused() {
        let dir = temp_dir("links");
        let target = dir.join("victim");
        std::fs::write(&target, "keep\n").unwrap();
        let link = dir.join("tws.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_private_append(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
        // A dangling link is not followed to create its target either.
        let dangling = dir.join("dangling.log");
        std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
        assert!(open_private_append(&dangling).is_err());
        assert!(!dir.join("missing").exists());
        assert!(open_private_append(&dir).is_err(), "a directory");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
