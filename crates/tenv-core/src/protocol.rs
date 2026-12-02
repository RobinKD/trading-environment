//! UI <-> backend protocol.
//!
//! The UI sends [`Command`]s and receives [`Event`]s. Every request and subscription carries a
//! [`RequestId`] chosen by the UI (see [`crate::BackendHandle::next_request_id`]); responses,
//! updates and errors echo it back so the UI
//! can route them to the right panel.

use std::fmt;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};

use crate::aggregate::BarUpdate;
use crate::bar::Bar;
use crate::contract::{ContractDescription, ContractRef};
use crate::market_data::MarketDataType;
use crate::quote::Quote;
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
            port: 7497,
            client_id: 1,
        }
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
            Event::Connection(_) | Event::LineUsage(_) => None,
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
