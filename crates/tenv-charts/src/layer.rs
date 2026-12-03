//! Extension points for overlays (indicators, drawings) and extra panes.
//!
//! Nothing here is implemented by this crate yet. Indicators (SMA, Bollinger Bands, ...) and
//! drawings (horizontal and trend lines) will implement [`ChartLayer`] and be attached to a
//! [`Chart`](crate::Chart) with [`Chart::add_layer`](crate::Chart::add_layer). Sub-pane
//! indicators (RSI, MACD, ...) will get their own pane: the chart lays panes out with
//! [`split_panes`](crate::layout::split_panes), which already takes any number of weights.

use egui::{Painter, Rect};

use crate::series::BarSeries;
use crate::style::ChartStyle;
use crate::view::{PriceScale, TimeScale};

/// Which pane a layer draws into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneTarget {
    /// The main price pane (overlays such as moving averages, drawings).
    Price,
}

/// Everything a layer needs to paint one frame.
pub struct LayerPaintContext<'a> {
    pub painter: &'a Painter,
    /// The pane's plot rectangle (without axes).
    pub rect: Rect,
    pub series: &'a BarSeries,
    /// Inclusive range of visible bar indices.
    pub visible: (usize, usize),
    pub time: &'a TimeScale,
    pub price: &'a PriceScale,
    pub style: &'a ChartStyle,
}

/// Something drawn on top of the bars of a pane.
pub trait ChartLayer {
    /// Short name for legends and menus.
    fn name(&self) -> &str;

    fn target(&self) -> PaneTarget {
        PaneTarget::Price
    }

    /// The layer's value range over bars `visible` (inclusive), so auto-fit includes it.
    fn value_range(&self, _series: &BarSeries, _visible: (usize, usize)) -> Option<(f64, f64)> {
        None
    }

    /// Called when bars were replaced, appended or prepended, so incremental state can update.
    fn on_series_changed(&mut self, _series: &BarSeries) {}

    fn paint(&self, ctx: &LayerPaintContext<'_>);
}
