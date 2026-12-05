//! A chart panel: its symbol, timeframe and options, its backend requests and its chart.
//!
//! This file holds the panel's logic (command generation and event handling), which is tested
//! without a window; the egui toolbar lives in [`crate::panel_ui`].

use std::sync::Arc;

use tenv_charts::{Chart, ChartType};
use tenv_core::{
    Command, ContractDescription, ContractDetails, ContractRef, Event, HistoryDuration,
    HistoryRange, HistoryRequest, MarketDataType, RequestId, SecType, SessionSchedule, Timeframe,
};

use crate::linking::LinkGroup;
use crate::sink::CommandSink;

/// Identifies a panel inside the app (also the dock tab).
pub type PanelId = u64;

/// Bars asked for per scroll-back request.
pub const SCROLLBACK_BARS: u32 = 1000;

/// Maximum symbol-field length sent to the backend.
pub const MAX_SYMBOL_INPUT: usize = 32;

/// History length of the first load, sized to give a few thousand bars at most.
pub fn initial_duration(tf: Timeframe) -> HistoryDuration {
    match tf {
        Timeframe::Sec5 => HistoryDuration::Seconds(3600),
        Timeframe::Min1 | Timeframe::Min2 | Timeframe::Min3 => HistoryDuration::Days(5),
        Timeframe::Min5 | Timeframe::Min10 => HistoryDuration::Days(20),
        Timeframe::Min15 | Timeframe::Min30 => HistoryDuration::Months(2),
        Timeframe::Hour1 | Timeframe::Hour2 | Timeframe::Hour4 => HistoryDuration::Months(6),
        Timeframe::Day1 => HistoryDuration::Years(2),
        Timeframe::Week1 => HistoryDuration::Years(10),
        Timeframe::Month1 => HistoryDuration::Years(30),
    }
}

/// The search result that best matches the typed `text`: an exact symbol (or local symbol)
/// match, preferring stocks, then dated futures, indices and continuous futures; else the first
/// result.
pub fn best_match<'a>(
    results: &'a [ContractDescription],
    text: &str,
) -> Option<&'a ContractDescription> {
    let t = text.trim();
    let rank = |s: SecType| match s {
        SecType::Stock => 0,
        SecType::Future => 1,
        SecType::Index => 2,
        SecType::ContinuousFuture => 3,
        _ => 4,
    };
    results
        .iter()
        .filter(|r| {
            r.contract.symbol.eq_ignore_ascii_case(t)
                || r.contract
                    .local_symbol
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(t))
        })
        .min_by_key(|r| rank(r.contract.sec_type))
        .or_else(|| results.first())
}

/// Session schedule used for a contract's chart (time zone, extended-hours shading).
pub fn schedule_for(contract: &ContractRef, always_open: bool) -> Arc<SessionSchedule> {
    Arc::new(if always_open {
        SessionSchedule::always_open()
    } else {
        SessionSchedule::default_for(contract)
    })
}

/// Symbol field and autocomplete state.
#[derive(Debug, Default)]
pub struct SymbolSearch {
    pub text: String,
    pub request: Option<RequestId>,
    pub results: Vec<ContractDescription>,
    /// Popup with results is shown.
    pub open: bool,
    /// Load the best match as soon as the results of `request` arrive (Enter pressed or
    /// symbol given on the command line).
    resolve: bool,
    /// The pending resolution was asked for by the user (and so is passed on to linked panels),
    /// not by start-up or a restored layout.
    by_user: bool,
}

/// Status line of a panel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PanelStatus {
    #[default]
    Idle,
    Loading,
    Error(String),
}

/// One chart panel.
#[derive(Debug)]
pub struct ChartPanel {
    id: PanelId,
    contract: Option<ContractRef>,
    description: String,
    timeframe: Timeframe,
    rth_only: bool,
    always_open: bool,
    pub(crate) chart: Chart,
    live: Option<RequestId>,
    history: Option<RequestId>,
    older: Option<RequestId>,
    /// Symbol to resolve once connected.
    pending_symbol: Option<String>,
    pub(crate) search: SymbolSearch,
    market_data_type: Option<MarketDataType>,
    status: PanelStatus,
    link: LinkGroup,
    /// A symbol the user chose, waiting to be passed on to the panel's link group.
    symbol_change: Option<(ContractRef, String)>,
    /// Contract details of the current contract (exchange sessions, min tick), once the backend
    /// sent them.
    details: Option<Arc<ContractDetails>>,
}

impl ChartPanel {
    pub fn new(id: PanelId, timeframe: Timeframe, always_open: bool) -> Self {
        Self {
            id,
            contract: None,
            description: String::new(),
            timeframe,
            rth_only: false,
            always_open,
            // No instrument yet: any schedule will do until the first contract is loaded.
            chart: Chart::new(timeframe, Arc::new(SessionSchedule::always_open())),
            live: None,
            history: None,
            older: None,
            pending_symbol: None,
            search: SymbolSearch::default(),
            market_data_type: None,
            status: PanelStatus::Idle,
            link: LinkGroup::None,
            symbol_change: None,
            details: None,
        }
    }

    pub fn id(&self) -> PanelId {
        self.id
    }

    pub fn contract(&self) -> Option<&ContractRef> {
        self.contract.as_ref()
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn timeframe(&self) -> Timeframe {
        self.timeframe
    }

    pub fn rth_only(&self) -> bool {
        self.rth_only
    }

    pub fn chart_type(&self) -> ChartType {
        self.chart.chart_type()
    }

    pub fn chart(&self) -> &Chart {
        &self.chart
    }

    /// Contract details of the current contract, if received.
    pub fn details(&self) -> Option<&ContractDetails> {
        self.details.as_deref()
    }

    /// Contract details arrived (for any contract): the panel takes them if they are for its
    /// contract, switching the chart to the exchange's actual sessions and the contract's price
    /// decimals without reloading.
    pub fn apply_details(&mut self, details: &Arc<ContractDetails>) {
        let Some(contract) = &self.contract else {
            return;
        };
        if contract.key() != details.key() {
            return;
        }
        if !self.always_open {
            self.chart.set_schedule(details.schedule.clone());
        }
        self.chart.set_price_decimals(details.price_decimals());
        self.details = Some(details.clone());
    }

    /// The session schedule for the current contract: from its details when known, else the
    /// built-in default.
    fn schedule(&self, contract: &ContractRef) -> Arc<SessionSchedule> {
        match &self.details {
            Some(d) if !self.always_open && d.key() == contract.key() => d.schedule.clone(),
            _ => schedule_for(contract, self.always_open),
        }
    }

    pub fn market_data_type(&self) -> Option<MarketDataType> {
        self.market_data_type
    }

    pub fn status(&self) -> &PanelStatus {
        &self.status
    }

    pub fn link(&self) -> LinkGroup {
        self.link
    }

    pub fn set_link(&mut self, link: LinkGroup) {
        self.link = link;
    }

    /// The symbol waiting to be resolved once connected, if any.
    pub fn pending_symbol(&self) -> Option<&str> {
        self.pending_symbol.as_deref()
    }

    /// Takes the symbol the user last chose (search, autocomplete), to pass it on to the
    /// panel's link group.
    pub fn take_symbol_change(&mut self) -> Option<(ContractRef, String)> {
        self.symbol_change.take()
    }

    /// Tab title.
    pub fn title(&self) -> String {
        match &self.contract {
            Some(c) => format!("{} · {}", c.display_name(), self.timeframe),
            None => format!("Chart · {}", self.timeframe),
        }
    }

    /// Whether `req` is one of this panel's requests.
    pub fn owns(&self, req: RequestId) -> bool {
        [self.live, self.history, self.older, self.search.request].contains(&Some(req))
    }

    /// Requests `symbol` once the backend is connected (see [`Self::on_connected`]).
    pub fn set_pending_symbol(&mut self, symbol: &str) {
        self.pending_symbol = Some(symbol.trim().to_owned());
        self.search.text = symbol.trim().to_owned();
    }

    /// Sets the contract without requesting anything (restoring a layout); it loads on
    /// [`Self::on_connected`].
    pub fn restore_contract(&mut self, contract: ContractRef, description: &str) {
        self.forget_details_unless(&contract);
        self.search.text = contract.display_name();
        self.description = description.to_owned();
        self.contract = Some(contract);
        self.pending_symbol = None;
    }

    pub fn set_chart_type(&mut self, t: ChartType) {
        self.chart.set_chart_type(t);
    }

    /// The backend (re)connected: resolve a pending symbol or reload the current contract
    /// (subscriptions do not survive a reconnect).
    pub fn on_connected(&mut self, sink: &dyn CommandSink) {
        if let Some(s) = self.pending_symbol.take() {
            self.resolve_symbol(&s, sink, false);
        } else if self.contract.is_some() {
            self.reload(sink);
        }
    }

    /// The connection dropped: requests are gone, keep the bars on screen.
    pub fn on_disconnected(&mut self) {
        self.live = None;
        self.history = None;
        self.older = None;
        self.search.request = None;
        self.market_data_type = None;
    }

    /// Looks `text` up and loads the best match when the results arrive (Enter in the symbol
    /// field). The result is passed on to the panel's link group.
    pub fn request_symbol(&mut self, text: &str, sink: &dyn CommandSink) {
        self.resolve_symbol(text, sink, true);
    }

    fn resolve_symbol(&mut self, text: &str, sink: &dyn CommandSink, by_user: bool) {
        let text: String = text.trim().chars().take(MAX_SYMBOL_INPUT).collect();
        if text.is_empty() {
            return;
        }
        self.search.text = text.clone();
        self.search.resolve = true;
        self.search.by_user = by_user;
        self.search.open = false;
        let req = sink.next_id();
        self.search.request = Some(req);
        sink.send(Command::SearchContracts {
            req_id: req,
            pattern: text,
        });
    }

    /// The symbol field changed: refresh the autocomplete list.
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

    /// Shows `contract` chosen by the user here (autocomplete); it is passed on to the panel's
    /// link group.
    pub fn load_by_user(
        &mut self,
        contract: ContractRef,
        description: &str,
        sink: &dyn CommandSink,
    ) {
        self.symbol_change = Some((contract.clone(), description.to_owned()));
        self.load(contract, description, sink);
    }

    /// Shows `contract` (from another panel, a link group or start-up). Not passed on.
    pub fn load(&mut self, contract: ContractRef, description: &str, sink: &dyn CommandSink) {
        self.forget_details_unless(&contract);
        self.search.text = contract.display_name();
        self.search.open = false;
        self.search.resolve = false;
        self.description = description.to_owned();
        self.contract = Some(contract);
        self.reload(sink);
    }

    /// Drops the contract details unless they are for `contract`.
    fn forget_details_unless(&mut self, contract: &ContractRef) {
        if self
            .details
            .as_ref()
            .is_some_and(|d| d.key() != contract.key())
        {
            self.details = None;
        }
    }

    pub fn set_timeframe(&mut self, tf: Timeframe, sink: &dyn CommandSink) {
        if tf != self.timeframe {
            self.timeframe = tf;
            self.reload(sink);
        }
    }

    /// Sets the RTH flag without reloading (restoring a layout before loading).
    pub fn set_rth_only_quiet(&mut self, rth_only: bool) {
        self.rth_only = rth_only;
    }

    pub fn set_rth_only(&mut self, rth_only: bool, sink: &dyn CommandSink) {
        if rth_only != self.rth_only {
            self.rth_only = rth_only;
            self.reload(sink);
        }
    }

    /// Cancels this panel's requests and subscriptions (symbol/timeframe change, close).
    pub fn stop(&mut self, sink: &dyn CommandSink) {
        for req in [self.history.take(), self.older.take()]
            .into_iter()
            .flatten()
        {
            sink.send(Command::CancelHistory { req_id: req });
        }
        if let Some(req) = self.live.take() {
            sink.send(Command::UnsubscribeBars { req_id: req });
        }
        self.market_data_type = None;
    }

    /// Panel closed.
    pub fn close(&mut self, sink: &dyn CommandSink) {
        self.stop(sink);
        self.search.request = None;
    }

    /// Clears the chart and requests history plus live bars for the current settings.
    pub fn reload(&mut self, sink: &dyn CommandSink) {
        self.stop(sink);
        let Some(contract) = self.contract.clone() else {
            return;
        };
        let schedule = self.schedule(&contract);
        self.chart.reset(self.timeframe, schedule);
        self.chart
            .set_price_decimals(self.details.as_ref().and_then(|d| d.price_decimals()));
        self.chart.set_title(self.title());
        let history = sink.next_id();
        sink.send(Command::RequestHistory {
            req_id: history,
            request: HistoryRequest {
                contract: contract.clone(),
                timeframe: self.timeframe,
                range: HistoryRange::EndDuration {
                    end: None,
                    duration: initial_duration(self.timeframe),
                },
                regular_hours_only: self.rth_only,
            },
        });
        let live = sink.next_id();
        sink.send(Command::SubscribeBars {
            req_id: live,
            contract,
            timeframe: self.timeframe,
            regular_hours_only: self.rth_only,
        });
        self.history = Some(history);
        self.live = Some(live);
        self.status = PanelStatus::Loading;
    }

    /// The chart wants bars before `before` (scroll-back).
    pub fn request_older(&mut self, before: jiff::Timestamp, sink: &dyn CommandSink) {
        let Some(contract) = self.contract.clone() else {
            self.chart.older_history_failed();
            return;
        };
        if let Some(old) = self.older.take() {
            sink.send(Command::CancelHistory { req_id: old });
        }
        let req = sink.next_id();
        sink.send(Command::RequestHistory {
            req_id: req,
            request: HistoryRequest {
                contract,
                timeframe: self.timeframe,
                range: HistoryRange::Before {
                    before,
                    count: SCROLLBACK_BARS,
                },
                regular_hours_only: self.rth_only,
            },
        });
        self.older = Some(req);
    }

    /// Handles an event addressed to one of this panel's requests.
    pub fn handle_event(&mut self, event: Event, sink: &dyn CommandSink) {
        match event {
            Event::ContractSearchResults { req_id, results } => {
                if self.search.request != Some(req_id) {
                    return;
                }
                self.search.request = None;
                if self.search.resolve {
                    self.search.resolve = false;
                    match best_match(&results, &self.search.text) {
                        Some(best) => {
                            let (c, d) = (best.contract.clone(), best.description.clone());
                            if self.search.by_user {
                                self.load_by_user(c, &d, sink);
                            } else {
                                self.load(c, &d, sink);
                            }
                        }
                        None => {
                            self.status =
                                PanelStatus::Error(format!("No match for {}", self.search.text));
                        }
                    }
                    self.search.results = results;
                    self.search.open = false;
                } else {
                    self.search.open = !results.is_empty();
                    self.search.results = results;
                }
            }
            Event::HistoricalBars {
                req_id,
                timeframe,
                bars,
                ..
            } => {
                if timeframe != self.timeframe {
                    return;
                }
                if self.history == Some(req_id) {
                    self.history = None;
                    self.status = if bars.is_empty() && self.chart.series().is_empty() {
                        PanelStatus::Error("No data".into())
                    } else {
                        PanelStatus::Idle
                    };
                    self.chart.set_history(bars);
                } else if self.older == Some(req_id) {
                    self.older = None;
                    self.chart.prepend_history(&bars);
                }
            }
            Event::Bars { req_id, update } => {
                if self.live == Some(req_id) {
                    self.chart.apply_update(&update);
                    if self.status == PanelStatus::Loading && self.history.is_none() {
                        self.status = PanelStatus::Idle;
                    }
                }
            }
            Event::MarketDataType {
                req_id,
                market_data_type,
            } => {
                if self.live == Some(req_id) {
                    self.market_data_type = Some(market_data_type);
                }
            }
            Event::Error {
                req_id: Some(req_id),
                error,
            } => {
                if self.older == Some(req_id) {
                    self.older = None;
                    self.chart.older_history_failed();
                    tracing::warn!("scroll-back failed: {error}");
                } else if self.history == Some(req_id) {
                    self.history = None;
                    self.status = PanelStatus::Error(error.to_string());
                } else if self.live == Some(req_id) {
                    self.live = None;
                    self.status = PanelStatus::Error(error.to_string());
                } else if self.search.request == Some(req_id) {
                    self.search.request = None;
                    if self.search.resolve {
                        self.search.resolve = false;
                        self.status = PanelStatus::Error(error.to_string());
                    }
                }
            }
            Event::ContractDetails(d) => self.apply_details(&d),
            Event::Error { req_id: None, .. }
            | Event::Quote { .. }
            | Event::Connection(_)
            | Event::TradingMode(_)
            | Event::LineUsage(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Recorder;
    use tenv_core::{BackendError, Bar, BarUpdate};

    fn desc(c: ContractRef, d: &str) -> ContractDescription {
        ContractDescription {
            contract: c,
            description: d.into(),
        }
    }

    fn aapl() -> ContractRef {
        ContractRef::stock("AAPL", "NASDAQ")
    }

    fn loaded_panel(rec: &Recorder) -> ChartPanel {
        let mut p = ChartPanel::new(1, Timeframe::Min5, false);
        p.load(aapl(), "APPLE INC", rec);
        rec.take();
        p
    }

    fn ids(cmds: &[Command]) -> Vec<RequestId> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::RequestHistory { req_id, .. }
                | Command::SubscribeBars { req_id, .. }
                | Command::UnsubscribeBars { req_id }
                | Command::CancelHistory { req_id }
                | Command::SearchContracts { req_id, .. } => Some(*req_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn best_match_prefers_exact_symbol_and_stocks() {
        let mut fut = ContractRef::continuous_future("NQ", "CME");
        fut.sec_type = SecType::Future;
        fut.expiry = Some("202612".into());
        fut.local_symbol = Some("NQZ6".into());
        let cont = ContractRef::continuous_future("NQ", "CME");
        let results = vec![
            desc(cont.clone(), "cont"),
            desc(fut.clone(), "fut"),
            desc(ContractRef::stock("NQQ", "NASDAQ"), "other"),
        ];
        assert_eq!(best_match(&results, "nq").map(|r| &r.contract), Some(&fut));
        assert_eq!(
            best_match(&results, "NQZ6").map(|r| &r.contract),
            Some(&fut)
        );
        assert_eq!(best_match(&results, "N").map(|r| &r.contract), Some(&cont));
        assert!(best_match(&[], "N").is_none());
    }

    #[test]
    fn initial_durations_are_sized_to_timeframe() {
        assert_eq!(initial_duration(Timeframe::Min1), HistoryDuration::Days(5));
        assert_eq!(initial_duration(Timeframe::Day1), HistoryDuration::Years(2));
        for tf in Timeframe::ALL {
            assert!(!initial_duration(tf).is_zero());
        }
    }

    #[test]
    fn load_requests_history_and_live_bars() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Min5, false);
        p.load(aapl(), "APPLE INC", &rec);
        let cmds = rec.take();
        assert_eq!(cmds.len(), 2);
        match &cmds[0] {
            Command::RequestHistory { request, .. } => {
                assert_eq!(request.contract, aapl());
                assert_eq!(request.timeframe, Timeframe::Min5);
                assert!(!request.regular_hours_only);
                assert_eq!(
                    request.range,
                    HistoryRange::EndDuration {
                        end: None,
                        duration: HistoryDuration::Days(20)
                    }
                );
            }
            c => panic!("unexpected {c:?}"),
        }
        assert!(matches!(
            &cmds[1],
            Command::SubscribeBars {
                timeframe: Timeframe::Min5,
                regular_hours_only: false,
                ..
            }
        ));
        assert_eq!(p.status(), &PanelStatus::Loading);
        assert_eq!(p.title(), "AAPL · 5m");
        for id in ids(&cmds) {
            assert!(p.owns(id));
        }
    }

    #[test]
    fn timeframe_change_unsubscribes_then_resubscribes() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Min5, false);
        p.load(aapl(), "APPLE INC", &rec);
        let first = ids(&rec.take());
        p.set_timeframe(Timeframe::Min5, &rec);
        assert!(rec.take().is_empty(), "same timeframe is a no-op");
        p.set_timeframe(Timeframe::Hour1, &rec);
        let cmds = rec.take();
        assert_eq!(cmds[0], Command::CancelHistory { req_id: first[0] });
        assert_eq!(cmds[1], Command::UnsubscribeBars { req_id: first[1] });
        assert!(matches!(
            &cmds[2],
            Command::RequestHistory { request, .. } if request.timeframe == Timeframe::Hour1
        ));
        assert!(matches!(
            &cmds[3],
            Command::SubscribeBars {
                timeframe: Timeframe::Hour1,
                ..
            }
        ));
        assert!(!p.owns(first[1]));
        // RTH toggle reloads with the flag.
        p.set_rth_only(true, &rec);
        let cmds = rec.take();
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::SubscribeBars {
                regular_hours_only: true,
                ..
            }
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Command::RequestHistory { request, .. } if request.regular_hours_only
        )));
    }

    #[test]
    fn close_cancels_everything() {
        let rec = Recorder::default();
        let mut p = loaded_panel(&rec);
        p.close(&rec);
        let cmds = rec.take();
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], Command::CancelHistory { .. }));
        assert!(matches!(cmds[1], Command::UnsubscribeBars { .. }));
        p.close(&rec);
        assert!(rec.take().is_empty());
    }

    #[test]
    fn history_then_live_then_scrollback() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Min1, true);
        p.load(aapl(), "APPLE INC", &rec);
        let cmds = rec.take();
        let (hist, live) = (ids(&cmds)[0], ids(&cmds)[1]);
        let t0 = jiff::Timestamp::from_second(1_767_000_000).unwrap();
        let bar = |m: i64| {
            Bar::new(
                t0 + jiff::SignedDuration::from_mins(m),
                10.0,
                11.0,
                9.0,
                10.5,
                1.0,
            )
        };
        p.handle_event(
            Event::MarketDataType {
                req_id: live,
                market_data_type: MarketDataType::Delayed,
            },
            &rec,
        );
        assert_eq!(p.market_data_type(), Some(MarketDataType::Delayed));
        p.handle_event(
            Event::HistoricalBars {
                req_id: hist,
                timeframe: Timeframe::Min1,
                bars: (10..20).map(bar).collect(),
                start: t0,
                end: t0,
            },
            &rec,
        );
        assert_eq!(p.status(), &PanelStatus::Idle);
        assert_eq!(p.chart().series().len(), 10);
        p.handle_event(
            Event::Bars {
                req_id: live,
                update: BarUpdate {
                    closed: vec![],
                    forming: Some(bar(20)),
                    changed: true,
                },
            },
            &rec,
        );
        assert_eq!(p.chart().series().len(), 11);
        // Scroll-back maps to HistoryRange::Before at the oldest bar.
        let oldest = p.chart().series().first_time().unwrap();
        p.request_older(oldest, &rec);
        let cmds = rec.take();
        let older = match &cmds[..] {
            [Command::RequestHistory { req_id, request }] => {
                assert_eq!(
                    request.range,
                    HistoryRange::Before {
                        before: oldest,
                        count: SCROLLBACK_BARS
                    }
                );
                *req_id
            }
            c => panic!("unexpected {c:?}"),
        };
        p.handle_event(
            Event::HistoricalBars {
                req_id: older,
                timeframe: Timeframe::Min1,
                bars: (0..10).map(bar).collect(),
                start: t0,
                end: t0,
            },
            &rec,
        );
        assert_eq!(p.chart().series().len(), 21);
        assert!(!p.owns(older));
        // Stale events of other requests are ignored.
        p.handle_event(
            Event::Bars {
                req_id: RequestId(999),
                update: BarUpdate {
                    closed: vec![bar(30)],
                    forming: None,
                    changed: true,
                },
            },
            &rec,
        );
        assert_eq!(p.chart().series().len(), 21);
    }

    #[test]
    fn errors_are_routed() {
        let rec = Recorder::default();
        let mut p = loaded_panel(&rec);
        let oldest = jiff::Timestamp::from_second(1_767_000_000).unwrap();
        p.request_older(oldest, &rec);
        let older = ids(&rec.take())[0];
        p.handle_event(
            Event::Error {
                req_id: Some(older),
                error: BackendError::Upstream {
                    code: 162,
                    message: "pacing".into(),
                },
            },
            &rec,
        );
        assert!(!p.owns(older));
        assert!(!p.chart().scrollback().is_in_flight());
        assert_eq!(p.status(), &PanelStatus::Loading);
        let live = p.live.unwrap();
        p.handle_event(
            Event::Error {
                req_id: Some(live),
                error: BackendError::LineLimit { limit: 100 },
            },
            &rec,
        );
        assert!(matches!(p.status(), PanelStatus::Error(m) if m.contains("line limit")));
    }

    #[test]
    fn symbol_resolution_on_enter() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Day1, false);
        p.request_symbol("  aapl ", &rec);
        let cmds = rec.take();
        let req = match &cmds[..] {
            [Command::SearchContracts { req_id, pattern }] => {
                assert_eq!(pattern, "aapl");
                *req_id
            }
            c => panic!("unexpected {c:?}"),
        };
        p.handle_event(
            Event::ContractSearchResults {
                req_id: req,
                results: vec![desc(aapl(), "APPLE INC")],
            },
            &rec,
        );
        assert_eq!(p.contract(), Some(&aapl()));
        assert_eq!(p.description(), "APPLE INC");
        assert_eq!(rec.take().len(), 2);
        // No match.
        p.request_symbol("ZZZZ", &rec);
        let req = ids(&rec.take())[0];
        p.handle_event(
            Event::ContractSearchResults {
                req_id: req,
                results: vec![],
            },
            &rec,
        );
        assert!(matches!(p.status(), PanelStatus::Error(m) if m.contains("ZZZZ")));
        assert_eq!(p.contract(), Some(&aapl()));
        // Typing opens the autocomplete list; empty text closes it.
        p.search.text = "AA".into();
        p.search_changed(&rec);
        let req = ids(&rec.take())[0];
        p.handle_event(
            Event::ContractSearchResults {
                req_id: req,
                results: vec![desc(aapl(), "APPLE INC")],
            },
            &rec,
        );
        assert!(p.search.open);
        assert_eq!(p.contract(), Some(&aapl()));
        p.search.text.clear();
        p.search_changed(&rec);
        assert!(!p.search.open);
        assert!(rec.take().is_empty());
        // Over-long input is truncated.
        p.request_symbol(&"X".repeat(100), &rec);
        assert!(matches!(
            &rec.take()[..],
            [Command::SearchContracts { pattern, .. }] if pattern.len() == MAX_SYMBOL_INPUT
        ));
    }

    #[test]
    fn only_user_choices_are_passed_to_the_link_group() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Day1, false);
        // Start-up resolution: not passed on.
        p.set_pending_symbol("AAPL");
        p.on_connected(&rec);
        let req = ids(&rec.take())[0];
        p.handle_event(
            Event::ContractSearchResults {
                req_id: req,
                results: vec![desc(aapl(), "APPLE INC")],
            },
            &rec,
        );
        assert_eq!(p.contract(), Some(&aapl()));
        assert!(p.take_symbol_change().is_none());
        rec.take();
        // Enter in the symbol field: passed on.
        p.request_symbol("MSFT", &rec);
        let req = ids(&rec.take())[0];
        let msft = ContractRef::stock("MSFT", "NASDAQ");
        p.handle_event(
            Event::ContractSearchResults {
                req_id: req,
                results: vec![desc(msft.clone(), "MICROSOFT")],
            },
            &rec,
        );
        assert_eq!(
            p.take_symbol_change(),
            Some((msft.clone(), "MICROSOFT".into()))
        );
        assert!(p.take_symbol_change().is_none());
        // Autocomplete pick: passed on; loads from elsewhere: not.
        p.load_by_user(aapl(), "APPLE INC", &rec);
        assert_eq!(p.take_symbol_change().map(|c| c.0), Some(aapl()));
        p.load(msft, "", &rec);
        assert!(p.take_symbol_change().is_none());
    }

    #[test]
    fn restored_contract_loads_on_connect() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Hour1, false);
        p.set_pending_symbol("X");
        p.restore_contract(aapl(), "APPLE INC");
        assert!(rec.take().is_empty());
        assert!(p.pending_symbol().is_none());
        assert_eq!(p.title(), "AAPL · 1h");
        p.on_connected(&rec);
        let cmds = rec.take();
        assert!(matches!(
            &cmds[..],
            [
                Command::RequestHistory { .. },
                Command::SubscribeBars { .. }
            ]
        ));
    }

    #[test]
    fn pending_symbol_waits_for_connection() {
        let rec = Recorder::default();
        let mut p = ChartPanel::new(1, Timeframe::Day1, false);
        p.set_pending_symbol("SPY");
        assert!(rec.take().is_empty());
        p.on_connected(&rec);
        assert!(matches!(
            &rec.take()[..],
            [Command::SearchContracts { pattern, .. }] if pattern == "SPY"
        ));
        // Reconnect with a loaded contract reloads it.
        let mut p = loaded_panel(&rec);
        p.on_disconnected();
        p.on_connected(&rec);
        let cmds = rec.take();
        assert_eq!(cmds.len(), 2, "{cmds:?}");
    }

    #[test]
    fn contract_details_set_sessions_and_decimals() {
        use jiff::civil::date;
        use tenv_core::{DayOverride, SessionSchedule};
        let rec = Recorder::default();
        let mut p = loaded_panel(&rec);
        let mut schedule = SessionSchedule::us_equities();
        schedule.set_override(date(2026, 7, 3), DayOverride::Closed);
        let details = Arc::new(ContractDetails {
            contract: aapl(),
            con_id: Some(265598),
            long_name: "APPLE INC".into(),
            min_tick: Some(0.01),
            time_zone: "America/New_York".into(),
            schedule: Arc::new(schedule),
        });
        // Details for another contract are ignored.
        let other = Arc::new(ContractDetails {
            contract: ContractRef::stock("MSFT", "NASDAQ"),
            ..(*details).clone()
        });
        p.handle_event(Event::ContractDetails(other), &rec);
        assert!(p.details().is_none());
        p.handle_event(Event::ContractDetails(details.clone()), &rec);
        assert_eq!(p.details(), Some(&*details));
        assert!(Arc::ptr_eq(
            p.chart().series().schedule(),
            &details.schedule
        ));
        assert!(rec.take().is_empty(), "details never trigger requests");
        // A reload keeps the known sessions; another symbol forgets them.
        p.set_timeframe(Timeframe::Hour1, &rec);
        assert!(Arc::ptr_eq(
            p.chart().series().schedule(),
            &details.schedule
        ));
        p.load(ContractRef::stock("MSFT", "NASDAQ"), "MICROSOFT", &rec);
        assert!(p.details().is_none());
        assert!(!Arc::ptr_eq(
            p.chart().series().schedule(),
            &details.schedule
        ));
    }
}
