//! Benchmarks for session lookups, bucket computation, `resample` and live aggregation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    bar_time, bucket_for, resample, Bar, BarAggregator, SessionMode, SessionSchedule, Timeframe,
};

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    jiff::civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
}

fn start() -> Timestamp {
    utc(2026, 1, 5, 0, 0, 0)
}

/// `count` bars of `step` seconds inside trading hours of `schedule`, a simple zig-zag path.
fn bars(schedule: &SessionSchedule, step: i64, count: usize) -> Vec<Bar> {
    bars_where(step, count, |t| schedule.is_trading(t))
}

/// Like [`bars`] but inside regular trading hours only (an RTH series).
fn rth_bars(schedule: &SessionSchedule, step: i64, count: usize) -> Vec<Bar> {
    bars_where(step, count, |t| schedule.is_regular_hours(t))
}

fn bars_where(step: i64, count: usize, keep: impl Fn(Timestamp) -> bool) -> Vec<Bar> {
    let mut out = Vec::with_capacity(count);
    let mut t = start();
    let mut p: f64 = 100.0;
    let mut i = 0u64;
    while out.len() < count {
        if keep(t) {
            let o = p;
            p += if (i * 7919) % 13 < 6 { 0.25 } else { -0.25 };
            let (h, l) = (o.max(p) + 0.1, o.min(p) - 0.1);
            out.push(Bar::new(t, o, h, l, p, 100.0 + (i % 50) as f64));
            i += 1;
        }
        t += SignedDuration::from_secs(step);
    }
    out
}

fn bench_session(c: &mut Criterion) {
    let eq = SessionSchedule::us_equities();
    let cme = SessionSchedule::cme_equity_futures();
    let ts: Vec<Timestamp> = (0..1000)
        .map(|i| start() + SignedDuration::from_secs(i * 3_607))
        .collect();
    c.bench_function("session/trading_date x1000", |b| {
        b.iter(|| {
            for &t in &ts {
                black_box(eq.trading_date(black_box(t)));
            }
        })
    });
    c.bench_function("session/is_trading x1000", |b| {
        b.iter(|| {
            for &t in &ts {
                black_box(cme.is_trading(black_box(t)));
            }
        })
    });
    for (name, tf) in [
        ("min1", Timeframe::Min1),
        ("hour1", Timeframe::Hour1),
        ("day1", Timeframe::Day1),
    ] {
        c.bench_function(&format!("bucket_for/{name} x1000"), |b| {
            b.iter(|| {
                for &t in &ts {
                    black_box(bucket_for(&cme, tf, SessionMode::Extended, black_box(t)));
                }
            })
        });
    }
    for (name, tf) in [("day1", Timeframe::Day1), ("week1", Timeframe::Week1)] {
        c.bench_function(&format!("bar_time/{name} x1000"), |b| {
            b.iter(|| {
                for &t in &ts {
                    black_box(bar_time(&cme, tf, SessionMode::Extended, black_box(t)));
                }
            })
        });
    }
    let eq = SessionSchedule::us_equities();
    for (name, tf) in [("hour1", Timeframe::Hour1), ("day1", Timeframe::Day1)] {
        c.bench_function(&format!("bucket_for/{name} rth x1000"), |b| {
            b.iter(|| {
                for &t in &ts {
                    black_box(bucket_for(&eq, tf, SessionMode::Regular, black_box(t)));
                }
            })
        });
    }
}

fn bench_resample(c: &mut Criterion) {
    let eq = SessionSchedule::us_equities();
    let sec5 = bars(&eq, 5, 120_000);
    let min1 = bars(&eq, 60, 100_000);
    let mut days = Vec::new();
    for i in 0..9_000 {
        let d = tenv_core::time::add_days(Date::new(2000, 1, 3).unwrap(), i);
        if eq.trading_day(d).is_some() {
            let p = 100.0 + (i % 20) as f64;
            days.push(Bar::new(
                eq.day_start_utc(d),
                p,
                p + 1.0,
                p - 1.0,
                p + 0.5,
                1e6,
            ));
        }
    }
    let mut g = c.benchmark_group("resample");
    g.sample_size(20);
    g.bench_function("sec5->min1 (120k bars)", |b| {
        b.iter(|| {
            resample(
                black_box(&sec5),
                Timeframe::Sec5,
                Timeframe::Min1,
                &eq,
                SessionMode::Extended,
            )
            .unwrap()
        })
    });
    g.bench_function("min1->min5 (100k bars)", |b| {
        b.iter(|| {
            resample(
                black_box(&min1),
                Timeframe::Min1,
                Timeframe::Min5,
                &eq,
                SessionMode::Extended,
            )
            .unwrap()
        })
    });
    g.bench_function("min1->hour1 (100k bars)", |b| {
        b.iter(|| {
            resample(
                black_box(&min1),
                Timeframe::Min1,
                Timeframe::Hour1,
                &eq,
                SessionMode::Extended,
            )
            .unwrap()
        })
    });
    let rth_min1 = rth_bars(&eq, 60, 100_000);
    g.bench_function("min1->hour1 rth (100k bars)", |b| {
        b.iter(|| {
            resample(
                black_box(&rth_min1),
                Timeframe::Min1,
                Timeframe::Hour1,
                &eq,
                SessionMode::Regular,
            )
            .unwrap()
        })
    });
    for (name, tf, mode, src) in [
        ("min1->day1", Timeframe::Day1, SessionMode::Extended, &min1),
        (
            "min1->week1",
            Timeframe::Week1,
            SessionMode::Extended,
            &min1,
        ),
        (
            "min1->day1 rth",
            Timeframe::Day1,
            SessionMode::Regular,
            &rth_min1,
        ),
    ] {
        g.bench_function(format!("{name} (100k bars)"), |b| {
            b.iter(|| resample(black_box(src), Timeframe::Min1, tf, &eq, mode).unwrap())
        });
    }
    g.bench_function("day1->week1 (~6.4k bars)", |b| {
        b.iter(|| {
            resample(
                black_box(&days),
                Timeframe::Day1,
                Timeframe::Week1,
                &eq,
                SessionMode::Extended,
            )
            .unwrap()
        })
    });
    g.finish();
}

fn bench_aggregator(c: &mut Criterion) {
    let eq = Arc::new(SessionSchedule::us_equities());
    let sec5 = bars(&eq, 5, 12_000);
    let mut g = c.benchmark_group("aggregator");
    g.sample_size(20);
    // 12k 5s bars, each preceded by its 5 ticks: the live path of one chart.
    g.bench_function("min1 ticks+bars (12k 5s bars, 60k ticks)", |b| {
        b.iter_batched(
            || BarAggregator::new(eq.clone(), Timeframe::Min1, SessionMode::Extended),
            |mut agg| {
                for bar in &sec5 {
                    for k in 0..5 {
                        let t = bar.time + SignedDuration::from_secs(k);
                        black_box(agg.push_tick(t, bar.close, 10.0));
                    }
                    black_box(agg.push_bar(bar));
                }
                agg
            },
            BatchSize::SmallInput,
        )
    });
    let rth_sec5 = rth_bars(&eq, 5, 12_000);
    g.bench_function("min1 rth ticks+bars (12k 5s bars, 60k ticks)", |b| {
        b.iter_batched(
            || BarAggregator::new(eq.clone(), Timeframe::Min1, SessionMode::Regular),
            |mut agg| {
                for bar in &rth_sec5 {
                    for k in 0..5 {
                        let t = bar.time + SignedDuration::from_secs(k);
                        black_box(agg.push_tick(t, bar.close, 10.0));
                    }
                    black_box(agg.push_bar(bar));
                }
                agg
            },
            BatchSize::SmallInput,
        )
    });
    g.finish();
}

criterion_group!(benches, bench_session, bench_resample, bench_aggregator);
criterion_main!(benches);
