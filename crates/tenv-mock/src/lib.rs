//! Deterministic fake market-data backend.
//!
//! [`MockBackend`] implements [`tenv_core::MarketDataBackend`] so the app runs identically with
//! `--mock` as on TWS. Highlights:
//! - a fixed searchable [`Universe`] of US stocks/ETFs, futures (front month + CONTFUT) and indices,
//! - seedable, deterministic price paths ([`path`]) that are consistent between history at any
//!   timeframe and live 5-second bars/ticks, and respect exchange sessions,
//! - simulated delayed data for symbols without entitlement, line limits and usage events through
//!   the shared [`tenv_core::SubscriptionRegistry`],
//! - a simulated clock with configurable speed, driven by Tokio time (tests use a paused clock).

pub mod backend;
pub mod path;
pub mod rng;
pub mod universe;

pub use backend::{MockBackend, MockConfig, MockError};
pub use universe::{Instrument, Universe};
