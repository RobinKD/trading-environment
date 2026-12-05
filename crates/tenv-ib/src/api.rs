//! The boundary between the backend engine and the TWS client library.
//!
//! The engine ([`crate::engine`]) only talks to TWS through [`TwsApi`] / [`Connector`], using the
//! plain types below. [`crate::adapter`] implements them on top of `ibapi`; tests implement them
//! with a scripted fake, since `ibapi` has no public test server. Keeping `ibapi` types out of the
//! engine also keeps the read-only guarantee easy to check: nothing here can place, modify or
//! cancel an order.

use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use jiff::civil::Date;
use jiff::Timestamp;
use tenv_core::{ConnectionConfig, ContractRef, HistoryDuration, MarketDataType};

/// A notice (error or warning) from TWS: IB's numeric code and its message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub code: i32,
    pub message: String,
}

impl Notice {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// Errors from [`TwsApi`] and [`Connector`] calls.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TwsError {
    /// TWS answered the request with an error notice (e.g. 200 "No security definition").
    #[error("{0}")]
    Notice(Notice),
    /// The connected TWS is too old for the client.
    #[error("server version {actual} too old (need {required}): {feature}")]
    ServerVersion {
        required: i32,
        actual: i32,
        feature: String,
    },
    /// Paper TWS waits for the user to accept its paper-trading disclaimer.
    #[error("paper-trading disclaimer not accepted")]
    PaperDisclaimer,
    /// Another API client uses the same client id.
    #[error("client id {0} already in use")]
    ClientIdInUse(i32),
    /// Nothing accepted the connection (TWS not running, API disabled, wrong port).
    #[error("connection failed: {0}")]
    ConnectFailed(String),
    /// TWS closed the handshake (e.g. the host is not a trusted IP).
    #[error("connection rejected: {0}")]
    Rejected(String),
    /// The connection to TWS dropped.
    #[error("connection lost")]
    ConnectionLost,
    /// TWS did not answer in time.
    #[error("timed out")]
    Timeout,
    /// The request was malformed (a bug or an unsupported contract).
    #[error("invalid request: {0}")]
    Invalid(String),
    /// Anything else (decode errors, I/O).
    #[error("{0}")]
    Other(String),
}

impl TwsError {
    /// The TWS error code, for [`TwsError::Notice`].
    pub fn code(&self) -> Option<i32> {
        match self {
            TwsError::Notice(n) => Some(n.code),
            _ => None,
        }
    }

    /// Whether the error means the connection to TWS is gone.
    pub fn is_connection_lost(&self) -> bool {
        matches!(self, TwsError::ConnectionLost)
    }
}

/// An item of a streaming subscription.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent<T> {
    Data(T),
    /// A non-fatal notice for this request (e.g. 10167 "Displaying delayed market data").
    Notice(Notice),
    /// Items were lost (the consumer fell behind); state built from earlier items may be stale.
    Gap,
}

/// A notice not tied to a request: connectivity (1100/1101/1102), farm status, ...
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalNotice {
    Notice(Notice),
    /// Notices were lost; connection state must be re-derived.
    Gap,
}

/// One contract-search match (IB `reqMatchingSymbols`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SymbolMatch {
    pub con_id: i32,
    pub symbol: String,
    /// IB security type code (`STK`, `IND`, `FUT`, ...).
    pub sec_type: String,
    pub exchange: String,
    pub primary_exchange: String,
    pub currency: String,
    pub description: String,
    /// IB security type codes of derivatives listed on it (`FUT`, `OPT`, ...).
    pub derivative_sec_types: Vec<String>,
}

/// Contract details (IB `reqContractDetails`), reduced to what the app uses.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawDetails {
    pub con_id: i32,
    pub symbol: String,
    /// IB security type code (`STK`, `IND`, `FUT`, `CONTFUT`).
    pub sec_type: String,
    pub exchange: String,
    pub primary_exchange: String,
    pub currency: String,
    pub local_symbol: String,
    /// `YYYYMM` or `YYYYMMDD`, for futures.
    pub expiry: Option<String>,
    pub multiplier: Option<String>,
    pub long_name: String,
    pub min_tick: f64,
    /// IB's (often legacy) time-zone name, e.g. `US/Eastern`.
    pub time_zone_id: String,
    /// `YYYYMMDD:HHMM-YYYYMMDD:HHMM` or `YYYYMMDD:CLOSED` entries.
    pub trading_hours: Vec<String>,
    pub liquid_hours: Vec<String>,
}

/// IB historical bar sizes the backend requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IbBarSize {
    Sec5,
    Min1,
    Min2,
    Min3,
    Min5,
    Min10,
    Min15,
    Min30,
    Hour1,
    Day1,
}

impl IbBarSize {
    /// IB's bar-size string.
    pub fn ib_string(self) -> &'static str {
        match self {
            IbBarSize::Sec5 => "5 secs",
            IbBarSize::Min1 => "1 min",
            IbBarSize::Min2 => "2 mins",
            IbBarSize::Min3 => "3 mins",
            IbBarSize::Min5 => "5 mins",
            IbBarSize::Min10 => "10 mins",
            IbBarSize::Min15 => "15 mins",
            IbBarSize::Min30 => "30 mins",
            IbBarSize::Hour1 => "1 hour",
            IbBarSize::Day1 => "1 day",
        }
    }
}

/// A historical-data request as sent to TWS (`TRADES`).
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryQuery {
    pub contract: ContractRef,
    pub bar_size: IbBarSize,
    pub duration: HistoryDuration,
    /// End of the window; `None` = now (required for continuous futures).
    pub end: Option<Timestamp>,
    /// IB `useRTH`.
    pub regular_hours_only: bool,
}

/// When a historical bar starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RawBarTime {
    /// Daily (and longer) bars: the trading date.
    Date(Date),
    /// Intraday bars: the bar start.
    Time(Timestamp),
}

/// A bar as TWS sends it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawBar {
    pub time: RawBarTime,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// `None` when TWS sends none (indices).
    pub volume: Option<f64>,
}

/// A historical-data response.
#[derive(Debug, Clone, PartialEq)]
pub struct RawHistory {
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub bars: Vec<RawBar>,
}

/// Price fields of a market-data line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceField {
    Bid,
    Ask,
    Last,
    High,
    Low,
    /// Previous session's close.
    Close,
    Open,
}

/// Size fields of a market-data line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeField {
    Bid,
    Ask,
    Last,
    /// Cumulative volume of the day.
    Volume,
}

/// A market-data tick, with IB's real-time and delayed tick types folded together (`delayed`
/// tells which one TWS used).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuoteTick {
    Price {
        field: PriceField,
        price: f64,
        /// Size sent with the price (IB sends bid/ask/last prices with their size).
        size: Option<f64>,
        delayed: bool,
    },
    Size {
        field: SizeField,
        size: f64,
        delayed: bool,
    },
    /// Time of the last trade.
    LastTimestamp { time: Timestamp, delayed: bool },
    /// The data type TWS serves this line with.
    MarketDataType(MarketDataType),
}

/// A stream of subscription items; it ends with `Err` on a terminal error.
pub type ApiStream<T> = BoxStream<'static, Result<StreamEvent<T>, TwsError>>;
/// A one-shot call.
pub type ApiFuture<T> = BoxFuture<'static, Result<T, TwsError>>;

/// A connected TWS session. Read-only by construction: market data and contract lookups only.
pub trait TwsApi: Send + Sync + 'static {
    /// Server version negotiated in the handshake.
    fn server_version(&self) -> i32;
    /// Account ids TWS reported in the handshake (never logged or sent to the UI unmasked).
    fn managed_accounts(&self) -> Vec<String>;
    /// `false` once the socket is gone.
    fn is_connected(&self) -> bool;
    /// Notices without a request (connectivity, farms). The first call also yields those
    /// received during the handshake.
    fn notices(&self) -> BoxStream<'static, GlobalNotice>;
    fn matching_symbols(&self, pattern: &str) -> ApiFuture<Vec<SymbolMatch>>;
    fn contract_details(&self, contract: &ContractRef) -> ApiFuture<Vec<RawDetails>>;
    fn historical_bars(&self, query: &HistoryQuery) -> ApiFuture<RawHistory>;
    /// 5-second `TRADES` bars, all hours (the engine filters regular hours itself).
    fn realtime_bars(&self, contract: &ContractRef) -> ApiFuture<ApiStream<RawBar>>;
    /// Streaming top-of-book ticks requested with market data type `mdt`.
    fn market_data(
        &self,
        contract: &ContractRef,
        mdt: MarketDataType,
    ) -> ApiFuture<ApiStream<QuoteTick>>;
    /// Closes the connection.
    fn disconnect(&self) -> BoxFuture<'static, ()>;
}

/// Opens TWS sessions.
pub trait Connector: Send + Sync + 'static {
    fn connect(&self, config: &ConnectionConfig) -> ApiFuture<Arc<dyn TwsApi>>;
}
