//! Trading Environment desktop app: eframe + egui_dock shell around `tenv-charts`, driven by a
//! market-data backend (`tenv-mock` for now) on a background thread.
//!
//! The binary is `trading-environment` (`src/main.rs`); the modules live in this library so the
//! app logic can be tested without a window.

pub mod app;
pub mod args;
pub mod panel;
pub mod panel_ui;
pub mod sink;
pub mod state;

pub use app::TradingApp;
pub use args::{Args, ChartSpec};
