//! Core domain types and infrastructure for Trading Environment.
//!
//! This crate is UI- and broker-agnostic: instrument and market-data types, exchange session
//! definitions and bar aggregation.

pub mod aggregate;
pub mod bar;
pub mod contract;
pub mod market_data;
pub mod quote;
pub mod session;
pub mod timeframe;

pub use aggregate::{bucket_for, resample, AggregateError, BarAggregator, BarUpdate, Bucket};
pub use bar::Bar;
pub use contract::{ContractDescription, ContractError, ContractKey, ContractRef, SecType};
pub use market_data::MarketDataType;
pub use quote::Quote;
pub use session::{
    DayOverride, DayTime, LocalSpan, SessionError, SessionSchedule, TradingDay, UtcSpan,
    WeeklyTemplate,
};
pub use timeframe::{Timeframe, TimeframeParseError};
