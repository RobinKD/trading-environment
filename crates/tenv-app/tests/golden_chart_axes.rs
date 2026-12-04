//! Golden values of the chart engine on deterministic mock data: per-bar metadata (regular-hours
//! flag, exchange-local time, time-axis mark), the time-axis labels chosen and their text, the
//! crosshair time label, and the price-axis ticks and their text.
//!
//! The bars come from the mock price generator (seed 7) resampled with `tenv_core::resample`,
//! as the app's chart panels show them. The expected values were produced by the revision that
//! introduced the chart engine and must only change on purpose (e.g. a change of how daily,
//! weekly or monthly bars are stamped changes the daily/weekly/monthly rows).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::Arc;

use jiff::civil::Date;
use jiff::Timestamp;
use tenv_charts::ticks::{default_price_decimals, format_price, format_volume, PriceTicks};
use tenv_charts::timelabels::{format_axis_label, format_crosshair_label, select_labels};
use tenv_charts::BarSeries;
use tenv_core::{resample, Bar, SecType, SessionMode, SessionSchedule, Timeframe};
use tenv_mock::path::PathGen;
use tenv_mock::Universe;

/// FNV-1a, stable across Rust versions (unlike `DefaultHasher`).
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// Minimum distance between time labels (the chart's `TIME_LABEL_SPACING`).
const LABEL_SPACING: f32 = 72.0;
/// Bar spacing of a freshly opened chart (`TimeScale::DEFAULT_SPACING`).
const BAR_SPACING: f32 = 8.0;
/// Bars visible in the simulated view (a ~1600 px wide plot at the default spacing).
const VISIBLE: usize = 200;

fn bars_for(symbol: &str, sec_type: SecType, tf: Timeframe) -> (Vec<Bar>, Arc<SessionSchedule>) {
    let u = Universe::standard(Date::constant(2026, 3, 13), false);
    let idx = u
        .instruments()
        .iter()
        .position(|i| i.contract.symbol == symbol && i.contract.sec_type == sec_type)
        .expect("instrument");
    let inst = &u.instruments()[idx];
    let schedule = Arc::new(SessionSchedule::default_for(&inst.contract));
    let mut g = PathGen::new(7);
    let now: Timestamp = "2026-03-13T22:00:00Z".parse().unwrap();
    let bars = if tf.is_intraday() {
        // Two and a half weeks around the US DST change of 2026-03-08.
        let from: Timestamp = "2026-02-25T00:00:00Z".parse().unwrap();
        let minutes = g.intraday(idx, inst, from, now, Timeframe::Min1, false);
        resample(
            &minutes,
            Timeframe::Min1,
            tf,
            &schedule,
            SessionMode::Extended,
        )
        .unwrap()
    } else {
        let days = g.daily_bars(
            idx,
            inst,
            Date::constant(2016, 1, 4),
            Date::constant(2026, 3, 13),
            now,
            false,
        );
        if tf == Timeframe::Day1 {
            days
        } else {
            resample(&days, Timeframe::Day1, tf, &schedule, SessionMode::Extended).unwrap()
        }
    };
    (bars, schedule)
}

fn summarize(symbol: &str, sec_type: SecType, tf: Timeframe) -> String {
    let (bars, schedule) = bars_for(symbol, sec_type, tf);
    let mut series = BarSeries::new(tf, schedule);
    series.set_history(bars);
    let n = series.len();
    let meta = series.meta();

    let mut h = Fnv::new();
    let mut rth = 0;
    for m in meta {
        rth += usize::from(m.rth);
        h.bytes(format!("{}|{}|{:?};", m.rth, m.local, m.mark).as_bytes());
    }

    // The view a freshly opened chart shows: the latest VISIBLE bars at the default spacing.
    let lo = n.saturating_sub(VISIBLE);
    let hi = n - 1;
    let mut labels = Vec::new();
    select_labels(
        lo..=hi,
        LABEL_SPACING,
        |i| meta[i].mark,
        |i| (i - lo) as f32 * BAR_SPACING,
        &mut labels,
    );
    let mut buf = String::new();
    let mut texts = Vec::new();
    for l in &labels {
        format_axis_label(&mut buf, meta[l.index].local, l.mark, tf.is_intraday());
        texts.push(format!("{}:{:?}:{}", l.index - lo, l.mark, buf));
    }

    format_crosshair_label(
        &mut buf,
        meta[hi].local,
        tf.intraday_seconds(),
        tf == Timeframe::Month1,
    );
    let crosshair = buf.clone();

    let window = &series.bars()[lo..=hi];
    let low = window.iter().map(|b| b.low).fold(f64::INFINITY, f64::min);
    let high = window
        .iter()
        .map(|b| b.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let last = series.last().unwrap();
    let ticks = PriceTicks::new(low, high, 10).unwrap();
    let decimals = ticks.decimals().max(default_price_decimals(last.close));
    let mut tick_texts = Vec::new();
    for v in ticks.iter() {
        format_price(&mut buf, v, decimals);
        tick_texts.push(buf.clone());
    }
    format_volume(&mut buf, last.volume);
    let volume = buf.clone();

    let mut out = String::new();
    let _ = write!(
        out,
        "{symbol} {} n={n} rth={rth} meta={:016x}\n  labels: {}\n  crosshair: {crosshair}\n  \
         ticks: {}\n  volume: {volume}",
        tf.label(),
        h.0,
        texts.join(" "),
        tick_texts.join(" "),
    );
    out
}

const CASES: [(&str, SecType, Timeframe); 9] = [
    ("AAPL", SecType::Stock, Timeframe::Min1),
    ("AAPL", SecType::Stock, Timeframe::Min5),
    ("AAPL", SecType::Stock, Timeframe::Min15),
    ("AAPL", SecType::Stock, Timeframe::Hour1),
    ("ES", SecType::Future, Timeframe::Min5),
    ("ES", SecType::Future, Timeframe::Hour4),
    ("SPY", SecType::Stock, Timeframe::Day1),
    ("SPY", SecType::Stock, Timeframe::Week1),
    ("SPY", SecType::Stock, Timeframe::Month1),
];

const EXPECTED: [&str; 9] = [
    "AAPL 1m n=12420 rth=5070 meta=76d3fcf86b588bce\n  labels: 5:Min15:14:45 20:Hour:15:00 35:Min15:15:15 50:Min30:15:30 65:Min15:15:45 80:Hour:16:00 95:Min15:16:15 110:Min30:16:30 125:Min15:16:45 140:Hour:17:00 155:Min15:17:15 170:Min30:17:30 185:Min15:17:45 195:Min5:17:55\n  crosshair: Fri 13 Mar '26  17:59\n  ticks: 262.50 263.00 263.50 264.00 264.50 265.00\n  volume: 4430",
    "AAPL 5m n=2484 rth=1014 meta=223fc61ad7e1657e\n  labels: 8:Hour6:18:00 20:Hour:19:00 32:Day:Fri 13 44:Hour:05:00 56:Hour6:06:00 68:Hour:07:00 80:Hour:08:00 92:Hour:09:00 104:Hour:10:00 116:Hour:11:00 128:Hour6:12:00 140:Hour:13:00 152:Hour:14:00 164:Hour:15:00 176:Hour:16:00 188:Hour:17:00\n  crosshair: Fri 13 Mar '26  17:55\n  ticks: 262.50 263.00 263.50 264.00 264.50 265.00 265.50 266.00 266.50 267.00\n  volume: 18.8K",
    "AAPL 15m n=828 rth=338 meta=88c936ed79077dae\n  labels: 16:Day:Wed 11 36:Hour:09:00 48:Hour6:12:00 60:Hour:15:00 80:Day:Thu 12 100:Hour:09:00 112:Hour6:12:00 124:Hour:15:00 144:Day:Fri 13 164:Hour:09:00 176:Hour6:12:00 188:Hour:15:00\n  crosshair: Fri 13 Mar '26  17:45\n  ticks: 263.00 264.00 265.00 266.00 267.00 268.00 269.00 270.00\n  volume: 61.5K",
    "AAPL 1h n=207 rth=78 meta=8e73a2d5a8974b40\n  labels: 10:Day:Thu 26 26:Day:Fri 27 42:Month:Mar 58:Day:Tue 3 74:Day:Wed 4 90:Day:Thu 5 106:Day:Fri 6 122:Day:Mon 9 138:Day:Tue 10 154:Day:Wed 11 170:Day:Thu 12 186:Day:Fri 13\n  crosshair: Fri 13 Mar '26  17:00\n  ticks: 260.00 262.00 264.00 266.00 268.00 270.00 272.00\n  volume: 233.8K",
    "ES 5m n=3576 rth=1014 meta=c726d0070b56dda1\n  labels: 8:Day:Fri 13 20:Hour:01:00 32:Hour:02:00 44:Hour:03:00 56:Hour:04:00 68:Hour:05:00 80:Hour6:06:00 92:Hour:07:00 104:Hour:08:00 116:Hour:09:00 128:Hour:10:00 140:Hour:11:00 152:Hour6:12:00 164:Hour:13:00 176:Hour:14:00 188:Hour:15:00\n  crosshair: Fri 13 Mar '26  15:55\n  ticks: 5930.00 5940.00 5950.00 5960.00 5970.00 5980.00 5990.00 6000.00\n  volume: 520",
    "ES 4h n=78 rth=13 meta=139626d346139a2d\n  labels: 2:Day:Wed 25 18:Month:Mar 32:Day:Wed 4 44:Day:Fri 6 56:Day:Tue 10 68:Day:Thu 12\n  crosshair: Fri 13 Mar '26  12:00\n  ticks: 5925.00 5950.00 5975.00 6000.00 6025.00 6050.00 6075.00 6100.00 6125.00\n  volume: 667.6K",
    "SPY 1D n=2660 rth=2660 meta=41401dc7b6a15204\n  labels: 0:Day:9 16:Month:Jul 25:Day:14 39:Month:Aug 48:Day:14 60:Month:Sep 69:Day:12 82:Month:Oct 91:Day:14 105:Month:Nov 114:Day:14 125:Month:Dec 134:Day:12 148:Year:2026 157:Day:14 170:Month:Feb 179:Day:13 190:Month:Mar 199:Day:13\n  crosshair: Fri 13 Mar '26\n  ticks: 570.00 580.00 590.00 600.00 610.00 620.00 630.00 640.00 650.00 660.00\n  volume: 57.86M",
    "SPY 1W n=532 rth=532 meta=ad36ee8ab53465f5\n  labels: 3:Month:Jun 16:Month:Sep 33:Year:2023 42:Month:Mar 55:Month:Jun 64:Month:Aug 85:Year:2024 94:Month:Mar 103:Month:May 116:Month:Aug 125:Month:Oct 138:Year:2025 151:Month:Apr 164:Month:Jul 177:Month:Oct 190:Year:2026\n  crosshair: Mon 9 Mar '26\n  ticks: 550.00 600.00 650.00 700.00 750.00 800.00\n  volume: 296.79M",
    "SPY 1M n=123 rth=123 meta=4edf066b90935364\n  labels: 0:Year:2016 12:Year:2017 24:Year:2018 36:Year:2019 48:Year:2020 60:Year:2021 72:Year:2022 84:Year:2023 96:Year:2024 108:Year:2025 120:Year:2026\n  crosshair: Mar 2026\n  ticks: 600.00 700.00 800.00 900.00 1000.00\n  volume: 595.37M",
];

#[test]
fn chart_axes_match_reference() {
    let mut failures = Vec::new();
    for ((symbol, sec_type, tf), expected) in CASES.iter().zip(EXPECTED) {
        let got = summarize(symbol, *sec_type, *tf);
        if got != expected {
            failures.push(got);
        }
    }
    assert!(
        failures.is_empty(),
        "chart axes changed; actual values:\n{}",
        failures.join("\n")
    );
}
