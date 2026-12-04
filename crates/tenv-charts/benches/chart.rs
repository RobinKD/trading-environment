//! Benchmarks for the chart engine: a full headless egui frame (layout + paint + tessellation)
//! at different numbers of visible bars, time-label selection, scroll-back prepend and the live
//! update path.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use egui::{pos2, Event, RawInput, Rect};
use jiff::{SignedDuration, Timestamp};
use tenv_charts::timelabels::select_labels;
use tenv_charts::{BarSeries, Chart, ChartType};
use tenv_core::{Bar, BarUpdate, SessionSchedule, Timeframe};

/// `n` one-minute bars ending around 2025-12-02 (sine-wave prices, all with volume).
fn bars(n: usize) -> Vec<Bar> {
    let end = Timestamp::from_second(1_764_700_000).unwrap();
    let t0 = end - SignedDuration::from_mins(n as i64);
    (0..n)
        .map(|k| {
            let p = 100.0 + (k as f64 * 0.01).sin() * 5.0 + (k as f64 * 0.37).sin();
            Bar::new(
                t0 + SignedDuration::from_mins(k as i64),
                p,
                p + 1.0,
                p - 1.0,
                p + 0.3,
                1000.0 + (k % 97) as f64,
            )
        })
        .collect()
}

fn input(width: f32, time: f64, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(width, 900.0))),
        time: Some(time),
        events,
        ..Default::default()
    }
}

/// One frame including tessellation (what a real repaint costs on the CPU).
fn frame(ctx: &egui::Context, chart: &mut Chart, width: f32, time: f64, events: Vec<Event>) {
    let out = ctx.run_ui(input(width, time, events), |ui| {
        black_box(chart.ui(ui));
    });
    let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
    black_box(prims);
}

/// A chart with `loaded` bars zoomed to show about `visible` bars in a window `width` wide.
fn chart_showing(
    ctx: &egui::Context,
    loaded: usize,
    visible: usize,
    width: f32,
    t: ChartType,
) -> Chart {
    let mut c = Chart::new(Timeframe::Min1, Arc::new(SessionSchedule::us_equities()));
    c.set_chart_type(t);
    c.set_title("BENCH · 1m");
    c.set_history(bars(loaded));
    frame(ctx, &mut c, width, 0.0, vec![]);
    let target = (width - 80.0) / visible as f32;
    let factor = target / c.time_scale().spacing();
    let ev = vec![
        Event::PointerMoved(pos2(width - 90.0, 300.0)),
        Event::Zoom(factor),
    ];
    frame(ctx, &mut c, width, 1.0, ev);
    c
}

fn frame_benches(cr: &mut Criterion) {
    let mut g = cr.benchmark_group("frame");
    {
        // Baseline: egui plus the chart's fixed cost (axes, background) without bars.
        let ctx = egui::Context::default();
        let mut c = Chart::new(Timeframe::Min1, Arc::new(SessionSchedule::us_equities()));
        let mut time = 0.0;
        g.bench_function("empty chart", |b| {
            b.iter(|| {
                time += 0.016;
                frame(&ctx, &mut c, 1600.0, time, vec![]);
            })
        });
    }
    for (visible, width) in [(500usize, 1600.0f32), (5000, 2600.0)] {
        for t in [ChartType::Candles, ChartType::Line] {
            let ctx = egui::Context::default();
            let mut c = chart_showing(&ctx, 100_000, visible, width, t);
            eprintln!(
                "{t:?} ~{visible}: spacing {:.3} => {:.0} bars",
                c.time_scale().spacing(),
                c.time_scale()
                    .visible_bars(egui::Rangef::new(0.0, width - 70.0))
            );
            let mut time = 2.0;
            g.bench_function(format!("{t:?} 100k loaded ~{visible} visible idle"), |b| {
                b.iter(|| {
                    time += 0.016;
                    frame(&ctx, &mut c, width, time, vec![]);
                })
            });
            let mut x = 300.0;
            g.bench_function(format!("{t:?} 100k loaded ~{visible} visible hover"), |b| {
                b.iter(|| {
                    time += 0.016;
                    x = if x > 900.0 { 300.0 } else { x + 3.0 };
                    let ev = vec![Event::PointerMoved(pos2(x, 300.0))];
                    frame(&ctx, &mut c, width, time, ev);
                })
            });
        }
    }
    g.finish();
}

fn label_benches(cr: &mut Criterion) {
    let mut g = cr.benchmark_group("labels");
    let mut s = BarSeries::new(Timeframe::Min1, Arc::new(SessionSchedule::us_equities()));
    s.set_history(bars(100_000));
    let meta = s.meta();
    let mut out = Vec::new();
    for (visible, spacing) in [(500usize, 3.0f32), (5000, 0.5)] {
        let lo = meta.len() - visible;
        let hi = meta.len() - 1;
        g.bench_function(format!("select_labels {visible} visible"), |b| {
            b.iter(|| {
                select_labels(
                    lo..=hi,
                    72.0,
                    |i| meta[i].mark,
                    |i| (i - lo) as f32 * spacing,
                    &mut out,
                );
                black_box(out.len())
            })
        });
    }
    g.finish();
}

fn series_benches(cr: &mut Criterion) {
    let mut g = cr.benchmark_group("series");
    g.sample_size(20);
    let sched = Arc::new(SessionSchedule::us_equities());
    let all = bars(101_000);
    let (older, newer) = all.split_at(1000);
    let mut base = BarSeries::new(Timeframe::Min1, sched.clone());
    base.set_history(newer.to_vec());
    g.bench_function("prepend 1000 to 100k", |b| {
        b.iter_batched(
            || base.clone(),
            |mut s| black_box(s.prepend(older)),
            BatchSize::LargeInput,
        )
    });
    g.bench_function("set_history 100k", |b| {
        b.iter_batched(
            || {
                (
                    BarSeries::new(Timeframe::Min1, sched.clone()),
                    newer.to_vec(),
                )
            },
            |(mut s, h)| {
                s.set_history(h);
                black_box(s.len())
            },
            BatchSize::LargeInput,
        )
    });
    let mut live = base.clone();
    let last = *live.last().unwrap();
    let mut k = 0.0;
    g.bench_function("apply_update forming bar (replace)", |b| {
        b.iter(|| {
            k += 0.01;
            let mut f = last;
            f.close += k % 1.0;
            black_box(live.apply_update(&BarUpdate {
                closed: vec![],
                forming: Some(f),
                changed: true,
            }))
        })
    });
    g.finish();
}

criterion_group!(group, frame_benches, label_benches, series_benches);
criterion_main!(group);
