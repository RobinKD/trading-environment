//! The store on disk: directory and file creation, permissions, persistence across reopen, and
//! refusal of a database from a newer app version.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use tenv_core::ContractRef;
use tenv_store::paths::ensure_dir;
use tenv_store::{Store, StoreError, WatchlistItem, DB_FILE_NAME};

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("tenv-store-{tag}-{}-{nanos}", std::process::id()));
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn file_store_persists_and_is_private() {
    let tmp = TempDir::new("persist");
    let dir = tmp.0.join("nested").join("data");
    ensure_dir(&dir).unwrap();
    let db = dir.join(DB_FILE_NAME);
    let list = {
        let mut s = Store::open(&db).unwrap();
        assert_eq!(s.path(), Some(db.as_path()));
        let id = s.create_watchlist("Mine").unwrap();
        s.add_item(
            id,
            &WatchlistItem::Symbol(ContractRef::stock("AAPL", "NASDAQ")),
            None,
        )
        .unwrap();
        s.save_layout_json("Main", 1, "{}").unwrap();
        s.set_last_layout("Main").unwrap();
        id
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&db).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "db file mode {mode:o}");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "data dir mode {mode:o}");
    }
    let s = Store::open(&db).unwrap();
    assert_eq!(s.watchlist(list).unwrap().unwrap().entries.len(), 1);
    assert_eq!(s.last_layout().unwrap().as_deref(), Some("Main"));
    assert_eq!(
        s.load_layout_json("Main").unwrap(),
        Some((1, "{}".to_owned()))
    );
}

#[cfg(unix)]
#[test]
fn loose_permissions_are_tightened() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("perms");
    ensure_dir(&tmp.0).unwrap();
    let db = tmp.0.join(DB_FILE_NAME);
    std::fs::write(&db, b"").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    Store::open(&db).unwrap();
    let mode = std::fs::metadata(&db).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A symlink planted where the database should be must not be followed: following it would
/// chmod the link target and let SQLite write the database into (or over) another file of the
/// user.
#[cfg(unix)]
#[test]
fn symlinked_database_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("symlink");
    ensure_dir(&tmp.0).unwrap();
    let target = tmp.0.join("victim");
    std::fs::write(&target, b"").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let db = tmp.0.join(DB_FILE_NAME);
    std::os::unix::fs::symlink(&target, &db).unwrap();
    assert!(matches!(Store::open(&db), Err(StoreError::Io { .. })));
    let meta = std::fs::metadata(&target).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o644, "target chmodded");
    assert_eq!(meta.len(), 0, "a database was written into the target");
    // A dangling link is refused too (following it would create the target).
    let dangling = tmp.0.join("dangling.db");
    std::os::unix::fs::symlink(tmp.0.join("nowhere"), &dangling).unwrap();
    assert!(Store::open(&dangling).is_err());
    assert!(!tmp.0.join("nowhere").exists());
}

/// Another user who can write into the data directory could plant `tenv.db-wal` (replayed into
/// the database on open) or replace the database file, so such a directory is refused.
#[cfg(unix)]
#[test]
fn data_dir_writable_by_others_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("shared");
    ensure_dir(&tmp.0).unwrap();
    for mode in [0o777, 0o1777, 0o770, 0o702] {
        std::fs::set_permissions(&tmp.0, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(
            matches!(ensure_dir(&tmp.0), Err(StoreError::Io { .. })),
            "mode {mode:o} accepted"
        );
    }
    // Readable by others is the owner's choice (the database file itself stays 0600).
    std::fs::set_permissions(&tmp.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    ensure_dir(&tmp.0).unwrap();
}

#[test]
fn newer_database_is_refused_and_left_alone() {
    let tmp = TempDir::new("newer");
    ensure_dir(&tmp.0).unwrap();
    let db = tmp.0.join(DB_FILE_NAME);
    drop(Store::open(&db).unwrap());
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
    }
    assert!(matches!(
        Store::open(&db),
        Err(StoreError::NewerSchema { found: 99, .. })
    ));
    let c = rusqlite::Connection::open(&db).unwrap();
    let v: i64 = c
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(v, 99);
}

#[test]
fn bad_paths_are_errors() {
    let tmp = TempDir::new("bad");
    ensure_dir(&tmp.0).unwrap();
    // A directory where the database file should be.
    let dir_as_db = tmp.0.join("db-is-a-dir");
    ensure_dir(&dir_as_db).unwrap();
    assert!(matches!(
        Store::open(&dir_as_db),
        Err(StoreError::Io { .. })
    ));
    // A file where the data directory should be.
    let file = tmp.0.join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(ensure_dir(&file).is_err());
    assert!(ensure_dir(&file.join("sub")).is_err());
    // Not a database.
    let junk = tmp.0.join("junk.db");
    std::fs::write(&junk, vec![0x42u8; 4096]).unwrap();
    assert!(Store::open(&junk).is_err());
}
