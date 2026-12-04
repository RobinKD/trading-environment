//! Watchlists: named, ordered lists of contracts and section headers.
//!
//! Contracts are stored as JSON of the full [`ContractRef`], so a symbol keeps its exchange,
//! currency, expiry and conId. Items whose stored contract no longer parses or validates are
//! skipped with a warning when a list is read (never a panic or a failed load).

use rusqlite::{params, OptionalExtension, Transaction};
use tenv_core::{ContractKey, ContractRef};

use crate::{validate_name, Result, Store, StoreError};

/// Row id of a watchlist.
pub type WatchlistId = i64;
/// Row id of a watchlist item.
pub type ItemId = i64;

/// Maximum number of watchlists.
pub const MAX_WATCHLISTS: usize = 100;
/// Maximum number of items (symbols and sections) per watchlist.
pub const MAX_ITEMS: usize = 500;

/// One entry of a watchlist.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchlistItem {
    Symbol(ContractRef),
    /// A section header, e.g. "Tech".
    Section(String),
}

/// A stored item with its id.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchlistEntry {
    pub id: ItemId,
    pub item: WatchlistItem,
}

/// Id and name of a watchlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistSummary {
    pub id: WatchlistId,
    pub name: String,
}

/// A watchlist with its items in order.
#[derive(Debug, Clone, PartialEq)]
pub struct Watchlist {
    pub id: WatchlistId,
    pub name: String,
    pub entries: Vec<WatchlistEntry>,
}

impl Watchlist {
    /// The contracts of the list, in order.
    pub fn contracts(&self) -> impl Iterator<Item = &ContractRef> {
        self.entries.iter().filter_map(|e| match &e.item {
            WatchlistItem::Symbol(c) => Some(c),
            WatchlistItem::Section(_) => None,
        })
    }
}

/// Item ids of `list` in position order.
fn item_ids(tx: &Transaction<'_>, list: WatchlistId) -> Result<Vec<ItemId>> {
    let mut stmt =
        tx.prepare("SELECT id FROM watchlist_items WHERE list_id = ?1 ORDER BY position, id")?;
    let ids = stmt
        .query_map(params![list], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<ItemId>>>()?;
    Ok(ids)
}

/// Writes positions 0..n for `ids`.
fn renumber(tx: &Transaction<'_>, ids: &[ItemId]) -> Result<()> {
    let mut stmt = tx.prepare("UPDATE watchlist_items SET position = ?1 WHERE id = ?2")?;
    for (pos, id) in ids.iter().enumerate() {
        stmt.execute(params![pos as i64, id])?;
    }
    Ok(())
}

fn list_exists(tx: &Transaction<'_>, list: WatchlistId) -> Result<bool> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM watchlists WHERE id = ?1",
            params![list],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn name_taken(tx: &Transaction<'_>, name: &str, except: Option<WatchlistId>) -> Result<bool> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM watchlists WHERE lower(name) = lower(?1) AND id IS NOT ?2",
            params![name, except],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Parses a stored item row; `None` (with a warning) for corrupt data.
fn parse_item(
    id: ItemId,
    kind: &str,
    label: Option<String>,
    contract: Option<String>,
) -> Option<WatchlistItem> {
    match (kind, label, contract) {
        ("section", Some(label), _) => match validate_name(&label) {
            Ok(l) => Some(WatchlistItem::Section(l)),
            Err(e) => {
                tracing::warn!("skipping watchlist section {id}: {e}");
                None
            }
        },
        ("symbol", _, Some(json)) => match serde_json::from_str::<ContractRef>(&json) {
            Ok(c) => match c.validate() {
                Ok(()) => Some(WatchlistItem::Symbol(c)),
                Err(e) => {
                    tracing::warn!("skipping watchlist item {id}: {e}");
                    None
                }
            },
            Err(e) => {
                tracing::warn!("skipping watchlist item {id}: {e}");
                None
            }
        },
        _ => {
            tracing::warn!("skipping malformed watchlist item {id}");
            None
        }
    }
}

/// Validates an item and returns its (kind, label, contract JSON) columns.
fn encode(item: &WatchlistItem) -> Result<(&'static str, Option<String>, Option<String>)> {
    match item {
        WatchlistItem::Section(name) => Ok(("section", Some(validate_name(name)?), None)),
        WatchlistItem::Symbol(c) => {
            c.validate()?;
            Ok(("symbol", None, Some(serde_json::to_string(c)?)))
        }
    }
}

/// Contract keys already in `list`.
fn keys_in(tx: &Transaction<'_>, list: WatchlistId) -> Result<Vec<ContractKey>> {
    let mut stmt =
        tx.prepare("SELECT contract FROM watchlist_items WHERE list_id = ?1 AND kind = 'symbol'")?;
    let jsons = stmt
        .query_map(params![list], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jsons
        .iter()
        .filter_map(|j| serde_json::from_str::<ContractRef>(j).ok())
        .map(|c| c.key())
        .collect())
}

impl Store {
    /// All watchlists, in display order.
    pub fn watchlists(&self) -> Result<Vec<WatchlistSummary>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT id, name FROM watchlists ORDER BY position, id LIMIT ?1")?;
        let rows = stmt
            .query_map(params![MAX_WATCHLISTS as i64], |r| {
                Ok(WatchlistSummary {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// A watchlist with its items, `None` if it does not exist.
    pub fn watchlist(&self, id: WatchlistId) -> Result<Option<Watchlist>> {
        let name: Option<String> = self
            .conn()
            .query_row(
                "SELECT name FROM watchlists WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(name) = name else {
            return Ok(None);
        };
        // LIMIT: a damaged or edited database may hold more rows than `add_items` allows; every
        // symbol row becomes a market-data subscription, so never read more than MAX_ITEMS.
        let mut stmt = self.conn().prepare(
            "SELECT id, kind, label, contract FROM watchlist_items
             WHERE list_id = ?1 ORDER BY position, id LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![id, MAX_ITEMS as i64], |r| {
                Ok((
                    r.get::<_, ItemId>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let entries = rows
            .into_iter()
            .filter_map(|(item_id, kind, label, contract)| {
                parse_item(item_id, &kind, label, contract)
                    .map(|item| WatchlistEntry { id: item_id, item })
            })
            .collect();
        Ok(Some(Watchlist { id, name, entries }))
    }

    /// Creates an empty watchlist named `name` (unique, case-insensitive) at the end.
    pub fn create_watchlist(&mut self, name: &str) -> Result<WatchlistId> {
        let name = validate_name(name)?;
        let tx = self.conn_mut().transaction()?;
        let count: i64 = tx.query_row("SELECT count(*) FROM watchlists", [], |r| r.get(0))?;
        if count as usize >= MAX_WATCHLISTS {
            return Err(StoreError::InvalidName("too many watchlists"));
        }
        if name_taken(&tx, &name, None)? {
            return Err(StoreError::DuplicateName {
                what: "watchlist",
                name,
            });
        }
        let pos: i64 = tx.query_row(
            "SELECT coalesce(max(position) + 1, 0) FROM watchlists",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO watchlists (name, position) VALUES (?1, ?2)",
            params![name, pos],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Renames a watchlist.
    pub fn rename_watchlist(&mut self, id: WatchlistId, name: &str) -> Result<()> {
        let name = validate_name(name)?;
        let tx = self.conn_mut().transaction()?;
        if !list_exists(&tx, id)? {
            return Err(StoreError::NotFound("watchlist"));
        }
        if name_taken(&tx, &name, Some(id))? {
            return Err(StoreError::DuplicateName {
                what: "watchlist",
                name,
            });
        }
        tx.execute(
            "UPDATE watchlists SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes a watchlist and its items.
    pub fn delete_watchlist(&mut self, id: WatchlistId) -> Result<()> {
        let n = self
            .conn()
            .execute("DELETE FROM watchlists WHERE id = ?1", params![id])?;
        if n == 0 {
            return Err(StoreError::NotFound("watchlist"));
        }
        Ok(())
    }

    /// Inserts `item` at `index` (clamped; `None` = at the end). A contract already in the list
    /// (same [`ContractRef::key`]) is refused.
    pub fn add_item(
        &mut self,
        list: WatchlistId,
        item: &WatchlistItem,
        index: Option<usize>,
    ) -> Result<ItemId> {
        let ids = self.add_items(list, std::slice::from_ref(item), index)?;
        ids.into_iter()
            .next()
            .ok_or(StoreError::Corrupt("item not inserted".into()))
    }

    /// Inserts several items in one transaction, starting at `index` (clamped; `None` = at the
    /// end). Fails as a whole if any item is invalid or a duplicate.
    pub fn add_items(
        &mut self,
        list: WatchlistId,
        items: &[WatchlistItem],
        index: Option<usize>,
    ) -> Result<Vec<ItemId>> {
        let tx = self.conn_mut().transaction()?;
        if !list_exists(&tx, list)? {
            return Err(StoreError::NotFound("watchlist"));
        }
        let mut ids = item_ids(&tx, list)?;
        if ids.len() + items.len() > MAX_ITEMS {
            return Err(StoreError::InvalidName("watchlist is full"));
        }
        let mut keys = keys_in(&tx, list)?;
        let mut new_ids = Vec::with_capacity(items.len());
        {
            let mut stmt = tx.prepare(
                "INSERT INTO watchlist_items (list_id, position, kind, label, contract)
                 VALUES (?1, 0, ?2, ?3, ?4)",
            )?;
            for item in items {
                if let WatchlistItem::Symbol(c) = item {
                    let k = c.key();
                    if keys.contains(&k) {
                        return Err(StoreError::DuplicateSymbol(c.display_name()));
                    }
                    keys.push(k);
                }
                let (kind, label, contract) = encode(item)?;
                stmt.execute(params![list, kind, label, contract])?;
                new_ids.push(tx.last_insert_rowid());
            }
        }
        let at = index.unwrap_or(ids.len()).min(ids.len());
        ids.splice(at..at, new_ids.iter().copied());
        renumber(&tx, &ids)?;
        tx.commit()?;
        Ok(new_ids)
    }

    /// Removes an item.
    pub fn remove_item(&mut self, item: ItemId) -> Result<()> {
        let n = self
            .conn()
            .execute("DELETE FROM watchlist_items WHERE id = ?1", params![item])?;
        if n == 0 {
            return Err(StoreError::NotFound("watchlist item"));
        }
        Ok(())
    }

    /// Moves an item to position `to` (clamped) within its list.
    pub fn move_item(&mut self, item: ItemId, to: usize) -> Result<()> {
        let tx = self.conn_mut().transaction()?;
        let list: Option<WatchlistId> = tx
            .query_row(
                "SELECT list_id FROM watchlist_items WHERE id = ?1",
                params![item],
                |r| r.get(0),
            )
            .optional()?;
        let list = list.ok_or(StoreError::NotFound("watchlist item"))?;
        let mut ids = item_ids(&tx, list)?;
        ids.retain(|i| *i != item);
        let to = to.min(ids.len());
        ids.insert(to, item);
        renumber(&tx, &ids)?;
        tx.commit()?;
        Ok(())
    }

    /// Renames a section header.
    pub fn rename_section(&mut self, item: ItemId, name: &str) -> Result<()> {
        let name = validate_name(name)?;
        let n = self.conn().execute(
            "UPDATE watchlist_items SET label = ?1 WHERE id = ?2 AND kind = 'section'",
            params![name, item],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound("section"));
        }
        Ok(())
    }

    /// Creates the default watchlist ([`crate::default_watchlist`]) if the store has no
    /// watchlist at all. Returns its id when created, `None` if lists already existed. Running
    /// it again is a no-op.
    pub fn seed_default_watchlist(&mut self) -> Result<Option<WatchlistId>> {
        if !self.watchlists()?.is_empty() {
            return Ok(None);
        }
        let id = self.create_watchlist(crate::DEFAULT_WATCHLIST_NAME)?;
        self.add_items(id, &crate::default_watchlist(), None)?;
        Ok(Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::open_in_memory().unwrap()
    }

    fn sym(s: &str) -> WatchlistItem {
        WatchlistItem::Symbol(ContractRef::stock(s, "NASDAQ"))
    }

    fn labels(w: &Watchlist) -> Vec<String> {
        w.entries
            .iter()
            .map(|e| match &e.item {
                WatchlistItem::Symbol(c) => c.symbol.clone(),
                WatchlistItem::Section(s) => format!("[{s}]"),
            })
            .collect()
    }

    #[test]
    fn list_crud() {
        let mut s = store();
        let a = s.create_watchlist("Tech").unwrap();
        let b = s.create_watchlist(" Energy ").unwrap();
        assert_eq!(
            s.watchlists().unwrap(),
            vec![
                WatchlistSummary {
                    id: a,
                    name: "Tech".into()
                },
                WatchlistSummary {
                    id: b,
                    name: "Energy".into()
                }
            ]
        );
        assert!(matches!(
            s.create_watchlist("tech"),
            Err(StoreError::DuplicateName { .. })
        ));
        assert!(s.create_watchlist("").is_err());
        s.rename_watchlist(a, "Growth").unwrap();
        s.rename_watchlist(a, "growth").unwrap(); // same list, case change is fine
        assert!(matches!(
            s.rename_watchlist(b, "GROWTH"),
            Err(StoreError::DuplicateName { .. })
        ));
        assert!(matches!(
            s.rename_watchlist(999, "x"),
            Err(StoreError::NotFound(_))
        ));
        s.add_item(a, &sym("AAPL"), None).unwrap();
        s.delete_watchlist(a).unwrap();
        assert!(s.watchlist(a).unwrap().is_none());
        assert!(matches!(
            s.delete_watchlist(a),
            Err(StoreError::NotFound(_))
        ));
        // Items were deleted with the list.
        let n: i64 = s
            .conn()
            .query_row("SELECT count(*) FROM watchlist_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn items_add_move_remove_rename() {
        let mut s = store();
        let l = s.create_watchlist("L").unwrap();
        let sec = s
            .add_item(l, &WatchlistItem::Section("Tech".into()), None)
            .unwrap();
        let aapl = s.add_item(l, &sym("AAPL"), None).unwrap();
        s.add_item(l, &sym("MSFT"), None).unwrap();
        s.add_item(l, &sym("NVDA"), Some(1)).unwrap();
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(labels(&w), ["[Tech]", "NVDA", "AAPL", "MSFT"]);
        assert!(matches!(
            s.add_item(l, &sym("aapl"), None),
            Err(StoreError::DuplicateSymbol(_))
        ));
        s.move_item(aapl, 0).unwrap();
        s.move_item(sec, 99).unwrap();
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(labels(&w), ["AAPL", "NVDA", "MSFT", "[Tech]"]);
        s.rename_section(sec, "Semis").unwrap();
        assert!(matches!(
            s.rename_section(aapl, "x"),
            Err(StoreError::NotFound(_))
        ));
        s.remove_item(aapl).unwrap();
        assert!(s.remove_item(aapl).is_err());
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(labels(&w), ["NVDA", "MSFT", "[Semis]"]);
        assert_eq!(w.contracts().count(), 2);
        // Invalid items are refused, and a failing batch inserts nothing.
        let bad = WatchlistItem::Symbol(ContractRef::stock("", "NASDAQ"));
        assert!(s.add_item(l, &bad, None).is_err());
        assert!(s.add_items(l, &[sym("AMD"), bad], None).is_err());
        assert_eq!(s.watchlist(l).unwrap().unwrap().entries.len(), 3);
        assert!(matches!(
            s.add_item(999, &sym("X"), None),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn full_contract_is_kept() {
        let mut s = store();
        let l = s.create_watchlist("Futures").unwrap();
        let mut es = ContractRef::future("ES", "CME", "202612", "50").unwrap();
        es.local_symbol = Some("ESZ6".into());
        es.con_id = Some(495512563);
        s.add_item(l, &WatchlistItem::Symbol(es.clone()), None)
            .unwrap();
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(w.entries[0].item, WatchlistItem::Symbol(es));
    }

    #[test]
    fn corrupt_items_are_skipped() {
        let mut s = store();
        let l = s.create_watchlist("L").unwrap();
        s.add_item(l, &sym("AAPL"), None).unwrap();
        for (kind, label, contract) in [
            ("symbol", None, Some("{not json")),
            (
                "symbol",
                None,
                Some(
                    r#"{"sec_type":"Stock","symbol":"","exchange":"SMART","primary_exchange":null,"currency":"USD","expiry":null,"multiplier":null,"local_symbol":null,"con_id":null}"#,
                ),
            ),
            ("section", Some("bad\u{1}name"), None),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO watchlist_items (list_id, position, kind, label, contract)
                     VALUES (?1, 9, ?2, ?3, ?4)",
                    params![l, kind, label, contract],
                )
                .unwrap();
        }
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(labels(&w), ["AAPL"]);
    }

    #[test]
    fn reads_are_bounded_even_if_the_database_is_not() {
        let mut s = store();
        let l = s.create_watchlist("L").unwrap();
        s.conn()
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {})
                 INSERT INTO watchlist_items (list_id, position, kind, label)
                 SELECT {l}, i, 'section', 'S' || i FROM n;
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {})
                 INSERT INTO watchlists (name, position) SELECT 'W' || i, i + 1 FROM n;",
                MAX_ITEMS * 4,
                MAX_WATCHLISTS * 4,
            ))
            .unwrap();
        let w = s.watchlist(l).unwrap().unwrap();
        assert_eq!(w.entries.len(), MAX_ITEMS);
        assert_eq!(labels(&w)[0], "[S0]");
        assert_eq!(s.watchlists().unwrap().len(), MAX_WATCHLISTS);
        assert_eq!(s.watchlists().unwrap()[0].id, l);
    }

    #[test]
    fn seeding_is_idempotent() {
        let mut s = store();
        let id = s.seed_default_watchlist().unwrap().unwrap();
        assert_eq!(s.seed_default_watchlist().unwrap(), None);
        assert_eq!(s.watchlists().unwrap().len(), 1);
        let w = s.watchlist(id).unwrap().unwrap();
        assert_eq!(w.name, crate::DEFAULT_WATCHLIST_NAME);
        assert_eq!(w.entries.len(), crate::default_watchlist().len());
        // A store that already has (other) lists is left alone.
        let mut s = store();
        s.create_watchlist("Mine").unwrap();
        assert_eq!(s.seed_default_watchlist().unwrap(), None);
        assert_eq!(s.watchlists().unwrap().len(), 1);
    }

    #[test]
    fn limits() {
        let mut s = store();
        let l = s.create_watchlist("Big").unwrap();
        let items: Vec<WatchlistItem> = (0..MAX_ITEMS)
            .map(|i| WatchlistItem::Section(format!("S{i}")))
            .collect();
        s.add_items(l, &items, None).unwrap();
        assert!(s
            .add_item(l, &WatchlistItem::Section("one more".into()), None)
            .is_err());
    }
}
