//! Benchmarks for the mock's history generation (cold caches, as on a first chart load).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;

use chrono::{NaiveDate, TimeZone, Utc};
use criterion::{criterion_group, criterion_main, Criterion};
use tenv_core::Timeframe;
use tenv_mock::path::PathGen;
use tenv_mock::Universe;

fn benches(c: &mut Criterion) {
    let today = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let universe = Universe::standard(today, false);
    let aapl = universe.get(0).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 12, 2, 15, 0, 0).unwrap();
    let mut g = c.benchmark_group("mock");
    g.sample_size(10);
    g.bench_function("daily_bars 2000..2026 cold (AAPL)", |b| {
        b.iter(|| {
            let mut gen = PathGen::new(42);
            let first = NaiveDate::from_ymd_opt(2000, 1, 3).unwrap();
            black_box(gen.daily_bars(0, aapl, first, today, now, false))
        })
    });
    g.bench_function("intraday min1 5 days cold (AAPL)", |b| {
        b.iter(|| {
            let mut gen = PathGen::new(42);
            let from = Utc.with_ymd_and_hms(2026, 11, 24, 0, 0, 0).unwrap();
            black_box(gen.intraday(0, aapl, from, now, Timeframe::Min1, false))
        })
    });
    g.bench_function("intraday sec5 1 day warm (AAPL)", |b| {
        let mut gen = PathGen::new(42);
        let from = Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 12, 2, 1, 0, 0).unwrap();
        b.iter(|| black_box(gen.intraday(0, aapl, from, to, Timeframe::Sec5, false)))
    });
    g.finish();
}

criterion_group!(group, benches);
criterion_main!(group);
