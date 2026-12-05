//! UI <-> backend protocol.
//!
//! The UI sends [`Command`]s and receives [`Event`]s. Every request and subscription carries a
//! [`RequestId`] chosen by the UI (see [`crate::BackendHandle::next_request_id`]); responses,
//! updates and errors echo it back so the UI
//! can route them to the right panel.

use std::fmt;
use std::sync::Arc;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};

use crate::aggregate::BarUpdate;
use crate::bar::Bar;
use crate::contract::{ContractDescription, ContractKey, ContractRef};
use crate::market_data::MarketDataType;
use crate::quote::Quote;
use crate::session::SessionSchedule;
use crate::timeframe::Timeframe;

/// Identifier of a request or subscription, unique per backend handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// TWS / IB Gateway connection parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub host: String,
    /// 7497 = TWS paper, 7496 = TWS live.
    pub port: u16,
    pub client_id: i32,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: PAPER_PORT,
            client_id: 1,
        }
    }
}

/// TWS paper-trading API port.
pub const PAPER_PORT: u16 = 7497;
/// TWS live-trading API port.
pub const LIVE_PORT: u16 = 7496;
/// IB Gateway live-trading API port (treated as live too, conservatively).
pub const GATEWAY_LIVE_PORT: u16 = 4001;
/// Longest accepted host name (DNS limit).
pub const MAX_HOST_LEN: usize = 253;

/// Why a [`ConnectionConfig`] is unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionConfigError {
    #[error("the host is empty")]
    EmptyHost,
    #[error("the host is too long (max {MAX_HOST_LEN} characters)")]
    HostTooLong,
    #[error("the host contains invalid characters")]
    InvalidHost,
    #[error("the port must be between 1 and 65535")]
    InvalidPort,
    #[error("the client id must not be negative")]
    NegativeClientId,
}

impl ConnectionConfig {
    /// Checks host, port and client id. Hosts are names or IP addresses (IPv6 without brackets).
    pub fn validate(&self) -> Result<(), ConnectionConfigError> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err(ConnectionConfigError::EmptyHost);
        }
        if host.len() > MAX_HOST_LEN {
            return Err(ConnectionConfigError::HostTooLong);
        }
        if !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'))
        {
            return Err(ConnectionConfigError::InvalidHost);
        }
        if self.port == 0 {
            return Err(ConnectionConfigError::InvalidPort);
        }
        if self.client_id < 0 {
            return Err(ConnectionConfigError::NegativeClientId);
        }
        Ok(())
    }

    /// `host:port` for a socket connect (`[v6]:port` for IPv6 addresses).
    pub fn address(&self) -> String {
        let host = self.host.trim();
        if host.contains(':') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// Whether the port is a live-trading port: TWS's 7496 or IB Gateway's 4001.
    pub fn is_live_port(&self) -> bool {
        self.port == LIVE_PORT || self.port == GATEWAY_LIVE_PORT
    }
}

/// Which implementation is behind the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendKind {
    Tws,
    Mock,
}

/// Connection status reported by the backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected {
        /// TWS server version (0 for the mock).
        server_version: i32,
        backend: BackendKind,
    },
    /// Connection lost; retrying (attempt counts from 1).
    Reconnecting {
        attempt: u32,
    },
    /// Connected to TWS, but TWS has lost its own connection to IB's servers (IB notices 1100 /
    /// 2110). No market data flows; subscriptions are dropped and the backend reports
    /// [`Connected`](Self::Connected) again once TWS is back online.
    LinkLost {
        server_version: i32,
    },
}

/// The kind of account the backend is connected to, for the "LIVE" / "PAPER" badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TradingMode {
    /// Paper-trading account (IB account ids starting with `D`).
    Paper,
    /// Live account: real money.
    Live,
    /// Not known (mock, or TWS reported no account).
    #[default]
    Unknown,
}

/// Contract details the backend sends with history (time zone, trading / regular hours, min
/// tick), so charts get holiday-aware sessions and correct price decimals.
///
/// Sent as [`Event::ContractDetails`] before the [`Event::HistoricalBars`] of a request.
#[derive(Debug, Clone, PartialEq)]
pub struct ContractDetails {
    /// The contract as the UI asked for it (route by [`ContractRef::key`]).
    pub contract: ContractRef,
    /// IB contract id of the instrument the data comes from (for a continuous future: the
    /// current front month), if known.
    pub con_id: Option<i32>,
    /// Human-readable name, e.g. `APPLE INC`.
    pub long_name: String,
    /// Minimum price increment, if known (finite and > 0).
    pub min_tick: Option<f64>,
    /// Exchange time zone (IANA name).
    pub time_zone: String,
    /// Sessions: the default template for the instrument with the exchange's actual trading and
    /// regular hours (holidays, early closes) loaded for the days the backend knows.
    pub schedule: Arc<SessionSchedule>,
}

/// Most price decimals derived from a min tick.
pub const MAX_TICK_DECIMALS: usize = 8;

impl ContractDetails {
    /// The key panels route these details by.
    pub fn key(&self) -> ContractKey {
        self.contract.key()
    }

    /// Price decimals implied by the min tick (`0.25` -> 2, `0.1` -> 1, `0.005` -> 3), or
    /// `None` without a usable min tick.
    pub fn price_decimals(&self) -> Option<usize> {
        self.min_tick.and_then(decimals_for_tick)
    }
}

/// Number of decimals needed to show multiples of `tick` exactly (at most
/// [`MAX_TICK_DECIMALS`]); `None` for non-finite or non-positive ticks.
pub fn decimals_for_tick(tick: f64) -> Option<usize> {
    if !(tick.is_finite() && tick > 0.0) {
        return None;
    }
    (0..=MAX_TICK_DECIMALS)
        .find(|&d| {
            let scaled = tick * 10f64.powi(d as i32);
            let rounded = scaled.round();
            rounded >= 1.0 && (scaled - rounded).abs() <= 1e-6 * scaled
        })
        .or(Some(MAX_TICK_DECIMALS))
}

/// A history length, mapping 1:1 onto IB duration strings (`"60 S"`, `"5 D"`, `"2 W"`, `"6 M"`,
/// `"1 Y"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HistoryDuration {
    Seconds(u32),
    Days(u32),
    Weeks(u32),
    Months(u32),
    Years(u32),
}

impl HistoryDuration {
    /// The IB duration string.
    pub fn ib_string(self) -> String {
        match self {
            HistoryDuration::Seconds(n) => format!("{n} S"),
            HistoryDuration::Days(n) => format!("{n} D"),
            HistoryDuration::Weeks(n) => format!("{n} W"),
            HistoryDuration::Months(n) => format!("{n} M"),
            HistoryDuration::Years(n) => format!("{n} Y"),
        }
    }

    /// `true` if the duration is zero.
    pub fn is_zero(self) -> bool {
        matches!(
            self,
            HistoryDuration::Seconds(0)
                | HistoryDuration::Days(0)
                | HistoryDuration::Weeks(0)
                | HistoryDuration::Months(0)
                | HistoryDuration::Years(0)
        )
    }

    /// `end - self` in calendar terms (days of 24 h; months/years by the UTC calendar, clamping
    /// the day to the month's end), saturating at the minimum representable time.
    pub fn before(self, end: Timestamp) -> Timestamp {
        const DAY: i64 = 86_400;
        let secs = |n: i64| end.checked_sub(SignedDuration::from_secs(n)).ok();
        let months = |n: i64| {
            let span = Span::new().try_months(n).ok()?;
            end.to_zoned_datetime(TimeZone::UTC)
                .checked_sub(span)
                .ok()
                .map(|z| z.timestamp())
        };
        let r = match self {
            HistoryDuration::Seconds(n) => secs(n.into()),
            HistoryDuration::Days(n) => secs(i64::from(n) * DAY),
            HistoryDuration::Weeks(n) => secs(i64::from(n) * 7 * DAY),
            HistoryDuration::Months(n) => months(n.into()),
            HistoryDuration::Years(n) => n.checked_mul(12).and_then(|m| months(m.into())),
        };
        r.unwrap_or(Timestamp::MIN)
    }
}

/// Which bars a history request wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryRange {
    /// Bars in `[end - duration, end)`; `end = None` means "now". Initial chart load.
    EndDuration {
        end: Option<Timestamp>,
        duration: HistoryDuration,
    },
    /// The `count` bars immediately before `before` (exclusive). Scroll-back.
    Before { before: Timestamp, count: u32 },
}

/// A historical-bars request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryRequest {
    pub contract: ContractRef,
    pub timeframe: Timeframe,
    pub range: HistoryRange,
    /// Only regular trading hours (IB `useRTH`); bars are then bucketed with
    /// [`SessionMode::Regular`](crate::SessionMode::Regular) (first intraday bar at the RTH open).
    pub regular_hours_only: bool,
}

/// Market-data line usage, for the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineUsage {
    pub used: usize,
    pub limit: usize,
}

/// Errors reported by a backend, with or without a request id.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum BackendError {
    #[error("not connected")]
    NotConnected,
    #[error("unknown contract: {0}")]
    UnknownContract(String),
    #[error("market-data line limit reached ({limit} lines)")]
    LineLimit { limit: usize },
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("request id already in use")]
    DuplicateRequestId,
    #[error("unknown request id")]
    UnknownRequest,
    #[error("upstream error {code}: {message}")]
    Upstream { code: i32, message: String },
    #[error("connection error: {0}")]
    Connection(String),
    #[error("backend channel closed")]
    Closed,
}

/// Commands from the UI to the backend.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Connect(ConnectionConfig),
    Disconnect,
    /// Contract lookup for autocomplete; answered by [`Event::ContractSearchResults`].
    SearchContracts {
        req_id: RequestId,
        pattern: String,
    },
    /// Answered by one [`Event::HistoricalBars`] (or an [`Event::Error`]).
    RequestHistory {
        req_id: RequestId,
        request: HistoryRequest,
    },
    CancelHistory {
        req_id: RequestId,
    },
    /// Streams [`Event::Quote`] (and [`Event::MarketDataType`]) until unsubscribed.
    SubscribeQuotes {
        req_id: RequestId,
        contract: ContractRef,
    },
    UnsubscribeQuotes {
        req_id: RequestId,
    },
    /// Streams [`Event::Bars`] for `timeframe`, built from 5-second bars and ticks, until
    /// unsubscribed. The first event carries the bar forming at subscription time.
    SubscribeBars {
        req_id: RequestId,
        contract: ContractRef,
        timeframe: Timeframe,
        /// Regular trading hours only: data outside RTH is dropped and bars are bucketed with
        /// [`SessionMode::Regular`](crate::SessionMode::Regular), like history with
        /// [`HistoryRequest::regular_hours_only`].
        regular_hours_only: bool,
    },
    UnsubscribeBars {
        req_id: RequestId,
    },
    /// Preferred market-data type (IB `reqMarketDataType`). The backend falls back to delayed
    /// data where not entitled and reports the effective type per subscription.
    SetMarketDataType(MarketDataType),
    /// Stops the backend task.
    Shutdown,
}

/// Events from the backend to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connection(ConnectionState),
    ContractSearchResults {
        req_id: RequestId,
        results: Vec<ContractDescription>,
    },
    /// Historical bars, oldest first. `start..end` is the time range the response covers (bars
    /// may be absent inside it because of sessions or gaps). The last bar may be partial if the
    /// range reaches "now".
    HistoricalBars {
        req_id: RequestId,
        timeframe: Timeframe,
        bars: Vec<Bar>,
        start: Timestamp,
        end: Timestamp,
    },
    /// Live bar update for a [`Command::SubscribeBars`] subscription.
    Bars {
        req_id: RequestId,
        update: BarUpdate,
    },
    /// Quote snapshot for a [`Command::SubscribeQuotes`] subscription.
    Quote {
        req_id: RequestId,
        quote: Quote,
    },
    /// The effective market-data type of a subscription (sent on subscribe and on change).
    MarketDataType {
        req_id: RequestId,
        market_data_type: MarketDataType,
    },
    LineUsage(LineUsage),
    /// Contract details (sessions, min tick) for a contract the UI asked about; sent before the
    /// history of that contract. Not tied to one request: every panel showing the contract can
    /// use them.
    ContractDetails(Arc<ContractDetails>),
    /// The kind of account behind the connection (sent after [`ConnectionState::Connected`]).
    TradingMode(TradingMode),
    Error {
        req_id: Option<RequestId>,
        error: BackendError,
    },
}

impl Event {
    /// Events that may be dropped under back-pressure because a newer one supersedes them:
    /// quote snapshots and forming-bar updates that close no bar.
    pub fn is_coalescable(&self) -> bool {
        match self {
            Event::Quote { .. } => true,
            Event::Bars { update, .. } => update.closed.is_empty(),
            _ => false,
        }
    }

    /// The request id the event refers to, if any.
    pub fn req_id(&self) -> Option<RequestId> {
        match self {
            Event::ContractSearchResults { req_id, .. }
            | Event::HistoricalBars { req_id, .. }
            | Event::Bars { req_id, .. }
            | Event::Quote { req_id, .. }
            | Event::MarketDataType { req_id, .. } => Some(*req_id),
            Event::Error { req_id, .. } => *req_id,
            Event::Connection(_)
            | Event::LineUsage(_)
            | Event::ContractDetails(_)
            | Event::TradingMode(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i16, mo: i8, d: i8, h: i8) -> Timestamp {
        jiff::civil::date(y, mo, d)
            .at(h, 0, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn duration_ib_strings() {
        assert_eq!(HistoryDuration::Seconds(60).ib_string(), "60 S");
        assert_eq!(HistoryDuration::Days(5).ib_string(), "5 D");
        assert_eq!(HistoryDuration::Weeks(2).ib_string(), "2 W");
        assert_eq!(HistoryDuration::Months(6).ib_string(), "6 M");
        assert_eq!(HistoryDuration::Years(1).ib_string(), "1 Y");
        assert!(HistoryDuration::Days(0).is_zero());
    }

    #[test]
    fn duration_before_uses_calendar_months() {
        let end = utc(2026, 3, 31, 12);
        assert_eq!(HistoryDuration::Months(1).before(end), utc(2026, 2, 28, 12));
        assert_eq!(HistoryDuration::Years(1).before(end), utc(2025, 3, 31, 12));
        assert_eq!(HistoryDuration::Days(2).before(end), utc(2026, 3, 29, 12));
        assert_eq!(HistoryDuration::Years(u32::MAX).before(end), Timestamp::MIN);
    }

    #[test]
    fn connection_config_validation_and_address() {
        let ok = ConnectionConfig::default();
        assert_eq!(ok.validate(), Ok(()));
        assert_eq!(ok.address(), "127.0.0.1:7497");
        assert!(!ok.is_live_port());
        let c = |host: &str, port: u16, client_id: i32| ConnectionConfig {
            host: host.into(),
            port,
            client_id,
        };
        assert_eq!(
            c("", 7497, 1).validate(),
            Err(ConnectionConfigError::EmptyHost)
        );
        assert_eq!(
            c("  ", 7497, 1).validate(),
            Err(ConnectionConfigError::EmptyHost)
        );
        assert_eq!(
            c(&"a".repeat(MAX_HOST_LEN + 1), 7497, 1).validate(),
            Err(ConnectionConfigError::HostTooLong)
        );
        assert_eq!(
            c("host name", 7497, 1).validate(),
            Err(ConnectionConfigError::InvalidHost)
        );
        assert_eq!(
            c("tws/../x", 7497, 1).validate(),
            Err(ConnectionConfigError::InvalidHost)
        );
        assert_eq!(
            c("tws", 0, 1).validate(),
            Err(ConnectionConfigError::InvalidPort)
        );
        assert_eq!(
            c("tws", 7497, -1).validate(),
            Err(ConnectionConfigError::NegativeClientId)
        );
        assert_eq!(c("::1", 7496, 0).address(), "[::1]:7496");
        assert!(c("::1", 7496, 0).is_live_port());
        assert_eq!(c(" gw.local ", 4002, 7).address(), "gw.local:4002");
    }

    #[test]
    fn tick_decimals() {
        assert_eq!(decimals_for_tick(0.25), Some(2));
        assert_eq!(decimals_for_tick(0.1), Some(1));
        assert_eq!(decimals_for_tick(0.01), Some(2));
        assert_eq!(decimals_for_tick(0.005), Some(3));
        assert_eq!(decimals_for_tick(0.0001), Some(4));
        assert_eq!(decimals_for_tick(1.0), Some(0));
        assert_eq!(decimals_for_tick(5.0), Some(0));
        assert_eq!(decimals_for_tick(0.03125), Some(5));
        assert_eq!(decimals_for_tick(1e-12), Some(MAX_TICK_DECIMALS));
        assert_eq!(decimals_for_tick(0.0), None);
        assert_eq!(decimals_for_tick(-0.25), None);
        assert_eq!(decimals_for_tick(f64::NAN), None);
        let d = ContractDetails {
            contract: crate::ContractRef::stock("AAPL", "NASDAQ"),
            con_id: Some(265598),
            long_name: "APPLE INC".into(),
            min_tick: Some(0.01),
            time_zone: "America/New_York".into(),
            schedule: Arc::new(SessionSchedule::us_equities()),
        };
        assert_eq!(d.price_decimals(), Some(2));
        assert_eq!(d.key(), crate::ContractRef::stock("AAPL", "NASDAQ").key());
        let ev = Event::ContractDetails(Arc::new(d));
        assert_eq!(ev.req_id(), None);
        assert!(!ev.is_coalescable());
    }

    #[test]
    fn coalescable_events() {
        let q = Event::Quote {
            req_id: RequestId(1),
            quote: Quote::default(),
        };
        assert!(q.is_coalescable());
        assert_eq!(q.req_id(), Some(RequestId(1)));
        let t = utc(2026, 3, 31, 12);
        let closing = Event::Bars {
            req_id: RequestId(2),
            update: BarUpdate {
                closed: vec![Bar::from_trade(t, 1.0, 1.0)],
                forming: None,
                changed: true,
            },
        };
        assert!(!closing.is_coalescable());
        assert!(!Event::LineUsage(LineUsage {
            used: 1,
            limit: 100
        })
        .is_coalescable());
    }
}
