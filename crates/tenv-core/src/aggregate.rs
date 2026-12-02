//! Bar aggregation: building higher timeframes from 5-second bars and ticks.
//!
//! # Bucket alignment
//!
//! - **Intraday** buckets align to the exchange's *local wall clock*: a 1h bucket covers
//!   10:00–11:00 local, a 4h bucket 08:00–12:00, and so on, computed from local midnight. A bucket
//!   never crosses a trading-day boundary: it is clipped to the trading day's start and end. The
//!   first bucket of a session can therefore be **partial** and is stamped with the clipped start
//!   (e.g. a 4h bucket of a CME future that would start at 16:00 CT starts at the 17:00 CT day
//!   start). When a session opens off the grid (US stocks RTH 09:30 with 1h bars), the bucket is
//!   still the clock-aligned 09:00–10:00 one; only trading-day boundaries clip.
//! - On a DST fall-back day the repeated local hour forms two distinct buckets; a bucket that
//!   contains a transition is longer/shorter in real time than its nominal length.
//! - **Daily** = one trading day per the session's day start (e.g. CME futures from 17:00 CT of
//!   the previous calendar day).
//! - **Weekly** = the ISO week (Monday–Sunday) of the trading date.
//! - **Monthly** = the calendar month of the trading date.
//! - Daily and longer bars are stamped with the template start of the period's first calendar
//!   trading date (stable even when that date is a holiday).
//! - Gaps produce no bars: buckets exist only when data falls into them.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{
    DateTime, Duration, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;

use crate::bar::Bar;
use crate::session::{
    add_days, is_supported_time, month_first, next_month_first, week_monday, SessionSchedule,
};
use crate::timeframe::Timeframe;

/// Length of IB real-time bars, the base resolution for [`BarAggregator::push_bar`].
pub const BASE_BAR_SECONDS: i64 = 5;

/// A half-open aggregation bucket `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bucket {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl Bucket {
    pub fn contains(&self, t: DateTime<Utc>) -> bool {
        self.start <= t && t < self.end
    }
}

/// Errors from [`resample`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AggregateError {
    #[error("cannot build {target} bars from {from} bars")]
    IncompatibleTimeframes { from: Timeframe, target: Timeframe },
    #[error("input bars are not strictly increasing in time (index {index})")]
    Unsorted { index: usize },
    #[error("input bar {index} is invalid (non-finite or inconsistent OHLC)")]
    InvalidBar { index: usize },
}

/// Computes the bucket of timeframe `tf` that contains `t` (see the module docs for alignment).
///
/// For timestamps outside the supported range ([`is_supported_time`]) a one-second bucket
/// starting at `t` is returned instead of risking overflow.
pub fn bucket_for(schedule: &SessionSchedule, tf: Timeframe, t: DateTime<Utc>) -> Bucket {
    if !is_supported_time(t) {
        return Bucket {
            start: t,
            end: t.checked_add_signed(Duration::seconds(1)).unwrap_or(t),
        };
    }
    bucket_cached(schedule, tf, t, &mut DayStartCache::default())
}

/// Remembers the last two [`SessionSchedule::day_start_utc`] results. Consecutive buckets of a
/// sorted series share trading days (and a day's end is the next day's start), so
/// [`resample`] reuses them instead of repeating the local-to-UTC conversions.
#[derive(Debug, Clone, Default)]
struct DayStartCache {
    entries: [Option<(NaiveDate, DateTime<Utc>)>; 2],
}

impl DayStartCache {
    fn get(&mut self, schedule: &SessionSchedule, date: NaiveDate) -> DateTime<Utc> {
        for (d, t) in self.entries.iter().flatten() {
            if *d == date {
                return *t;
            }
        }
        let t = schedule.day_start_utc(date);
        self.entries = [self.entries[1], Some((date, t))];
        t
    }
}

/// [`bucket_for`] with memoized trading-day starts (same result for any cache contents, as
/// long as the cache is only used with one schedule).
fn bucket_cached(
    schedule: &SessionSchedule,
    tf: Timeframe,
    t: DateTime<Utc>,
    days: &mut DayStartCache,
) -> Bucket {
    let local_t = t.with_timezone(&schedule.timezone());
    let date = schedule.trading_date_of_local(local_t.naive_local());
    let (start, end) = match tf.intraday_seconds() {
        Some(step) => {
            let day_start = days.get(schedule, date);
            let day_end = days.get(schedule, add_days(date, 1));
            let (s, e) = clock_bucket(&local_t, t, i64::from(step));
            (s.max(day_start), e.min(day_end))
        }
        None => {
            let (first, next) = match tf {
                Timeframe::Week1 => {
                    let m = week_monday(date);
                    (m, add_days(m, 7))
                }
                Timeframe::Month1 => (month_first(date), next_month_first(date)),
                _ => (date, add_days(date, 1)),
            };
            (days.get(schedule, first), days.get(schedule, next))
        }
    };
    if start <= t && t < end {
        Bucket { start, end }
    } else {
        // Defensive fallback for pathological time-zone data: an epoch-aligned bucket.
        let step = tf.nominal_seconds().max(1) as i64;
        let s = t.timestamp().div_euclid(step) * step;
        let start = DateTime::from_timestamp(s, 0).unwrap_or(t);
        Bucket {
            start,
            end: start + Duration::seconds(step),
        }
    }
}

/// The local-clock-aligned bucket of `step` seconds containing `t` (`local_t` is `t` in the
/// schedule's time zone), before day clipping.
fn clock_bucket(
    local_t: &DateTime<Tz>,
    t: DateTime<Utc>,
    step: i64,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let tz = local_t.timezone();
    let local = local_t.naive_local();
    let secs = i64::from(local.time().num_seconds_from_midnight());
    let floor = secs - secs.rem_euclid(step);
    let midnight = local.date().and_time(chrono::NaiveTime::MIN);
    let start_local = midnight + Duration::seconds(floor);
    let end_local = start_local + Duration::seconds(step);
    // Start: the latest candidate not after `t` (distinguishes repeated fall-back hours).
    let start = resolve_bound(tz, start_local, |c| c <= t, true).unwrap_or(t);
    // End: the earliest candidate after `t`.
    let mut end =
        resolve_bound(tz, end_local, |c| c > t, false).unwrap_or(start + Duration::seconds(step));
    // A DST fall-back between `t` and `end` can set the local clock back below the bucket start;
    // the bucket then ends at that transition (the repeated local time starts a new bucket).
    let offset = |x: DateTime<Utc>| x.with_timezone(&tz).offset().fix().local_minus_utc();
    let off_t = local_t.offset().fix().local_minus_utc();
    if offset(end) != off_t {
        // Binary search (whole seconds) for the first instant with the new offset.
        let at = |s: i64| DateTime::from_timestamp(s, 0).unwrap_or(t);
        let (mut lo, mut hi) = (t.timestamp(), end.timestamp());
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if offset(at(mid)) == off_t {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let transition = at(hi);
        if transition > t && transition.with_timezone(&tz).naive_local() <= start_local {
            end = end.min(transition);
        }
    }
    (start, end)
}

/// Resolves a local time to UTC choosing among DST candidates with `pred`, preferring the latest
/// (`latest = true`) or earliest matching candidate. Gaps resolve to the transition instant.
fn resolve_bound(
    tz: chrono_tz::Tz,
    local: NaiveDateTime,
    pred: impl Fn(DateTime<Utc>) -> bool,
    latest: bool,
) -> Option<DateTime<Utc>> {
    match tz.from_local_datetime(&local) {
        LocalResult::Single(a) => Some(a.with_timezone(&Utc)),
        LocalResult::Ambiguous(a, b) => {
            let (a, b) = (a.with_timezone(&Utc), b.with_timezone(&Utc));
            let (first, second) = if latest { (b, a) } else { (a, b) };
            if pred(first) {
                Some(first)
            } else {
                Some(second)
            }
        }
        LocalResult::None => Some(crate::session::resolve_local(tz, local)),
    }
}

/// Resamples a time-sorted bar series of `source` timeframe into `target` buckets.
///
/// Output bars are stamped with their bucket start. Bars must be strictly increasing in time and
/// valid; `target` must be buildable from `source` ([`Timeframe::can_resample_from`]).
pub fn resample(
    bars: &[Bar],
    source: Timeframe,
    target: Timeframe,
    schedule: &SessionSchedule,
) -> Result<Vec<Bar>, AggregateError> {
    if !target.can_resample_from(source) {
        return Err(AggregateError::IncompatibleTimeframes {
            from: source,
            target,
        });
    }
    let mut out: Vec<Bar> = Vec::new();
    let mut current: Option<(Bucket, Bar)> = None;
    let mut days = DayStartCache::default();
    for (index, bar) in bars.iter().enumerate() {
        if !bar.is_valid() {
            return Err(AggregateError::InvalidBar { index });
        }
        if index > 0 && bars[index - 1].time >= bar.time {
            return Err(AggregateError::Unsorted { index });
        }
        match &mut current {
            Some((bucket, acc)) if bucket.contains(bar.time) => acc.merge(bar),
            _ => {
                if let Some((_, done)) = current.take() {
                    out.push(done);
                }
                let bucket = bucket_cached(schedule, target, bar.time, &mut days);
                let mut first = *bar;
                first.time = bucket.start;
                current = Some((bucket, first));
            }
        }
    }
    if let Some((_, done)) = current {
        out.push(done);
    }
    Ok(out)
}

/// Result of feeding data into a [`BarAggregator`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BarUpdate {
    /// Bars closed by this update, oldest first (usually zero or one; two when a sparse update
    /// both closes the previous bucket and completes its own).
    pub closed: Vec<Bar>,
    /// The forming bar after the update, if any.
    pub forming: Option<Bar>,
    /// `false` if the input was ignored (invalid, late or duplicate) and nothing changed.
    pub changed: bool,
}

impl BarUpdate {
    fn ignored(forming: Option<Bar>) -> Self {
        Self {
            closed: Vec::new(),
            forming,
            changed: false,
        }
    }

    /// `true` if at least one bar was closed.
    pub fn closed_any(&self) -> bool {
        !self.closed.is_empty()
    }
}

#[derive(Debug, Clone)]
struct Forming {
    bucket: Bucket,
    /// Aggregate of the base (5s) bars received for this bucket.
    committed: Option<Bar>,
    /// Start time of the last committed base bar.
    last_base: Option<DateTime<Utc>>,
    /// Ticks received after the last base bar, aggregated per 5s slot. They are provisional:
    /// when the base bar for a slot arrives, it replaces that slot's ticks.
    provisional: BTreeMap<DateTime<Utc>, Bar>,
    /// `committed` merged with `provisional`, stamped with `bucket.start`.
    view: Bar,
}

impl Forming {
    fn rebuild_view(&mut self) {
        let mut parts = self.committed.iter().chain(self.provisional.values());
        if let Some(first) = parts.next() {
            let mut v = *first;
            for p in parts {
                v.merge(p);
            }
            v.time = self.bucket.start;
            self.view = v;
        }
    }
}

/// Live aggregator for one timeframe.
///
/// Feed it IB 5-second bars with [`push_bar`](Self::push_bar) and trades with
/// [`push_tick`](Self::push_tick). Ticks update the forming bar immediately; when the 5-second
/// bar covering those ticks arrives it *replaces* them, so volume is never double counted. Call
/// [`on_time`](Self::on_time) periodically to close a bar whose bucket has ended without new
/// data (e.g. at the session close).
#[derive(Debug, Clone)]
pub struct BarAggregator {
    schedule: Arc<SessionSchedule>,
    timeframe: Timeframe,
    forming: Option<Forming>,
    /// End of the last closed bucket; older data is ignored.
    closed_until: Option<DateTime<Utc>>,
}

impl BarAggregator {
    pub fn new(schedule: Arc<SessionSchedule>, timeframe: Timeframe) -> Self {
        Self {
            schedule,
            timeframe,
            forming: None,
            closed_until: None,
        }
    }

    pub fn timeframe(&self) -> Timeframe {
        self.timeframe
    }

    pub fn schedule(&self) -> &Arc<SessionSchedule> {
        &self.schedule
    }

    /// The current forming bar.
    pub fn forming(&self) -> Option<&Bar> {
        self.forming.as_ref().map(|f| &f.view)
    }

    /// Bucket of the current forming bar.
    pub fn forming_bucket(&self) -> Option<Bucket> {
        self.forming.as_ref().map(|f| f.bucket)
    }

    /// Clears all state.
    pub fn reset(&mut self) {
        self.forming = None;
        self.closed_until = None;
    }

    fn forming_bar(&self) -> Option<Bar> {
        self.forming().copied()
    }

    fn is_late(&self, t: DateTime<Utc>) -> bool {
        self.closed_until.is_some_and(|c| t < c)
    }

    /// Closes the forming bar (if any) and returns it.
    fn close_forming(&mut self) -> Option<Bar> {
        let f = self.forming.take()?;
        self.closed_until = Some(f.bucket.end);
        Some(f.view)
    }

    /// Prepares the forming bucket for data at `t`. Returns `None` if `t` is too old.
    fn roll_to(&mut self, t: DateTime<Utc>, closed: &mut Vec<Bar>) -> Option<()> {
        if self.is_late(t) {
            return None;
        }
        if let Some(f) = &self.forming {
            if f.bucket.contains(t) {
                return Some(());
            }
            if t < f.bucket.start {
                return None;
            }
            if let Some(b) = self.close_forming() {
                closed.push(b);
            }
        }
        let bucket = bucket_for(&self.schedule, self.timeframe, t);
        self.forming = Some(Forming {
            bucket,
            committed: None,
            last_base: None,
            provisional: BTreeMap::new(),
            view: Bar::new(bucket.start, 0.0, 0.0, 0.0, 0.0, 0.0),
        });
        Some(())
    }

    /// Feeds a base bar (an IB 5-second real-time bar, or any bar contained in one bucket).
    ///
    /// Bars older than the forming bucket, or not newer than the last base bar, are ignored.
    pub fn push_bar(&mut self, bar: &Bar) -> BarUpdate {
        if !bar.is_valid() {
            return BarUpdate::ignored(self.forming_bar());
        }
        let mut closed = Vec::new();
        if self.roll_to(bar.time, &mut closed).is_none() {
            return BarUpdate::ignored(self.forming_bar());
        }
        let Some(f) = self.forming.as_mut() else {
            return BarUpdate::ignored(None);
        };
        if f.last_base.is_some_and(|lb| bar.time <= lb) {
            // Duplicate or out-of-order base bar. Any rolled-over close has already happened,
            // which cannot be the case here because roll_to only rolls forward.
            return BarUpdate {
                closed,
                forming: Some(f.view),
                changed: false,
            };
        }
        match &mut f.committed {
            Some(c) => c.merge(bar),
            None => f.committed = Some(*bar),
        }
        f.last_base = Some(bar.time);
        // The base bar supersedes ticks of its own (and earlier) slots.
        let keep = f.provisional.split_off(&(bar.time + Duration::seconds(1)));
        f.provisional = keep;
        f.rebuild_view();
        let bucket_end = f.bucket.end;
        if bar.time + Duration::seconds(BASE_BAR_SECONDS) >= bucket_end {
            if let Some(b) = self.close_forming() {
                closed.push(b);
            }
        }
        BarUpdate {
            closed,
            forming: self.forming_bar(),
            changed: true,
        }
    }

    /// Feeds a trade (last price and size). Updates the forming bar provisionally.
    ///
    /// Ticks older than the forming bucket, or inside a 5s slot whose base bar has already been
    /// received, are ignored. Non-finite prices or sizes, and timestamps outside the supported
    /// range ([`is_supported_time`]), are ignored; a negative size counts as 0.
    pub fn push_tick(&mut self, time: DateTime<Utc>, price: f64, size: f64) -> BarUpdate {
        if !price.is_finite() || !size.is_finite() || !is_supported_time(time) {
            return BarUpdate::ignored(self.forming_bar());
        }
        let size = size.max(0.0);
        let mut closed = Vec::new();
        if self.roll_to(time, &mut closed).is_none() {
            return BarUpdate::ignored(self.forming_bar());
        }
        let Some(f) = self.forming.as_mut() else {
            return BarUpdate::ignored(None);
        };
        let slot_secs = time.timestamp().div_euclid(BASE_BAR_SECONDS) * BASE_BAR_SECONDS;
        let slot = DateTime::from_timestamp(slot_secs, 0).unwrap_or(time);
        if f.last_base.is_some_and(|lb| slot <= lb) {
            return BarUpdate {
                closed,
                forming: Some(f.view),
                changed: false,
            };
        }
        f.provisional
            .entry(slot)
            .and_modify(|b| b.apply_trade(price, size))
            .or_insert_with(|| Bar::from_trade(slot, price, size));
        f.rebuild_view();
        BarUpdate {
            closed,
            forming: Some(f.view),
            changed: true,
        }
    }

    /// Closes the forming bar if its bucket has ended by `now`.
    pub fn on_time(&mut self, now: DateTime<Utc>) -> BarUpdate {
        match &self.forming {
            Some(f) if f.bucket.end <= now => {
                let closed: Vec<Bar> = self.close_forming().into_iter().collect();
                BarUpdate {
                    closed,
                    forming: None,
                    changed: true,
                }
            }
            _ => BarUpdate::ignored(self.forming_bar()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    fn bar5(t: DateTime<Utc>, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar::new(t, o, h, l, c, v)
    }

    fn stocks() -> Arc<SessionSchedule> {
        Arc::new(SessionSchedule::us_equities())
    }

    #[test]
    fn hourly_buckets_align_to_local_clock() {
        let s = SessionSchedule::us_equities();
        // 2026-06-16 10:17 EDT = 14:17 UTC.
        let b = bucket_for(&s, Timeframe::Hour1, utc(2026, 6, 16, 14, 17, 0));
        assert_eq!(b.start, utc(2026, 6, 16, 14, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 16, 15, 0, 0));
        // RTH open 09:30 falls in the clock-aligned 09:00 bucket.
        let b = bucket_for(&s, Timeframe::Hour1, utc(2026, 6, 16, 13, 30, 0));
        assert_eq!(b.start, utc(2026, 6, 16, 13, 0, 0));
        // 4h buckets: 04:00-08:00, 08:00-12:00 local.
        let b = bucket_for(&s, Timeframe::Hour4, utc(2026, 6, 16, 13, 30, 0));
        assert_eq!(b.start, utc(2026, 6, 16, 12, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 16, 16, 0, 0));
    }

    #[test]
    fn first_bucket_of_futures_session_is_clipped() {
        let s = SessionSchedule::cme_equity_futures();
        // Sunday 17:30 CDT = 22:30 UTC. Clock 4h bucket would be 16:00-20:00 CDT; clipped to 17:00.
        let b = bucket_for(&s, Timeframe::Hour4, utc(2026, 6, 14, 22, 30, 0));
        assert_eq!(b.start, utc(2026, 6, 14, 22, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 15, 1, 0, 0));
        // Monday 16:30 CDT is in the break; its bucket belongs to the old day and is clipped at
        // 17:00 (day boundary).
        let b = bucket_for(&s, Timeframe::Hour4, utc(2026, 6, 15, 21, 30, 0));
        assert_eq!(b.start, utc(2026, 6, 15, 21, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 15, 22, 0, 0));
    }

    #[test]
    fn daily_weekly_monthly_buckets_follow_trading_date() {
        let s = SessionSchedule::cme_equity_futures();
        // Sunday 18:00 CDT belongs to Monday 2026-06-15.
        let t = utc(2026, 6, 14, 23, 0, 0);
        let d = bucket_for(&s, Timeframe::Day1, t);
        assert_eq!(d.start, utc(2026, 6, 14, 22, 0, 0));
        assert_eq!(d.end, utc(2026, 6, 15, 22, 0, 0));
        let w = bucket_for(&s, Timeframe::Week1, t);
        assert_eq!(w.start, utc(2026, 6, 14, 22, 0, 0)); // Monday's day start
        assert_eq!(w.end, utc(2026, 6, 21, 22, 0, 0));
        // 2026-06-30 18:00 CDT belongs to July 1 -> July bucket.
        let m = bucket_for(&s, Timeframe::Month1, utc(2026, 6, 30, 23, 0, 0));
        assert_eq!(m.start, utc(2026, 6, 30, 22, 0, 0));
        assert_eq!(m.end, utc(2026, 7, 31, 22, 0, 0));
    }

    #[test]
    fn resample_matches_uncached_bucket_for() {
        // `resample` memoizes day starts; it must group exactly like per-bar `bucket_for`,
        // including across DST changes (New York and Lord Howe's 30-minute shift).
        let tmpl = SessionSchedule::always_open().template().clone();
        let schedules = [
            SessionSchedule::us_equities(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::new("ny24", chrono_tz::America::New_York, tmpl.clone()).unwrap(),
            SessionSchedule::new("lh24", chrono_tz::Australia::Lord_Howe, tmpl).unwrap(),
        ];
        let starts = [
            utc(2026, 3, 6, 0, 0, 0),
            utc(2026, 4, 3, 0, 0, 0),
            utc(2026, 10, 2, 0, 0, 0),
            utc(2026, 10, 30, 0, 0, 0),
        ];
        for s in &schedules {
            for start in starts {
                let bars: Vec<Bar> = (0..(4 * 24 * 60 / 7))
                    .map(|i| bar5(start + Duration::minutes(7 * i), 1.0, 2.0, 0.5, 1.5, 1.0))
                    .collect();
                for tf in [
                    Timeframe::Min15,
                    Timeframe::Min30,
                    Timeframe::Hour1,
                    Timeframe::Hour4,
                    Timeframe::Day1,
                    Timeframe::Week1,
                    Timeframe::Month1,
                ] {
                    let mut expected: Vec<Bar> = Vec::new();
                    let mut last: Option<Bucket> = None;
                    for b in &bars {
                        match last {
                            Some(k) if k.contains(b.time) => {
                                if let Some(e) = expected.last_mut() {
                                    e.merge(b);
                                }
                            }
                            _ => {
                                let k = bucket_for(s, tf, b.time);
                                let mut first = *b;
                                first.time = k.start;
                                expected.push(first);
                                last = Some(k);
                            }
                        }
                    }
                    let got = resample(&bars, Timeframe::Min1, tf, s).unwrap();
                    assert_eq!(got, expected, "{} {tf} from {start}", s.name());
                }
            }
        }
    }

    #[test]
    fn dst_fall_back_hour_forms_two_buckets() {
        // Use the 24x7 schedule in New York time to see the repeated hour.
        let tmpl = SessionSchedule::always_open().template().clone();
        let s = SessionSchedule::new("ny24", chrono_tz::America::New_York, tmpl).unwrap();
        // 2026-11-01: 01:30 EDT = 05:30 UTC, 01:30 EST = 06:30 UTC.
        let a = bucket_for(&s, Timeframe::Hour1, utc(2026, 11, 1, 5, 30, 0));
        let b = bucket_for(&s, Timeframe::Hour1, utc(2026, 11, 1, 6, 30, 0));
        assert_eq!(a.start, utc(2026, 11, 1, 5, 0, 0));
        assert_eq!(a.end, utc(2026, 11, 1, 6, 0, 0));
        assert_eq!(b.start, utc(2026, 11, 1, 6, 0, 0));
        assert_eq!(b.end, utc(2026, 11, 1, 7, 0, 0));
        // Spring forward 2026-03-08: 4h bucket 00:00-04:00 local is 3 real hours.
        let c = bucket_for(&s, Timeframe::Hour4, utc(2026, 3, 8, 7, 30, 0)); // 03:30 EDT
        assert_eq!(c.start, utc(2026, 3, 8, 5, 0, 0)); // 00:00 EST
        assert_eq!(c.end, utc(2026, 3, 8, 8, 0, 0)); // 04:00 EDT
                                                     // Daily bucket on the fall-back day is 25h long.
        let d = bucket_for(&s, Timeframe::Day1, utc(2026, 11, 1, 12, 0, 0));
        assert_eq!(d.end - d.start, Duration::hours(25));
    }

    #[test]
    fn buckets_partition_time_across_dst_changes() {
        let tmpl = SessionSchedule::always_open().template().clone();
        let schedules = [
            SessionSchedule::new("ny24", chrono_tz::America::New_York, tmpl).unwrap(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::us_equities(),
        ];
        for s in &schedules {
            for (start, end) in [
                (utc(2026, 3, 6, 0, 0, 0), utc(2026, 3, 10, 0, 0, 0)),
                (utc(2026, 10, 30, 0, 0, 0), utc(2026, 11, 3, 0, 0, 0)),
            ] {
                for tf in Timeframe::ALL {
                    let mut t = start;
                    let mut prev: Option<Bucket> = None;
                    while t < end {
                        let b = bucket_for(s, tf, t);
                        assert!(b.contains(t), "{} {tf} {t}: {b:?}", s.name());
                        if let Some(p) = prev {
                            if p != b {
                                assert!(b.start >= p.end, "{} {tf} {t}: {p:?} -> {b:?}", s.name());
                            }
                        }
                        prev = Some(b);
                        t += Duration::minutes(5);
                    }
                }
            }
        }
    }

    #[test]
    fn aggregator_builds_minute_bars_from_5s_bars() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        let mut last = BarUpdate::default();
        for i in 0..12 {
            let p = 100.0 + i as f64;
            last = agg.push_bar(&bar5(
                t0 + Duration::seconds(5 * i),
                p,
                p + 0.5,
                p - 0.5,
                p + 0.2,
                10.0,
            ));
            if i < 11 {
                assert!(last.closed.is_empty());
                assert!(last.changed);
            }
        }
        // The 12th bar ends exactly at the bucket end -> closes immediately.
        assert_eq!(last.closed.len(), 1);
        let b = last.closed[0];
        assert_eq!(b.time, t0);
        assert_eq!(
            (b.open, b.high, b.low, b.close, b.volume),
            (100.0, 111.5, 99.5, 111.2, 120.0)
        );
        assert!(last.forming.is_none());
        // Late bar for the closed minute is ignored.
        let u = agg.push_bar(&bar5(t0 + Duration::seconds(30), 1.0, 1.0, 1.0, 1.0, 1.0));
        assert!(!u.changed);
    }

    #[test]
    fn next_bucket_closes_previous_and_gaps_do_not_fabricate() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_bar(&bar5(t0, 10.0, 11.0, 9.0, 10.5, 1.0));
        // Next data 3 minutes later: one closed bar, no empty bars in between.
        let u = agg.push_bar(&bar5(
            t0 + Duration::minutes(3),
            12.0,
            12.0,
            12.0,
            12.0,
            2.0,
        ));
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].time, t0);
        assert_eq!(u.forming.unwrap().time, t0 + Duration::minutes(3));
    }

    #[test]
    fn sparse_bar_can_close_two_buckets() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_bar(&bar5(t0, 10.0, 10.0, 10.0, 10.0, 1.0));
        let u = agg.push_bar(&bar5(
            t0 + Duration::seconds(115),
            11.0,
            11.0,
            11.0,
            11.0,
            1.0,
        ));
        assert_eq!(u.closed.len(), 2);
        assert_eq!(u.closed[0].time, t0);
        assert_eq!(u.closed[1].time, t0 + Duration::minutes(1));
        assert!(u.forming.is_none());
    }

    #[test]
    fn ticks_are_replaced_by_base_bar() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        let u = agg.push_tick(t0 + Duration::seconds(1), 100.0, 5.0);
        assert!(u.changed && u.closed.is_empty());
        agg.push_tick(t0 + Duration::seconds(2), 101.0, 5.0);
        let u = agg.push_tick(t0 + Duration::seconds(6), 102.0, 1.0); // next slot
        let f = u.forming.unwrap();
        assert_eq!(
            (f.open, f.high, f.low, f.close, f.volume),
            (100.0, 102.0, 100.0, 102.0, 11.0)
        );
        // Base bar for slot 0 (authoritative volume 12) replaces the slot-0 ticks only.
        let u = agg.push_bar(&bar5(t0, 100.0, 101.5, 99.5, 101.0, 12.0));
        let f = u.forming.unwrap();
        assert_eq!(
            (f.open, f.high, f.low, f.close, f.volume),
            (100.0, 102.0, 99.5, 102.0, 13.0)
        );
        // A late tick inside slot 0 is ignored.
        let u = agg.push_tick(t0 + Duration::seconds(3), 50.0, 100.0);
        assert!(!u.changed);
        assert_eq!(agg.forming().unwrap().low, 99.5);
        // Base bar for slot 5 replaces the slot-5 tick.
        let u = agg.push_bar(&bar5(
            t0 + Duration::seconds(5),
            101.0,
            102.0,
            101.0,
            101.5,
            4.0,
        ));
        let f = u.forming.unwrap();
        assert_eq!((f.close, f.volume), (101.5, 16.0));
    }

    #[test]
    fn tick_in_new_bucket_closes_forming() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_tick(t0, 10.0, 1.0);
        let u = agg.push_tick(t0 + Duration::seconds(61), 11.0, 1.0);
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].close, 10.0);
        assert_eq!(u.forming.unwrap().open, 11.0);
        // Invalid input is ignored.
        assert!(
            !agg.push_tick(t0 + Duration::seconds(62), f64::NAN, 1.0)
                .changed
        );
        assert!(
            !agg.push_bar(&bar5(t0 + Duration::seconds(65), 1.0, 0.5, 1.0, 1.0, 1.0))
                .changed
        );
    }

    #[test]
    fn on_time_closes_ended_bucket() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Hour1);
        let t0 = utc(2026, 6, 16, 19, 50, 0); // 15:50 EDT
        agg.push_bar(&bar5(t0, 10.0, 10.0, 10.0, 10.0, 1.0));
        assert!(!agg.on_time(utc(2026, 6, 16, 19, 59, 59)).changed);
        let u = agg.on_time(utc(2026, 6, 16, 20, 0, 0));
        assert_eq!(u.closed.len(), 1);
        assert!(agg.forming().is_none());
    }

    #[test]
    fn daily_aggregation_spans_futures_overnight_session() {
        let s = Arc::new(SessionSchedule::cme_equity_futures());
        let mut agg = BarAggregator::new(s, Timeframe::Day1);
        // Sunday evening and Monday morning belong to the same daily bar.
        agg.push_bar(&bar5(
            utc(2026, 6, 14, 22, 0, 0),
            100.0,
            101.0,
            99.0,
            100.0,
            1.0,
        ));
        let u = agg.push_bar(&bar5(
            utc(2026, 6, 15, 14, 0, 0),
            100.0,
            105.0,
            100.0,
            104.0,
            1.0,
        ));
        assert!(u.closed.is_empty());
        assert_eq!(u.forming.unwrap().high, 105.0);
        // Monday 17:00 CDT opens Tuesday's bar.
        let u = agg.push_bar(&bar5(
            utc(2026, 6, 15, 22, 0, 0),
            104.0,
            104.0,
            104.0,
            104.0,
            1.0,
        ));
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].time, utc(2026, 6, 14, 22, 0, 0));
        assert_eq!(u.closed[0].volume, 2.0);
    }

    #[test]
    fn resample_matches_live_aggregation() {
        let sched = stocks();
        let t0 = utc(2026, 6, 16, 13, 25, 0);
        let bars: Vec<Bar> = (0..600)
            .map(|i| {
                let p = 100.0 + ((i * 7) % 13) as f64 * 0.1;
                bar5(
                    t0 + Duration::seconds(5 * i),
                    p,
                    p + 0.3,
                    p - 0.2,
                    p + 0.1,
                    (i % 5) as f64,
                )
            })
            .collect();
        for tf in [
            Timeframe::Min1,
            Timeframe::Min5,
            Timeframe::Min15,
            Timeframe::Hour1,
        ] {
            let batch = resample(&bars, Timeframe::Sec5, tf, &sched).unwrap();
            let mut agg = BarAggregator::new(sched.clone(), tf);
            let mut live = Vec::new();
            for b in &bars {
                live.extend(agg.push_bar(b).closed);
            }
            live.extend(agg.forming().copied());
            assert_eq!(batch, live, "{tf}");
        }
    }

    #[test]
    fn resample_daily_to_weekly_and_monthly() {
        let sched = SessionSchedule::us_equities();
        let days = sched.trading_days(
            NaiveDate::from_ymd_opt(2026, 6, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
        );
        let bars: Vec<Bar> = days
            .iter()
            .enumerate()
            .map(|(i, d)| {
                bar5(
                    d.start,
                    i as f64 + 1.0,
                    i as f64 + 2.0,
                    i as f64,
                    i as f64 + 1.5,
                    1.0,
                )
            })
            .collect();
        let weeks = resample(&bars, Timeframe::Day1, Timeframe::Week1, &sched).unwrap();
        assert_eq!(weeks.len(), 9);
        assert_eq!(weeks[0].volume, 5.0);
        let months = resample(&bars, Timeframe::Day1, Timeframe::Month1, &sched).unwrap();
        assert_eq!(months.len(), 2);
        assert_eq!(months[0].volume, 22.0); // June 2026 has 22 weekdays
        assert_eq!(months[0].open, 1.0);
        assert_eq!(months[1].close, bars.last().unwrap().close);
    }

    #[test]
    fn resample_rejects_bad_input() {
        let sched = SessionSchedule::us_equities();
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        let a = bar5(t0, 1.0, 1.0, 1.0, 1.0, 1.0);
        let b = bar5(t0 - Duration::seconds(5), 1.0, 1.0, 1.0, 1.0, 1.0);
        assert_eq!(
            resample(&[a, b], Timeframe::Sec5, Timeframe::Min1, &sched),
            Err(AggregateError::Unsorted { index: 1 })
        );
        let bad = bar5(t0, f64::NAN, 1.0, 1.0, 1.0, 1.0);
        assert_eq!(
            resample(&[bad], Timeframe::Sec5, Timeframe::Min1, &sched),
            Err(AggregateError::InvalidBar { index: 0 })
        );
        assert!(matches!(
            resample(&[a], Timeframe::Min2, Timeframe::Min3, &sched),
            Err(AggregateError::IncompatibleTimeframes { .. })
        ));
        assert_eq!(
            resample(&[], Timeframe::Sec5, Timeframe::Min1, &sched),
            Ok(vec![])
        );
    }

    #[test]
    fn extreme_timestamps_do_not_panic() {
        let extremes = [DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC];
        let schedules = [
            SessionSchedule::us_equities(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::always_open(),
        ];
        for s in schedules {
            let s = Arc::new(s);
            for t in extremes {
                let _ = s.trading_date(t);
                assert!(!s.is_trading(t));
                assert!(!s.is_regular_hours(t));
                for tf in Timeframe::ALL {
                    let _ = bucket_for(&s, tf, t);
                    let mut agg = BarAggregator::new(s.clone(), tf);
                    let bar = bar5(t, 1.0, 1.0, 1.0, 1.0, 1.0);
                    assert!(!agg.push_bar(&bar).changed);
                    assert!(!agg.push_tick(t, 1.0, 1.0).changed);
                    assert_eq!(
                        resample(&[bar], Timeframe::Sec5, tf, &s),
                        if tf.can_resample_from(Timeframe::Sec5) {
                            Err(AggregateError::InvalidBar { index: 0 })
                        } else {
                            Err(AggregateError::IncompatibleTimeframes {
                                from: Timeframe::Sec5,
                                target: tf,
                            })
                        }
                    );
                }
            }
        }
    }
}
