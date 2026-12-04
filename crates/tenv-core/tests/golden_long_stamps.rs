//! Golden digests of daily, weekly and monthly bars (stamp and OHLCV) for data *anywhere*:
//! inside sessions, in the gaps between them, on weekends and on closed days, including
//! pre-market data in regular-hours series and partial first periods.
//!
//! This pins the data-driven stamping approved in M1 2c (membership by trading date,
//! Saturday–Friday trading weeks, stamp = start of the session containing the period's first
//! data, gap/closed-day fallbacks, clamping to the first data) for every built-in schedule, a
//! 24x7 schedule in a DST zone (New York) and in a 30-minute-DST zone (Lord Howe), and IB
//! holiday overrides, in both session modes, across the 2026 DST changes, Presidents' Day and
//! Thanksgiving. `resample` and the live `BarAggregator` must produce the same bars. The digests
//! were produced by the 2c candidate and must only change on purpose.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use jiff::civil::Date;
use jiff::Timestamp;
use tenv_core::{
    resample, Bar, BarAggregator, DayOverride, SessionMode, SessionSchedule, Timeframe,
};

/// FNV-1a, stable across Rust versions (unlike `DefaultHasher`).
fn fnv(h: &mut u64, v: u64) {
    for b in v.to_le_bytes() {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn ts(s: &str) -> i64 {
    s.parse::<Timestamp>().unwrap().as_second()
}

fn schedules() -> Vec<SessionSchedule> {
    let all = SessionSchedule::always_open().template().clone();
    let mut thanksgiving = SessionSchedule::us_equities();
    thanksgiving
        .apply_ib_hours(
            "20261126:CLOSED;20261127:0400-20261127:1700",
            "20261126:CLOSED;20261127:0930-20261127:1300",
        )
        .unwrap();
    let mut presidents = SessionSchedule::us_equities();
    presidents.set_override(Date::constant(2026, 2, 16), DayOverride::Closed);
    let mut cme_presidents = SessionSchedule::cme_equity_futures();
    cme_presidents.set_override(Date::constant(2026, 2, 16), DayOverride::Closed);
    vec![
        SessionSchedule::us_equities(),
        SessionSchedule::us_index(),
        SessionSchedule::cme_equity_futures(),
        SessionSchedule::cbot_futures(),
        SessionSchedule::nymex_futures(),
        SessionSchedule::comex_futures(),
        SessionSchedule::always_open(),
        SessionSchedule::with_time_zone_name("ny24", "America/New_York", all.clone()).unwrap(),
        SessionSchedule::with_time_zone_name("lh24", "Australia/Lord_Howe", all).unwrap(),
        thanksgiving,
        presidents,
        cme_presidents,
    ]
}

/// UTC windows; each starts at an odd minute so the first periods are partial.
fn windows() -> [(i64, i64); 5] {
    [
        (ts("2026-02-11T03:07:00Z"), ts("2026-03-12T00:00:00Z")),
        (ts("2026-03-25T15:07:00Z"), ts("2026-04-09T00:00:00Z")),
        (ts("2026-09-30T21:07:00Z"), ts("2026-10-08T00:00:00Z")),
        (ts("2026-10-21T11:07:00Z"), ts("2026-11-05T00:00:00Z")),
        (ts("2026-11-19T23:07:00Z"), ts("2026-12-04T00:00:00Z")),
    ]
}

type Digest = (String, SessionMode, u64, usize);

fn digests() -> Vec<Digest> {
    let mut out = Vec::new();
    for s in schedules() {
        let sched = Arc::new(s.clone());
        for mode in [SessionMode::Extended, SessionMode::Regular] {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut n = 0;
            for (a, b) in windows() {
                // Every 20 minutes around the clock, and the same samples restricted to the
                // sessions of the mode (so IB overrides decide where the data is).
                let mut anywhere = Vec::new();
                let mut in_session = Vec::new();
                let mut t = a;
                let mut i = 0u64;
                while t < b {
                    let p = 100.0 + (i % 23) as f64 * 0.25;
                    let at = Timestamp::from_second(t).unwrap();
                    let bar = Bar::new(at, p, p + 1.0, p - 1.0, p + 0.5, (i % 7) as f64);
                    anywhere.push(bar);
                    let keep = if mode.is_regular() {
                        s.is_regular_hours(at)
                    } else {
                        s.is_trading(at)
                    };
                    if keep {
                        in_session.push(bar);
                    }
                    t += 1200;
                    i += 1;
                }
                for (bars, tf) in [&anywhere, &in_session].into_iter().flat_map(|bars| {
                    [Timeframe::Day1, Timeframe::Week1, Timeframe::Month1].map(|tf| (bars, tf))
                }) {
                    let got = resample(bars, Timeframe::Min1, tf, &s, mode).unwrap();
                    let mut agg = BarAggregator::new(sched.clone(), tf, mode);
                    let mut live = Vec::new();
                    for bar in bars {
                        live.extend(agg.push_bar(bar).closed);
                    }
                    live.extend(agg.forming().copied());
                    assert_eq!(got, live, "{} {mode:?} {tf} from {a}", s.name());
                    for bar in &got {
                        fnv(&mut h, bar.time.as_second() as u64);
                        for v in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
                            fnv(&mut h, v.to_bits());
                        }
                        n += 1;
                    }
                }
            }
            out.push((s.name().to_owned(), mode, h, n));
        }
    }
    out
}

#[test]
fn long_bar_stamps_of_data_anywhere_are_unchanged() {
    let got = digests();
    let got_ref: Vec<(&str, SessionMode, u64, usize)> = got
        .iter()
        .map(|(n, m, h, c)| (n.as_str(), *m, *h, *c))
        .collect();
    let expected: &[(&str, SessionMode, u64, usize)] = &[
        (
            "US equities",
            SessionMode::Extended,
            0x104c54cf5c4477e1,
            195,
        ),
        ("US equities", SessionMode::Regular, 0x3d3c6e9ce888636a, 192),
        ("US index", SessionMode::Extended, 0xd68c065fdd308c25, 193),
        ("US index", SessionMode::Regular, 0xd68c065fdd308c25, 193),
        ("CME Globex", SessionMode::Extended, 0xf7d8643615b3c279, 200),
        ("CME Globex", SessionMode::Regular, 0x1a1514f635c31fbd, 195),
        ("CBOT", SessionMode::Extended, 0xf7d8643615b3c279, 200),
        ("CBOT", SessionMode::Regular, 0x0d95e7e9557cf6e4, 195),
        ("NYMEX", SessionMode::Extended, 0xf7d8643615b3c279, 200),
        ("NYMEX", SessionMode::Regular, 0x8d236d644e88feb1, 195),
        ("COMEX", SessionMode::Extended, 0xf7d8643615b3c279, 200),
        ("COMEX", SessionMode::Regular, 0x3553f435bd36193a, 195),
        ("24x7", SessionMode::Extended, 0x902f5a3db0893fa5, 216),
        ("24x7", SessionMode::Regular, 0x902f5a3db0893fa5, 216),
        ("ny24", SessionMode::Extended, 0x993f5764d160db65, 218),
        ("ny24", SessionMode::Regular, 0x993f5764d160db65, 218),
        ("lh24", SessionMode::Extended, 0x778bf44a6e8d142d, 218),
        ("lh24", SessionMode::Regular, 0x778bf44a6e8d142d, 218),
        (
            "US equities",
            SessionMode::Extended,
            0x2e0df993c6614289,
            194,
        ),
        ("US equities", SessionMode::Regular, 0xf6bc245c0cf031e6, 191),
        (
            "US equities",
            SessionMode::Extended,
            0x9e8c46a543bbd325,
            194,
        ),
        ("US equities", SessionMode::Regular, 0x55d68aa6b79ffffa, 191),
        ("CME Globex", SessionMode::Extended, 0x6decaa6d9308a62b, 199),
        ("CME Globex", SessionMode::Regular, 0xbbaaa0199037e745, 194),
    ];
    assert_eq!(got_ref, expected, "{got:#x?}");
}
