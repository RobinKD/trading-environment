//! Historical bars: mapping app requests onto TWS queries and TWS bars onto app bars.
//!
//! - Bar sizes: intraday timeframes up to 1h are requested as they are; 2h and 4h are built from
//!   1h bars, so their buckets follow tenv-core's clock grid (IB aligns them to the session
//!   start). Daily bars are requested as they are; weekly and monthly bars are built from daily
//!   bars, because IB stamps its own weekly/monthly bars at the period's *end*.
//! - Daily bars come with a trading date only; they are stamped like tenv-core stamps aggregated
//!   bars (session start of the date: e.g. 04:00 ET for stocks, 17:00 CT of the previous evening
//!   for CME futures, the RTH open for RTH-only series), using the contract's IB sessions.
//! - Continuous futures accept no end date (TWS error 10339): ranges that end in the past are
//!   requested from now and cut afterwards.
//! - Scroll-back (`HistoryRange::Before`) sizes the query from the contract's sessions so it
//!   returns at least `count` bars where data exists.

use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    resample, BackendError, Bar, ContractRef, HistoryDuration, HistoryRange, HistoryRequest,
    SecType, SessionMode, SessionSchedule, Timeframe,
};

use crate::api::{HistoryQuery, IbBarSize, RawBar, RawBarTime, RawHistory};

/// Longest duration IB accepts in days before years must be used.
const MAX_DAYS: u32 = 365;
/// TWS's shortest duration.
const MIN_SECONDS: u32 = 30;
/// Longest duration used for 5-second bars (IB: 5 secs bars for at most an hour per request).
const MAX_SEC5_SECONDS: u32 = 3_600;
/// Most years of history requested at once.
const MAX_YEARS: u32 = 50;
const DAY: i64 = 86_400;

/// IB bar size to request for `tf`, and the timeframe of those bars.
pub fn ib_bar_size(tf: Timeframe) -> (IbBarSize, Timeframe) {
    match tf {
        Timeframe::Sec5 => (IbBarSize::Sec5, Timeframe::Sec5),
        Timeframe::Min1 => (IbBarSize::Min1, Timeframe::Min1),
        Timeframe::Min2 => (IbBarSize::Min2, Timeframe::Min2),
        Timeframe::Min3 => (IbBarSize::Min3, Timeframe::Min3),
        Timeframe::Min5 => (IbBarSize::Min5, Timeframe::Min5),
        Timeframe::Min10 => (IbBarSize::Min10, Timeframe::Min10),
        Timeframe::Min15 => (IbBarSize::Min15, Timeframe::Min15),
        Timeframe::Min30 => (IbBarSize::Min30, Timeframe::Min30),
        Timeframe::Hour1 | Timeframe::Hour2 | Timeframe::Hour4 => {
            (IbBarSize::Hour1, Timeframe::Hour1)
        }
        Timeframe::Day1 | Timeframe::Week1 | Timeframe::Month1 => {
            (IbBarSize::Day1, Timeframe::Day1)
        }
    }
}

/// A duration TWS accepts: at least 30 s, at most 365 days (longer spans in whole years), 5-second
/// bars at most an hour. `None` for a zero duration.
pub fn normalize_duration(d: HistoryDuration, bar: IbBarSize) -> Option<HistoryDuration> {
    if d.is_zero() {
        return None;
    }
    let years = |days: u64| HistoryDuration::Years((days.div_ceil(365) as u32).min(MAX_YEARS));
    let d = match d {
        HistoryDuration::Seconds(s) => HistoryDuration::Seconds(s.max(MIN_SECONDS)),
        HistoryDuration::Days(n) if n > MAX_DAYS => years(n.into()),
        HistoryDuration::Weeks(n) if n > 52 => years(u64::from(n) * 7),
        HistoryDuration::Months(n) if n > 12 => years(u64::from(n) * 31),
        HistoryDuration::Years(n) => HistoryDuration::Years(n.min(MAX_YEARS)),
        other => other,
    };
    if bar == IbBarSize::Sec5 {
        let secs = match d {
            HistoryDuration::Seconds(s) => s,
            _ => MAX_SEC5_SECONDS,
        };
        return Some(HistoryDuration::Seconds(secs.min(MAX_SEC5_SECONDS)));
    }
    Some(d)
}

/// Whole days (rounded up, at least 1) from `from` to `to`.
fn days_between(from: Timestamp, to: Timestamp) -> u32 {
    let secs = (to - from).as_secs().max(1);
    u32::try_from((secs + DAY - 1) / DAY).unwrap_or(u32::MAX)
}

/// Calendar days back from `before` that hold at least `count` bars of `tf` (intraday), judged by
/// the schedule's sessions; capped at a year.
fn intraday_days_for(
    schedule: &SessionSchedule,
    mode: SessionMode,
    tf: Timeframe,
    before: Timestamp,
    count: u32,
) -> u32 {
    let bar_secs = i64::from(tf.intraday_seconds().unwrap_or(60));
    let needed = bar_secs.saturating_mul(count.into());
    let mut have: i64 = 0;
    let mut date = schedule.trading_date(before);
    for day in 1..=MAX_DAYS {
        let spans = if mode.is_regular() {
            schedule.regular_spans(date)
        } else {
            schedule.trading_spans(date)
        };
        for s in spans {
            let end = s.end.min(before);
            if end > s.start {
                have = have.saturating_add((end - s.start).as_secs());
            }
        }
        if have >= needed {
            // One extra day: the walk starts mid-day and IB counts days back from `before`.
            return day + 1;
        }
        date = tenv_core::time::add_days(date, -1);
    }
    MAX_DAYS
}

/// Calendar days that hold at least `count` bars of a daily or longer timeframe.
fn long_days_for(tf: Timeframe, count: u32) -> u32 {
    let count = count.max(1);
    match tf {
        Timeframe::Week1 => count.saturating_mul(7).saturating_add(7),
        Timeframe::Month1 => count.saturating_mul(31).saturating_add(31),
        // Five sessions per seven days, plus holidays.
        _ => (count.saturating_mul(7) / 5).saturating_add(7),
    }
}

/// A planned history request: the TWS query and how to turn its bars into the answer.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryPlan {
    pub query: HistoryQuery,
    /// Timeframe of the bars TWS returns.
    pub fetch: Timeframe,
    pub target: Timeframe,
    pub mode: SessionMode,
    /// Keep only bars before this time (requests ending in the past).
    pub before: Option<Timestamp>,
    /// Keep only the last `n` bars (scroll-back).
    pub last: Option<usize>,
    /// The time range the answer covers.
    pub start: Timestamp,
    pub end: Timestamp,
}

/// Plans `req` for TWS. `contract` is the contract as it may be sent to TWS (see
/// [`crate::mapping::for_tws`]); `schedule` the contract's sessions.
pub fn plan(
    req: &HistoryRequest,
    contract: ContractRef,
    schedule: &SessionSchedule,
    now: Timestamp,
) -> Result<HistoryPlan, BackendError> {
    let (bar_size, fetch) = ib_bar_size(req.timeframe);
    let mode = SessionMode::from_regular_hours_only(req.regular_hours_only);
    let continuous = contract.sec_type == SecType::ContinuousFuture;
    let invalid = |m: &str| BackendError::InvalidRequest(m.to_owned());
    // (window end, duration back from that end, keep-before, keep-last)
    let (end, duration, last) = match req.range {
        HistoryRange::EndDuration { end, duration } => {
            if duration.is_zero() {
                return Err(invalid("empty duration"));
            }
            (end.filter(|e| *e < now), duration, None)
        }
        HistoryRange::Before { before, count } => {
            if count == 0 {
                return Err(invalid("zero bars requested"));
            }
            let days = if req.timeframe.is_intraday() {
                intraday_days_for(schedule, mode, req.timeframe, before.min(now), count)
            } else {
                long_days_for(req.timeframe, count)
            };
            let last = usize::try_from(count).unwrap_or(usize::MAX);
            (
                Some(before.min(now)),
                HistoryDuration::Days(days),
                Some(last),
            )
        }
    };
    let window_end = end.unwrap_or(now);
    let window_start = duration.before(window_end);
    // Continuous futures: no end date; ask for everything from the window start up to now.
    let (query_end, query_duration) = match end {
        Some(_) if continuous => (None, HistoryDuration::Days(days_between(window_start, now))),
        e => (e, duration),
    };
    let query_duration =
        normalize_duration(query_duration, bar_size).ok_or_else(|| invalid("empty duration"))?;
    Ok(HistoryPlan {
        query: HistoryQuery {
            contract,
            bar_size,
            duration: query_duration,
            end: query_end,
            regular_hours_only: req.regular_hours_only,
        },
        fetch,
        target: req.timeframe,
        mode,
        before: end,
        last,
        start: window_start,
        end: window_end,
    })
}

/// Where a daily bar of trading date `date` starts, before stamping: the trading-day start
/// (extended hours) or the date's first regular session (RTH only).
fn daily_anchor(
    schedule: &SessionSchedule,
    mode: SessionMode,
    date: jiff::civil::Date,
) -> Timestamp {
    if mode.is_regular() {
        if let Some(s) = schedule.regular_spans(date).first() {
            return s.start;
        }
        if let Some(s) = schedule.trading_spans(date).first() {
            return s.start;
        }
    }
    schedule.day_start_utc(date)
}

/// How far past the end of the requested window a history bar may start (daily bars are
/// stamped at their session start, which can lie a little after the clock in edge cases).
const MAX_HISTORY_SKEW: SignedDuration = SignedDuration::from_hours(48);

/// A TWS bar as an app bar (without final stamp for daily bars); `None` if unusable.
fn to_bar(schedule: &SessionSchedule, mode: SessionMode, raw: &RawBar) -> Option<Bar> {
    let time = match raw.time {
        RawBarTime::Time(t) => t,
        RawBarTime::Date(d) => daily_anchor(schedule, mode, d),
    };
    // Indices have no volume; delayed volume can be negative.
    let volume = raw
        .volume
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let bar = Bar::new(time, raw.open, raw.high, raw.low, raw.close, volume);
    bar.is_valid().then_some(bar)
}

/// Converts TWS's answer per `plan`: invalid bars dropped, sorted, de-duplicated, daily bars
/// stamped, resampled to the target timeframe, cut to the requested window.
pub fn convert(
    raw: &RawHistory,
    plan: &HistoryPlan,
    schedule: &SessionSchedule,
) -> Result<Vec<Bar>, BackendError> {
    // Bars far past the requested window are bad data (or a bad TWS clock): one of them would
    // become the chart's last bar, so live bars land before it and the price line shows it.
    let latest = plan.end.checked_add(MAX_HISTORY_SKEW).unwrap_or(plan.end);
    let mut bars: Vec<Bar> = raw
        .bars
        .iter()
        .filter_map(|b| to_bar(schedule, plan.mode, b))
        .filter(|b| b.time <= latest)
        .collect();
    let dropped = raw.bars.len() - bars.len();
    if dropped > 0 {
        tracing::debug!("dropped {dropped} invalid bars from TWS");
    }
    bars.sort_by_key(|b| b.time);
    // Keep the last of equal timestamps (TWS sends the forming bar last).
    bars.dedup_by(|later, earlier| {
        if later.time == earlier.time {
            *earlier = *later;
            true
        } else {
            false
        }
    });
    let needs_stamp = !plan.fetch.is_intraday();
    let mut bars = if plan.fetch != plan.target || needs_stamp {
        resample(&bars, plan.fetch, plan.target, schedule, plan.mode)
            .map_err(|e| BackendError::InvalidRequest(e.to_string()))?
    } else {
        bars
    };
    if let Some(before) = plan.before {
        bars.retain(|b| b.time < before);
    }
    if let Some(n) = plan.last {
        let skip = bars.len().saturating_sub(n);
        bars.drain(..skip);
    }
    Ok(bars)
}

/// The time range to report for an answer: the planned window, narrowed to what TWS reports.
pub fn answer_range(raw: &RawHistory, plan: &HistoryPlan) -> (Timestamp, Timestamp) {
    let start = raw.start.map_or(plan.start, |s| s.max(plan.start));
    let end = raw.end.map_or(plan.end, |e| e.min(plan.end));
    if start <= end {
        (start, end)
    } else {
        (plan.start, plan.end)
    }
}

/// History length used to seed a live bar subscription with the bar forming now: long enough to
/// contain the current bucket of `tf`.
pub fn seed_duration(tf: Timeframe) -> HistoryDuration {
    match tf {
        Timeframe::Sec5 => HistoryDuration::Seconds(60),
        Timeframe::Min1 | Timeframe::Min2 | Timeframe::Min3 | Timeframe::Min5 => {
            HistoryDuration::Seconds(3_600)
        }
        Timeframe::Min10 | Timeframe::Min15 | Timeframe::Min30 => HistoryDuration::Seconds(14_400),
        Timeframe::Hour1 | Timeframe::Hour2 | Timeframe::Hour4 => HistoryDuration::Days(2),
        Timeframe::Day1 => HistoryDuration::Days(5),
        Timeframe::Week1 => HistoryDuration::Days(10),
        Timeframe::Month1 => HistoryDuration::Months(2),
    }
}

/// Live data later than this past the local clock is rejected (bad clocks or bad data).
pub const MAX_FUTURE_SKEW: SignedDuration = SignedDuration::from_secs(60);

/// Whether live data stamped `t` is too far in the future to be trusted.
pub fn is_far_future(t: Timestamp, now: Timestamp) -> bool {
    now.checked_add(MAX_FUTURE_SKEW)
        .is_ok_and(|limit| t > limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn et(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(tenv_core::time_zone("America/New_York").unwrap())
            .unwrap()
            .timestamp()
    }

    fn ct(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(tenv_core::time_zone("America/Chicago").unwrap())
            .unwrap()
            .timestamp()
    }

    fn req(c: ContractRef, tf: Timeframe, range: HistoryRange, rth: bool) -> HistoryRequest {
        HistoryRequest {
            contract: c,
            timeframe: tf,
            range,
            regular_hours_only: rth,
        }
    }

    fn raw(time: RawBarTime, o: f64, h: f64, l: f64, c: f64, v: Option<f64>) -> RawBar {
        RawBar {
            time,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: v,
        }
    }

    #[test]
    fn bar_sizes() {
        use Timeframe::*;
        let sizes: Vec<(&str, Timeframe)> = [
            Sec5, Min1, Min2, Min3, Min5, Min10, Min15, Min30, Hour1, Hour2, Hour4, Day1, Week1,
            Month1,
        ]
        .into_iter()
        .map(|tf| {
            let (b, f) = ib_bar_size(tf);
            (b.ib_string(), f)
        })
        .collect();
        assert_eq!(
            sizes,
            [
                ("5 secs", Sec5),
                ("1 min", Min1),
                ("2 mins", Min2),
                ("3 mins", Min3),
                ("5 mins", Min5),
                ("10 mins", Min10),
                ("15 mins", Min15),
                ("30 mins", Min30),
                ("1 hour", Hour1),
                ("1 hour", Hour1),
                ("1 hour", Hour1),
                ("1 day", Day1),
                ("1 day", Day1),
                ("1 day", Day1),
            ]
        );
        for tf in [Hour2, Hour4, Week1, Month1] {
            assert!(tf.can_resample_from(ib_bar_size(tf).1), "{tf}");
        }
    }

    #[test]
    fn durations_are_normalized() {
        use HistoryDuration::*;
        let n = |d| normalize_duration(d, IbBarSize::Min1);
        assert_eq!(n(Days(20)), Some(Days(20)));
        assert_eq!(n(Days(365)), Some(Days(365)));
        assert_eq!(n(Days(366)), Some(Years(2)));
        assert_eq!(n(Weeks(52)), Some(Weeks(52)));
        assert_eq!(n(Weeks(60)), Some(Years(2)));
        assert_eq!(n(Months(6)), Some(Months(6)));
        assert_eq!(n(Months(24)), Some(Years(3)));
        assert_eq!(n(Years(30)), Some(Years(30)));
        assert_eq!(n(Years(500)), Some(Years(MAX_YEARS)));
        assert_eq!(n(Seconds(5)), Some(Seconds(30)));
        assert_eq!(n(Days(0)), None);
        assert_eq!(
            normalize_duration(Days(3), IbBarSize::Sec5),
            Some(Seconds(3_600))
        );
        assert_eq!(
            normalize_duration(Seconds(600), IbBarSize::Sec5),
            Some(Seconds(600))
        );
        assert_eq!(Days(20).ib_string(), "20 D");
    }

    #[test]
    fn plans_initial_and_continuous_requests() {
        let now = et(2026, 6, 16, 10, 0);
        let s = SessionSchedule::us_equities();
        let r = req(
            ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Min5,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(20),
            },
            false,
        );
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        assert_eq!(p.query.end, None);
        assert_eq!(p.query.duration, HistoryDuration::Days(20));
        assert_eq!(p.query.bar_size, IbBarSize::Min5);
        assert_eq!(p.before, None);
        assert_eq!(p.end, now);
        assert_eq!(p.start, now - SignedDuration::from_hours(20 * 24));
        // An end in the past is sent as the end date...
        let end = et(2026, 6, 1, 16, 0);
        let r2 = HistoryRequest {
            range: HistoryRange::EndDuration {
                end: Some(end),
                duration: HistoryDuration::Days(2),
            },
            ..r.clone()
        };
        let p = plan(&r2, r2.contract.clone(), &s, now).unwrap();
        assert_eq!(p.query.end, Some(end));
        assert_eq!(p.before, Some(end));
        // ...except for continuous futures: from now, cut afterwards.
        let es = ContractRef::continuous_future("ES", "CME");
        let r3 = HistoryRequest {
            contract: es.clone(),
            ..r2.clone()
        };
        let p = plan(&r3, es, &SessionSchedule::cme_equity_futures(), now).unwrap();
        assert_eq!(p.query.end, None);
        assert_eq!(p.query.duration, HistoryDuration::Days(17));
        assert_eq!(p.before, Some(end));
        // Zero durations are rejected.
        let r4 = HistoryRequest {
            range: HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(0),
            },
            ..r
        };
        assert!(plan(&r4, r4.contract.clone(), &s, now).is_err());
    }

    #[test]
    fn scroll_back_is_sized_from_sessions() {
        let now = et(2026, 6, 16, 10, 0);
        let s = SessionSchedule::us_equities();
        let aapl = ContractRef::stock("AAPL", "NASDAQ");
        // 500 5-minute RTH bars = 6.4 sessions: more than a week back from a Tuesday.
        let before = et(2026, 6, 16, 9, 30);
        let r = req(
            aapl.clone(),
            Timeframe::Min5,
            HistoryRange::Before { before, count: 500 },
            true,
        );
        let p = plan(&r, aapl.clone(), &s, now).unwrap();
        assert_eq!(p.query.end, Some(before));
        let HistoryDuration::Days(days) = p.query.duration else {
            panic!("{:?}", p.query.duration)
        };
        // Seven RTH sessions back from Tuesday's open (two weekends), plus a day.
        assert_eq!(days, 13);
        assert_eq!(p.last, Some(500));
        // Extended hours hold 16h a day: fewer days (Tuesday pre-market, Monday, Friday,
        // Thursday).
        let r = HistoryRequest {
            regular_hours_only: false,
            ..r
        };
        let p = plan(&r, aapl.clone(), &s, now).unwrap();
        assert_eq!(p.query.duration, HistoryDuration::Days(7));
        // Daily: 300 sessions back is more than a year.
        let r = req(
            aapl.clone(),
            Timeframe::Day1,
            HistoryRange::Before { before, count: 300 },
            false,
        );
        let p = plan(&r, aapl, &s, now).unwrap();
        assert_eq!(p.query.duration, HistoryDuration::Years(2));
    }

    #[test]
    fn daily_bars_are_stamped_at_session_start() {
        let s = SessionSchedule::us_equities();
        let r = req(
            ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Day1,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(5),
            },
            false,
        );
        let now = et(2026, 6, 16, 10, 0);
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        let history = RawHistory {
            start: None,
            end: None,
            bars: vec![
                raw(
                    RawBarTime::Date(date(2026, 6, 12)),
                    10.0,
                    11.0,
                    9.0,
                    10.5,
                    Some(100.0),
                ),
                raw(
                    RawBarTime::Date(date(2026, 6, 15)),
                    10.5,
                    12.0,
                    10.0,
                    11.0,
                    Some(-5.0),
                ),
                raw(
                    RawBarTime::Date(date(2026, 6, 16)),
                    11.0,
                    11.5,
                    10.5,
                    11.2,
                    None,
                ),
                // Invalid (high < low): dropped.
                raw(
                    RawBarTime::Date(date(2026, 6, 11)),
                    1.0,
                    0.5,
                    2.0,
                    1.0,
                    Some(1.0),
                ),
            ],
        };
        let bars = convert(&history, &p, &s).unwrap();
        let times: Vec<Timestamp> = bars.iter().map(|b| b.time).collect();
        assert_eq!(
            times,
            [
                et(2026, 6, 12, 4, 0),
                et(2026, 6, 15, 4, 0),
                et(2026, 6, 16, 4, 0)
            ]
        );
        assert_eq!(bars[0].volume, 100.0);
        assert_eq!(bars[1].volume, 0.0, "negative delayed volume");
        assert_eq!(bars[2].volume, 0.0, "no volume (index)");
        // RTH-only: stamped at the 09:30 open.
        let rth = HistoryRequest {
            regular_hours_only: true,
            ..r.clone()
        };
        let p = plan(&rth, rth.contract.clone(), &s, now).unwrap();
        let bars = convert(&history, &p, &s).unwrap();
        assert_eq!(bars[0].time, et(2026, 6, 12, 9, 30));
        // CME futures: the trading date's session opens the evening before.
        let cme = SessionSchedule::cme_equity_futures();
        let es = ContractRef::continuous_future("ES", "CME");
        let r = HistoryRequest {
            contract: es.clone(),
            ..r
        };
        let p = plan(&r, es, &cme, now).unwrap();
        let bars = convert(&history, &p, &cme).unwrap();
        assert_eq!(
            bars[1].time,
            ct(2026, 6, 14, 17, 0),
            "Monday = Sunday 17:00 CT"
        );
        assert_eq!(bars[2].time, ct(2026, 6, 15, 17, 0));
    }

    #[test]
    fn far_future_history_bars_are_dropped() {
        let s = SessionSchedule::us_equities();
        let now = et(2026, 6, 16, 10, 0);
        let bar = |time| raw(time, 10.0, 11.0, 9.0, 10.5, Some(100.0));
        let history = RawHistory {
            start: None,
            end: None,
            bars: vec![
                bar(RawBarTime::Time(et(2026, 6, 16, 9, 55))),
                bar(RawBarTime::Time(et(2036, 6, 16, 9, 55))),
                bar(RawBarTime::Date(date(2026, 6, 16))),
                bar(RawBarTime::Date(date(2090, 1, 2))),
            ],
        };
        for tf in [Timeframe::Min5, Timeframe::Day1, Timeframe::Week1] {
            let r = req(
                ContractRef::stock("AAPL", "NASDAQ"),
                tf,
                HistoryRange::EndDuration {
                    end: None,
                    duration: HistoryDuration::Days(5),
                },
                false,
            );
            let p = plan(&r, r.contract.clone(), &s, now).unwrap();
            let bars = convert(&history, &p, &s).unwrap();
            assert!(!bars.is_empty(), "{tf}");
            assert!(
                bars.iter().all(|b| b.time <= now),
                "{tf}: {:?}",
                bars.iter().map(|b| b.time).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn weekly_and_monthly_from_daily() {
        let s = SessionSchedule::us_equities();
        let now = et(2026, 6, 16, 10, 0);
        let days = [
            (date(2026, 5, 29), 1.0),
            (date(2026, 6, 1), 2.0),
            (date(2026, 6, 2), 3.0),
            (date(2026, 6, 5), 4.0),
            (date(2026, 6, 8), 5.0),
        ];
        let history = RawHistory {
            start: None,
            end: None,
            bars: days
                .iter()
                .map(|(d, p)| raw(RawBarTime::Date(*d), *p, *p, *p, *p, Some(10.0)))
                .collect(),
        };
        let r = req(
            ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Week1,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Months(1),
            },
            false,
        );
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        assert_eq!(p.query.bar_size, IbBarSize::Day1);
        let weeks = convert(&history, &p, &s).unwrap();
        assert_eq!(weeks.len(), 3);
        assert_eq!(weeks[1].time, et(2026, 6, 1, 4, 0));
        assert_eq!(
            (weeks[1].open, weeks[1].close, weeks[1].volume),
            (2.0, 4.0, 30.0)
        );
        let r = HistoryRequest {
            timeframe: Timeframe::Month1,
            ..r
        };
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        let months = convert(&history, &p, &s).unwrap();
        assert_eq!(months.len(), 2);
        assert_eq!(months[1].time, et(2026, 6, 1, 4, 0));
        assert_eq!(months[1].high, 5.0);
    }

    #[test]
    fn intraday_resampling_dedup_and_cut() {
        let s = SessionSchedule::us_equities();
        let now = et(2026, 6, 16, 16, 0);
        let hour = |h: i8| RawBarTime::Time(et(2026, 6, 16, h, 0));
        let history = RawHistory {
            start: Some(utc(2026, 6, 1, 0, 0)),
            end: Some(now),
            bars: vec![
                raw(hour(9), 1.0, 2.0, 1.0, 2.0, Some(1.0)),
                raw(hour(8), 1.0, 1.0, 1.0, 1.0, Some(1.0)),
                raw(hour(10), 2.0, 3.0, 2.0, 3.0, Some(1.0)),
                raw(hour(10), 2.0, 4.0, 2.0, 4.0, Some(2.0)),
                raw(hour(11), 4.0, 5.0, 4.0, 5.0, Some(1.0)),
                raw(RawBarTime::Time(Timestamp::MAX), 1.0, 1.0, 1.0, 1.0, None),
            ],
        };
        let r = req(
            ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Hour2,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(1),
            },
            false,
        );
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        let bars = convert(&history, &p, &s).unwrap();
        let summary: Vec<(Timestamp, f64, f64)> =
            bars.iter().map(|b| (b.time, b.high, b.volume)).collect();
        assert_eq!(
            summary,
            [
                (et(2026, 6, 16, 8, 0), 2.0, 2.0),
                (et(2026, 6, 16, 10, 0), 5.0, 3.0),
            ]
        );
        let (start, end) = answer_range(&history, &p);
        assert_eq!(end, now);
        assert_eq!(start, p.start);
        // Scroll-back keeps the last `count` bars before `before`.
        let r = req(
            ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Hour1,
            HistoryRange::Before {
                before: et(2026, 6, 16, 11, 0),
                count: 2,
            },
            false,
        );
        let p = plan(&r, r.contract.clone(), &s, now).unwrap();
        let bars = convert(&history, &p, &s).unwrap();
        let times: Vec<Timestamp> = bars.iter().map(|b| b.time).collect();
        assert_eq!(times, [et(2026, 6, 16, 9, 0), et(2026, 6, 16, 10, 0)]);
    }

    #[test]
    fn far_future_data_is_rejected() {
        let now = utc(2026, 6, 16, 14, 0);
        assert!(!is_far_future(now, now));
        assert!(!is_far_future(now + SignedDuration::from_secs(60), now));
        assert!(is_far_future(now + SignedDuration::from_secs(61), now));
        assert!(is_far_future(Timestamp::MAX, now));
        assert!(!is_far_future(Timestamp::MIN, now));
        assert!(!is_far_future(Timestamp::MAX, Timestamp::MAX));
    }

    #[test]
    fn seed_windows_cover_the_current_bucket() {
        for tf in [
            Timeframe::Sec5,
            Timeframe::Min5,
            Timeframe::Min30,
            Timeframe::Hour4,
            Timeframe::Day1,
            Timeframe::Week1,
            Timeframe::Month1,
        ] {
            let d = seed_duration(tf);
            let now = utc(2026, 6, 16, 14, 0);
            let span = now - d.before(now);
            assert!(
                span.as_secs() as u64 >= tf.nominal_seconds().min(31 * 86_400),
                "{tf}"
            );
        }
    }
}
