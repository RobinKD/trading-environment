//! Interactive Brokers TWS backend for Trading Environment.
//!
//! [`TwsBackend`] implements tenv-core's [`MarketDataBackend`] over the `ibapi` crate, speaking
//! the same `Command` / `Event` protocol as the mock: connection with auto-reconnect, contract
//! search, contract details (sessions, min tick), history, live bars and quotes with the
//! real-time -> delayed fallback, and line usage.
//!
//! **Read-only.** The backend requests market data and contract information only; it has no
//! code path that places, modifies or cancels orders (a test scans the sources to keep it that
//! way). Enabling TWS's "Read-Only API" setting is still recommended.
//!
//! Layout:
//! - [`api`]: the trait boundary ([`TwsApi`], [`Connector`]) and its plain data types.
//! - [`adapter`]: the `ibapi` implementation of that boundary.
//! - [`engine`]: the backend task (connection state machine, lines, history).
//! - [`mapping`], [`history`], [`quotes`], [`mdtype`], [`errors`], [`backoff`]: pure mapping
//!   and state-machine logic, unit-tested without TWS.
//! - [`logging`]: account-id masking for the `--log-tws` file.

pub mod adapter;
pub mod api;
pub mod backoff;
pub mod engine;
pub mod errors;
pub mod history;
pub mod logging;
pub mod mapping;
pub mod mdtype;
pub mod quotes;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod fake;

use std::sync::Arc;

pub use api::{Connector, TwsApi};
pub use engine::{trading_mode, EngineOptions};
pub use errors::MIN_SERVER_VERSION;
pub use logging::{mask_account_ids, MaskingWriter};
use tenv_core::{BackendContext, MarketDataBackend};

/// The TWS market-data backend.
pub struct TwsBackend {
    connector: Arc<dyn Connector>,
    options: EngineOptions,
}

impl TwsBackend {
    /// A backend connecting through `ibapi`.
    pub fn new() -> Self {
        Self::with_connector(Arc::new(adapter::IbConnector), EngineOptions::default())
    }

    /// A backend over any [`Connector`] (tests use a fake TWS).
    pub fn with_connector(connector: Arc<dyn Connector>, options: EngineOptions) -> Self {
        Self { connector, options }
    }
}

impl Default for TwsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MarketDataBackend for TwsBackend {
    fn run(self, ctx: BackendContext) -> impl std::future::Future<Output = ()> + Send {
        engine::Engine::new(self.connector, self.options).run(ctx)
    }
}
