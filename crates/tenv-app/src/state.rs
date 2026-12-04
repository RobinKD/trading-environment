//! App-state store: connection status, line usage, the chart and watchlist panels and symbol
//! linking between them. Backend events are applied here each frame; nothing in this module
//! needs a window.

use std::collections::BTreeMap;

use tenv_core::{BackendError, ConnectionState, ContractRef, Event, LineUsage, Timeframe};
use tenv_store::{Store, WatchlistId, WatchlistItem};

use crate::linking::{propagation_targets, watchlist_targets, ClickTarget, LinkGroup};
use crate::panel::{ChartPanel, PanelId};
use crate::sink::CommandSink;
use crate::watchlist::{WatchlistAction, WatchlistPanel};

/// Timeframe of a chart opened by a watchlist click when no chart can take the symbol.
pub const WATCHLIST_CHART_TIMEFRAME: Timeframe = Timeframe::Day1;

/// Maximum backend events applied per frame (the rest wait for the next frame, which is
/// requested immediately).
pub const MAX_EVENTS_PER_FRAME: usize = 2_000;

/// Everything the UI shows that comes from the backend.
#[derive(Debug)]
pub struct AppState {
    connection: ConnectionState,
    lines: Option<LineUsage>,
    panels: BTreeMap<PanelId, ChartPanel>,
    watchlists: BTreeMap<PanelId, WatchlistPanel>,
    next_panel: PanelId,
    /// Most recently focused chart (target of unlinked watchlist clicks).
    last_chart: Option<PanelId>,
    /// Last error not tied to a panel request.
    last_error: Option<String>,
    always_open: bool,
}

impl AppState {
    pub fn new(always_open: bool) -> Self {
        Self {
            connection: ConnectionState::Disconnected,
            lines: None,
            panels: BTreeMap::new(),
            watchlists: BTreeMap::new(),
            next_panel: 1,
            last_chart: None,
            last_error: None,
            always_open,
        }
    }

    pub fn connection(&self) -> &ConnectionState {
        &self.connection
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.connection, ConnectionState::Connected { .. })
    }

    pub fn lines(&self) -> Option<LineUsage> {
        self.lines
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn panels(&self) -> impl Iterator<Item = &ChartPanel> {
        self.panels.values()
    }

    pub fn panel(&self, id: PanelId) -> Option<&ChartPanel> {
        self.panels.get(&id)
    }

    pub fn panel_mut(&mut self, id: PanelId) -> Option<&mut ChartPanel> {
        self.panels.get_mut(&id)
    }

    pub fn watchlists(&self) -> impl Iterator<Item = &WatchlistPanel> {
        self.watchlists.values()
    }

    pub fn watchlist(&self, id: PanelId) -> Option<&WatchlistPanel> {
        self.watchlists.get(&id)
    }

    pub fn watchlist_mut(&mut self, id: PanelId) -> Option<&mut WatchlistPanel> {
        self.watchlists.get_mut(&id)
    }

    /// Whether `id` is a panel (chart or watchlist).
    pub fn has_panel(&self, id: PanelId) -> bool {
        self.panels.contains_key(&id) || self.watchlists.contains_key(&id)
    }

    /// Ids of all panels.
    pub fn panel_ids(&self) -> Vec<PanelId> {
        self.panels
            .keys()
            .chain(self.watchlists.keys())
            .copied()
            .collect()
    }

    /// Records the most recently focused chart.
    pub fn set_last_chart(&mut self, id: PanelId) {
        if self.panels.contains_key(&id) {
            self.last_chart = Some(id);
        }
    }

    pub fn last_chart(&self) -> Option<PanelId> {
        self.last_chart
    }

    fn next_id(&mut self) -> PanelId {
        let id = self.next_panel;
        self.next_panel += 1;
        id
    }

    /// Creates an empty chart panel.
    pub fn add_panel(&mut self, timeframe: Timeframe) -> PanelId {
        let id = self.next_id();
        self.panels
            .insert(id, ChartPanel::new(id, timeframe, self.always_open));
        id
    }

    /// Creates a watchlist panel showing stored list `list` (the first list if `None` or
    /// missing).
    pub fn add_watchlist_panel(
        &mut self,
        list: Option<WatchlistId>,
        link: LinkGroup,
        store: &Store,
        sink: &dyn CommandSink,
    ) -> PanelId {
        let id = self.next_id();
        let mut p = WatchlistPanel::new(id);
        p.set_link(link);
        if self.is_connected() {
            p.on_connected(sink);
        }
        show_list(&mut p, list, store, sink);
        self.watchlists.insert(id, p);
        id
    }

    /// Creates a panel showing `symbol` (resolved now if connected, else on connect).
    pub fn add_panel_with_symbol(
        &mut self,
        symbol: &str,
        timeframe: Timeframe,
        sink: &dyn CommandSink,
    ) -> PanelId {
        let id = self.add_panel(timeframe);
        let connected = self.is_connected();
        if let Some(p) = self.panels.get_mut(&id) {
            p.set_pending_symbol(symbol);
            if connected {
                p.on_connected(sink);
            }
        }
        id
    }

    /// Closes a panel, releasing its subscriptions.
    pub fn remove_panel(&mut self, id: PanelId, sink: &dyn CommandSink) {
        if let Some(mut p) = self.panels.remove(&id) {
            p.close(sink);
        }
        if let Some(mut p) = self.watchlists.remove(&id) {
            p.close(sink);
        }
        if self.last_chart == Some(id) {
            self.last_chart = None;
        }
    }

    /// Closes every panel (before loading a layout).
    pub fn remove_all_panels(&mut self, sink: &dyn CommandSink) {
        for id in self.panel_ids() {
            self.remove_panel(id, sink);
        }
    }

    /// (id, link group) of every chart.
    pub fn chart_links(&self) -> Vec<(PanelId, LinkGroup)> {
        self.panels.values().map(|p| (p.id(), p.link())).collect()
    }

    /// Passes symbols the user chose in a chart on to the other charts of its link group.
    pub fn propagate_links(&mut self, sink: &dyn CommandSink) {
        let changes: Vec<(PanelId, LinkGroup, ContractRef, String)> = self
            .panels
            .values_mut()
            .filter_map(|p| {
                let (c, d) = p.take_symbol_change()?;
                Some((p.id(), p.link(), c, d))
            })
            .collect();
        if changes.is_empty() {
            return;
        }
        let links = self.chart_links();
        for (source, group, contract, description) in changes {
            for target in propagation_targets(source, group, &links) {
                if let Some(p) = self.panels.get_mut(&target) {
                    if p.contract().map(ContractRef::key) != Some(contract.key()) {
                        p.load(contract.clone(), &description, sink);
                    }
                }
            }
        }
    }

    /// Loads `contract` from a watchlist in link group `group` into the target charts (see
    /// [`watchlist_targets`]). Returns the id of a chart opened for it, which the caller must
    /// add to the dock.
    pub fn open_from_watchlist(
        &mut self,
        group: LinkGroup,
        contract: &ContractRef,
        sink: &dyn CommandSink,
    ) -> Option<PanelId> {
        match watchlist_targets(group, &self.chart_links(), self.last_chart) {
            ClickTarget::Charts(ids) => {
                for id in ids {
                    if let Some(p) = self.panels.get_mut(&id) {
                        if p.contract().map(ContractRef::key) != Some(contract.key()) {
                            p.load(contract.clone(), "", sink);
                        }
                    }
                }
                None
            }
            ClickTarget::NewChart(g) => {
                let id = self.add_panel(WATCHLIST_CHART_TIMEFRAME);
                let connected = self.is_connected();
                if let Some(p) = self.panels.get_mut(&id) {
                    p.set_link(g);
                    if connected {
                        p.load(contract.clone(), "", sink);
                    } else {
                        p.restore_contract(contract.clone(), "");
                    }
                }
                self.last_chart = Some(id);
                Some(id)
            }
        }
    }

    /// Carries out the actions queued by watchlist panels against the store, reloads the
    /// affected panels and opens clicked symbols in linked charts. Returns charts opened for
    /// clicks (to be added to the dock). Store errors are shown in the panel.
    pub fn process_watchlist_actions(
        &mut self,
        store: &mut Store,
        sink: &dyn CommandSink,
    ) -> Vec<PanelId> {
        let mut new_charts = Vec::new();
        let queued: Vec<(PanelId, Vec<WatchlistAction>)> = self
            .watchlists
            .values_mut()
            .map(|p| (p.id(), p.take_actions()))
            .filter(|(_, a)| !a.is_empty())
            .collect();
        for (panel, actions) in queued {
            for action in actions {
                if let Some(id) = self.watchlist_action(panel, action, store, sink) {
                    new_charts.push(id);
                }
            }
        }
        new_charts
    }

    fn watchlist_action(
        &mut self,
        panel: PanelId,
        action: WatchlistAction,
        store: &mut Store,
        sink: &dyn CommandSink,
    ) -> Option<PanelId> {
        let (list, link) = {
            let p = self.watchlists.get(&panel)?;
            (p.list_id(), p.link())
        };
        let result: Result<Option<WatchlistId>, tenv_store::StoreError> = match action {
            WatchlistAction::Open(contract) => {
                return self.open_from_watchlist(link, &contract, sink);
            }
            WatchlistAction::SelectList(id) => {
                if let Some(p) = self.watchlists.get_mut(&panel) {
                    p.set_status(None);
                    show_list(p, Some(id), store, sink);
                }
                return None;
            }
            WatchlistAction::CreateList(name) => match store.create_watchlist(&name) {
                Ok(id) => {
                    if let Some(p) = self.watchlists.get_mut(&panel) {
                        p.set_status(None);
                        show_list(p, Some(id), store, sink);
                    }
                    return None;
                }
                Err(e) => Err(e),
            },
            WatchlistAction::DeleteList => match list {
                Some(id) => store.delete_watchlist(id).map(|()| {
                    // Every panel showing the deleted list falls back to the first list.
                    for p in self.watchlists.values_mut() {
                        if p.list_id() == Some(id) {
                            show_list(p, None, store, sink);
                        }
                    }
                    None
                }),
                None => Ok(None),
            },
            WatchlistAction::RenameList(name) => match list {
                Some(id) => store.rename_watchlist(id, &name).map(|()| Some(id)),
                None => Ok(None),
            },
            WatchlistAction::AddSymbol(contract) => match list {
                Some(id) => store
                    .add_item(id, &WatchlistItem::Symbol(contract), None)
                    .map(|_| Some(id)),
                None => Ok(None),
            },
            WatchlistAction::AddSection(name) => match list {
                Some(id) => store
                    .add_item(id, &WatchlistItem::Section(name), None)
                    .map(|_| Some(id)),
                None => Ok(None),
            },
            WatchlistAction::RenameSection(item, name) => {
                store.rename_section(item, &name).map(|()| list)
            }
            WatchlistAction::RemoveItem(item) => store.remove_item(item).map(|()| list),
            WatchlistAction::MoveItem(item, to) => store.move_item(item, to).map(|()| list),
        };
        match result {
            Ok(Some(changed)) => {
                if let Some(p) = self.watchlists.get_mut(&panel) {
                    p.set_status(None);
                }
                for p in self.watchlists.values_mut() {
                    if p.list_id() == Some(changed) {
                        show_list(p, Some(changed), store, sink);
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("watchlist change failed: {e}");
                if let Some(p) = self.watchlists.get_mut(&panel) {
                    p.set_status(Some(e.to_string()));
                }
            }
        }
        None
    }

    /// Applies one backend event.
    pub fn apply(&mut self, event: Event, sink: &dyn CommandSink) {
        match event {
            Event::Connection(state) => {
                let was_connected = self.is_connected();
                self.connection = state;
                match (&self.connection, was_connected) {
                    (ConnectionState::Connected { .. }, false) => {
                        self.last_error = None;
                        for p in self.panels.values_mut() {
                            p.on_connected(sink);
                        }
                        for p in self.watchlists.values_mut() {
                            p.on_connected(sink);
                        }
                    }
                    (ConnectionState::Connected { .. }, true) => {}
                    (_, true) => {
                        for p in self.panels.values_mut() {
                            p.on_disconnected();
                        }
                        for p in self.watchlists.values_mut() {
                            p.on_disconnected();
                        }
                    }
                    (_, false) => {}
                }
            }
            Event::LineUsage(u) => self.lines = Some(u),
            Event::Error {
                req_id: None,
                error,
            } => self.set_error(&error),
            other => {
                let Some(req) = other.req_id() else {
                    return;
                };
                // A handful of panels: a linear scan is cheaper than keeping a routing map in
                // sync with every request a panel makes or cancels.
                if let Some(p) = self.panels.values_mut().find(|p| p.owns(req)) {
                    p.handle_event(other, sink);
                } else if let Some(w) = self.watchlists.values_mut().find(|w| w.owns(req)) {
                    w.handle_event(other);
                } else if let Event::Error { error, .. } = &other {
                    // Errors of cancelled requests are expected; log the rest at debug level.
                    tracing::debug!("error for unrouted request {req}: {error}");
                }
            }
        }
    }

    fn set_error(&mut self, error: &BackendError) {
        tracing::warn!("backend error: {error}");
        self.last_error = Some(error.to_string());
    }
}

/// Shows stored list `list` in `panel` (the first stored list if `None` or gone; nothing if the
/// store has no list or cannot be read).
fn show_list(
    panel: &mut WatchlistPanel,
    list: Option<WatchlistId>,
    store: &Store,
    sink: &dyn CommandSink,
) {
    let loaded = match list {
        Some(id) => store.watchlist(id),
        None => Ok(None),
    };
    let loaded = match loaded {
        Ok(Some(w)) => Ok(Some(w)),
        Ok(None) => store.watchlists().and_then(|all| match all.first() {
            Some(first) => store.watchlist(first.id),
            None => Ok(None),
        }),
        Err(e) => Err(e),
    };
    match loaded {
        Ok(w) => panel.set_list(w.as_ref(), sink),
        Err(e) => {
            tracing::warn!("cannot read watchlist: {e}");
            panel.set_status(Some(e.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Recorder;
    use tenv_core::{BackendKind, Command, ContractDescription, ContractRef, RequestId};

    fn connected() -> Event {
        Event::Connection(ConnectionState::Connected {
            server_version: 0,
            backend: BackendKind::Mock,
        })
    }

    #[test]
    fn panels_resolve_symbols_on_connect() {
        let rec = Recorder::default();
        let mut s = AppState::new(false);
        let a = s.add_panel_with_symbol("AAPL", Timeframe::Min5, &rec);
        let b = s.add_panel_with_symbol("SPY", Timeframe::Day1, &rec);
        assert!(rec.take().is_empty(), "nothing sent before connecting");
        s.apply(connected(), &rec);
        let cmds = rec.take();
        assert_eq!(cmds.len(), 2);
        let req_a = match &cmds[0] {
            Command::SearchContracts { req_id, pattern } if pattern == "AAPL" => *req_id,
            c => panic!("{c:?}"),
        };
        s.apply(
            Event::ContractSearchResults {
                req_id: req_a,
                results: vec![ContractDescription {
                    contract: ContractRef::stock("AAPL", "NASDAQ"),
                    description: "APPLE INC".into(),
                }],
            },
            &rec,
        );
        assert_eq!(rec.take().len(), 2, "history + live for panel A");
        assert!(s.panel(a).and_then(|p| p.contract()).is_some());
        assert!(s.panel(b).and_then(|p| p.contract()).is_none());
        // Connected panels added later resolve immediately.
        s.add_panel_with_symbol("QQQ", Timeframe::Min1, &rec);
        assert_eq!(rec.take().len(), 1);
    }

    #[test]
    fn connection_lines_and_errors() {
        let rec = Recorder::default();
        let mut s = AppState::new(false);
        assert!(!s.is_connected());
        s.apply(connected(), &rec);
        assert!(s.is_connected());
        s.apply(
            Event::LineUsage(LineUsage {
                used: 3,
                limit: 100,
            }),
            &rec,
        );
        assert_eq!(
            s.lines(),
            Some(LineUsage {
                used: 3,
                limit: 100
            })
        );
        s.apply(
            Event::Error {
                req_id: None,
                error: BackendError::Connection("socket closed".into()),
            },
            &rec,
        );
        assert!(s.last_error().is_some_and(|e| e.contains("socket closed")));
        // Unrouted events are ignored.
        s.apply(
            Event::Error {
                req_id: Some(RequestId(77)),
                error: BackendError::UnknownRequest,
            },
            &rec,
        );
        s.apply(
            Event::Connection(ConnectionState::Reconnecting { attempt: 1 }),
            &rec,
        );
        assert!(!s.is_connected());
        s.apply(connected(), &rec);
        assert!(s.last_error().is_none());
    }

    #[test]
    fn removing_a_panel_releases_its_lines() {
        let rec = Recorder::default();
        let mut s = AppState::new(false);
        s.apply(connected(), &rec);
        let id = s.add_panel(Timeframe::Min5);
        if let Some(p) = s.panel_mut(id) {
            p.load(ContractRef::stock("AAPL", "NASDAQ"), "", &rec);
        }
        rec.take();
        s.remove_panel(id, &rec);
        let cmds = rec.take();
        assert!(cmds
            .iter()
            .any(|c| matches!(c, Command::UnsubscribeBars { .. })));
        assert!(s.panel(id).is_none());
        s.remove_panel(id, &rec);
        assert!(rec.take().is_empty());
    }
}
