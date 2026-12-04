//! Saved layouts: named, versioned JSON blobs.
//!
//! The store does not know the layout structure (that belongs to the app); it stores the JSON
//! with a format version chosen by the caller and refuses versions newer than the caller can
//! read. Loading never panics: corrupt, unknown or too-new data is an error the app turns into
//! "fall back to the default layout".

use jiff::Timestamp;
use rusqlite::{params, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::settings::LAST_LAYOUT;
use crate::{validate_name, Result, Store, StoreError};

/// Maximum size of one layout's JSON.
pub const MAX_LAYOUT_BYTES: usize = 1024 * 1024;

/// A saved layout's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutInfo {
    pub name: String,
    pub version: u32,
    pub updated_at: Timestamp,
}

impl Store {
    /// Saves (or replaces) layout `name` as format `version` (must be ≥ 1).
    pub fn save_layout<T: Serialize>(&self, name: &str, version: u32, layout: &T) -> Result<()> {
        let json = serde_json::to_string(layout)?;
        self.save_layout_json(name, version, &json)
    }

    /// Saves (or replaces) layout `name` from already serialized JSON.
    pub fn save_layout_json(&self, name: &str, version: u32, json: &str) -> Result<()> {
        let name = validate_name(name)?;
        if version == 0 {
            return Err(StoreError::UnsupportedLayoutVersion {
                found: 0,
                supported: version,
            });
        }
        if json.len() > MAX_LAYOUT_BYTES {
            return Err(StoreError::LayoutTooLarge(json.len()));
        }
        self.conn().execute(
            "INSERT INTO layouts (name, version, data, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (name) DO UPDATE SET
                version = excluded.version, data = excluded.data, updated_at = excluded.updated_at",
            params![name, version, json, Timestamp::now().as_second()],
        )?;
        Ok(())
    }

    /// The stored format version and JSON of layout `name`.
    pub fn load_layout_json(&self, name: &str) -> Result<Option<(u32, String)>> {
        let row: Option<(i64, String)> = self
            .conn()
            .query_row(
                "SELECT version, data FROM layouts WHERE name = ?1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((version, data)) = row else {
            return Ok(None);
        };
        let version = u32::try_from(version)
            .map_err(|_| StoreError::Corrupt(format!("layout version {version}")))?;
        if data.len() > MAX_LAYOUT_BYTES {
            return Err(StoreError::LayoutTooLarge(data.len()));
        }
        Ok(Some((version, data)))
    }

    /// Loads layout `name` into `T`. Versions 1..=`max_version` are accepted (`T` must read
    /// all of them); anything else, or JSON that does not match `T`, is an error.
    pub fn load_layout<T: DeserializeOwned>(
        &self,
        name: &str,
        max_version: u32,
    ) -> Result<Option<(u32, T)>> {
        let Some((version, json)) = self.load_layout_json(name)? else {
            return Ok(None);
        };
        if version == 0 || version > max_version {
            return Err(StoreError::UnsupportedLayoutVersion {
                found: version,
                supported: max_version,
            });
        }
        Ok(Some((version, serde_json::from_str(&json)?)))
    }

    /// All saved layouts, by name.
    pub fn layouts(&self) -> Result<Vec<LayoutInfo>> {
        let mut stmt = self.conn().prepare(
            "SELECT name, version, updated_at FROM layouts ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|(name, version, at)| LayoutInfo {
                name,
                version: u32::try_from(version).unwrap_or(0),
                updated_at: Timestamp::from_second(at).unwrap_or(Timestamp::UNIX_EPOCH),
            })
            .collect())
    }

    /// Deletes layout `name`. Returns whether it existed. Clears the "last layout" setting if it
    /// named this layout.
    pub fn delete_layout(&self, name: &str) -> Result<bool> {
        let n = self
            .conn()
            .execute("DELETE FROM layouts WHERE name = ?1", params![name])?;
        if self.last_layout()?.as_deref() == Some(name) {
            self.remove_setting(LAST_LAYOUT)?;
        }
        Ok(n > 0)
    }

    /// Name of the layout to reopen at start-up.
    pub fn last_layout(&self) -> Result<Option<String>> {
        self.setting(LAST_LAYOUT)
    }

    /// Remembers `name` as the layout to reopen at start-up.
    pub fn set_last_layout(&self, name: &str) -> Result<()> {
        let name = validate_name(name)?;
        self.set_setting(LAST_LAYOUT, &name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct L {
        charts: Vec<String>,
    }

    #[test]
    fn save_load_list_delete() {
        let s = Store::open_in_memory().unwrap();
        let l = L {
            charts: vec!["AAPL".into()],
        };
        s.save_layout("Main", 1, &l).unwrap();
        assert_eq!(s.load_layout::<L>("Main", 1).unwrap(), Some((1, l)));
        assert_eq!(s.load_layout::<L>("Other", 1).unwrap(), None);
        // Overwrite.
        let l2 = L { charts: vec![] };
        s.save_layout("Main", 1, &l2).unwrap();
        s.save_layout("alpha", 1, &l2).unwrap();
        let names: Vec<String> = s.layouts().unwrap().into_iter().map(|i| i.name).collect();
        assert_eq!(names, ["alpha", "Main"]);
        s.set_last_layout("Main").unwrap();
        assert_eq!(s.last_layout().unwrap().as_deref(), Some("Main"));
        assert!(s.delete_layout("Main").unwrap());
        assert!(!s.delete_layout("Main").unwrap());
        assert_eq!(s.last_layout().unwrap(), None);
        assert!(s.save_layout("", 1, &l2).is_err());
        assert!(s.save_layout("x", 0, &l2).is_err());
    }

    #[test]
    fn bad_layout_data_is_an_error_not_a_panic() {
        let s = Store::open_in_memory().unwrap();
        s.save_layout_json("newer", 7, "{}").unwrap();
        assert!(matches!(
            s.load_layout::<L>("newer", 1),
            Err(StoreError::UnsupportedLayoutVersion {
                found: 7,
                supported: 1
            })
        ));
        s.save_layout_json("corrupt", 1, "{\"charts\": [1, ")
            .unwrap();
        assert!(matches!(
            s.load_layout::<L>("corrupt", 1),
            Err(StoreError::Json(_))
        ));
        s.save_layout_json("wrong", 1, "{\"x\": 1}").unwrap();
        assert!(s.load_layout::<L>("wrong", 1).is_err());
        s.conn()
            .execute(
                "INSERT INTO layouts (name, version, data, updated_at) VALUES ('neg', -1, '{}', 0)",
                [],
            )
            .unwrap();
        assert!(matches!(
            s.load_layout::<L>("neg", 1),
            Err(StoreError::Corrupt(_))
        ));
        let big = format!("\"{}\"", "x".repeat(MAX_LAYOUT_BYTES));
        assert!(matches!(
            s.save_layout_json("big", 1, &big),
            Err(StoreError::LayoutTooLarge(_))
        ));
    }
}
