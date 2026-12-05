//! A watchlist panel: one stored watchlist with live quotes.
//!
//! This file holds the logic (rows, quote subscriptions, sorting, event handling), tested
//! without a window; the egui view lives in [`crate::watchlist_ui`]. Changes to the stored list
//! (add, remove, rename, ...) are queued as [`WatchlistAction`]s and carried out by
//! [`crate::state::AppState::process_watchlist_actions`] against the store, which then reloads
//! every panel showing that list.
//!
//! Every symbol row holds its own quote subscription (one request id per row). The backend's
//! ref-counted line registry makes rows of the same contract in several panels share one
//! market-data line, so line usage is counted once per contract.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tenv_core::{
    Command, ContractDescription, ContractKey, ContractRef, Event, MarketDataType, Quote, RequestId,
};
use tenv_store::{ItemId, Watchlist, WatchlistId, WatchlistItem};

use crate::linking::LinkGroup;
use crate::panel::{best_match, PanelId, MAX_SYMBOL_INPUT};
use crate::sink::CommandSink;

/// A sortable column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Column {
    Symbol,
    Last,
    Change,
    ChangePct,
    Volume,
}

impl Column {
    pub const ALL: [Column; 5] = [
        Column::Symbol,
        Column::Last,
        Column::Change,
        Column::ChangePct,
        Column::Volume,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Column::Symbol => "Symbol",
            Column::Last => "Last",
            Column::Change => "Chg",
            Column::ChangePct => "Chg%",
            Column::Volume => "Volume",
        }
    }
}

/// Row order: the stored order with sections, or a flat list sorted by a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SortState {
    #[default]
    Manual,
    By {
        column: Column,
        descending: bool,
    },
}

impl SortState {
    /// The next state when the header of `column` is clicked: ascending, then descending, then
    /// back to the manual order (with sections).
    pub fn clicked(self, column: Column) -> SortState {
        match self {
            SortState::By {
                column: c,
                descending: false,
            } if c == column => SortState::By {
                column,
                descending: true,
            },
            SortState::By {
                column: c,
                descending: true,
            } if c == column => SortState::Manual,
            _ => SortState::By {
                column,
                descending: false,
            },
        }
    }
}

/// A symbol row's live state.
#[derive(Debug, Clone, PartialEq)]
pub struct SymbolRow {
    pub contract: ContractRef,
    pub quote: Quote,
    pub req: Option<RequestId>,
    pub market_data_type: Option<MarketDataType>,
    pub error: Option<String>,
}

/// One row.
#[derive(Debug, Clone, PartialEq)]
pub enum RowKind {
    Section(String),
    Symbol(Box<SymbolRow>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub item: ItemId,
    pub kind: RowKind,
}

impl Row {
    pub fn symbol(&self) -> Option<&SymbolRow> {
        match &self.kind {
            RowKind::Symbol(s) => Some(s),
            RowKind::Section(_) => None,
        }
    }
}

/// A change to the stored watchlist (or a row click), executed by the app state.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchlistAction {
    SelectList(WatchlistId),
    CreateList(String),
    RenameList(String),
    DeleteList,
    AddSymbol(ContractRef),
    AddSection(String),
    RenameSection(ItemId, String),
    RemoveItem(ItemId),
    MoveItem(ItemId, usize),
    /// Load the contract into the linked chart(s).
    Open(ContractRef),
}

impl WatchlistAction {
    /// Whether the action deletes something, so the user must confirm it first (see
    /// [`crate::confirm`]).
    pub fn needs_confirmation(&self) -> bool {
        matches!(
            self,
            WatchlistAction::DeleteList | WatchlistAction::RemoveItem(_)
        )
    }
}

/// An inline text prompt of the watchlist panel (deletions are confirmed in a modal dialog
/// instead, see [`crate::confirm`]).
#[derive(Debug, Clone, PartialEq)]
pub enum EditPrompt {
    NewList(String),
    RenameList(String),
    AddSection(String),
    RenameSection(ItemId, String),
}

/// Symbol field state for adding symbols.
#[derive(Debug, Default)]
pub struct AddSearch {
    pub text: String,
    pub request: Option<RequestId>,
    pub results: Vec<ContractDescription>,
    pub open: bool,
    /// Add the best match when the results of `request` arrive (Enter pressed).
    pub resolve: bool,
}

/// Values compared when sorting by a column; `None` sorts last.
fn sort_key(row: &SymbolRow, column: Column) -> Option<f64> {
    match column {
        Column::Symbol => None,
        Column::Last => row.quote.last,
        Column::Change => row.quote.change(),
        Column::ChangePct => row.quote.change_pct(),
        Column::Volume => row.quote.volume,
    }
}

/// Indices of `rows` in display order. Manual: all rows (sections included) in stored order.
/// Sorted: symbol rows only, missing values last in either direction, ties in stored order.
///
/// Runs every frame, so each row's sort key is computed once (not once per comparison: the
/// symbol column would otherwise build and upper-case two names per comparison).
pub fn display_order(rows: &[Row], sort: SortState) -> Vec<usize> {
    let SortState::By { column, descending } = sort else {
        return (0..rows.len()).collect();
    };
    let directed = |o: Ordering| if descending { o.reverse() } else { o };
    let symbols = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.symbol().map(|s| (i, s)));
    if column == Column::Symbol {
        let mut keyed: Vec<(String, usize)> = symbols
            .map(|(i, s)| {
                let mut name = s.contract.display_name();
                name.make_ascii_uppercase();
                (name, i)
            })
            .collect();
        keyed.sort_by(|(na, a), (nb, b)| directed(na.cmp(nb)).then(a.cmp(b)));
        return keyed.into_iter().map(|(_, i)| i).collect();
    }
    let mut keyed: Vec<(Option<f64>, usize)> =
        symbols.map(|(i, s)| (sort_key(s, column), i)).collect();
    keyed.sort_by(|(ka, a), (kb, b)| {
        let ord = match (ka, kb) {
            (Some(x), Some(y)) => directed(x.total_cmp(y)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        ord.then(a.cmp(b))
    });
    keyed.into_iter().map(|(_, i)| i).collect()
}

/// A watchlist panel.
#[derive(Debug)]
pub struct WatchlistPanel {
    id: PanelId,
    list: Option<WatchlistId>,
    name: String,
    rows: Vec<Row>,
    /// Quote request -> row index.
    subs: HashMap<RequestId, usize>,
    link: LinkGroup,
    sort: SortState,
    selected: Option<ItemId>,
    connected: bool,
    /// Last error of a store operation or the symbol search.
    status: Option<String>,
    pub(crate) search: AddSearch,
    pub(crate) prompt: Option<EditPrompt>,
    actions: Vec<WatchlistAction>,
}

impl WatchlistPanel {
    pub fn new(id: PanelId) -> Self {
        Self {
            id,
            list: None,
            name: String::new(),
            rows: Vec::new(),
            subs: HashMap::new(),
            link: LinkGroup::None,
            sort: SortState::Manual,
            selected: None,
            connected: false,
            status: None,
            search: AddSearch::default(),
            prompt: None,
            actions: Vec::new(),
        }
    }

    pub fn id(&self) -> PanelId {
        self.id
    }

    /// The stored list shown, if any.
    pub fn list_id(&self) -> Option<WatchlistId> {
        self.list
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn link(&self) -> LinkGroup {
        self.link
    }

    pub fn set_link(&mut self, link: LinkGroup) {
        self.link = link;
    }

    pub fn sort(&self) -> SortState {
        self.sort
    }

    pub fn set_sort(&mut self, sort: SortState) {
        self.sort = sort;
    }

    pub fn selected(&self) -> Option<ItemId> {
        self.selected
    }

    pub fn select(&mut self, item: Option<ItemId>) {
        self.selected = item;
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub fn set_status(&mut self, status: Option<String>) {
        self.status = status;
    }

    /// Tab title.
    pub fn title(&self) -> String {
        if self.name.is_empty() {
            "Watchlist".to_owned()
        } else {
            format!("Watchlist · {}", self.name)
        }
    }

    /// Whether any row's data is delayed.
    pub fn any_delayed(&self) -> bool {
        self.rows.iter().any(|r| {
            r.symbol()
                .and_then(|s| s.market_data_type)
                .is_some_and(MarketDataType::is_delayed)
        })
    }

    /// Number of live quote subscriptions of this panel.
    pub fn subscription_count(&self) -> usize {
        self.subs.len()
    }

    /// Queues an action for the app state.
    pub fn push_action(&mut self, action: WatchlistAction) {
        self.actions.push(action);
    }

    /// Whether actions are queued.
    pub fn has_actions(&self) -> bool {
        !self.actions.is_empty()
    }

    /// Takes the queued actions.
    pub fn take_actions(&mut self) -> Vec<WatchlistAction> {
        std::mem::take(&mut self.actions)
    }

    /// Whether `req` belongs to this panel.
    pub fn owns(&self, req: RequestId) -> bool {
        self.subs.contains_key(&req) || self.search.request == Some(req)
    }

    /// Shows `list` (or nothing), keeping the subscriptions of contracts that stay, cancelling
    /// those of removed rows and subscribing new rows (when connected).
    pub fn set_list(&mut self, list: Option<&Watchlist>, sink: &dyn CommandSink) {
        if self.list != list.map(|l| l.id) {
            self.selected = None;
        }
        self.list = list.map(|l| l.id);
        self.name = list.map(|l| l.name.clone()).unwrap_or_default();
        let mut old: HashMap<ContractKey, SymbolRow> = HashMap::new();
        for row in self.rows.drain(..) {
            if let RowKind::Symbol(s) = row.kind {
                old.insert(s.contract.key(), *s);
            }
        }
        let mut rows = Vec::new();
        for entry in list.map(|l| l.entries.as_slice()).unwrap_or_default() {
            let kind = match &entry.item {
                WatchlistItem::Section(name) => RowKind::Section(name.clone()),
                WatchlistItem::Symbol(c) => {
                    let row = match old.remove(&c.key()) {
                        Some(mut kept) => {
                            kept.contract = c.clone();
                            kept
                        }
                        None => SymbolRow {
                            contract: c.clone(),
                            quote: Quote::default(),
                            req: None,
                            market_data_type: None,
                            error: None,
                        },
                    };
                    RowKind::Symbol(Box::new(row))
                }
            };
            rows.push(Row {
                item: entry.id,
                kind,
            });
        }
        for gone in old.into_values() {
            if let Some(req) = gone.req {
                sink.send(Command::UnsubscribeQuotes { req_id: req });
            }
        }
        self.rows = rows;
        if self
            .selected
            .is_some_and(|s| !self.rows.iter().any(|r| r.item == s))
        {
            self.selected = None;
        }
        if self.connected {
            self.subscribe_missing(sink);
        }
        self.rebuild_subs();
    }

    fn rebuild_subs(&mut self) {
        self.subs = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.symbol().and_then(|s| s.req).map(|req| (req, i)))
            .collect();
    }

    fn subscribe_missing(&mut self, sink: &dyn CommandSink) {
        for row in &mut self.rows {
            if let RowKind::Symbol(s) = &mut row.kind {
                if s.req.is_none() {
                    let req = sink.next_id();
                    sink.send(Command::SubscribeQuotes {
                        req_id: req,
                        contract: s.contract.clone(),
                    });
                    s.req = Some(req);
                    s.error = None;
                }
            }
        }
    }

    /// The backend (re)connected: subscribe every row.
    pub fn on_connected(&mut self, sink: &dyn CommandSink) {
        self.connected = true;
        self.subscribe_missing(sink);
        self.rebuild_subs();
    }

    /// The connection dropped: subscriptions are gone, keep the last quotes on screen.
    pub fn on_disconnected(&mut self) {
        self.connected = false;
        for row in &mut self.rows {
            if let RowKind::Symbol(s) = &mut row.kind {
                s.req = None;
                s.market_data_type = None;
            }
        }
        self.subs.clear();
        self.search.request = None;
    }

    /// Panel closed (or replaced by a layout): cancel every subscription.
    pub fn close(&mut self, sink: &dyn CommandSink) {
        for row in &mut self.rows {
            if let RowKind::Symbol(s) = &mut row.kind {
                if let Some(req) = s.req.take() {
                    sink.send(Command::UnsubscribeQuotes { req_id: req });
                }
            }
        }
        self.subs.clear();
        self.search.request = None;
    }

    /// The add-symbol field changed: refresh the autocomplete list.
    pub fn search_changed(&mut self, sink: &dyn CommandSink) {
        let text: String = self
            .search
            .text
            .trim()
            .chars()
            .take(MAX_SYMBOL_INPUT)
            .collect();
        self.search.resolve = false;
        if text.is_empty() {
            self.search.request = None;
            self.search.results.clear();
            self.search.open = false;
            return;
        }
        let req = sink.next_id();
        self.search.request = Some(req);
        sink.send(Command::SearchContracts {
            req_id: req,
            pattern: text,
        });
    }

    /// Enter in the add-symbol field: look the text up and add the best match.
    pub fn request_add(&mut self, sink: &dyn CommandSink) {
        let text: String = self
            .search
            .text
            .trim()
            .chars()
            .take(MAX_SYMBOL_INPUT)
            .collect();
        if text.is_empty() {
            return;
        }
        self.search.text = text.clone();
        self.search.resolve = true;
        self.search.open = false;
        let req = sink.next_id();
        self.search.request = Some(req);
        sink.send(Command::SearchContracts {
            req_id: req,
            pattern: text,
        });
    }

    /// Adds a contract picked from the autocomplete list.
    pub fn add_contract(&mut self, contract: ContractRef) {
        self.search.text.clear();
        self.search.open = false;
        self.search.resolve = false;
        self.search.results.clear();
        self.actions.push(WatchlistAction::AddSymbol(contract));
    }

    /// Handles an event addressed to one of this panel's requests.
    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Quote { req_id, quote } => {
                if let Some(s) = self.row_for(req_id) {
                    s.quote = quote;
                    s.error = None;
                }
            }
            Event::MarketDataType {
                req_id,
                market_data_type,
            } => {
                if let Some(s) = self.row_for(req_id) {
                    s.market_data_type = Some(market_data_type);
                }
            }
            Event::ContractSearchResults { req_id, results } => {
                if self.search.request != Some(req_id) {
                    return;
                }
                self.search.request = None;
                if self.search.resolve {
                    self.search.resolve = false;
                    match best_match(&results, &self.search.text) {
                        Some(best) => {
                            let c = best.contract.clone();
                            self.add_contract(c);
                        }
                        None => {
                            self.status = Some(format!("No match for {}", self.search.text));
                        }
                    }
                } else {
                    self.search.open = !results.is_empty();
                    self.search.results = results;
                }
            }
            Event::Error {
                req_id: Some(req_id),
                error,
            } => {
                if self.search.request == Some(req_id) {
                    self.search.request = None;
                    if self.search.resolve {
                        self.search.resolve = false;
                        self.status = Some(error.to_string());
                    }
                    return;
                }
                if let Some(i) = self.subs.remove(&req_id) {
                    if let Some(RowKind::Symbol(s)) = self.rows.get_mut(i).map(|r| &mut r.kind) {
                        s.req = None;
                        s.market_data_type = None;
                        s.error = Some(error.to_string());
                    }
                }
            }
            Event::Error { req_id: None, .. }
            | Event::HistoricalBars { .. }
            | Event::Bars { .. }
            | Event::Connection(_)
            | Event::ContractDetails(_)
            | Event::TradingMode(_)
            | Event::LineUsage(_) => {}
        }
    }

    fn row_for(&mut self, req: RequestId) -> Option<&mut SymbolRow> {
        let i = *self.subs.get(&req)?;
        match &mut self.rows.get_mut(i)?.kind {
            RowKind::Symbol(s) if s.req == Some(req) => Some(s),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Recorder;
    use tenv_core::BackendError;
    use tenv_store::WatchlistEntry;

    fn stock(s: &str) -> ContractRef {
        ContractRef::stock(s, "NASDAQ")
    }

    fn list(id: WatchlistId, items: &[(ItemId, &str)]) -> Watchlist {
        Watchlist {
            id,
            name: format!("L{id}"),
            entries: items
                .iter()
                .map(|(i, s)| WatchlistEntry {
                    id: *i,
                    item: match s.strip_prefix('#') {
                        Some(sec) => WatchlistItem::Section(sec.into()),
                        None => WatchlistItem::Symbol(stock(s)),
                    },
                })
                .collect(),
        }
    }

    fn subs(cmds: &[Command]) -> Vec<(RequestId, String)> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::SubscribeQuotes { req_id, contract } => {
                    Some((*req_id, contract.symbol.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn unsubs(cmds: &[Command]) -> Vec<RequestId> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::UnsubscribeQuotes { req_id } => Some(*req_id),
                _ => None,
            })
            .collect()
    }

    fn quote(last: f64, prev: f64, vol: Option<f64>) -> Quote {
        Quote {
            last: Some(last),
            prev_close: Some(prev),
            volume: vol,
            ..Quote::default()
        }
    }

    #[test]
    fn subscriptions_follow_the_list() {
        let rec = Recorder::default();
        let mut p = WatchlistPanel::new(1);
        p.set_list(
            Some(&list(1, &[(1, "#Tech"), (2, "AAPL"), (3, "MSFT")])),
            &rec,
        );
        assert!(rec.take().is_empty(), "not connected yet");
        p.on_connected(&rec);
        let s = subs(&rec.take());
        assert_eq!(
            s.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(),
            ["AAPL", "MSFT"]
        );
        let (aapl, msft) = (s[0].0, s[1].0);
        assert!(p.owns(aapl) && p.owns(msft));
        assert_eq!(p.subscription_count(), 2);
        // MSFT removed, NVDA added, AAPL kept on its subscription.
        p.set_list(Some(&list(1, &[(2, "AAPL"), (4, "NVDA")])), &rec);
        let cmds = rec.take();
        assert_eq!(unsubs(&cmds), [msft]);
        assert_eq!(
            subs(&cmds).iter().map(|x| x.1.as_str()).collect::<Vec<_>>(),
            ["NVDA"]
        );
        assert!(p.owns(aapl) && !p.owns(msft));
        // Switching to another list drops everything not in it.
        p.set_list(Some(&list(2, &[(9, "AAPL")])), &rec);
        let cmds = rec.take();
        assert_eq!(unsubs(&cmds).len(), 1);
        assert!(subs(&cmds).is_empty());
        assert!(p.owns(aapl));
        // Closing cancels the rest.
        p.close(&rec);
        assert_eq!(unsubs(&rec.take()), [aapl]);
        assert_eq!(p.subscription_count(), 0);
    }

    #[test]
    fn quotes_errors_and_reconnects() {
        let rec = Recorder::default();
        let mut p = WatchlistPanel::new(1);
        p.on_connected(&rec);
        p.set_list(Some(&list(1, &[(1, "AAPL"), (2, "ZZZ")])), &rec);
        let s = subs(&rec.take());
        let (aapl, zzz) = (s[0].0, s[1].0);
        p.handle_event(Event::Quote {
            req_id: aapl,
            quote: quote(102.0, 100.0, Some(5e6)),
        });
        p.handle_event(Event::MarketDataType {
            req_id: aapl,
            market_data_type: MarketDataType::Delayed,
        });
        let row = p.rows()[0].symbol().unwrap();
        assert_eq!(row.quote.change(), Some(2.0));
        assert!(p.any_delayed());
        p.handle_event(Event::Error {
            req_id: Some(zzz),
            error: BackendError::UnknownContract("ZZZ".into()),
        });
        let row = p.rows()[1].symbol().unwrap();
        assert!(row.error.as_deref().is_some_and(|e| e.contains("ZZZ")));
        assert!(!p.owns(zzz));
        // Stale events are ignored.
        p.handle_event(Event::Quote {
            req_id: RequestId(999),
            quote: quote(1.0, 1.0, None),
        });
        // Disconnect keeps quotes, reconnect resubscribes every row.
        p.on_disconnected();
        assert_eq!(p.subscription_count(), 0);
        assert_eq!(p.rows()[0].symbol().unwrap().quote.last, Some(102.0));
        assert!(!p.any_delayed());
        p.on_connected(&rec);
        assert_eq!(subs(&rec.take()).len(), 2);
    }

    #[test]
    fn sorting() {
        let rec = Recorder::default();
        let mut p = WatchlistPanel::new(1);
        p.on_connected(&rec);
        p.set_list(
            Some(&list(
                1,
                &[(1, "#A"), (2, "MSFT"), (3, "#B"), (4, "AAPL"), (5, "NVDA")],
            )),
            &rec,
        );
        let s = subs(&rec.take());
        let q = [
            quote(400.0, 410.0, Some(1.0)),
            quote(200.0, 190.0, None),
            quote(100.0, 100.0, Some(3.0)),
        ];
        for ((req, _), q) in s.iter().zip(q) {
            p.handle_event(Event::Quote {
                req_id: *req,
                quote: q,
            });
        }
        let names = |order: Vec<usize>| -> Vec<String> {
            order
                .into_iter()
                .map(|i| match &p.rows()[i].kind {
                    RowKind::Section(s) => format!("[{s}]"),
                    RowKind::Symbol(s) => s.contract.symbol.clone(),
                })
                .collect()
        };
        assert_eq!(
            names(display_order(p.rows(), SortState::Manual)),
            ["[A]", "MSFT", "[B]", "AAPL", "NVDA"]
        );
        let by = |column, descending| SortState::By { column, descending };
        assert_eq!(
            names(display_order(p.rows(), by(Column::Symbol, false))),
            ["AAPL", "MSFT", "NVDA"]
        );
        assert_eq!(
            names(display_order(p.rows(), by(Column::Last, true))),
            ["MSFT", "AAPL", "NVDA"]
        );
        assert_eq!(
            names(display_order(p.rows(), by(Column::ChangePct, false))),
            ["MSFT", "NVDA", "AAPL"]
        );
        // Missing volume sorts last in both directions.
        assert_eq!(
            names(display_order(p.rows(), by(Column::Volume, false))),
            ["MSFT", "NVDA", "AAPL"]
        );
        assert_eq!(
            names(display_order(p.rows(), by(Column::Volume, true))),
            ["NVDA", "MSFT", "AAPL"]
        );
    }

    /// The original comparator (keys computed per comparison), kept as the reference for
    /// [`display_order`].
    fn reference_order(rows: &[Row], column: Column, descending: bool) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..rows.len())
            .filter(|i| rows[*i].symbol().is_some())
            .collect();
        idx.sort_by(|a, b| {
            let (Some(ra), Some(rb)) = (rows[*a].symbol(), rows[*b].symbol()) else {
                return Ordering::Equal;
            };
            let dir = |o: Ordering| if descending { o.reverse() } else { o };
            let ord = if column == Column::Symbol {
                let na = ra.contract.display_name().to_ascii_uppercase();
                let nb = rb.contract.display_name().to_ascii_uppercase();
                dir(na.cmp(&nb))
            } else {
                match (sort_key(ra, column), sort_key(rb, column)) {
                    (Some(x), Some(y)) => dir(x.total_cmp(&y)),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                }
            };
            ord.then(a.cmp(b))
        });
        idx
    }

    #[test]
    fn display_order_matches_reference_on_random_rows() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        let names = ["aapl", "AAPL", "msft", "Es", "ES", "nvda", "spy"];
        for _ in 0..200 {
            let n = next(40) as usize;
            let value = |next: &mut dyn FnMut(u64) -> u64| match next(6) {
                0 => None,
                1 => Some(f64::NAN),
                2 => Some(100.0),
                _ => Some(next(1000) as f64 / 7.0),
            };
            let rows: Vec<Row> = (0..n)
                .map(|i| {
                    let kind = if next(5) == 0 {
                        RowKind::Section(format!("S{i}"))
                    } else {
                        let sym = names[next(names.len() as u64) as usize];
                        let contract = if next(3) == 0 {
                            ContractRef::continuous_future(sym, "CME")
                        } else {
                            stock(sym)
                        };
                        RowKind::Symbol(Box::new(SymbolRow {
                            contract,
                            quote: Quote {
                                last: value(&mut next),
                                prev_close: value(&mut next),
                                volume: value(&mut next),
                                ..Quote::default()
                            },
                            req: None,
                            market_data_type: None,
                            error: None,
                        }))
                    };
                    Row {
                        item: i as ItemId,
                        kind,
                    }
                })
                .collect();
            for column in Column::ALL {
                for descending in [false, true] {
                    assert_eq!(
                        display_order(&rows, SortState::By { column, descending }),
                        reference_order(&rows, column, descending),
                        "{column:?} descending={descending}"
                    );
                }
            }
        }
    }

    #[test]
    fn header_clicks_cycle() {
        let s = SortState::Manual.clicked(Column::Last);
        assert_eq!(
            s,
            SortState::By {
                column: Column::Last,
                descending: false
            }
        );
        let s = s.clicked(Column::Last);
        assert_eq!(
            s,
            SortState::By {
                column: Column::Last,
                descending: true
            }
        );
        assert_eq!(s.clicked(Column::Last), SortState::Manual);
        assert_eq!(
            s.clicked(Column::Volume),
            SortState::By {
                column: Column::Volume,
                descending: false
            }
        );
    }

    #[test]
    fn adding_symbols_through_search() {
        let rec = Recorder::default();
        let mut p = WatchlistPanel::new(1);
        p.search.text = " amd ".into();
        p.request_add(&rec);
        let req = match &rec.take()[..] {
            [Command::SearchContracts { req_id, pattern }] => {
                assert_eq!(pattern, "amd");
                *req_id
            }
            c => panic!("{c:?}"),
        };
        assert!(p.owns(req));
        p.handle_event(Event::ContractSearchResults {
            req_id: req,
            results: vec![ContractDescription {
                contract: stock("AMD"),
                description: "ADVANCED MICRO DEVICES".into(),
            }],
        });
        assert_eq!(p.take_actions(), [WatchlistAction::AddSymbol(stock("AMD"))]);
        assert!(p.search.text.is_empty());
        // No match.
        p.search.text = "QQQQQ".into();
        p.request_add(&rec);
        let req = match &rec.take()[..] {
            [Command::SearchContracts { req_id, .. }] => *req_id,
            c => panic!("{c:?}"),
        };
        p.handle_event(Event::ContractSearchResults {
            req_id: req,
            results: vec![],
        });
        assert!(p.take_actions().is_empty());
        assert!(p.status().is_some_and(|s| s.contains("QQQQQ")));
        // Typing shows the autocomplete list.
        p.search.text = "A".into();
        p.search_changed(&rec);
        let req = match &rec.take()[..] {
            [Command::SearchContracts { req_id, .. }] => *req_id,
            c => panic!("{c:?}"),
        };
        p.handle_event(Event::ContractSearchResults {
            req_id: req,
            results: vec![ContractDescription {
                contract: stock("AAPL"),
                description: String::new(),
            }],
        });
        assert!(p.search.open);
        assert!(p.take_actions().is_empty());
    }
}
