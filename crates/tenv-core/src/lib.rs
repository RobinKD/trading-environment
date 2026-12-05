//! Core domain types and infrastructure for Trading Environment.
//!
//! This crate is UI- and broker-agnostic. It contains:
//! - instrument and market-data types ([`ContractRef`], [`Bar`], [`Timeframe`], [`Quote`],
//!   [`MarketDataType`]),
//! - exchange session definitions ([`SessionSchedule`]),
//! - bar aggregation from 5-second bars and ticks ([`BarAggregator`], [`resample`]),
//! - the UI <-> backend protocol ([`Command`], [`Event`]) and the [`MarketDataBackend`] trait,
//! - a reusable ref-counted [`SubscriptionRegistry`] for market-data lines.

pub mod aggregate;
pub mod backend;
pub mod bar;
pub mod contract;
pub mod market_data;
pub mod protocol;
pub mod quote;
pub mod session;
pub mod subscription;
pub mod time;
pub mod timeframe;

pub use aggregate::{
    bar_time, bucket_for, resample, AggregateError, BarAggregator, BarUpdate, Bucket,
};
pub use backend::{
    spawn_backend, BackendContext, BackendHandle, EventSink, MarketDataBackend, SpawnError, WakeFn,
    DEFAULT_EVENT_CAPACITY,
};
pub use bar::Bar;
pub use contract::{ContractDescription, ContractError, ContractKey, ContractRef, SecType};
pub use market_data::MarketDataType;
pub use protocol::{
    decimals_for_tick, BackendError, BackendKind, Command, ConnectionConfig, ConnectionConfigError,
    ConnectionState, ContractDetails, Event, HistoryDuration, HistoryRange, HistoryRequest,
    LineUsage, RequestId, TradingMode, LIVE_PORT, PAPER_PORT,
};
pub use quote::Quote;
pub use session::{
    is_supported_time, DayOverride, DayTime, LocalSpan, SessionError, SessionMode, SessionSchedule,
    TradingDay, UtcSpan, WeeklyTemplate,
};
pub use subscription::{
    Acquire, DataKind, LineKey, Release, SubscriptionError, SubscriptionRegistry,
    DEFAULT_LINE_LIMIT,
};
pub use time::{time_zone, UnknownTimeZone};
pub use timeframe::{Timeframe, TimeframeParseError};
