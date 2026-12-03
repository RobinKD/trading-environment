//! Pane layout inside the chart rectangle.

use egui::{Rect, Vec2};

/// Width of the price axis and height of the time axis, in points.
pub const PRICE_AXIS_WIDTH: f32 = 68.0;
pub const TIME_AXIS_HEIGHT: f32 = 22.0;
/// Minimum pane height in points.
pub const MIN_PANE_HEIGHT: f32 = 24.0;

/// The chart's main areas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartAreas {
    /// All panes stacked (without axes).
    pub plot: Rect,
    /// Price axis strip right of the panes.
    pub price_axis: Rect,
    /// Time axis strip below the panes.
    pub time_axis: Rect,
}

impl ChartAreas {
    pub fn new(full: Rect) -> Self {
        let axis_w = PRICE_AXIS_WIDTH.min(full.width() * 0.5).max(0.0);
        let axis_h = TIME_AXIS_HEIGHT.min(full.height() * 0.5).max(0.0);
        let plot = Rect::from_min_max(
            full.min,
            egui::pos2(full.max.x - axis_w, full.max.y - axis_h),
        );
        let price_axis = Rect::from_min_max(
            egui::pos2(plot.max.x, full.min.y),
            egui::pos2(full.max.x, plot.max.y),
        );
        let time_axis = Rect::from_min_max(
            egui::pos2(full.min.x, plot.max.y),
            egui::pos2(plot.max.x, full.max.y),
        );
        Self {
            plot,
            price_axis,
            time_axis,
        }
    }
}

/// Splits `rect` vertically into panes with the given relative `weights` (top to bottom),
/// writing the pane rectangles into `out` (cleared first). Non-finite or negative weights count
/// as zero; if all are zero the space is shared equally.
pub fn split_panes(rect: Rect, weights: &[f32], out: &mut Vec<Rect>) {
    out.clear();
    if weights.is_empty() {
        return;
    }
    let clean = |w: f32| if w.is_finite() && w > 0.0 { w } else { 0.0 };
    let total: f32 = weights.iter().copied().map(clean).sum();
    let n = weights.len() as f32;
    let mut y = rect.min.y;
    for (k, w) in weights.iter().copied().enumerate() {
        let frac = if total > 0.0 {
            clean(w) / total
        } else {
            1.0 / n
        };
        let bottom = if k + 1 == weights.len() {
            rect.max.y
        } else {
            y + rect.height() * frac
        };
        out.push(Rect::from_min_size(
            egui::pos2(rect.min.x, y),
            Vec2::new(rect.width(), (bottom - y).max(0.0)),
        ));
        y = bottom;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn areas_partition_the_rect() {
        let full = Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0));
        let a = ChartAreas::new(full);
        assert_eq!(
            a.plot.max,
            pos2(800.0 - PRICE_AXIS_WIDTH, 600.0 - TIME_AXIS_HEIGHT)
        );
        assert_eq!(a.price_axis.max.x, 800.0);
        assert_eq!(a.time_axis.max.y, 600.0);
        // Tiny rects do not produce negative sizes.
        let tiny = ChartAreas::new(Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0)));
        assert!(tiny.plot.width() >= 0.0 && tiny.plot.height() >= 0.0);
    }

    #[test]
    fn panes_split_by_weight() {
        let r = Rect::from_min_max(pos2(0.0, 100.0), pos2(400.0, 500.0));
        let mut out = Vec::new();
        split_panes(r, &[3.0, 1.0], &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].min.y, 100.0);
        assert_eq!(out[0].max.y, 400.0);
        assert_eq!(out[1].min.y, 400.0);
        assert_eq!(out[1].max.y, 500.0);
        split_panes(r, &[0.0, f32::NAN], &mut out);
        assert_eq!(out[0].height(), 200.0);
        split_panes(r, &[], &mut out);
        assert!(out.is_empty());
        split_panes(r, &[1.0, 1.0, 2.0], &mut out);
        assert_eq!(out[2].height(), 200.0);
    }
}
