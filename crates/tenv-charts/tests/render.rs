//! Runs the chart widget headless through egui frames (no window): rendering of every chart type
//! must not panic, input must reach the view, and zooming out must ask for older history.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use egui::{pos2, Event, RawInput, Rect};
use jiff::{SignedDuration, Timestamp};
use tenv_charts::{Chart, ChartOutput, ChartType};
use tenv_core::{Bar, SessionSchedule, Timeframe};

fn bars(n: i64) -> Vec<Bar> {
    let t0 = Timestamp::from_second(1_767_000_000).unwrap();
    (0..n)
        .map(|k| {
            let p = 100.0 + (k as f64 * 0.1).sin() * 5.0;
            Bar::new(
                t0 + SignedDuration::from_mins(5 * k),
                p,
                p + 1.0,
                p - 1.0,
                p + 0.5,
                1000.0 + k as f64,
            )
        })
        .collect()
}

fn frame(ctx: &egui::Context, chart: &mut Chart, time: f64, events: Vec<Event>) -> ChartOutput {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
        time: Some(time),
        events,
        ..Default::default()
    };
    let mut out = ChartOutput::default();
    let output = ctx.run_ui(input, |ui| {
        out = chart.ui(ui);
    });
    // No renderer: discard texture uploads.
    output.drop_without_applying_deltas();
    out
}

fn stock_chart() -> Chart {
    Chart::new(Timeframe::Min5, Arc::new(SessionSchedule::us_equities()))
}

#[test]
fn renders_all_chart_types_and_empty_state() {
    let ctx = egui::Context::default();
    let mut empty = stock_chart();
    let out = frame(&ctx, &mut empty, 0.0, vec![]);
    assert_eq!(out.need_older, None);
    for t in ChartType::ALL {
        let mut c = stock_chart();
        c.set_chart_type(t);
        c.set_title("TEST · 5m");
        c.set_history(bars(3000));
        let hover = vec![Event::PointerMoved(pos2(300.0, 200.0))];
        let out = frame(&ctx, &mut c, 1.0, hover);
        assert!(out.hovered_index.is_some(), "{t:?}");
        // Latest bars are in view after the first frame, so no scroll-back yet.
        assert_eq!(out.need_older, None);
        assert!(c.time_scale().is_following());
    }
}

#[test]
fn zooming_out_requests_older_history_once() {
    let ctx = egui::Context::default();
    let mut c = stock_chart();
    c.set_history(bars(300));
    let first = c.series().first_time();
    frame(&ctx, &mut c, 0.0, vec![]);
    let spacing = c.time_scale().spacing();
    let zoom_out = vec![Event::PointerMoved(pos2(400.0, 300.0)), Event::Zoom(0.25)];
    let out = frame(&ctx, &mut c, 1.0, zoom_out);
    assert!(c.time_scale().spacing() < spacing);
    assert_eq!(out.need_older, first);
    // In flight: no second request.
    let out = frame(&ctx, &mut c, 2.0, vec![]);
    assert_eq!(out.need_older, None);
    // The answer arrives; the view keeps showing the same bars.
    let right = c.time_scale().right_index();
    let mut older = bars(600);
    older.truncate(300);
    for b in &mut older {
        b.time -= SignedDuration::from_mins(5 * 300);
    }
    assert_eq!(c.prepend_history(&older), 300);
    assert_eq!(c.time_scale().right_index(), right + 300.0);
}

#[test]
fn live_bars_keep_following_the_latest_bar() {
    let ctx = egui::Context::default();
    let mut c = stock_chart();
    c.set_history(bars(500));
    frame(&ctx, &mut c, 0.0, vec![]);
    let right = c.time_scale().right_index();
    c.apply_update(&tenv_core::BarUpdate {
        closed: vec![],
        forming: Some(bars(501)[500]),
        changed: true,
    });
    assert_eq!(c.time_scale().right_index(), right + 1.0);
}

/// Repaint delay egui asks for after one frame (`Duration::MAX` = wait for input).
fn repaint_delay(
    ctx: &egui::Context,
    chart: &mut Chart,
    time: f64,
    events: Vec<Event>,
) -> std::time::Duration {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
        time: Some(time),
        events,
        ..Default::default()
    };
    let output = ctx.run_ui(input, |ui| {
        chart.ui(ui);
    });
    let delay = output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(std::time::Duration::ZERO, |v| v.repaint_delay);
    output.drop_without_applying_deltas();
    delay
}

#[test]
fn idle_chart_does_not_request_repaints() {
    use std::time::Duration;
    let ctx = egui::Context::default();
    let mut c = stock_chart();
    c.set_history(bars(3000));
    // egui itself repaints once more after the first frame and after any input; after that an
    // idle chart (hovered or not) must wait for input or new data.
    let mut delays = Vec::new();
    for k in 0..10 {
        let ev = if k == 4 {
            vec![Event::PointerMoved(pos2(300.0, 200.0))]
        } else {
            vec![]
        };
        delays.push(repaint_delay(&ctx, &mut c, f64::from(k), ev));
    }
    assert!(
        delays[2..4].iter().all(|d| *d == Duration::MAX),
        "{delays:?}"
    );
    assert!(
        delays[6..].iter().all(|d| *d == Duration::MAX),
        "{delays:?}"
    );
}
