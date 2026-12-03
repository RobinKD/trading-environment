//! Golden bucket boundaries of intraday and daily bars.
//!
//! Pins `bucket_for` for every built-in schedule, both session modes and every timeframe up to
//! daily, sampled every 5 minutes across both 2026 US/EU DST changes and Thanksgiving week (with
//! IB holiday hours). The digests were produced by the last approved revision (and match the
//! earlier chrono-based implementation); they must only change on purpose. Weekly and monthly
//! buckets are pinned by explicit tests in `aggregate.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiff::Timestamp;
use tenv_core::{bucket_for, SessionMode, SessionSchedule, Timeframe};

/// FNV-1a, stable across Rust versions (unlike `DefaultHasher`).
fn fnv(h: &mut u64, v: i64) {
    for b in v.to_le_bytes() {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn ts(s: &str) -> i64 {
    s.parse::<Timestamp>().unwrap().as_second()
}

fn schedules() -> Vec<SessionSchedule> {
    let mut stocks_holiday = SessionSchedule::us_equities();
    stocks_holiday
        .apply_ib_hours(
            "20261126:CLOSED;20261127:0400-20261127:1700",
            "20261126:CLOSED;20261127:0930-20261127:1300",
        )
        .unwrap();
    vec![
        SessionSchedule::us_equities(),
        SessionSchedule::us_index(),
        SessionSchedule::cme_equity_futures(),
        SessionSchedule::cbot_futures(),
        SessionSchedule::nymex_futures(),
        SessionSchedule::comex_futures(),
        SessionSchedule::always_open(),
        stocks_holiday,
    ]
}

/// `(schedule name, mode, digest, number of distinct buckets)`.
fn digests() -> Vec<(String, SessionMode, u64, usize)> {
    let windows = [
        (ts("2026-03-05T00:00:00Z"), ts("2026-03-11T00:00:00Z")),
        (ts("2026-03-27T00:00:00Z"), ts("2026-03-31T00:00:00Z")),
        (ts("2026-10-23T00:00:00Z"), ts("2026-11-04T00:00:00Z")),
        (ts("2026-11-24T00:00:00Z"), ts("2026-12-02T00:00:00Z")),
    ];
    let mut out = Vec::new();
    for s in schedules() {
        for mode in [SessionMode::Extended, SessionMode::Regular] {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut n = 0;
            for tf in Timeframe::ALL {
                if matches!(tf, Timeframe::Week1 | Timeframe::Month1) {
                    continue;
                }
                for (a, b) in windows {
                    let mut prev = None;
                    let mut t = a;
                    while t < b {
                        let k = bucket_for(&s, tf, mode, Timestamp::from_second(t).unwrap());
                        let cur = (k.start.as_second(), k.end.as_second());
                        assert!(cur.0 <= t && t < cur.1, "{} {mode:?} {tf} {t}", s.name());
                        if prev != Some(cur) {
                            fnv(&mut h, cur.0);
                            fnv(&mut h, cur.1);
                            n += 1;
                            prev = Some(cur);
                        }
                        t += 300;
                    }
                }
            }
            out.push((s.name().to_owned(), mode, h, n));
        }
    }
    out
}

#[test]
fn intraday_and_daily_buckets_are_unchanged() {
    let expected: &[(&str, SessionMode, u64, usize)] = &[
        (
            "US equities",
            SessionMode::Extended,
            0xe59b6b99a5234152,
            53_138,
        ),
        (
            "US equities",
            SessionMode::Regular,
            0xf6ecd36da811e775,
            53_228,
        ),
        (
            "US index",
            SessionMode::Extended,
            0x1868514bf3b306f3,
            53_228,
        ),
        ("US index", SessionMode::Regular, 0x1868514bf3b306f3, 53_228),
        (
            "CME Globex",
            SessionMode::Extended,
            0xb0b91560cd3c7084,
            53_200,
        ),
        (
            "CME Globex",
            SessionMode::Regular,
            0x76ee5e770f8593df,
            53_330,
        ),
        ("CBOT", SessionMode::Extended, 0xb0b91560cd3c7084, 53_200),
        ("CBOT", SessionMode::Regular, 0x6f5f913f1292eac7, 53_350),
        ("NYMEX", SessionMode::Extended, 0x256aa8907f8b0418, 53_168),
        ("NYMEX", SessionMode::Regular, 0xbc22b47836d273fb, 53_298),
        ("COMEX", SessionMode::Extended, 0x256aa8907f8b0418, 53_168),
        ("COMEX", SessionMode::Regular, 0xa478646a5ddfb9a3, 53_358),
        ("24x7", SessionMode::Extended, 0x207df2fffcef8cc4, 53_130),
        ("24x7", SessionMode::Regular, 0x207df2fffcef8cc4, 53_130),
        (
            "US equities",
            SessionMode::Extended,
            0xe59b6b99a5234152,
            53_138,
        ),
        (
            "US equities",
            SessionMode::Regular,
            0x686385b715a7efdd,
            53_227,
        ),
    ];
    let got = digests();
    let got_ref: Vec<(&str, SessionMode, u64, usize)> = got
        .iter()
        .map(|(n, m, h, c)| (n.as_str(), *m, *h, *c))
        .collect();
    assert_eq!(got_ref, expected, "{got:#x?}");
}
