//! The chart widget: state plus an immediate-mode `ui` that handles input and paints.

use std::sync::Arc;

use egui::{
    pos2, Align2, Color32, CursorIcon, FontId, Mesh, PointerButton, Pos2, Rect, Sense, Shape,
    Stroke, Ui, Vec2,
};
use jiff::Timestamp;
use tenv_core::{Bar, BarUpdate, SessionSchedule, Timeframe};

use crate::layer::{ChartLayer, LayerPaintContext, PaneTarget};
use crate::layout::{split_panes, ChartAreas, MIN_PANE_HEIGHT};
use crate::scrollback::ScrollBack;
use crate::series::BarSeries;
use crate::style::{ChartStyle, ChartType};
use crate::ticks::{default_price_decimals, format_price, format_volume, PriceTicks};
use crate::timelabels::{format_axis_label, format_crosshair_label, select_labels, TimeLabel};
use crate::view::{PriceScale, TimeScale};

/// What happened during a frame that the owner of the chart must act on.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ChartOutput {
    /// The view nears the oldest bar: request bars before this time (scroll-back). Answer with
    /// [`Chart::prepend_history`] or [`Chart::older_history_failed`].
    pub need_older: Option<Timestamp>,
    /// Bar under the crosshair, if any.
    pub hovered_index: Option<usize>,
}

/// Minimum distance between time-axis labels, in points.
const TIME_LABEL_SPACING: f32 = 72.0;
/// Target distance between price grid lines, in points.
const PRICE_TICK_SPACING: f32 = 48.0;
/// Volume pane weight relative to the price pane (1.0) by default.
const DEFAULT_VOLUME_WEIGHT: f32 = 0.25;

/// A price chart with a volume pane, axes, crosshair, pan/zoom and scroll-back.
pub struct Chart {
    series: BarSeries,
    time: TimeScale,
    price: PriceScale,
    chart_type: ChartType,
    style: ChartStyle,
    volume_weight: f32,
    scrollback: ScrollBack,
    layers: Vec<Box<dyn ChartLayer>>,
    title: String,
    price_decimals: Option<usize>,
    shade_extended: bool,
    /// Reset the view once the next frame knows the plot size.
    needs_view_reset: bool,
    /// Time of the last frame (egui input time), for scroll-back debouncing.
    now: f64,
    // Scratch buffers reused across frames.
    labels: Vec<TimeLabel>,
    panes: Vec<Rect>,
    text: String,
}

impl std::fmt::Debug for Chart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chart")
            .field("timeframe", &self.series.timeframe())
            .field("bars", &self.series.len())
            .field("chart_type", &self.chart_type)
            .field("layers", &self.layers.len())
            .finish_non_exhaustive()
    }
}

impl Chart {
    pub fn new(timeframe: Timeframe, schedule: Arc<SessionSchedule>) -> Self {
        Self {
            series: BarSeries::new(timeframe, schedule),
            time: TimeScale::default(),
            price: PriceScale::default(),
            chart_type: ChartType::default(),
            style: ChartStyle::default(),
            volume_weight: DEFAULT_VOLUME_WEIGHT,
            scrollback: ScrollBack::default(),
            layers: Vec::new(),
            title: String::new(),
            price_decimals: None,
            shade_extended: true,
            needs_view_reset: true,
            now: 0.0,
            labels: Vec::new(),
            panes: Vec::new(),
            text: String::new(),
        }
    }

    // --- data -------------------------------------------------------------------------------

    pub fn series(&self) -> &BarSeries {
        &self.series
    }

    /// Drops all bars and starts over with a new timeframe / session schedule (symbol or
    /// timeframe change). The view resets when the first data arrives.
    pub fn reset(&mut self, timeframe: Timeframe, schedule: Arc<SessionSchedule>) {
        self.series = BarSeries::new(timeframe, schedule);
        self.scrollback.reset();
        self.price.set_auto(true);
        self.needs_view_reset = true;
        self.notify_layers();
    }

    /// Replaces the session schedule without dropping bars (contract details arrived with the
    /// exchange's actual hours).
    pub fn set_schedule(&mut self, schedule: Arc<SessionSchedule>) {
        self.series.set_schedule(schedule);
    }

    /// Initial history (replaces the bars, keeping newer live bars).
    pub fn set_history(&mut self, bars: Vec<Bar>) {
        let was_empty = self.series.is_empty();
        let before = self.series.len();
        self.series.set_history(bars);
        if was_empty {
            self.needs_view_reset = true;
        } else if self.series.len() > before {
            self.time.on_prepended(self.series.len() - before);
        }
        self.notify_layers();
    }

    /// Older bars from a scroll-back request. Returns the number of bars added.
    pub fn prepend_history(&mut self, bars: &[Bar]) -> usize {
        let n = self.series.prepend(bars);
        self.time.on_prepended(n);
        self.scrollback.complete(n, self.now);
        if n > 0 {
            self.notify_layers();
        }
        n
    }

    /// The scroll-back request failed; it is retried after a back-off.
    pub fn older_history_failed(&mut self) {
        self.scrollback.fail(self.now);
    }

    /// Live bar update.
    pub fn apply_update(&mut self, update: &BarUpdate) {
        let change = self.series.apply_update(update);
        if change.appended + change.inserted > 0 {
            if self.series.len() == change.appended {
                self.needs_view_reset = true;
            }
            self.time.on_appended(change.appended + change.inserted);
        }
        if change.any() {
            self.notify_layers();
        }
    }

    fn notify_layers(&mut self) {
        for l in &mut self.layers {
            l.on_series_changed(&self.series);
        }
    }

    // --- settings ---------------------------------------------------------------------------

    pub fn chart_type(&self) -> ChartType {
        self.chart_type
    }

    pub fn set_chart_type(&mut self, t: ChartType) {
        self.chart_type = t;
    }

    pub fn style(&self) -> &ChartStyle {
        &self.style
    }

    pub fn set_style(&mut self, style: ChartStyle) {
        self.style = style;
    }

    /// Title shown in the legend (e.g. `AAPL · 5m`).
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.title = title.into();
    }

    /// Decimals for price labels (`None` = derived from the price level).
    pub fn set_price_decimals(&mut self, decimals: Option<usize>) {
        self.price_decimals = decimals.map(|d| d.min(10));
    }

    /// Shade bars outside regular trading hours (intraday timeframes only).
    pub fn set_shade_extended_hours(&mut self, on: bool) {
        self.shade_extended = on;
    }

    /// Attaches an overlay (extension point for indicators and drawings).
    pub fn add_layer(&mut self, mut layer: Box<dyn ChartLayer>) {
        layer.on_series_changed(&self.series);
        self.layers.push(layer);
    }

    pub fn time_scale(&self) -> &TimeScale {
        &self.time
    }

    pub fn price_scale(&self) -> &PriceScale {
        &self.price
    }

    pub fn scrollback(&self) -> &ScrollBack {
        &self.scrollback
    }

    fn decimals(&self) -> usize {
        self.price_decimals
            .unwrap_or_else(|| default_price_decimals(self.series.last().map_or(1.0, |b| b.close)))
    }

    // --- frame ------------------------------------------------------------------------------

    /// Shows the chart in all available space.
    pub fn ui(&mut self, ui: &mut Ui) -> ChartOutput {
        let size = ui.available_size().max(Vec2::splat(1.0));
        let (full, _) = ui.allocate_exact_size(size, Sense::hover());
        let id = ui.scope_id().with("tenv_chart");
        self.now = ui.input(|i| i.time);
        let areas = ChartAreas::new(full);
        let plot_x = areas.plot.x_range();
        let len = self.series.len();

        if self.needs_view_reset && len > 0 {
            self.time.reset(len);
            self.price.set_auto(true);
            self.needs_view_reset = false;
        }

        let show_volume = self.series.has_volume() && areas.plot.height() > 3.0 * MIN_PANE_HEIGHT;
        let weights = [1.0, self.volume_weight];
        let n_panes = if show_volume { 2 } else { 1 };
        let mut panes = std::mem::take(&mut self.panes);
        split_panes(areas.plot, &weights[..n_panes], &mut panes);
        let price_rect = panes.first().copied().unwrap_or(areas.plot);
        let volume_rect = panes.get(1).copied();
        self.panes = panes;

        self.handle_input(ui, id, &areas, price_rect, volume_rect);
        self.time.clamp(len, plot_x);

        let visible = self.time.visible_range(len, plot_x);
        self.fit_price(visible);

        let painter = ui.painter_at(full);
        let ppp = ui.ctx().pixels_per_point();
        painter.rect_filled(full, 0.0, self.style.background);
        if let Some(vis) = visible {
            self.paint_extended_hours(&painter, areas.plot, vis);
        }
        self.paint_price_grid(&painter, price_rect, areas.price_axis);
        if let Some(vis) = visible {
            self.paint_time_grid(&painter, &areas, vis);
            if let Some(vr) = volume_rect {
                self.paint_volume(&painter, vr, vis, ppp);
            }
            self.paint_bars(&painter, price_rect, vis, ppp);
            let ctx = LayerPaintContext {
                painter: &painter,
                rect: price_rect,
                series: &self.series,
                visible: vis,
                time: &self.time,
                price: &self.price,
                style: &self.style,
            };
            for l in self
                .layers
                .iter()
                .filter(|l| l.target() == PaneTarget::Price)
            {
                l.paint(&ctx);
            }
        }
        if let Some(vr) = volume_rect {
            painter.hline(
                areas.plot.x_range().expand(areas.price_axis.width()),
                vr.min.y,
                Stroke::new(1.0, self.style.pane_separator),
            );
        }
        self.paint_last_price(&painter, price_rect, areas.price_axis, ppp);
        painter.vline(
            areas.price_axis.min.x,
            areas.price_axis.y_range(),
            Stroke::new(1.0, self.style.axis_line),
        );
        painter.hline(
            areas.time_axis.x_range(),
            areas.time_axis.min.y,
            Stroke::new(1.0, self.style.axis_line),
        );

        // Only when the pointer is over this chart (not over a popup or another window).
        let hover = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|_| ui.rect_contains_pointer(areas.plot));
        let hovered_index = hover.and_then(|p| {
            let i = self.time.nearest_index(p.x, plot_x);
            usize::try_from(i).ok().filter(|i| *i < len)
        });
        self.paint_legend(&painter, price_rect, hovered_index);
        if let Some(p) = hover {
            self.paint_crosshair(
                &painter,
                &areas,
                (price_rect, volume_rect),
                p,
                hovered_index,
                ppp,
            );
        }

        let mut need_older = None;
        if len > 0 && plot_x.span() > 0.0 {
            let left = self.time.index_at(plot_x.min, plot_x);
            let visible_bars = self.time.visible_bars(plot_x);
            need_older =
                self.scrollback
                    .poll(left, visible_bars, self.series.first_time(), self.now);
            // A request held back by the debounce/back-off must not wait for the next input.
            if let Some(secs) = self.scrollback.retry_in(left, visible_bars, self.now) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f64(secs.min(60.0)));
            }
        }
        ChartOutput {
            need_older,
            hovered_index,
        }
    }

    fn handle_input(
        &mut self,
        ui: &Ui,
        id: egui::Id,
        areas: &ChartAreas,
        price_rect: Rect,
        volume_rect: Option<Rect>,
    ) {
        let len = self.series.len();
        let plot_x = areas.plot.x_range();
        let plot = ui.interact(areas.plot, id.with("plot"), Sense::click_and_drag());
        let price_axis = ui
            .interact(
                areas.price_axis,
                id.with("price_axis"),
                Sense::click_and_drag(),
            )
            .on_hover_cursor(CursorIcon::ResizeVertical);
        let time_axis = ui
            .interact(
                areas.time_axis,
                id.with("time_axis"),
                Sense::click_and_drag(),
            )
            .on_hover_cursor(CursorIcon::ResizeHorizontal);
        let separator = volume_rect.map(|vr| {
            let r = Rect::from_min_max(
                pos2(areas.plot.min.x, vr.min.y - 3.0),
                pos2(areas.plot.max.x, vr.min.y + 3.0),
            );
            ui.interact(r, id.with("pane_sep"), Sense::drag())
                .on_hover_cursor(CursorIcon::ResizeRow)
        });

        if let (Some(sep), Some(vr)) = (&separator, volume_rect) {
            if sep.dragged() {
                let total = areas.plot.height();
                let vol_h = (vr.height() - sep.drag_delta().y).clamp(
                    MIN_PANE_HEIGHT,
                    (total - 2.0 * MIN_PANE_HEIGHT).max(MIN_PANE_HEIGHT),
                );
                let price_h = (total - vol_h).max(1.0);
                self.volume_weight = (vol_h / price_h).clamp(0.05, 2.0);
            }
        }

        if plot.dragged_by(PointerButton::Primary) {
            let d = plot.drag_delta();
            self.time.pan(d.x, len, plot_x);
            let in_price = ui
                .input(|i| i.pointer.press_origin())
                .is_some_and(|p| price_rect.contains(p));
            if in_price {
                self.price.pan(d.y, price_rect.y_range());
            }
        }
        if plot.hovered() {
            let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
            let anchor = plot.hover_pos().map_or(areas.plot.max.x, |p| p.x);
            if (zoom - 1.0).abs() > f32::EPSILON {
                self.time.zoom(zoom, anchor, len, plot_x);
            } else if scroll.y != 0.0 {
                self.time
                    .zoom((scroll.y * 0.0025).exp(), anchor, len, plot_x);
            }
            if scroll.x != 0.0 {
                self.time.pan(scroll.x, len, plot_x);
            }
        }
        if plot.double_clicked() {
            self.time.reset(len);
            self.time.clamp(len, plot_x);
            self.price.set_auto(true);
        }
        if price_axis.dragged() {
            self.price.scale_by_drag(price_axis.drag_delta().y);
        }
        if price_axis.double_clicked() {
            self.price.set_auto(true);
        }
        if time_axis.dragged() {
            let factor = (time_axis.drag_delta().x * 0.01).exp();
            self.time.zoom(factor, areas.plot.max.x, len, plot_x);
        }
        if time_axis.double_clicked() {
            self.time.reset(len);
        }
    }

    /// Auto-fits the price scale to the visible bars (and layers).
    fn fit_price(&mut self, visible: Option<(usize, usize)>) {
        if !self.price.is_auto() {
            return;
        }
        let Some((lo, hi)) = visible else {
            return;
        };
        let bars = &self.series.bars()[lo..=hi];
        let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
        if self.chart_type == ChartType::Line {
            for b in bars {
                min = min.min(b.close);
                max = max.max(b.close);
            }
        } else {
            for b in bars {
                min = min.min(b.low);
                max = max.max(b.high);
            }
        }
        for l in &self.layers {
            if let Some((a, b)) = l.value_range(&self.series, (lo, hi)) {
                min = min.min(a);
                max = max.max(b);
            }
        }
        self.price.fit(min, max);
    }

    fn paint_extended_hours(&self, painter: &egui::Painter, plot: Rect, (lo, hi): (usize, usize)) {
        if !self.shade_extended || !self.series.timeframe().is_intraday() {
            return;
        }
        let meta = self.series.meta();
        let half = self.time.spacing() * 0.5;
        let px = plot.x_range();
        let mut run: Option<usize> = None;
        let flush = |start: usize, end: usize| {
            let x0 = (self.time.x_of(start as f64, px) - half).max(plot.min.x);
            let x1 = (self.time.x_of(end as f64, px) + half).min(plot.max.x);
            if x1 > x0 {
                painter.rect_filled(
                    Rect::from_x_y_ranges(x0..=x1, plot.y_range()),
                    0.0,
                    self.style.extended_hours,
                );
            }
        };
        for (i, m) in meta.iter().enumerate().take(hi + 1).skip(lo) {
            match (m.rth, run) {
                (false, None) => run = Some(i),
                (true, Some(s)) => {
                    flush(s, i - 1);
                    run = None;
                }
                _ => {}
            }
        }
        if let Some(s) = run {
            flush(s, hi);
        }
    }

    fn paint_price_grid(&mut self, painter: &egui::Painter, pane: Rect, axis: Rect) {
        let target = ((pane.height() / PRICE_TICK_SPACING).floor() as usize).max(2);
        let Some(ticks) = PriceTicks::new(self.price.min(), self.price.max(), target) else {
            return;
        };
        let decimals = ticks.decimals().max(self.decimals());
        let font = FontId::proportional(self.style.font_size);
        let mut buf = std::mem::take(&mut self.text);
        // Tick labels under the last-price label would be unreadable: skip them.
        let last_y = self
            .last_direction()
            .map(|(close, _)| self.price.y_of(close, pane.y_range()));
        let label_h = self.style.font_size + 4.0;
        for v in ticks.iter() {
            let y = self.price.y_of(v, pane.y_range());
            if y < pane.min.y + 6.0 || y > pane.max.y - 6.0 {
                continue;
            }
            painter.hline(pane.x_range(), y, Stroke::new(1.0, self.style.grid));
            if last_y.is_some_and(|ly| (ly - y).abs() < label_h) {
                continue;
            }
            format_price(&mut buf, v, decimals);
            painter.text(
                pos2(axis.min.x + 6.0, y),
                Align2::LEFT_CENTER,
                &buf,
                font.clone(),
                self.style.axis_text,
            );
        }
        self.text = buf;
    }

    fn paint_time_grid(
        &mut self,
        painter: &egui::Painter,
        areas: &ChartAreas,
        (lo, hi): (usize, usize),
    ) {
        let px = areas.plot.x_range();
        let meta = self.series.meta();
        let time = self.time;
        let mut labels = std::mem::take(&mut self.labels);
        select_labels(
            lo..=hi,
            TIME_LABEL_SPACING,
            |i| meta[i].mark,
            |i| time.x_of(i as f64, px),
            &mut labels,
        );
        let intraday = self.series.timeframe().is_intraday();
        let font = FontId::proportional(self.style.font_size);
        let mut buf = std::mem::take(&mut self.text);
        for l in &labels {
            if l.x < areas.plot.min.x || l.x > areas.plot.max.x {
                continue;
            }
            painter.vline(l.x, areas.plot.y_range(), Stroke::new(1.0, self.style.grid));
            // Labels whose text would be cut by the chart edges are left out.
            if l.x < areas.plot.min.x + 20.0 || l.x > areas.plot.max.x - 20.0 {
                continue;
            }
            format_axis_label(&mut buf, meta[l.index].local, l.mark, intraday);
            let strong = l.mark >= crate::timelabels::TimeMark::Day;
            let color = if strong {
                self.style.label_text
            } else {
                self.style.axis_text
            };
            painter.text(
                pos2(l.x, areas.time_axis.center().y),
                Align2::CENTER_CENTER,
                &buf,
                font.clone(),
                color,
            );
        }
        self.text = buf;
        self.labels = labels;
    }

    fn paint_volume(
        &self,
        painter: &egui::Painter,
        pane: Rect,
        (lo, hi): (usize, usize),
        ppp: f32,
    ) {
        let bars = &self.series.bars()[lo..=hi];
        let vmax = bars.iter().map(|b| b.volume).fold(0.0, f64::max);
        if vmax <= 0.0 {
            return;
        }
        let geo = BarGeometry::new(self.time.spacing(), ppp);
        let px = pane.x_range();
        let top = pane.min.y + pane.height() * 0.1;
        let h = f64::from(pane.max.y - top);
        let mut mesh = Mesh::default();
        mesh.reserve_triangles(bars.len() * 2);
        mesh.reserve_vertices(bars.len() * 4);
        for (k, b) in bars.iter().enumerate() {
            if b.volume <= 0.0 {
                continue;
            }
            let xc = geo.snap_center(self.time.x_of((lo + k) as f64, px));
            let y = pane.max.y - (b.volume / vmax * h) as f32;
            let half = geo.body_half.max(geo.px * 0.5);
            let r = Rect::from_min_max(
                pos2(xc - half, y.min(pane.max.y - geo.px)),
                pos2(xc + half, pane.max.y),
            );
            mesh.add_colored_rect(r, self.style.volume_color(b.close >= b.open));
        }
        painter.add(Shape::mesh(mesh));
    }

    fn paint_bars(&self, painter: &egui::Painter, pane: Rect, (lo, hi): (usize, usize), ppp: f32) {
        let bars = self.series.bars();
        let px = pane.x_range();
        let py = pane.y_range();
        let painter = painter.with_clip_rect(pane);
        if self.chart_type == ChartType::Line {
            let from = lo.saturating_sub(1);
            let to = (hi + 1).min(bars.len().saturating_sub(1));
            let points: Vec<Pos2> = (from..=to)
                .map(|i| {
                    pos2(
                        self.time.x_of(i as f64, px),
                        self.price.y_of(bars[i].close, py),
                    )
                })
                .collect();
            if points.len() >= 2 {
                painter.add(Shape::line(points, Stroke::new(1.6, self.style.line)));
            }
            return;
        }
        let geo = BarGeometry::new(self.time.spacing(), ppp);
        let n = hi + 1 - lo;
        let mut mesh = Mesh::default();
        mesh.reserve_triangles(n * 6);
        mesh.reserve_vertices(n * 12);
        for (i, b) in bars.iter().enumerate().take(hi + 1).skip(lo) {
            let color = self.style.direction_color(b.close >= b.open);
            let xc = geo.snap_center(self.time.x_of(i as f64, px));
            let yh = self.price.y_of(b.high, py);
            let yl = self.price.y_of(b.low, py);
            let yo = self.price.y_of(b.open, py);
            let yc = self.price.y_of(b.close, py);
            let w = geo.px * 0.5;
            mesh.add_colored_rect(
                Rect::from_min_max(pos2(xc - w, yh), pos2(xc + w, yl.max(yh + geo.px))),
                color,
            );
            match self.chart_type {
                ChartType::Candles => {
                    if geo.body_half > w {
                        let (top, bot) = (yo.min(yc), yo.max(yc));
                        mesh.add_colored_rect(
                            Rect::from_min_max(
                                pos2(xc - geo.body_half, top),
                                pos2(xc + geo.body_half, bot.max(top + geo.px)),
                            ),
                            color,
                        );
                    }
                }
                ChartType::Ohlc => {
                    let tick = geo.body_half.max(geo.px);
                    mesh.add_colored_rect(
                        Rect::from_min_max(pos2(xc - tick, yo - w), pos2(xc, yo + w)),
                        color,
                    );
                    mesh.add_colored_rect(
                        Rect::from_min_max(pos2(xc, yc - w), pos2(xc + tick, yc + w)),
                        color,
                    );
                }
                ChartType::Line => {}
            }
        }
        painter.add(Shape::mesh(mesh));
    }

    /// Direction of the last bar: close vs the previous close (or its own open).
    fn last_direction(&self) -> Option<(f64, bool)> {
        let bars = self.series.bars();
        let last = bars.last()?;
        let reference = bars
            .len()
            .checked_sub(2)
            .and_then(|i| bars.get(i))
            .map_or(last.open, |b| b.close);
        Some((last.close, last.close >= reference))
    }

    fn paint_last_price(&mut self, painter: &egui::Painter, pane: Rect, axis: Rect, ppp: f32) {
        let Some((close, up)) = self.last_direction() else {
            return;
        };
        let y = self.price.y_of(close, pane.y_range());
        if y < pane.min.y || y > pane.max.y {
            return;
        }
        let color = self.style.direction_color(up);
        let mut mesh = Mesh::default();
        dashed_line(
            &mut mesh,
            Axis::Horizontal,
            pane.x_range(),
            y,
            2.0,
            2.0,
            ppp,
            color,
        );
        painter.add(Shape::mesh(mesh));
        let mut buf = std::mem::take(&mut self.text);
        format_price(&mut buf, close, self.decimals());
        axis_label(
            painter,
            axis,
            y,
            &buf,
            color,
            Color32::WHITE,
            self.style.font_size,
        );
        self.text = buf;
    }

    fn paint_legend(&mut self, painter: &egui::Painter, pane: Rect, hovered: Option<usize>) {
        let font = FontId::proportional(self.style.font_size + 0.5);
        let mut pos = pane.min + Vec2::new(8.0, 6.0);
        if !self.title.is_empty() {
            let r = painter.text(
                pos,
                Align2::LEFT_TOP,
                &self.title,
                font.clone(),
                self.style.legend_text,
            );
            pos.x = r.max.x + 12.0;
        }
        let bars = self.series.bars();
        let Some(i) = hovered.or_else(|| bars.len().checked_sub(1)) else {
            return;
        };
        let Some(b) = bars.get(i) else {
            return;
        };
        let prev_close = i.checked_sub(1).and_then(|p| bars.get(p)).map(|p| p.close);
        let color = self.style.direction_color(b.close >= b.open);
        let decimals = self.decimals();
        let mut buf = std::mem::take(&mut self.text);
        let field = |pos: &mut Pos2, label: &str, buf: &str| {
            let r = painter.text(
                *pos,
                Align2::LEFT_TOP,
                label,
                font.clone(),
                self.style.axis_text,
            );
            let r = painter.text(
                pos2(r.max.x + 2.0, pos.y),
                Align2::LEFT_TOP,
                buf,
                font.clone(),
                color,
            );
            pos.x = r.max.x + 8.0;
        };
        for (label, v) in [("O", b.open), ("H", b.high), ("L", b.low), ("C", b.close)] {
            format_price(&mut buf, v, decimals);
            field(&mut pos, label, &buf);
        }
        if let Some(pc) = prev_close.filter(|p| *p != 0.0) {
            let ch = b.close - pc;
            buf.clear();
            use std::fmt::Write as _;
            let _ = write!(buf, "{ch:+.decimals$} ({:+.2}%)", ch / pc * 100.0);
            field(&mut pos, "", &buf);
        }
        if b.volume > 0.0 {
            format_volume(&mut buf, b.volume);
            field(&mut pos, "Vol", &buf);
        }
        self.text = buf;
    }

    fn paint_crosshair(
        &mut self,
        painter: &egui::Painter,
        areas: &ChartAreas,
        (price_rect, volume_rect): (Rect, Option<Rect>),
        p: Pos2,
        hovered: Option<usize>,
        ppp: f32,
    ) {
        let px = areas.plot.x_range();
        let x = self.time.x_of(self.time.nearest_index(p.x, px) as f64, px);
        let color = self.style.crosshair;
        let mut mesh = Mesh::default();
        if (areas.plot.min.x..=areas.plot.max.x).contains(&x) {
            let y_range = areas.plot.y_range();
            dashed_line(&mut mesh, Axis::Vertical, y_range, x, 4.0, 4.0, ppp, color);
        }
        dashed_line(&mut mesh, Axis::Horizontal, px, p.y, 4.0, 4.0, ppp, color);
        painter.add(Shape::mesh(mesh));
        let mut buf = std::mem::take(&mut self.text);
        if price_rect.contains(p) {
            format_price(
                &mut buf,
                self.price.price_at(p.y, price_rect.y_range()),
                self.decimals(),
            );
        } else if let Some(vr) = volume_rect.filter(|r| r.contains(p)) {
            if let Some((lo, hi)) = self.time.visible_range(self.series.len(), px) {
                let vmax = self.series.bars()[lo..=hi]
                    .iter()
                    .map(|b| b.volume)
                    .fold(0.0, f64::max);
                let top = vr.min.y + vr.height() * 0.1;
                let v = f64::from((vr.max.y - p.y) / (vr.max.y - top).max(1.0)) * vmax;
                format_volume(&mut buf, v.max(0.0));
            }
        }
        if !buf.is_empty() {
            axis_label(
                painter,
                areas.price_axis,
                p.y,
                &buf,
                self.style.label_bg,
                self.style.label_text,
                self.style.font_size,
            );
        }
        if let Some(i) = hovered {
            let meta = self.series.meta()[i];
            let tf = self.series.timeframe();
            format_crosshair_label(
                &mut buf,
                meta.local,
                tf.intraday_seconds(),
                tf == Timeframe::Month1,
            );
            let font = FontId::proportional(self.style.font_size);
            let galley = painter.layout_no_wrap(buf.clone(), font, self.style.label_text);
            let w = galley.size().x + 12.0;
            let left = (x - w / 2.0).clamp(
                areas.time_axis.min.x,
                (areas.time_axis.max.x - w).max(areas.time_axis.min.x),
            );
            let r = Rect::from_min_size(
                pos2(left, areas.time_axis.min.y + 1.0),
                Vec2::new(w, areas.time_axis.height() - 2.0),
            );
            painter.rect_filled(r, 2.0, self.style.label_bg);
            painter.galley(
                pos2(r.min.x + 6.0, r.center().y - galley.size().y / 2.0),
                galley,
                self.style.label_text,
            );
        }
        self.text = buf;
    }
}

/// Pixel-aligned bar widths for the current zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BarGeometry {
    /// One physical pixel, in points.
    px: f32,
    /// Half the body width in points (body is an odd number of physical pixels, centred on the
    /// wick).
    body_half: f32,
    ppp: f32,
}

impl BarGeometry {
    fn new(spacing: f32, ppp: f32) -> Self {
        let ppp = if ppp.is_finite() && ppp > 0.0 {
            ppp
        } else {
            1.0
        };
        let spacing_px = spacing * ppp;
        let mut body_px = (spacing_px * 0.7).floor() as i32;
        if body_px % 2 == 0 {
            body_px -= 1;
        }
        let body_px = body_px.max(1);
        Self {
            px: 1.0 / ppp,
            body_half: body_px as f32 / 2.0 / ppp,
            ppp,
        }
    }

    /// Centre of the physical pixel containing `x`.
    fn snap_center(&self, x: f32) -> f32 {
        ((x * self.ppp).floor() + 0.5) / self.ppp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Horizontal,
    Vertical,
}

/// Adds a dashed, one-physical-pixel-wide axis-aligned line to `mesh`: dashes of `dash` points
/// separated by `gap`, starting at `along.min` (the last dash is cut at `along.max`), at
/// cross-axis position `at` snapped to the centre of its pixel. Two triangles per dash, instead
/// of a feathered path per dash as with [`Shape::dashed_line`], which made the last-price line
/// alone cost more than all the candles.
#[allow(clippy::too_many_arguments)]
fn dashed_line(
    mesh: &mut Mesh,
    axis: Axis,
    along: egui::Rangef,
    at: f32,
    dash: f32,
    gap: f32,
    ppp: f32,
    color: Color32,
) {
    let period = dash + gap;
    if !(along.span() > 0.0 && dash > 0.0 && gap >= 0.0 && period.is_finite() && at.is_finite()) {
        return;
    }
    let geo = BarGeometry::new(1.0, ppp);
    let c = geo.snap_center(at);
    let (c0, c1) = (c - geo.px * 0.5, c + geo.px * 0.5);
    let n = (along.span() / period).ceil() as usize;
    mesh.reserve_triangles(n * 2);
    mesh.reserve_vertices(n * 4);
    for k in 0..n {
        let a = along.min + k as f32 * period;
        let b = (a + dash).min(along.max);
        if b <= a {
            break;
        }
        let r = match axis {
            Axis::Horizontal => Rect::from_min_max(pos2(a, c0), pos2(b, c1)),
            Axis::Vertical => Rect::from_min_max(pos2(c0, a), pos2(c1, b)),
        };
        mesh.add_colored_rect(r, color);
    }
}

/// A filled label on the price axis, vertically centred on `y`.
fn axis_label(
    painter: &egui::Painter,
    axis: Rect,
    y: f32,
    text: &str,
    bg: Color32,
    fg: Color32,
    size: f32,
) {
    let font = FontId::proportional(size);
    let galley = painter.layout_no_wrap(text.to_owned(), font, fg);
    let h = galley.size().y + 4.0;
    let top = (y - h / 2.0).clamp(axis.min.y, (axis.max.y - h).max(axis.min.y));
    let r = Rect::from_min_size(
        pos2(axis.min.x + 1.0, top),
        Vec2::new(axis.width() - 1.0, h),
    );
    painter.rect_filled(r, 2.0, bg);
    painter.galley(pos2(r.min.x + 5.0, r.min.y + 2.0), galley, fg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_geometry_is_pixel_aligned() {
        let g = BarGeometry::new(8.0, 1.0);
        assert_eq!(g.px, 1.0);
        assert_eq!(g.body_half, 2.5); // 5 px body
        assert_eq!(g.snap_center(10.3), 10.5);
        let g = BarGeometry::new(8.0, 2.0);
        assert_eq!(g.px, 0.5);
        assert_eq!(g.body_half, 2.75); // 11 physical px
        let g = BarGeometry::new(0.5, 1.0);
        assert_eq!(g.body_half, 0.5); // never below one pixel
        let g = BarGeometry::new(8.0, f32::NAN);
        assert_eq!(g.px, 1.0);
    }

    #[test]
    fn dashed_lines_are_pixel_snapped_and_cut_at_the_end() {
        let mut m = Mesh::default();
        let red = Color32::RED;
        dashed_line(
            &mut m,
            Axis::Horizontal,
            egui::Rangef::new(10.0, 21.0),
            5.2,
            2.0,
            2.0,
            1.0,
            red,
        );
        // Dashes at 10-12, 14-16, 18-20: three rects.
        assert_eq!(m.vertices.len(), 12);
        let ys: Vec<f32> = m.vertices.iter().map(|v| v.pos.y).collect();
        assert!(ys.iter().all(|y| *y == 5.0 || *y == 6.0), "{ys:?}");
        let max_x = m.vertices.iter().map(|v| v.pos.x).fold(0.0, f32::max);
        assert_eq!(max_x, 20.0);
        // The last dash is cut at the end of the range.
        let mut m = Mesh::default();
        dashed_line(
            &mut m,
            Axis::Vertical,
            egui::Rangef::new(0.0, 9.0),
            3.0,
            4.0,
            4.0,
            2.0,
            red,
        );
        assert_eq!(m.vertices.len(), 8);
        let max_y = m.vertices.iter().map(|v| v.pos.y).fold(0.0, f32::max);
        assert_eq!(max_y, 9.0);
        let xs: Vec<f32> = m.vertices.iter().map(|v| v.pos.x).collect();
        assert!(xs.iter().all(|x| *x == 3.0 || *x == 3.5), "{xs:?}");
        // Degenerate input draws nothing.
        let mut m = Mesh::default();
        dashed_line(
            &mut m,
            Axis::Vertical,
            egui::Rangef::new(5.0, 5.0),
            1.0,
            4.0,
            4.0,
            1.0,
            red,
        );
        dashed_line(
            &mut m,
            Axis::Vertical,
            egui::Rangef::new(0.0, 5.0),
            f32::NAN,
            4.0,
            4.0,
            1.0,
            red,
        );
        assert!(m.vertices.is_empty());
    }

    #[test]
    fn chart_state_follows_data() {
        use jiff::SignedDuration;
        let sched = Arc::new(SessionSchedule::always_open());
        let mut c = Chart::new(Timeframe::Min1, sched.clone());
        let t0 = Timestamp::from_second(1_767_000_000).unwrap();
        let bars: Vec<Bar> = (0..100)
            .map(|k| {
                let t = t0 + SignedDuration::from_mins(k);
                Bar::new(t, 10.0, 11.0, 9.0, 10.5, 5.0)
            })
            .collect();
        c.set_history(bars[50..].to_vec());
        assert_eq!(c.series().len(), 50);
        assert_eq!(c.prepend_history(&bars[..50]), 50);
        assert_eq!(c.series().len(), 100);
        assert!(!c.scrollback().is_in_flight());
        c.apply_update(&BarUpdate {
            closed: vec![],
            forming: Some(Bar::new(
                t0 + SignedDuration::from_mins(100),
                10.0,
                10.0,
                10.0,
                10.0,
                1.0,
            )),
            changed: true,
        });
        assert_eq!(c.series().len(), 101);
        assert!(c.series().last_is_forming());
        c.reset(Timeframe::Min5, sched);
        assert!(c.series().is_empty());
        assert_eq!(c.series().timeframe(), Timeframe::Min5);
    }
}
