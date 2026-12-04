//! Key/value settings.

use rusqlite::{params, OptionalExtension};

use crate::{Result, Store, StoreError};

/// Maximum key length (bytes).
pub const MAX_KEY_LEN: usize = 128;
/// Maximum value length (bytes).
pub const MAX_VALUE_LEN: usize = 64 * 1024;

/// Setting: name of the layout to reopen at start-up.
pub const LAST_LAYOUT: &str = "layout.last";

fn check(key: &str, value: Option<&str>) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_LEN {
        return Err(StoreError::InvalidName("setting key is empty or too long"));
    }
    if value.is_some_and(|v| v.len() > MAX_VALUE_LEN) {
        return Err(StoreError::InvalidName("setting value is too long"));
    }
    Ok(())
}

impl Store {
    /// The value of `key`, if set.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        check(key, None)?;
        Ok(self
            .conn()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Sets `key` to `value` (insert or replace).
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        check(key, Some(value))?;
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Removes `key`. Returns whether it was set.
    pub fn remove_setting(&self, key: &str) -> Result<bool> {
        check(key, None)?;
        Ok(self
            .conn()
            .execute("DELETE FROM settings WHERE key = ?1", params![key])?
            > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.setting("a").unwrap(), None);
        s.set_setting("a", "1").unwrap();
        s.set_setting("a", "2").unwrap();
        assert_eq!(s.setting("a").unwrap().as_deref(), Some("2"));
        assert!(s.remove_setting("a").unwrap());
        assert!(!s.remove_setting("a").unwrap());
        assert!(s.set_setting("", "x").is_err());
        assert!(s.set_setting("k", &"x".repeat(MAX_VALUE_LEN + 1)).is_err());
    }
}
