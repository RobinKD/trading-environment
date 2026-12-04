//! Local SQLite storage for Trading Environment.
//!
//! One [`Store`] wraps one SQLite database (normally `tenv.db` in the data directory, see
//! [`paths`]) and holds:
//! - **watchlists**: named lists of contracts and section headers ([`watchlist`]),
//! - **layouts**: named, versioned layout blobs plus the "last used" layout ([`layout`]),
//! - **settings**: a key/value table ([`settings`]),
//! - **the bar cache**: completed historical bars per contract/timeframe/RTH flag with the time
//!   ranges they cover, so only missing ranges need to be requested ([`bars`]).
//!
//! The schema is created and upgraded by a `user_version`-based list of migrations
//! ([`migrations`]). A database written by a newer version of the app is refused rather than
//! modified. The store is synchronous and meant to be owned by one thread (the UI thread); every
//! operation is small, and batch writes run in a transaction.
//!
//! The crate has no UI dependency: callers serialize their own layout types.

pub mod bars;
pub mod defaults;
pub mod layout;
pub mod migrations;
pub mod paths;
pub mod ranges;
pub mod settings;
pub mod watchlist;

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub use bars::{forming_cutoff, SeriesKey};
pub use defaults::{default_watchlist, DEFAULT_WATCHLIST_NAME};
pub use layout::{LayoutInfo, MAX_LAYOUT_BYTES};
pub use paths::{data_dir, DataDirError, DB_FILE_NAME};
pub use ranges::TimeRange;
pub use watchlist::{
    ItemId, Watchlist, WatchlistEntry, WatchlistId, WatchlistItem, WatchlistSummary,
};

/// Maximum length of a watchlist, section or layout name (characters).
pub const MAX_NAME_LEN: usize = 64;

/// Errors from the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cannot access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "the database has schema version {found}, newer than this app supports ({supported}); \
         use a newer version of the app or another data directory"
    )]
    NewerSchema { found: i64, supported: i64 },
    #[error("invalid name: {0}")]
    InvalidName(&'static str),
    #[error("a {what} named `{name}` already exists")]
    DuplicateName { what: &'static str, name: String },
    #[error("{0} is already in this watchlist")]
    DuplicateSymbol(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("invalid contract: {0}")]
    InvalidContract(#[from] tenv_core::ContractError),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("layout data has format version {found}; this app reads versions up to {supported}")]
    UnsupportedLayoutVersion { found: u32, supported: u32 },
    #[error("layout data is too large ({0} bytes)")]
    LayoutTooLarge(usize),
    #[error("invalid bar data: {0}")]
    InvalidBars(&'static str),
    #[error("corrupt data in the database: {0}")]
    Corrupt(String),
}

/// Result alias of this crate.
pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// The local database.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    path: Option<PathBuf>,
}

impl Store {
    /// Opens (creating if needed) the database file at `path` and brings its schema up to date.
    ///
    /// On Unix a new file is created with owner-only permissions (0600); an existing file with
    /// group/other permissions is tightened to 0600. The parent directory must exist (see
    /// [`paths::ensure_dir`]).
    pub fn open(path: &Path) -> Result<Self> {
        paths::create_private_file(path)?;
        // NOFOLLOW: SQLite itself also refuses a symlink, in case one was swapped in after the
        // check above.
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let mut store = Self {
            conn,
            path: Some(path.to_owned()),
        };
        store.init(true)?;
        Ok(store)
    }

    /// A private in-memory database (tests, or the fallback when the file cannot be opened).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut store = Self { conn, path: None };
        store.init(false)?;
        Ok(store)
    }

    /// The database file, `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The schema version of the open database.
    pub fn schema_version(&self) -> Result<i64> {
        migrations::user_version(&self.conn)
    }

    fn init(&mut self, file: bool) -> Result<()> {
        self.conn.busy_timeout(Duration::from_secs(5))?;
        self.conn.pragma_update(None, "foreign_keys", true)?;
        if file {
            // WAL: readers never block the writer; NORMAL sync is durable across app crashes
            // (only an OS crash can lose the last transactions) and much faster than FULL.
            let mode: String =
                self.conn
                    .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                tracing::warn!("SQLite journal mode is {mode}, not WAL");
            }
            self.conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        migrations::migrate(&mut self.conn)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// Validates a user-supplied name (list, section, layout): trimmed, non-empty, at most
/// [`MAX_NAME_LEN`] characters, no control characters. Returns the trimmed name.
pub fn validate_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(StoreError::InvalidName("empty"));
    }
    if n.chars().count() > MAX_NAME_LEN {
        return Err(StoreError::InvalidName("too long"));
    }
    if n.chars().any(char::is_control) {
        return Err(StoreError::InvalidName("contains control characters"));
    }
    Ok(n.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated() {
        assert_eq!(validate_name("  Tech  ").unwrap(), "Tech");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name(&"x".repeat(MAX_NAME_LEN + 1)).is_err());
        assert!(validate_name(&"é".repeat(MAX_NAME_LEN)).is_ok());
    }

    #[test]
    fn in_memory_store_is_migrated() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.schema_version().unwrap(), migrations::LATEST);
        assert!(s.path().is_none());
    }
}
