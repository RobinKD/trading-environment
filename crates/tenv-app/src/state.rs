//! App-state store: connection status, line usage and the chart panels. Backend events are
//! applied here each frame; nothing in this module needs a window.

use std::collections::BTreeMap;

use tenv_core::{BackendError, ConnectionState, Event, LineUsage, Timeframe};

use crate::panel::{ChartPanel, PanelId};
use crate::sink::CommandSink;

/// Maximum backend events applied per frame (the rest wait for the next frame, which is
/// requested immediately).
pub const MAX_EVENTS_PER_FRAME: usize = 2_000;

/// Everything the UI shows that comes from the backend.
#[derive(Debug)]
pub struct AppState {
    connection: ConnectionState,
    lines: Option<LineUsage>,
    panels: BTreeMap<PanelId, ChartPanel>,
    next_panel: PanelId,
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
            next_panel: 1,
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

    /// Creates an empty chart panel.
    pub fn add_panel(&mut self, timeframe: Timeframe) -> PanelId {
        let id = self.next_panel;
        self.next_panel += 1;
        self.panels
            .insert(id, ChartPanel::new(id, timeframe, self.always_open));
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
                    }
                    (ConnectionState::Connected { .. }, true) => {}
                    (_, true) => {
                        for p in self.panels.values_mut() {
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
