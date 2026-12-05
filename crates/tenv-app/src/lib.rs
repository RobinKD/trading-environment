//! Trading Environment desktop app: eframe + egui_dock shell around `tenv-charts`, driven by a
//! market-data backend (`tenv-ib` for TWS, or `tenv-mock`) on a background thread, with watchlists and layouts
//! stored by `tenv-store`.
//!
//! The binary is `trading-environment` (`src/main.rs`); the modules live in this library so the
//! app logic can be tested without a window.

pub mod app;
pub mod args;
pub mod confirm;
pub mod connection;
pub mod layout;
pub mod linking;
pub mod logfile;
pub mod panel;
pub mod panel_ui;
pub mod sink;
pub mod state;
pub mod storage;
pub mod watchlist;
pub mod watchlist_ui;
pub mod widgets;

pub use app::TradingApp;
pub use args::{Args, ChartSpec};
