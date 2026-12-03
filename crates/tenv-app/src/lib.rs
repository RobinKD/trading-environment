//! Trading Environment desktop app: chart panels driven by a market-data backend (`tenv-mock`
//! for now) on a background thread.
//!
//! The modules live in this library so the app logic can be tested without a window.

pub mod panel;
pub mod sink;
pub mod state;
