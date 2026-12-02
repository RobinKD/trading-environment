//! Benchmarks for indicator `batch` over long histories and per-tick `preview`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, Criterion};
use jiff::{SignedDuration, Timestamp};
use tenv_core::{Bar, SessionSchedule};
use tenv_indicators::{Atr, Bollinger, Ema, Indicator, Macd, Rsi, Sma, Stochastic, Vwap};

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    jiff::civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
}

const N: usize = 100_000;

/// `N` one-minute bars inside US-equity trading hours, a deterministic wobbly path.
fn bars(schedule: &SessionSchedule) -> Vec<Bar> {
    let mut out = Vec::with_capacity(N);
    let mut t: Timestamp = utc(2026, 1, 5, 0, 0, 0);
    let mut p: f64 = 5000.0;
    let mut i = 0u64;
    while out.len() < N {
        if schedule.is_trading(t) {
            let o = p;
            p += ((i * 2_654_435_761) % 101) as f64 / 100.0 - 0.5;
            let (h, l) = (o.max(p) + 0.25, o.min(p) - 0.25);
            out.push(Bar::new(t, o, h, l, p, 1000.0 + (i % 97) as f64));
            i += 1;
        }
        t += SignedDuration::from_mins(1);
    }
    out
}

fn bench_batch<I: Indicator>(c: &mut Criterion, name: &str, bars: &[Bar], mut ind: I) {
    c.bench_function(&format!("batch/{name} (100k bars)"), |b| {
        b.iter(|| black_box(ind.batch(black_box(bars))))
    });
}

fn bench_preview<I: Indicator>(c: &mut Criterion, name: &str, bars: &[Bar], mut ind: I) {
    ind.batch(&bars[..bars.len() - 1]);
    let last = bars[bars.len() - 1];
    c.bench_function(&format!("preview/{name} x1000"), |b| {
        b.iter(|| {
            for k in 0..1000 {
                let mut bar = last;
                bar.close += k as f64 * 0.01;
                black_box(ind.preview(black_box(&bar)));
            }
        })
    });
}

fn benches(c: &mut Criterion) {
    let sched = Arc::new(SessionSchedule::us_equities());
    let bars = bars(&sched);
    bench_batch(c, "sma20", &bars, Sma::new(20).unwrap());
    bench_batch(c, "ema20", &bars, Ema::new(20).unwrap());
    bench_batch(c, "bollinger20", &bars, Bollinger::new(20, 2.0).unwrap());
    bench_batch(c, "rsi14", &bars, Rsi::new(14).unwrap());
    bench_batch(c, "macd", &bars, Macd::new(12, 26, 9).unwrap());
    bench_batch(c, "atr14", &bars, Atr::new(14).unwrap());
    bench_batch(c, "stoch14", &bars, Stochastic::new(14, 3, 3).unwrap());
    bench_batch(c, "vwap", &bars, Vwap::new(sched.clone()));
    bench_preview(c, "sma20", &bars, Sma::new(20).unwrap());
    bench_preview(c, "bollinger20", &bars, Bollinger::new(20, 2.0).unwrap());
    bench_preview(c, "stoch14", &bars, Stochastic::new(14, 3, 3).unwrap());
    bench_preview(c, "vwap", &bars, Vwap::new(sched.clone()));
}

criterion_group!(group, benches);
criterion_main!(group);
