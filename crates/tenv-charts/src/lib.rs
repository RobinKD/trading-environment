//! egui chart widget for Trading Environment, drawn with egui's painter.
//!
//! - [`BarSeries`]: backend-independent bar data (history, scroll-back, live updates) with
//!   per-bar metadata precomputed on arrival (regular-hours flag, local time, time-axis mark).
//! - [`TimeScale`] / [`PriceScale`]: pure view transforms (bar index <-> x, price <-> y),
//!   pan/zoom and auto-fit.
//! - [`Chart`]: the widget. Candles, OHLC bars or a close line; a volume pane; bar-index time
//!   axis labelled in the exchange time zone; auto/manual price axis; crosshair with OHLC
//!   readout; last-price line; extended-hours shading; scroll-back requests
//!   ([`ChartOutput::need_older`]).
//! - [`ChartLayer`]: extension point for indicator overlays and drawings (not implemented yet).
//!
//! Rendering touches only visible bars and does not request repaints by itself: egui repaints
//! on input, and the app on new data.

pub mod chart;
pub mod layer;
pub mod layout;
pub mod scrollback;
pub mod series;
pub mod style;
pub mod ticks;
pub mod timelabels;
pub mod view;

pub use chart::{Chart, ChartOutput};
pub use layer::{ChartLayer, LayerPaintContext, PaneTarget};
pub use scrollback::ScrollBack;
pub use series::{BarMeta, BarSeries, RthClassifier, SeriesChange};
pub use style::{ChartStyle, ChartType};
pub use timelabels::TimeMark;
pub use view::{PriceScale, TimeScale};
