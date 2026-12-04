//! Golden bucket boundaries of intraday and daily bars.
//!
//! Pins `bucket_for` for every built-in schedule, both session modes and every timeframe up to
//! daily, sampled every 5 minutes across both 2026 US/EU DST changes and Thanksgiving week (with
//! IB holiday hours), plus the daily stamps (`bar_time`) of bars whose first data is in a
//! session. The digests must only change on purpose. Weekly and monthly buckets and stamps are
//! pinned by explicit tests in `aggregate.rs`.
//!
//! History of intended changes:
//! - The intraday digests and the extended-hours daily digests are those of the original
//!   (chrono-based) implementation.
//! - Data-driven daily stamps (M1 2c): `bucket_for` of daily bars became a pure membership range
//!   (one trading date, template day start to next day start) in both modes. Only the
//!   regular-hours entries of `intraday_and_daily_buckets_are_unchanged` changed, each by exactly
//!   one bucket fewer per trading date in the windows (30 dates, weekends and the holiday
//!   included; US index and 24x7, whose day starts at the RTH open, are unchanged): the part of a
//!   trading date before its (template) RTH open, i.e. pre-market or CME's evening session, no
//!   longer forms its own bucket. `intraday_buckets_are_unchanged` and
//!   `daily_stamps_of_session_data_are_unchanged` were produced with the previous revision
//!   (stamp = `bucket_for(..).start`) and show that intraday buckets and the daily stamps of
//!   bars whose first data is inside a session did not change.
//! - Saturday–Friday trading weeks (M1 2c follow-up): weekly *buckets* now run from Saturday's
//!   to the next Saturday's trading-day start (not pinned by digest here). For schedules without
//!   weekend sessions the weekly and monthly *bars* of in-session data are identical to the
//!   ISO-week revision: `weekly_and_monthly_bars_of_session_data_are_unchanged` was produced
//!   with that revision (47bb5d2) and passes unchanged.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiff::Timestamp;
use tenv_core::{bar_time, bucket_for, resample, Bar, SessionMode, SessionSchedule, Timeframe};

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

const MODES: [SessionMode; 2] = [SessionMode::Extended, SessionMode::Regular];

fn windows() -> [(i64, i64); 4] {
    [
        (ts("2026-03-05T00:00:00Z"), ts("2026-03-11T00:00:00Z")),
        (ts("2026-03-27T00:00:00Z"), ts("2026-03-31T00:00:00Z")),
        (ts("2026-10-23T00:00:00Z"), ts("2026-11-04T00:00:00Z")),
        (ts("2026-11-24T00:00:00Z"), ts("2026-12-02T00:00:00Z")),
    ]
}

type Digest = (String, SessionMode, u64, usize);

/// Digest of the distinct buckets of `tfs` over all samples of the windows.
fn bucket_digests(tfs: &[Timeframe]) -> Vec<Digest> {
    let mut out = Vec::new();
    for s in schedules() {
        for mode in MODES {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut n = 0;
            for &tf in tfs {
                for (a, b) in windows() {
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

fn check(got: Vec<Digest>, expected: &[(&str, SessionMode, u64, usize)]) {
    let got_ref: Vec<(&str, SessionMode, u64, usize)> = got
        .iter()
        .map(|(n, m, h, c)| (n.as_str(), *m, *h, *c))
        .collect();
    assert_eq!(got_ref, expected, "{got:#x?}");
}

fn intraday_timeframes() -> Vec<Timeframe> {
    Timeframe::ALL
        .into_iter()
        .filter(|tf| tf.is_intraday())
        .collect()
}

#[test]
fn intraday_buckets_are_unchanged() {
    use SessionMode::{Extended, Regular};
    check(
        bucket_digests(&intraday_timeframes()),
        &[
            ("US equities", Extended, 0x9da5e9ae3b2857a4, 53_104),
            ("US equities", Regular, 0xca33340f031fe18, 53_164),
            ("US index", Extended, 0x5a75bf6a3969eee0, 53_194),
            ("US index", Regular, 0x5a75bf6a3969eee0, 53_194),
            ("CME Globex", Extended, 0x6409f49aa6663b0c, 53_166),
            ("CME Globex", Regular, 0xf67bf38bf69ec778, 53_266),
            ("CBOT", Extended, 0x6409f49aa6663b0c, 53_166),
            ("CBOT", Regular, 0x191ac755784f9ee4, 53_286),
            ("NYMEX", Extended, 0x6e9f0ae8e06a7f88, 53_134),
            ("NYMEX", Regular, 0x440755526b3abe9c, 53_234),
            ("COMEX", Extended, 0x6e9f0ae8e06a7f88, 53_134),
            ("COMEX", Regular, 0x7c2b2305bc7967b0, 53_294),
            ("24x7", Extended, 0x80153ee7d0a4a524, 53_100),
            ("24x7", Regular, 0x80153ee7d0a4a524, 53_100),
            ("US equities", Extended, 0x9da5e9ae3b2857a4, 53_104),
            ("US equities", Regular, 0xe4c21d64b0146790, 53_163),
        ],
    );
}

#[test]
fn intraday_and_daily_buckets_are_unchanged() {
    use SessionMode::{Extended, Regular};
    let tfs: Vec<Timeframe> = Timeframe::ALL
        .into_iter()
        .filter(|tf| !matches!(tf, Timeframe::Week1 | Timeframe::Month1))
        .collect();
    check(
        bucket_digests(&tfs),
        &[
            ("US equities", Extended, 0xe59b6b99a5234152, 53_138),
            ("US equities", Regular, 0xf49845ce504a5c7e, 53_198),
            ("US index", Extended, 0x1868514bf3b306f3, 53_228),
            ("US index", Regular, 0x1868514bf3b306f3, 53_228),
            ("CME Globex", Extended, 0xb0b91560cd3c7084, 53_200),
            ("CME Globex", Regular, 0xe789ef4deb671ca8, 53_300),
            ("CBOT", Extended, 0xb0b91560cd3c7084, 53_200),
            ("CBOT", Regular, 0x05d685c8ac2008ec, 53_320),
            ("NYMEX", Extended, 0x256aa8907f8b0418, 53_168),
            ("NYMEX", Regular, 0x85c4a81821639374, 53_268),
            ("COMEX", Extended, 0x256aa8907f8b0418, 53_168),
            ("COMEX", Regular, 0xfbf600c414fcae10, 53_328),
            ("24x7", Extended, 0x207df2fffcef8cc4, 53_130),
            ("24x7", Regular, 0x207df2fffcef8cc4, 53_130),
            ("US equities", Extended, 0xe59b6b99a5234152, 53_138),
            ("US equities", Regular, 0xc64d5820ba9ad556, 53_197),
        ],
    );
}

/// The stamp of a daily bar whose first data is at `t`.
fn daily_stamp(s: &SessionSchedule, mode: SessionMode, t: Timestamp) -> Timestamp {
    bar_time(s, Timeframe::Day1, mode, t)
}

/// Digest of daily `(stamp, end)` pairs of a series sampled every 5 minutes inside sessions
/// (trading hours for extended mode, regular hours for regular mode), each bar stamped from its
/// first sample.
fn daily_stamp_digests() -> Vec<Digest> {
    let mut out = Vec::new();
    for s in schedules() {
        for mode in MODES {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut n = 0;
            for (a, b) in windows() {
                let mut prev_bucket = None;
                let mut t = a;
                while t < b {
                    let at = Timestamp::from_second(t).unwrap();
                    let in_session = if mode.is_regular() {
                        s.is_regular_hours(at)
                    } else {
                        s.is_trading(at)
                    };
                    if in_session {
                        let k = bucket_for(&s, Timeframe::Day1, mode, at);
                        if prev_bucket != Some(k) {
                            let stamp = daily_stamp(&s, mode, at);
                            fnv(&mut h, stamp.as_second());
                            fnv(&mut h, k.end.as_second());
                            n += 1;
                            prev_bucket = Some(k);
                        }
                    }
                    t += 300;
                }
            }
            out.push((s.name().to_owned(), mode, h, n));
        }
    }
    out
}

#[test]
fn daily_stamps_of_session_data_are_unchanged() {
    use SessionMode::{Extended, Regular};
    check(
        daily_stamp_digests(),
        &[
            ("US equities", Extended, 0xb7fc49f976f0bdd3, 22),
            ("US equities", Regular, 0x2605f6060c0ad331, 20),
            ("US index", Extended, 0xb396a549ec9cbaf1, 20),
            ("US index", Regular, 0xb396a549ec9cbaf1, 20),
            ("CME Globex", Extended, 0x10413c4c871c66ae, 24),
            ("CME Globex", Regular, 0x39f8a3a066a63365, 20),
            ("CBOT", Extended, 0x10413c4c871c66ae, 24),
            ("CBOT", Regular, 0xbbefb7c1dc80b3fe, 20),
            ("NYMEX", Extended, 0x10413c4c871c66ae, 24),
            ("NYMEX", Regular, 0x2099ef96ddd677e5, 20),
            ("COMEX", Extended, 0x10413c4c871c66ae, 24),
            ("COMEX", Regular, 0xbbefb7c1dc80b3fe, 20),
            ("24x7", Extended, 0x1bbb01a16bef5d95, 30),
            ("24x7", Regular, 0x1bbb01a16bef5d95, 30),
            ("US equities", Extended, 0x89a0e1bdcbef00ec, 21),
            ("US equities", Regular, 0xc974973cebe0671c, 19),
        ],
    );
}

/// Digest of weekly and monthly bars resampled from a series sampled every 20 minutes inside
/// sessions (trading hours for extended mode, regular hours for regular mode) through 2026, for
/// every schedule without weekend sessions.
fn long_bar_digests() -> Vec<Digest> {
    let (a, b) = (ts("2026-01-01T00:00:00Z"), ts("2027-01-01T00:00:00Z"));
    let mut out = Vec::new();
    for s in schedules().into_iter().filter(|s| s.name() != "24x7") {
        for mode in MODES {
            let mut bars = Vec::new();
            let mut t = a;
            while t < b {
                let at = Timestamp::from_second(t).unwrap();
                let keep = if mode.is_regular() {
                    s.is_regular_hours(at)
                } else {
                    s.is_trading(at)
                };
                if keep {
                    let p = 100.0 + (t / 1200 % 17) as f64;
                    bars.push(Bar::new(at, p, p + 1.0, p - 1.0, p + 0.5, 1.0));
                }
                t += 1200;
            }
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut n = 0;
            for tf in [Timeframe::Week1, Timeframe::Month1] {
                for bar in resample(&bars, Timeframe::Min1, tf, &s, mode).unwrap() {
                    fnv(&mut h, bar.time.as_second());
                    for v in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
                        fnv(&mut h, v.to_bits() as i64);
                    }
                    n += 1;
                }
            }
            out.push((s.name().to_owned(), mode, h, n));
        }
    }
    out
}

#[test]
fn weekly_and_monthly_bars_of_session_data_are_unchanged() {
    use SessionMode::{Extended, Regular};
    check(
        long_bar_digests(),
        &[
            ("US equities", Extended, 0xd53bbc3af23b470d, 66),
            ("US equities", Regular, 0xd0b42627af0db81f, 65),
            ("US index", Extended, 0xd0b42627af0db81f, 65),
            ("US index", Regular, 0xd0b42627af0db81f, 65),
            ("CME Globex", Extended, 0x0af453ef95b981bc, 66),
            ("CME Globex", Regular, 0xd0b42627af0db81f, 65),
            ("CBOT", Extended, 0x0af453ef95b981bc, 66),
            ("CBOT", Regular, 0x1fc42cf3b210ae8a, 65),
            ("NYMEX", Extended, 0x0af453ef95b981bc, 66),
            ("NYMEX", Regular, 0x87f1f165ddac5e4e, 65),
            ("COMEX", Extended, 0x0af453ef95b981bc, 66),
            ("COMEX", Regular, 0x20c7b5a0063c5bd3, 65),
            ("US equities", Extended, 0x288ecab742e65bde, 66),
            ("US equities", Regular, 0x6a40b7fcc25d8b85, 65),
        ],
    );
}
