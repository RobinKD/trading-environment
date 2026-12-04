//! Schema migrations, tracked with SQLite's `user_version`.
//!
//! `MIGRATIONS[i]` upgrades the schema from version `i` to `i + 1`. Each runs in its own
//! transaction together with the version bump, so a failed migration leaves the database at the
//! previous version. Migrations are append-only: never edit one that has been released.

use rusqlite::Connection;

use crate::{Result, StoreError};

/// The migrations, oldest first.
pub const MIGRATIONS: &[&str] = &[
    // 0 -> 1: watchlists, layouts, settings, bar cache.
    r#"
    CREATE TABLE settings (
        key   TEXT PRIMARY KEY NOT NULL,
        value TEXT NOT NULL
    ) STRICT;

    CREATE TABLE watchlists (
        id       INTEGER PRIMARY KEY,
        name     TEXT NOT NULL UNIQUE,
        position INTEGER NOT NULL
    ) STRICT;

    -- An item is a symbol (contract JSON) or a section header (label).
    CREATE TABLE watchlist_items (
        id       INTEGER PRIMARY KEY,
        list_id  INTEGER NOT NULL REFERENCES watchlists(id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        kind     TEXT NOT NULL CHECK (kind IN ('symbol', 'section')),
        label    TEXT,
        contract TEXT,
        CHECK ((kind = 'symbol' AND contract IS NOT NULL) OR (kind = 'section' AND label IS NOT NULL))
    ) STRICT;
    CREATE INDEX watchlist_items_by_list ON watchlist_items (list_id, position);

    CREATE TABLE layouts (
        name       TEXT PRIMARY KEY NOT NULL,
        version    INTEGER NOT NULL,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    ) STRICT;

    -- One row per (contract identity, timeframe, RTH flag).
    CREATE TABLE bar_series (
        id           INTEGER PRIMARY KEY,
        contract_key TEXT NOT NULL,
        timeframe    TEXT NOT NULL,
        rth          INTEGER NOT NULL CHECK (rth IN (0, 1)),
        UNIQUE (contract_key, timeframe, rth)
    ) STRICT;

    -- Completed bars; time = bar start in Unix seconds.
    CREATE TABLE bars (
        series_id INTEGER NOT NULL REFERENCES bar_series(id) ON DELETE CASCADE,
        time      INTEGER NOT NULL,
        open      REAL NOT NULL,
        high      REAL NOT NULL,
        low       REAL NOT NULL,
        close     REAL NOT NULL,
        volume    REAL NOT NULL,
        wap       REAL,
        count     INTEGER,
        PRIMARY KEY (series_id, time)
    ) STRICT, WITHOUT ROWID;

    -- Time ranges [start, end) covered by stored responses (Unix seconds), merged so they never
    -- overlap or touch. Bars may be absent inside a range (no session, no trades).
    CREATE TABLE bar_ranges (
        series_id INTEGER NOT NULL REFERENCES bar_series(id) ON DELETE CASCADE,
        start_time INTEGER NOT NULL,
        end_time   INTEGER NOT NULL CHECK (end_time > start_time),
        PRIMARY KEY (series_id, start_time)
    ) STRICT, WITHOUT ROWID;
    "#,
];

/// The schema version this build creates and understands.
pub const LATEST: i64 = MIGRATIONS.len() as i64;

/// The database's `user_version`.
pub fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// Applies all pending migrations. Refuses a database newer than [`LATEST`].
pub fn migrate(conn: &mut Connection) -> Result<()> {
    let current = user_version(conn)?;
    if current > LATEST {
        return Err(StoreError::NewerSchema {
            found: current,
            supported: LATEST,
        });
    }
    if current < 0 {
        return Err(StoreError::Corrupt(format!(
            "negative schema version {current}"
        )));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
        tracing::info!("database schema migrated to version {}", i + 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_from_scratch_and_is_idempotent() {
        let mut c = Connection::open_in_memory().unwrap();
        assert_eq!(user_version(&c).unwrap(), 0);
        migrate(&mut c).unwrap();
        assert_eq!(user_version(&c).unwrap(), LATEST);
        migrate(&mut c).unwrap();
        assert_eq!(user_version(&c).unwrap(), LATEST);
        let tables: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 7);
    }

    #[test]
    fn newer_schema_is_refused_untouched() {
        let mut c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", LATEST + 5).unwrap();
        assert!(matches!(
            migrate(&mut c),
            Err(StoreError::NewerSchema { found, .. }) if found == LATEST + 5
        ));
        assert_eq!(user_version(&c).unwrap(), LATEST + 5);
        c.pragma_update(None, "user_version", -1).unwrap();
        assert!(matches!(migrate(&mut c), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn failed_migration_rolls_back() {
        let mut c = Connection::open_in_memory().unwrap();
        // A conflicting table makes migration 1 fail half-way.
        c.execute_batch("CREATE TABLE layouts (x INTEGER)").unwrap();
        assert!(migrate(&mut c).is_err());
        assert_eq!(user_version(&c).unwrap(), 0);
        let settings: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'settings'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(settings, 0, "partial migration was rolled back");
    }
}
