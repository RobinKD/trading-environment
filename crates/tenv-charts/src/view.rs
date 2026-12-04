//! View transforms: bar index <-> x ([`TimeScale`]) and price <-> y ([`PriceScale`]).
//!
//! Both are pure state plus math so they can be unit-tested without a window.

use egui::Rangef;

/// Horizontal transform. Bar `i` is centred at `x = right - (right_index - i) * spacing`, where
/// `right` is the plot's right edge and `right_index` the (fractional) bar index shown there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeScale {
    /// Pixels per bar.
    spacing: f32,
    /// Fractional bar index at the right edge of the plot.
    right_index: f64,
    /// Keep the latest bar in view when new bars arrive.
    follow: bool,
}

impl Default for TimeScale {
    fn default() -> Self {
        Self {
            spacing: Self::DEFAULT_SPACING,
            right_index: Self::RIGHT_MARGIN_BARS,
            follow: true,
        }
    }
}

impl TimeScale {
    pub const MIN_SPACING: f32 = 0.5;
    pub const MAX_SPACING: f32 = 80.0;
    pub const DEFAULT_SPACING: f32 = 8.0;
    /// Empty space right of the latest bar after a reset, in bars.
    pub const RIGHT_MARGIN_BARS: f64 = 5.0;
    /// Bars that must stay visible at either edge when panning past the data.
    const MIN_VISIBLE_BARS: f64 = 3.0;

    pub fn spacing(&self) -> f32 {
        self.spacing
    }

    pub fn right_index(&self) -> f64 {
        self.right_index
    }

    pub fn is_following(&self) -> bool {
        self.follow
    }

    /// Screen x of the centre of (fractional) bar index `i`.
    pub fn x_of(&self, i: f64, plot_x: Rangef) -> f32 {
        let dx = (self.right_index - i) * f64::from(self.spacing);
        (f64::from(plot_x.max) - dx) as f32
    }

    /// Fractional bar index at screen x.
    pub fn index_at(&self, x: f32, plot_x: Rangef) -> f64 {
        self.right_index - f64::from(plot_x.max - x) / f64::from(self.spacing)
    }

    /// Nearest bar index at screen x (may be outside the data).
    pub fn nearest_index(&self, x: f32, plot_x: Rangef) -> i64 {
        self.index_at(x, plot_x).round() as i64
    }

    /// Number of bars that fit in the plot width.
    pub fn visible_bars(&self, plot_x: Rangef) -> f64 {
        f64::from(plot_x.span().max(0.0)) / f64::from(self.spacing)
    }

    /// Inclusive range of existing bar indices that are (at least partly) visible, or `None`.
    pub fn visible_range(&self, len: usize, plot_x: Rangef) -> Option<(usize, usize)> {
        if len == 0 || plot_x.span() <= 0.0 {
            return None;
        }
        let last = (len - 1) as f64;
        let lo = (self.index_at(plot_x.min, plot_x) - 0.5).floor().max(0.0);
        let hi = (self.right_index + 0.5).ceil().min(last);
        if lo > last || hi < 0.0 || lo > hi {
            return None;
        }
        Some((lo as usize, hi as usize))
    }

    /// Shows the latest bar near the right edge at the default zoom and resumes following.
    pub fn reset(&mut self, len: usize) {
        self.spacing = Self::DEFAULT_SPACING;
        self.right_index = last_index(len) + Self::RIGHT_MARGIN_BARS;
        self.follow = true;
    }

    /// Pans by `dx` pixels (positive = drag to the right = look at older bars).
    pub fn pan(&mut self, dx: f32, len: usize, plot_x: Rangef) {
        self.right_index -= f64::from(dx) / f64::from(self.spacing);
        self.clamp(len, plot_x);
    }

    /// Multiplies the bar spacing by `factor`, keeping the bar under `anchor_x` in place.
    pub fn zoom(&mut self, factor: f32, anchor_x: f32, len: usize, plot_x: Rangef) {
        if !(factor.is_finite() && factor > 0.0) {
            return;
        }
        let anchor = self.index_at(anchor_x, plot_x);
        self.spacing = (self.spacing * factor).clamp(Self::MIN_SPACING, Self::MAX_SPACING);
        self.right_index = anchor + f64::from(plot_x.max - anchor_x) / f64::from(self.spacing);
        self.clamp(len, plot_x);
    }

    /// Call after `n` bars were appended: keeps the latest bar in view while following.
    pub fn on_appended(&mut self, n: usize) {
        if self.follow {
            self.right_index += n as f64;
        }
    }

    /// Call after `n` bars were inserted at or before the visible area (scroll-back): keeps the
    /// same bars on screen.
    pub fn on_prepended(&mut self, n: usize) {
        self.right_index += n as f64;
    }

    /// Keeps at least a few bars visible and updates the follow flag (following while the
    /// latest bar is not right of the plot edge).
    pub fn clamp(&mut self, len: usize, plot_x: Rangef) {
        let last = last_index(len);
        let visible = self.visible_bars(plot_x);
        let min_right = Self::MIN_VISIBLE_BARS.min(last);
        let max_right = last + (visible - Self::MIN_VISIBLE_BARS).max(Self::RIGHT_MARGIN_BARS);
        self.right_index = self.right_index.clamp(min_right, max_right.max(min_right));
        self.follow = len == 0 || self.right_index + 0.5 >= last;
    }
}

fn last_index(len: usize) -> f64 {
    len.saturating_sub(1) as f64
}

/// Vertical transform of a pane: `[min, max]` mapped onto the pane's y range (max at the top).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceScale {
    min: f64,
    max: f64,
    auto: bool,
}

impl Default for PriceScale {
    fn default() -> Self {
        Self {
            min: 0.0,
            max: 1.0,
            auto: true,
        }
    }
}

impl PriceScale {
    /// Fraction of the visible range added above and below in auto mode.
    pub const AUTO_PADDING: f64 = 0.08;

    pub fn min(&self) -> f64 {
        self.min
    }

    pub fn max(&self) -> f64 {
        self.max
    }

    pub fn is_auto(&self) -> bool {
        self.auto
    }

    pub fn set_auto(&mut self, auto: bool) {
        self.auto = auto;
    }

    /// Screen y of `price`.
    pub fn y_of(&self, price: f64, plot_y: Rangef) -> f32 {
        let span = self.max - self.min;
        let frac = if span > 0.0 {
            (price - self.min) / span
        } else {
            0.5
        };
        (f64::from(plot_y.max) - frac * f64::from(plot_y.span())) as f32
    }

    /// Price at screen y.
    pub fn price_at(&self, y: f32, plot_y: Rangef) -> f64 {
        let h = f64::from(plot_y.span());
        if h <= 0.0 {
            return self.min;
        }
        self.min + f64::from(plot_y.max - y) / h * (self.max - self.min)
    }

    /// In auto mode, fits `[lo, hi]` (the visible data range) with padding. A flat range gets a
    /// small band around it. Ignored in manual mode or for non-finite input.
    pub fn fit(&mut self, lo: f64, hi: f64) {
        if !self.auto {
            return;
        }
        if let Some((a, b)) = fitted_range(lo, hi, Self::AUTO_PADDING) {
            self.min = a;
            self.max = b;
        }
    }

    /// Scales the range around its centre by dragging the price axis by `dy` pixels (drag down
    /// = compress = wider range). Switches to manual mode.
    pub fn scale_by_drag(&mut self, dy: f32) {
        let factor = f64::from(dy * 0.005).exp();
        let mid = 0.5 * (self.min + self.max);
        let half = 0.5 * (self.max - self.min) * factor;
        if half.is_finite() && half > 1e-12 * mid.abs().max(1e-12) {
            self.min = mid - half;
            self.max = mid + half;
            self.auto = false;
        }
    }

    /// Shifts the range by `dy` pixels (manual mode only; drag down = higher prices in view).
    pub fn pan(&mut self, dy: f32, plot_y: Rangef) {
        if self.auto || plot_y.span() <= 0.0 {
            return;
        }
        let d = f64::from(dy) / f64::from(plot_y.span()) * (self.max - self.min);
        self.min += d;
        self.max += d;
    }
}

/// `[lo, hi]` expanded by `padding` of its span on both sides; flat ranges get a band of 1 % of
/// the value (or a tiny absolute band around zero). Values are first clamped to
/// `+-f64::MAX / 8` so the range, its span and screen transforms of any finite price stay
/// finite.
pub fn fitted_range(lo: f64, hi: f64, padding: f64) -> Option<(f64, f64)> {
    if !(lo.is_finite() && hi.is_finite()) || lo > hi {
        return None;
    }
    const LIMIT: f64 = f64::MAX / 8.0;
    let (lo, hi) = (lo.clamp(-LIMIT, LIMIT), hi.clamp(-LIMIT, LIMIT));
    let span = hi - lo;
    if span <= f64::EPSILON * hi.abs().max(lo.abs()).max(1.0) {
        let band = (hi.abs() * 0.01).max(1e-6);
        return Some((lo - band, hi + band));
    }
    Some((lo - span * padding, hi + span * padding))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(min: f32, max: f32) -> Rangef {
        Rangef::new(min, max)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn index_x_round_trip() {
        let plot = px(0.0, 800.0);
        let mut t = TimeScale::default();
        t.reset(100);
        assert!(close(t.right_index(), 99.0 + TimeScale::RIGHT_MARGIN_BARS));
        let x = t.x_of(99.0, plot);
        assert!((x - (800.0 - 5.0 * 8.0)).abs() < 1e-4);
        for i in [0.0, 10.5, 99.0, 120.0] {
            assert!(close(t.index_at(t.x_of(i, plot), plot), i));
        }
        assert_eq!(t.nearest_index(x + 3.0, plot), 99);
        assert_eq!(t.nearest_index(x + 5.0, plot), 100);
        assert!(close(t.visible_bars(plot), 100.0));
    }

    #[test]
    fn visible_range_clamps_to_data() {
        let plot = px(0.0, 800.0);
        let mut t = TimeScale::default();
        t.reset(1000);
        assert_eq!(t.visible_range(1000, plot), Some((903, 999)));
        assert_eq!(t.visible_range(0, plot), None);
        t.reset(10);
        assert_eq!(t.visible_range(10, plot), Some((0, 9)));
        assert_eq!(t.visible_range(10, px(5.0, 5.0)), None);
    }

    #[test]
    fn zoom_keeps_anchor_bar_fixed() {
        let plot = px(100.0, 900.0);
        let mut t = TimeScale::default();
        t.reset(1000);
        let anchor_x = 500.0;
        let before = t.index_at(anchor_x, plot);
        t.zoom(2.0, anchor_x, 1000, plot);
        assert_eq!(t.spacing(), 16.0);
        assert!(close(t.index_at(anchor_x, plot), before));
        t.zoom(0.1, anchor_x, 1000, plot);
        assert!(close(t.index_at(anchor_x, plot), before));
        // Limits.
        t.zoom(1e-6, anchor_x, 1000, plot);
        assert_eq!(t.spacing(), TimeScale::MIN_SPACING);
        t.zoom(1e6, anchor_x, 1000, plot);
        assert_eq!(t.spacing(), TimeScale::MAX_SPACING);
        t.zoom(f32::NAN, anchor_x, 1000, plot);
        assert_eq!(t.spacing(), TimeScale::MAX_SPACING);
    }

    #[test]
    fn pan_clamps_and_controls_follow() {
        let plot = px(0.0, 800.0);
        let mut t = TimeScale::default();
        t.reset(1000);
        assert!(t.is_following());
        t.pan(400.0, 1000, plot); // 50 bars back
        assert!(!t.is_following());
        assert!(close(t.right_index(), 954.0));
        t.on_appended(3); // not following: view stays
        assert!(close(t.right_index(), 954.0));
        t.pan(1e7, 1000, plot);
        assert!(close(t.right_index(), 3.0));
        t.pan(-1e7, 1000, plot);
        assert!(t.is_following());
        assert!(close(t.right_index(), 999.0 + 100.0 - 3.0));
        t.reset(1000);
        t.on_appended(2);
        assert!(close(
            t.right_index(),
            1001.0 + TimeScale::RIGHT_MARGIN_BARS
        ));
        t.on_prepended(500);
        assert!(close(
            t.right_index(),
            1501.0 + TimeScale::RIGHT_MARGIN_BARS
        ));
    }

    #[test]
    fn price_transform_round_trip() {
        let plot = px(0.0, 500.0);
        let mut p = PriceScale::default();
        p.fit(100.0, 110.0);
        assert!(close(p.min(), 99.2));
        assert!(close(p.max(), 110.8));
        assert!((p.y_of(p.max(), plot) - 0.0).abs() < 1e-4);
        assert!((p.y_of(p.min(), plot) - 500.0).abs() < 1e-4);
        for price in [99.2, 105.0, 110.8, 120.0] {
            assert!((p.price_at(p.y_of(price, plot), plot) - price).abs() < 1e-3);
        }
    }

    #[test]
    fn auto_fit_and_manual_mode() {
        let mut p = PriceScale::default();
        p.fit(50.0, 50.0);
        assert!(close(p.min(), 49.5) && close(p.max(), 50.5));
        p.fit(f64::NAN, 1.0);
        assert!(close(p.min(), 49.5));
        p.fit(2.0, 1.0);
        assert!(close(p.min(), 49.5));
        p.scale_by_drag(100.0);
        assert!(!p.is_auto());
        let span = p.max() - p.min();
        assert!(close(span, 1.0 * (0.5f64).exp()));
        assert!(close(0.5 * (p.min() + p.max()), 50.0));
        p.fit(0.0, 1.0); // ignored in manual mode
        assert!(close(0.5 * (p.min() + p.max()), 50.0));
        p.pan(250.0, px(0.0, 500.0));
        assert!(close(0.5 * (p.min() + p.max()), 50.0 + span / 2.0));
        p.set_auto(true);
        p.fit(0.0, 1.0);
        assert!(close(p.min(), -0.08));
        assert_eq!(fitted_range(0.0, 0.0, 0.1), Some((-1e-6, 1e-6)));
    }

    #[test]
    fn extreme_prices_keep_a_finite_scale() {
        // Garbage bars with prices near f64::MAX are finite (so they pass validation), but the
        // padded range used to overflow to +-inf and every y coordinate became NaN.
        for (lo, hi) in [(-1e308, 1e308), (f64::MAX, f64::MAX), (-f64::MAX, 1.0)] {
            let (a, b) = fitted_range(lo, hi, PriceScale::AUTO_PADDING).unwrap();
            assert!(
                a.is_finite() && b.is_finite() && a < b,
                "{lo} {hi}: {a} {b}"
            );
            assert!((b - a).is_finite(), "{lo} {hi}: span overflows");
            let mut p = PriceScale::default();
            p.fit(lo, hi);
            for v in [lo, hi, 0.0, 100.0] {
                let y = p.y_of(v, px(0.0, 400.0));
                assert!(y.is_finite(), "y_of({v}) with fit({lo}, {hi}) = {y}");
            }
        }
    }
}
