//! When the live aggregator closes daily, weekly and monthly bars without new data
//! (`BarAggregator::on_time`): at the end of the bar's membership period, i.e. the trading-day
//! start of the next period's first calendar date (M1 2c). Weekly bars therefore close after the
//! Friday session (stocks: Saturday 04:00 ET; CME: Friday 17:00 CT, the start of Saturday's
//! trading date) instead of at the next Monday's day start.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use tenv_core::{Bar, BarAggregator, SessionMode, SessionSchedule, Timeframe};

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Feeds one 5s bar at `data`, then checks that `on_time` keeps the bar open one second before
/// `close` and closes it (stamped `stamp`) at `close`.
fn check(
    s: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    data: &str,
    stamp: &str,
    close: &str,
) {
    let ctx = format!("{} {tf} {mode:?} {data}", s.name());
    let mut agg = BarAggregator::new(Arc::new(s.clone()), tf, mode);
    let u = agg.push_bar(&Bar::new(utc(data), 1.0, 2.0, 0.5, 1.5, 3.0));
    assert!(u.changed && u.closed.is_empty(), "{ctx}");
    let close = utc(close);
    let before = agg.on_time(close - SignedDuration::from_secs(1));
    assert!(!before.changed, "{ctx}: closed early");
    let at = agg.on_time(close);
    assert_eq!(at.closed.len(), 1, "{ctx}: not closed at {close}");
    assert_eq!(at.closed[0].time, utc(stamp), "{ctx}");
    assert!(agg.forming().is_none(), "{ctx}");
}

#[test]
fn long_bars_close_at_the_end_of_their_period() {
    use SessionMode::{Extended, Regular};
    use Timeframe::{Day1, Month1, Week1};
    let stocks = SessionSchedule::us_equities();
    let cme = SessionSchedule::cme_equity_futures();
    // Friday 2026-06-19 11:00 EDT.
    let fri = "2026-06-19T15:00:00Z";
    for (s, tf, mode, data, stamp, close) in [
        // Daily bars close at the next trading-day start (unchanged).
        (
            &stocks,
            Day1,
            Extended,
            fri,
            "2026-06-19T08:00:00Z",
            "2026-06-20T08:00:00Z",
        ),
        (
            &stocks,
            Day1,
            Regular,
            fri,
            "2026-06-19T13:30:00Z",
            "2026-06-20T08:00:00Z",
        ),
        (
            &cme,
            Day1,
            Extended,
            fri,
            "2026-06-18T22:00:00Z",
            "2026-06-19T22:00:00Z",
        ),
        // Weekly: stocks at Saturday 04:00 EDT, CME at Friday 17:00 CDT.
        (
            &stocks,
            Week1,
            Extended,
            fri,
            "2026-06-19T08:00:00Z",
            "2026-06-20T08:00:00Z",
        ),
        (
            &stocks,
            Week1,
            Regular,
            fri,
            "2026-06-19T13:30:00Z",
            "2026-06-20T08:00:00Z",
        ),
        (
            &cme,
            Week1,
            Extended,
            fri,
            "2026-06-18T22:00:00Z",
            "2026-06-19T22:00:00Z",
        ),
        (
            &cme,
            Week1,
            Regular,
            fri,
            "2026-06-19T13:30:00Z",
            "2026-06-19T22:00:00Z",
        ),
        // Monthly: June 2026 ends at July 1's trading-day start.
        (
            &stocks,
            Month1,
            Extended,
            fri,
            "2026-06-19T08:00:00Z",
            "2026-07-01T08:00:00Z",
        ),
        (
            &cme,
            Month1,
            Extended,
            fri,
            "2026-06-18T22:00:00Z",
            "2026-06-30T22:00:00Z",
        ),
        // 24x7 (UTC): weeks run Saturday 00:00 to Saturday 00:00; Sunday data starts its week.
        (
            &SessionSchedule::always_open(),
            Week1,
            Extended,
            "2026-06-21T10:00:00Z",
            "2026-06-21T00:00:00Z",
            "2026-06-27T00:00:00Z",
        ),
    ] {
        check(s, tf, mode, data, stamp, close);
    }
}
