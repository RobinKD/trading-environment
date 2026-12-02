//! Indicator tests: published reference values, naive cross-checks, warm-up, preview semantics
//! and edge cases.

use super::*;
use jiff::{SignedDuration, Timestamp};

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    jiff::civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
}

fn t0() -> Timestamp {
    // Tuesday 2026-06-16 09:30 EDT.
    utc(2026, 6, 16, 13, 30, 0)
}

fn closes(xs: &[f64]) -> Vec<Bar> {
    xs.iter()
        .enumerate()
        .map(|(i, &c)| Bar::new(t0() + SignedDuration::from_mins(i as i64), c, c, c, c, 1.0))
        .collect()
}

fn hlc(rows: &[(f64, f64, f64)]) -> Vec<Bar> {
    rows.iter()
        .enumerate()
        .map(|(i, &(h, l, c))| {
            Bar::new(t0() + SignedDuration::from_mins(i as i64), c, h, l, c, 1.0)
        })
        .collect()
}

/// Deterministic pseudo-random OHLCV bars (xorshift), one per minute.
fn random_bars(n: usize, seed: u64) -> Vec<Bar> {
    let mut x = seed.max(1);
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut price = 100.0;
    (0..n)
        .map(|i| {
            let o = price;
            price *= 1.0 + (next() - 0.5) * 0.02;
            let c = price;
            let h = o.max(c) * (1.0 + next() * 0.005);
            let l = o.min(c) * (1.0 - next() * 0.005);
            let v = (next() * 1000.0).floor();
            Bar::new(t0() + SignedDuration::from_mins(i as i64), o, h, l, c, v)
        })
        .collect()
}

fn assert_close(a: f64, b: f64, tol: f64, what: &str) {
    assert!((a - b).abs() <= tol, "{what}: {a} vs {b} (tol {tol})");
}

/// For every bar: preview(bar) must equal update(bar), and preview must not change state.
fn check_preview_semantics<I: Indicator + Clone>(
    mut ind: I,
    bars: &[Bar],
) -> Vec<Option<I::Output>> {
    let mut out = Vec::new();
    for b in bars {
        let before = ind.clone();
        let p1 = ind.preview(b);
        let p2 = ind.preview(b);
        assert_eq!(p1, p2, "preview is pure");
        // Previewing an unrelated bar must not affect the next update either.
        let mut tweaked = *b;
        tweaked.close *= 1.01;
        tweaked.high = tweaked.high.max(tweaked.close);
        let _ = ind.preview(&tweaked);
        let u = ind.update(b);
        let mut fresh = before;
        assert_eq!(fresh.update(b), u, "preview left no trace");
        assert_eq!(p1, u, "preview equals update");
        out.push(u);
    }
    out
}

fn first_some<T>(xs: &[Option<T>]) -> Option<usize> {
    xs.iter().position(Option::is_some)
}

// ----- reference data --------------------------------------------------------------------------

/// StockCharts ChartSchool, "Moving Averages - Simple and Exponential", 10-day SMA/EMA
/// spreadsheet example. The published values were computed from unrounded prices, so they are
/// matched to within one cent.
const MA_CLOSES: [f64; 30] = [
    22.27, 22.19, 22.08, 22.17, 22.18, 22.13, 22.23, 22.43, 22.24, 22.29, 22.15, 22.39, 22.38,
    22.61, 23.36, 24.05, 23.75, 23.83, 23.95, 23.63, 23.82, 23.87, 23.65, 23.19, 23.10, 23.33,
    22.68, 23.10, 22.40, 22.17,
];
const SMA10: [f64; 21] = [
    22.22, 22.21, 22.23, 22.26, 22.31, 22.42, 22.61, 22.77, 22.91, 23.08, 23.21, 23.38, 23.53,
    23.65, 23.71, 23.69, 23.61, 23.51, 23.43, 23.28, 23.13,
];
const EMA10: [f64; 21] = [
    22.22, 22.21, 22.24, 22.27, 22.33, 22.52, 22.80, 22.97, 23.13, 23.28, 23.34, 23.43, 23.51,
    23.54, 23.47, 23.40, 23.39, 23.26, 23.23, 23.08, 22.92,
];

/// StockCharts ChartSchool, "Relative Strength Index (RSI)" spreadsheet (Wilder, 14 periods).
const RSI_CLOSES: [f64; 33] = [
    44.3389, 44.0902, 44.1497, 43.6124, 44.3278, 44.8264, 45.0955, 45.4245, 45.8433, 46.0826,
    45.8931, 46.0328, 45.6140, 46.2820, 46.2820, 46.0028, 46.0328, 46.4116, 46.2222, 45.6439,
    46.2122, 46.2521, 45.7137, 46.4515, 45.7835, 45.3548, 44.0288, 44.1783, 44.2181, 44.5672,
    43.4205, 42.6628, 43.1314,
];
const RSI14: [f64; 19] = [
    70.53, 66.32, 66.55, 69.41, 66.36, 57.97, 62.93, 63.26, 56.06, 62.38, 54.71, 50.42, 39.99,
    41.46, 41.87, 45.46, 37.30, 33.08, 37.77,
];

/// StockCharts ChartSchool, "Average True Range (ATR)" spreadsheet (Wilder, 14 periods). Matched
/// to within one cent (the published values come from unrounded prices).
const ATR_HLC: [(f64, f64, f64); 30] = [
    (48.70, 47.79, 48.16),
    (48.72, 48.14, 48.61),
    (48.90, 48.39, 48.75),
    (48.87, 48.37, 48.63),
    (48.82, 48.24, 48.74),
    (49.05, 48.64, 49.03),
    (49.20, 48.94, 49.07),
    (49.35, 48.86, 49.32),
    (49.92, 49.50, 49.91),
    (50.19, 49.87, 50.13),
    (50.12, 49.20, 49.53),
    (49.66, 48.90, 49.50),
    (49.88, 49.43, 49.75),
    (50.19, 49.73, 50.03),
    (50.36, 49.26, 50.31),
    (50.57, 50.09, 50.52),
    (50.65, 50.30, 50.41),
    (50.43, 49.21, 49.34),
    (49.63, 48.98, 49.37),
    (50.33, 49.61, 50.23),
    (50.29, 49.20, 49.24),
    (50.17, 49.43, 49.93),
    (49.32, 48.08, 48.43),
    (48.50, 47.64, 48.18),
    (48.32, 41.55, 46.57),
    (46.80, 44.28, 45.41),
    (47.80, 47.31, 47.77),
    (48.39, 47.20, 47.72),
    (48.66, 47.90, 48.62),
    (48.79, 47.73, 47.85),
];
const ATR14: [f64; 17] = [
    0.56, 0.59, 0.59, 0.57, 0.62, 0.62, 0.64, 0.67, 0.69, 0.78, 0.78, 1.21, 1.30, 1.38, 1.37, 1.34,
    1.32,
];

#[test]
fn sma_matches_stockcharts() {
    let out = check_preview_semantics(Sma::new(10).unwrap(), &closes(&MA_CLOSES));
    assert_eq!(first_some(&out), Some(9));
    for (i, want) in SMA10.iter().enumerate() {
        assert_close(
            out[9 + i].unwrap(),
            *want,
            0.0101,
            &format!("SMA[{}]", 9 + i),
        );
    }
}

#[test]
fn ema_matches_stockcharts() {
    let out = check_preview_semantics(Ema::new(10).unwrap(), &closes(&MA_CLOSES));
    assert_eq!(first_some(&out), Some(9));
    for (i, want) in EMA10.iter().enumerate() {
        assert_close(
            out[9 + i].unwrap(),
            *want,
            0.0101,
            &format!("EMA[{}]", 9 + i),
        );
    }
}

#[test]
fn rsi_matches_stockcharts_exactly() {
    let out = check_preview_semantics(Rsi::new(14).unwrap(), &closes(&RSI_CLOSES));
    assert_eq!(first_some(&out), Some(14));
    for (i, want) in RSI14.iter().enumerate() {
        assert_close(
            out[14 + i].unwrap(),
            *want,
            0.005,
            &format!("RSI[{}]", 14 + i),
        );
    }
}

#[test]
fn atr_matches_stockcharts() {
    let out = check_preview_semantics(Atr::new(14).unwrap(), &hlc(&ATR_HLC));
    assert_eq!(first_some(&out), Some(13));
    for (i, want) in ATR14.iter().enumerate() {
        assert_close(
            out[13 + i].unwrap(),
            *want,
            0.0101,
            &format!("ATR[{}]", 13 + i),
        );
    }
}

// ----- naive cross-checks ------------------------------------------------------------------------

fn naive_sma(xs: &[f64], n: usize) -> Vec<Option<f64>> {
    (0..xs.len())
        .map(|i| (i + 1 >= n).then(|| xs[i + 1 - n..=i].iter().sum::<f64>() / n as f64))
        .collect()
}

fn naive_ema(xs: &[f64], n: usize) -> Vec<Option<f64>> {
    let a = 2.0 / (n as f64 + 1.0);
    let mut v: Option<f64> = None;
    (0..xs.len())
        .map(|i| {
            if i + 1 == n {
                v = Some(xs[..n].iter().sum::<f64>() / n as f64);
            } else if let Some(p) = v {
                v = Some(a * xs[i] + (1.0 - a) * p);
            }
            v
        })
        .collect()
}

#[test]
fn sma_ema_match_naive_on_long_random_series() {
    let bars = random_bars(5000, 3);
    let xs: Vec<f64> = bars.iter().map(|b| b.close).collect();
    for n in [1, 2, 9, 50, 200] {
        let s = check_preview_semantics(Sma::new(n).unwrap(), &bars);
        let e = check_preview_semantics(Ema::new(n).unwrap(), &bars);
        for (i, (a, b)) in s.iter().zip(naive_sma(&xs, n)).enumerate() {
            match (a, b) {
                (Some(a), Some(b)) => assert_close(*a, b, 1e-9, &format!("sma{n}[{i}]")),
                (None, None) => {}
                _ => panic!("sma{n}[{i}] warm-up mismatch"),
            }
        }
        for (i, (a, b)) in e.iter().zip(naive_ema(&xs, n)).enumerate() {
            match (a, b) {
                (Some(a), Some(b)) => assert_close(*a, b, 1e-9, &format!("ema{n}[{i}]")),
                (None, None) => {}
                _ => panic!("ema{n}[{i}] warm-up mismatch"),
            }
        }
    }
}

#[test]
fn bollinger_matches_naive_population_std() {
    let bars = random_bars(3000, 11);
    let xs: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let out = check_preview_semantics(Bollinger::new(20, 2.0).unwrap(), &bars);
    assert_eq!(first_some(&out), Some(19));
    for i in 19..xs.len() {
        let w = &xs[i - 19..=i];
        let mean = w.iter().sum::<f64>() / 20.0;
        let var = w.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / 20.0;
        let o = out[i].unwrap();
        assert_close(o.middle, mean, 1e-9, "middle");
        assert_close(o.upper, mean + 2.0 * var.sqrt(), 1e-8, "upper");
        assert_close(o.lower, mean - 2.0 * var.sqrt(), 1e-8, "lower");
    }
    // On the StockCharts MA data the middle band is the 20-period SMA.
    let ma = Bollinger::new(20, 2.0).unwrap().batch(&closes(&MA_CLOSES));
    let sma = Sma::new(20).unwrap().batch(&closes(&MA_CLOSES));
    for (b, s) in ma.iter().zip(&sma) {
        assert_eq!(
            b.map(|b| (b.middle * 1e9).round()),
            s.map(|s| (s * 1e9).round())
        );
    }
}

#[test]
fn macd_matches_ema_difference() {
    let bars = random_bars(2000, 5);
    let xs: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let out = check_preview_semantics(Macd::new(12, 26, 9).unwrap(), &bars);
    let f = naive_ema(&xs, 12);
    let s = naive_ema(&xs, 26);
    let line: Vec<f64> = (25..xs.len())
        .map(|i| f[i].unwrap() - s[i].unwrap())
        .collect();
    let sig = naive_ema(&line, 9);
    assert_eq!(first_some(&out), Some(25));
    for i in 25..xs.len() {
        let o = out[i].unwrap();
        assert_close(o.macd, line[i - 25], 1e-9, "macd");
        match (o.signal, sig[i - 25]) {
            (Some(a), Some(b)) => {
                assert_close(a, b, 1e-9, "signal");
                assert_close(o.histogram.unwrap(), o.macd - b, 1e-9, "hist");
            }
            (None, None) => assert!(o.histogram.is_none()),
            _ => panic!("signal warm-up mismatch at {i}"),
        }
    }
    // Signal appears at bar 26 + 9 - 1 = 34 (index 33).
    assert!(out[32].unwrap().signal.is_none());
    assert!(out[33].unwrap().signal.is_some());
}

#[test]
fn stochastic_matches_naive() {
    let bars = random_bars(2000, 9);
    let out = check_preview_semantics(Stochastic::new(14, 3, 3).unwrap(), &bars);
    let raw: Vec<Option<f64>> = (0..bars.len())
        .map(|i| {
            (i >= 13).then(|| {
                let w = &bars[i - 13..=i];
                let hh = w.iter().map(|b| b.high).fold(f64::MIN, f64::max);
                let ll = w.iter().map(|b| b.low).fold(f64::MAX, f64::min);
                100.0 * (bars[i].close - ll) / (hh - ll)
            })
        })
        .collect();
    let k: Vec<Option<f64>> = (0..bars.len())
        .map(|i| (i >= 15).then(|| (i - 2..=i).map(|j| raw[j].unwrap()).sum::<f64>() / 3.0))
        .collect();
    assert_eq!(first_some(&out), Some(15));
    for i in 15..bars.len() {
        let o = out[i].unwrap();
        assert_close(o.k, k[i].unwrap(), 1e-9, "k");
        if i >= 17 {
            let d = (i - 2..=i).map(|j| k[j].unwrap()).sum::<f64>() / 3.0;
            assert_close(o.d.unwrap(), d, 1e-9, "d");
        } else {
            assert!(o.d.is_none());
        }
        assert!((0.0..=100.0).contains(&o.k));
    }
}

#[test]
fn atr_and_rsi_match_naive_on_random_series() {
    let bars = random_bars(3000, 21);
    let atr = check_preview_semantics(Atr::new(14).unwrap(), &bars);
    let mut trs = Vec::new();
    for (i, b) in bars.iter().enumerate() {
        let tr = if i == 0 {
            b.high - b.low
        } else {
            let pc = bars[i - 1].close;
            (b.high - b.low)
                .max((b.high - pc).abs())
                .max((b.low - pc).abs())
        };
        trs.push(tr);
    }
    let mut v = trs[..14].iter().sum::<f64>() / 14.0;
    assert_close(atr[13].unwrap(), v, 1e-9, "atr seed");
    for i in 14..bars.len() {
        v = (v * 13.0 + trs[i]) / 14.0;
        assert_close(atr[i].unwrap(), v, 1e-9, "atr");
    }
    let rsi = check_preview_semantics(Rsi::new(14).unwrap(), &bars);
    assert!(rsi.iter().flatten().all(|r| (0.0..=100.0).contains(r)));
}

#[test]
fn volume_ma_averages_volume() {
    let bars = random_bars(100, 2);
    let out = check_preview_semantics(VolumeMa::new(20).unwrap(), &bars);
    let vols: Vec<f64> = bars.iter().map(|b| b.volume).collect();
    for (a, b) in out.iter().zip(naive_sma(&vols, 20)) {
        assert_eq!(a.map(|x| (x * 1e6).round()), b.map(|x| (x * 1e6).round()));
    }
}

// ----- VWAP --------------------------------------------------------------------------------------

#[test]
fn vwap_is_session_anchored() {
    let sched = Arc::new(SessionSchedule::us_equities());
    let day1 = utc(2026, 6, 16, 14, 0, 0);
    let day2 = utc(2026, 6, 17, 8, 0, 0); // 04:00 EDT: new day
    let bars = [
        Bar::new(day1, 10.0, 12.0, 9.0, 11.0, 100.0), // tp 32/3
        Bar::new(
            day1 + SignedDuration::from_mins(1),
            11.0,
            13.0,
            11.0,
            12.0,
            300.0,
        ), // tp 12
        Bar::new(day2, 20.0, 21.0, 19.0, 20.0, 50.0), // tp 20, reset
    ];
    let out = check_preview_semantics(Vwap::new(sched.clone()), &bars);
    assert_close(out[0].unwrap(), 32.0 / 3.0, 1e-12, "vwap0");
    assert_close(
        out[1].unwrap(),
        (32.0 / 3.0 * 100.0 + 12.0 * 300.0) / 400.0,
        1e-12,
        "vwap1",
    );
    assert_close(out[2].unwrap(), 20.0, 1e-12, "vwap after reset");
    // 03:59 EDT still belongs to the previous trading day.
    let mut v = Vwap::new(sched);
    v.update(&bars[0]);
    let late = Bar::new(utc(2026, 6, 17, 7, 59, 0), 12.0, 12.0, 12.0, 12.0, 100.0);
    assert_close(
        v.update(&late).unwrap(),
        (32.0 / 3.0 + 12.0) / 2.0,
        1e-12,
        "same day",
    );
}

#[test]
fn vwap_anchors_futures_session_at_previous_evening() {
    let sched = Arc::new(SessionSchedule::cme_equity_futures());
    let mut v = Vwap::new(sched);
    // Monday 15:00 CDT, then Monday 17:00 CDT (= Tuesday's session): reset.
    v.update(&Bar::new(
        utc(2026, 6, 15, 20, 0, 0),
        1.0,
        1.0,
        1.0,
        1.0,
        1.0,
    ));
    let out = v.update(&Bar::new(
        utc(2026, 6, 15, 22, 0, 0),
        5.0,
        5.0,
        5.0,
        5.0,
        1.0,
    ));
    assert_eq!(out, Some(5.0));
}

#[test]
fn vwap_zero_volume_is_none() {
    let sched = Arc::new(SessionSchedule::us_index());
    let mut v = Vwap::new(sched);
    let b = Bar::new(t0(), 1.0, 1.0, 1.0, 1.0, 0.0);
    assert_eq!(v.preview(&b), None);
    assert_eq!(v.update(&b), None);
    let b2 = Bar { volume: 10.0, ..b };
    assert_eq!(v.update(&b2), Some(1.0));
    let neg = Bar { volume: -5.0, ..b };
    assert_eq!(v.update(&neg), None);
    assert_eq!(v.preview(&b), Some(1.0), "rejected bar left no trace");
}

// ----- warm-up, validation, edge cases -----------------------------------------------------------

#[test]
fn warmup_lengths_match_first_output() {
    let bars = random_bars(200, 4);
    let sched = Arc::new(SessionSchedule::always_open());
    fn check<I: Indicator>(mut ind: I, bars: &[Bar]) {
        let w = ind.warmup();
        let out = ind.batch(bars);
        assert_eq!(
            first_some(&out),
            Some(w - 1),
            "{}",
            std::any::type_name::<I>()
        );
    }
    check(Sma::new(20).unwrap(), &bars);
    check(Ema::new(20).unwrap(), &bars);
    check(VolumeMa::new(20).unwrap(), &bars);
    check(Bollinger::new(20, 2.0).unwrap(), &bars);
    check(Rsi::new(14).unwrap(), &bars);
    check(Macd::new(12, 26, 9).unwrap(), &bars);
    check(Atr::new(14).unwrap(), &bars);
    check(Stochastic::new(14, 3, 3).unwrap(), &bars);
    check(Vwap::new(sched), &bars);
}

#[test]
fn batch_equals_incremental_and_resets() {
    let bars = random_bars(500, 8);
    let mut ind = Macd::new(12, 26, 9).unwrap();
    let inc: Vec<_> = bars.iter().map(|b| ind.update(b)).collect();
    // batch() resets first, so calling it on a used indicator gives the same series.
    assert_eq!(ind.batch(&bars), inc);
    let mut st = Stochastic::new(14, 3, 3).unwrap();
    let inc: Vec<_> = bars.iter().map(|b| st.update(b)).collect();
    assert_eq!(st.batch(&bars), inc);
    let mut bb = Bollinger::new(20, 2.0).unwrap();
    let inc: Vec<_> = bars.iter().map(|b| bb.update(b)).collect();
    assert_eq!(bb.batch(&bars), inc);
}

#[test]
fn invalid_parameters_are_errors() {
    assert!(matches!(
        Sma::new(0),
        Err(IndicatorError::InvalidPeriod { .. })
    ));
    assert!(Ema::new(MAX_PERIOD + 1).is_err());
    assert!(Rsi::new(0).is_err());
    assert!(Atr::new(0).is_err());
    assert!(VolumeMa::new(0).is_err());
    assert!(Macd::new(12, 0, 9).is_err());
    assert!(Stochastic::new(14, 0, 3).is_err());
    assert!(matches!(
        Bollinger::new(20, 0.0),
        Err(IndicatorError::InvalidMultiplier { .. })
    ));
    assert!(Bollinger::new(20, f64::NAN).is_err());
    assert!(Bollinger::new(0, 2.0).is_err());
    assert!(Sma::new(MAX_PERIOD).is_ok());
}

#[test]
fn non_finite_bars_are_skipped() {
    let mut bars = closes(&[1.0, 2.0, 3.0, 4.0]);
    let nan = Bar::new(t0(), f64::NAN, f64::NAN, f64::NAN, f64::NAN, 1.0);
    let mut sma = Sma::new(3).unwrap();
    sma.update(&bars[0]);
    sma.update(&bars[1]);
    assert_eq!(sma.preview(&nan), None);
    assert_eq!(sma.update(&nan), None);
    assert_eq!(
        sma.update(&bars[2]),
        Some(2.0),
        "NaN bar did not enter the window"
    );
    let mut atr = Atr::new(2).unwrap();
    atr.update(&bars[0]);
    assert_eq!(atr.update(&nan), None);
    let mut st = Stochastic::new(2, 1, 1).unwrap();
    assert_eq!(st.update(&nan), None);
    let mut rsi = Rsi::new(2).unwrap();
    bars.insert(1, nan);
    let out = rsi.batch(&bars);
    assert_eq!(out[1], None);
    assert!(out[4].is_some());
}

#[test]
fn flat_prices_edge_cases() {
    let flat = closes(&[5.0; 30]);
    let rsi = Rsi::new(14).unwrap().batch(&flat);
    assert_eq!(rsi[14], Some(50.0));
    let st = Stochastic::new(14, 3, 3).unwrap().batch(&flat);
    assert_eq!(st[29].unwrap().k, 50.0);
    let bb = Bollinger::new(20, 2.0).unwrap().batch(&flat);
    let o = bb[29].unwrap();
    assert_eq!((o.lower, o.middle, o.upper), (5.0, 5.0, 5.0));
    let atr = Atr::new(14).unwrap().batch(&flat);
    assert_eq!(atr[29], Some(0.0));
    // Only gains: RSI 100.
    let up: Vec<f64> = (0..20).map(|i| i as f64).collect();
    assert_eq!(Rsi::new(14).unwrap().batch(&closes(&up))[19], Some(100.0));
}

#[test]
fn sources() {
    let b = Bar::new(t0(), 1.0, 4.0, 0.0, 2.0, 7.0);
    assert_eq!(Source::Open.value(&b), Some(1.0));
    assert_eq!(Source::Hl2.value(&b), Some(2.0));
    assert_eq!(Source::Hlc3.value(&b), Some(2.0));
    assert_eq!(Source::Ohlc4.value(&b), Some(1.75));
    assert_eq!(Source::Volume.value(&b), Some(7.0));
    let mut sma = Sma::with_source(1, Source::High).unwrap();
    assert_eq!(sma.update(&b), Some(4.0));
}

#[test]
fn long_run_has_no_drift() {
    // 200k updates at a high price level: the O(1) running sums stay exact enough.
    let n = 200_000;
    let bars: Vec<Bar> = (0..n)
        .map(|i| {
            let c = 4000.0 + ((i * 37) % 101) as f64 * 0.25;
            Bar::new(t0() + SignedDuration::from_secs(i as i64), c, c, c, c, 1.0)
        })
        .collect();
    let mut sma = Sma::new(50).unwrap();
    let mut bb = Bollinger::new(50, 2.0).unwrap();
    let (mut s, mut b) = (None, None);
    for bar in &bars {
        s = sma.update(bar);
        b = bb.update(bar);
    }
    let xs: Vec<f64> = bars[n - 50..].iter().map(|b| b.close).collect();
    let mean = xs.iter().sum::<f64>() / 50.0;
    let std = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / 50.0).sqrt();
    assert_close(s.unwrap(), mean, 1e-9, "sma drift");
    assert_close(b.unwrap().middle, mean, 1e-9, "bb mean drift");
    assert_close(b.unwrap().upper, mean + 2.0 * std, 1e-8, "bb std drift");
}
