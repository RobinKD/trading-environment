//! Opening the database at start-up.

use std::path::{Path, PathBuf};

use tenv_store::{paths, Store, StoreError, DB_FILE_NAME};

/// The opened store, and why the database file is not used if the store is the in-memory
/// fallback.
pub struct OpenedStore {
    pub store: Store,
    pub error: Option<String>,
}

/// Opens `<data dir>/tenv.db`, creating the directory if needed. The data directory is
/// `override_dir` (`--data-dir`) or the XDG default. If the file cannot be used the app runs on
/// an in-memory store and the error is returned for the status bar; only a failure of the
/// in-memory database itself is an error.
pub fn open_store(override_dir: Option<&Path>) -> Result<OpenedStore, StoreError> {
    match open_file_store(override_dir) {
        Ok(store) => Ok(OpenedStore { store, error: None }),
        Err(e) => {
            tracing::error!("{e}; running with an in-memory store");
            Ok(OpenedStore {
                store: Store::open_in_memory()?,
                error: Some(e),
            })
        }
    }
}

/// The database path for `override_dir`.
pub fn db_path(override_dir: Option<&Path>) -> Result<PathBuf, String> {
    let dir = tenv_store::data_dir(override_dir).map_err(|e| format!("no data directory: {e}"))?;
    Ok(dir.join(DB_FILE_NAME))
}

fn open_file_store(override_dir: Option<&Path>) -> Result<Store, String> {
    let path = db_path(override_dir)?;
    if let Some(dir) = path.parent() {
        paths::ensure_dir(dir).map_err(|e| format!("cannot create the data directory: {e}"))?;
    }
    Store::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tenv-app-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_the_data_dir_and_database() {
        let dir = scratch("create").join("nested");
        let opened = open_store(Some(&dir)).unwrap();
        assert!(opened.error.is_none());
        assert_eq!(opened.store.path(), Some(dir.join(DB_FILE_NAME).as_path()));
        assert!(dir.join(DB_FILE_NAME).is_file());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn unusable_data_dir_falls_back_to_memory() {
        let base = scratch("file");
        std::fs::create_dir_all(&base).unwrap();
        // A regular file where the data directory should be.
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let opened = open_store(Some(&blocker)).unwrap();
        assert!(opened.store.path().is_none());
        assert!(opened.error.unwrap().contains("data directory"));
        let opened = open_store(Some(Path::new(""))).unwrap();
        assert!(opened.store.path().is_none());
        assert!(opened.error.is_some());
        let _ = std::fs::remove_dir_all(base);
    }
}
