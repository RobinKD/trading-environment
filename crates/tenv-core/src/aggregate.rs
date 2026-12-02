//! Bar aggregation: building higher timeframes from 5-second bars and ticks.
//!
//! # Bucket alignment
//!
//! - **Intraday** buckets align to the exchange's *local wall clock*: a 1h bucket covers
//!   10:00–11:00 local, a 4h bucket 08:00–12:00, and so on, computed from local midnight. A bucket
//!   never crosses a trading-day boundary: it is clipped to the trading day's start and end. The
//!   first bucket of a session can therefore be **partial** and is stamped with the clipped start
//!   (e.g. a 4h bucket of a CME future that would start at 16:00 CT starts at the 17:00 CT day
//!   start). In [`SessionMode::Extended`], when a session opens off the grid (US stocks RTH 09:30
//!   with 1h bars), the bucket is still the clock-aligned 09:00–10:00 one; only trading-day
//!   boundaries clip.
//! - In [`SessionMode::Regular`] (RTH-only series, IB `useRTH=1`) intraday buckets are
//!   additionally clipped at every regular-session boundary of the trading day (the
//!   [`SessionSchedule::regular_spans`], so IB `liquidHours` overrides such as early closes apply).
//!   The first bucket therefore starts at the RTH open and the last one ends at the RTH close:
//!   US stocks 1h = 09:30–10:00 (stamped 09:30), 10:00–11:00, …, 15:00–16:00, matching IB. The
//!   local clock grid is kept in between. Timestamps outside regular hours are not part of an
//!   RTH series (callers filter them out), but still get a well-defined bucket: the clock bucket
//!   clipped to the non-regular segment they fall in (e.g. 09:00–09:30 pre-market), so buckets
//!   still partition time and never straddle an RTH boundary.
//! - On a DST fall-back day the repeated local hour forms two distinct buckets; a bucket that
//!   contains a transition is longer/shorter in real time than its nominal length.
//! - **Daily** = one trading day per the session's day start (e.g. CME futures from 17:00 CT of
//!   the previous calendar day).
//! - **Weekly** = the ISO week (Monday–Sunday) of the trading date.
//! - **Monthly** = the calendar month of the trading date.
//! - Daily bars are stamped with the template start of their trading date. Weekly and monthly
//!   bars are stamped at the period's **first actual session**: the template start of the first
//!   date in the period that has a session ([`SessionSchedule::has_session`], so holidays from
//!   overrides / IB hours count). A week whose Monday is a holiday (Presidents' Day) starts at
//!   Tuesday's day start; a month starting on a weekend starts on its first weekday. If the whole
//!   period has no session, the template start of its first calendar date is used (stable).
//! - In [`SessionMode::Regular`], daily and longer buckets instead start at the regular-hours
//!   open of that same date (the trading date for daily bars, the first actual session for
//!   weekly/monthly; its first regular span, override-aware; the template's RTH open if that date
//!   has no session), so an RTH daily bar of US stocks is stamped 09:30 ET and one of CME futures
//!   08:30 CT on the trading date.
//! - Daily and longer buckets end at the next period's template trading-day start. Data between
//!   the period's template start and its stamp (pre-market before the RTH open, or a holiday
//!   that opens the week) forms its own bucket, so buckets still partition time; it is never
//!   part of a well-formed series.
//! - Gaps produce no bars: buckets exist only when data falls into them.

use std::collections::BTreeMap;
use std::sync::Arc;

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use crate::bar::Bar;
use crate::session::{
    add_days, is_supported_time, month_first, next_month_first, week_monday, SessionMode,
    SessionSchedule, UtcSpan,
};
use crate::time::{floor_second, floor_to, seconds_of_day};
use crate::timeframe::Timeframe;

/// Length of IB real-time bars, the base resolution for [`BarAggregator::push_bar`].
pub const BASE_BAR_SECONDS: i64 = 5;

/// A half-open aggregation bucket `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bucket {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl Bucket {
    pub fn contains(&self, t: Timestamp) -> bool {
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

/// Computes the bucket of timeframe `tf` that contains `t` in session mode `mode` (see the
/// module docs for alignment).
///
/// For timestamps outside the supported range ([`is_supported_time`]) a one-second bucket
/// starting at `t` is returned instead of risking overflow.
pub fn bucket_for(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
) -> Bucket {
    bucket_guarded(schedule, tf, mode, t, &mut BucketCache::default())
}

/// [`bucket_for`] reusing `cache` (which must only ever be used with one schedule).
fn bucket_guarded(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
    cache: &mut BucketCache,
) -> Bucket {
    if !is_supported_time(t) {
        return Bucket {
            start: t,
            end: t.checked_add(SignedDuration::from_secs(1)).unwrap_or(t),
        };
    }
    bucket_cached(schedule, tf, mode, t, cache)
}

/// Remembers the last two [`SessionSchedule::day_start_utc`] results. Consecutive buckets of a
/// sorted series share trading days (and a day's end is the next day's start), so
/// [`resample`] reuses them instead of repeating the local-to-UTC conversions.
#[derive(Debug, Clone, Default)]
struct DayStartCache {
    entries: [Option<(Date, Timestamp)>; 2],
}

impl DayStartCache {
    fn get(&mut self, schedule: &SessionSchedule, date: Date) -> Timestamp {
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

/// Memoized calendar lookups for bucket computation: trading-day starts and (for
/// [`SessionMode::Regular`]) the regular spans of the most recent trading date.
#[derive(Debug, Clone, Default)]
struct BucketCache {
    days: DayStartCache,
    regular: Option<(Date, Vec<UtcSpan>)>,
}

impl BucketCache {
    fn regular_spans(&mut self, schedule: &SessionSchedule, date: Date) -> &[UtcSpan] {
        if self.regular.as_ref().is_none_or(|(d, _)| *d != date) {
            self.regular = Some((date, schedule.regular_spans(date)));
        }
        self.regular
            .as_ref()
            .map_or(&[], |(_, spans)| spans.as_slice())
    }

    /// Regular-hours open used as the start of RTH daily and longer buckets beginning on
    /// `date`: the first regular span of `date`, else the template's RTH open, else `None`.
    fn regular_open(&mut self, schedule: &SessionSchedule, date: Date) -> Option<Timestamp> {
        if let Some(span) = self.regular_spans(schedule, date).first() {
            return Some(span.start);
        }
        let first = schedule.template().regular.first()?;
        Some(schedule.local_to_utc(date, first.start))
    }
}

/// The first trading date in `[from, until)` with a session ([`SessionSchedule::has_session`],
/// so IB overrides count), or `None` if the whole period is closed. Bounded to one month.
fn first_session_date(schedule: &SessionSchedule, from: Date, until: Date) -> Option<Date> {
    let mut d = from;
    for _ in 0..31 {
        if d >= until {
            return None;
        }
        if schedule.has_session(d) {
            return Some(d);
        }
        let next = add_days(d, 1);
        if next == d {
            return None;
        }
        d = next;
    }
    None
}

/// [`bucket_for`] with memoized calendar lookups (same result for any cache contents, as long
/// as the cache is only used with one schedule). `t` must be supported ([`is_supported_time`]).
fn bucket_cached(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
    cache: &mut BucketCache,
) -> Bucket {
    let tz = schedule.timezone();
    // One time-zone lookup for `t`; the local time follows from the fixed offset.
    let offset_t = tz.to_offset(t);
    let local_t = offset_t.to_datetime(t);
    let date = schedule.trading_date_of_local(local_t);
    let (start, end) = match tf.intraday_seconds() {
        Some(step) => {
            let mut lo = cache.days.get(schedule, date);
            let mut hi = cache.days.get(schedule, add_days(date, 1));
            if mode.is_regular() {
                // Clip to the segment between the regular-session boundaries around `t`.
                for span in cache.regular_spans(schedule, date) {
                    for b in [span.start, span.end] {
                        if b <= t {
                            lo = lo.max(b);
                        } else {
                            hi = hi.min(b);
                        }
                    }
                }
            }
            let (s, e) = clock_bucket(tz, local_t, offset_t, t, i64::from(step));
            (s.max(lo), e.min(hi))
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
            let period_start = cache.days.get(schedule, first);
            let end = cache.days.get(schedule, next);
            // Weekly and monthly bars start at the period's first actual session; a daily
            // bucket's date is its own (only) day.
            let anchor = match tf {
                Timeframe::Week1 | Timeframe::Month1 => {
                    first_session_date(schedule, first, next).unwrap_or(first)
                }
                _ => first,
            };
            let regular_open = if mode.is_regular() {
                cache.regular_open(schedule, anchor)
            } else {
                None
            };
            let stamp = regular_open
                .unwrap_or_else(|| {
                    if anchor == first {
                        period_start
                    } else {
                        cache.days.get(schedule, anchor)
                    }
                })
                .max(period_start)
                .min(end);
            // Data between the period's template start and the stamp (a holiday that opens the
            // week, pre-market before the RTH open) forms its own bucket, so buckets still
            // partition time.
            if stamp <= t {
                (stamp, end)
            } else {
                (period_start, stamp)
            }
        }
    };
    if start <= t && t < end {
        Bucket { start, end }
    } else {
        // Defensive fallback for pathological time-zone data: an epoch-aligned bucket.
        let step = tf.nominal_seconds().max(1) as i64;
        let start = floor_to(t, step);
        Bucket {
            start,
            end: start
                .checked_add(SignedDuration::from_secs(step))
                .unwrap_or(start),
        }
    }
}

/// The local-clock-aligned bucket of `step` seconds containing `t` (`local_t` is `t` in the
/// schedule's time zone `tz`, at UTC offset `offset_t`), before day clipping. `t` must be
/// supported ([`is_supported_time`]), so the civil arithmetic below cannot overflow.
fn clock_bucket(
    tz: &TimeZone,
    local_t: DateTime,
    offset_t: Offset,
    t: Timestamp,
    step: i64,
) -> (Timestamp, Timestamp) {
    let secs = seconds_of_day(local_t.time());
    let floor = secs - secs.rem_euclid(step);
    let midnight = local_t.date().to_datetime(Time::midnight());
    let start_local = midnight
        .checked_add(SignedDuration::from_secs(floor))
        .unwrap_or(midnight);
    let end_local = start_local
        .checked_add(SignedDuration::from_secs(step))
        .unwrap_or(start_local);
    let step_dur = SignedDuration::from_secs(step);
    // Start: the latest candidate not after `t` (distinguishes repeated fall-back hours).
    let start = resolve_bound(tz, start_local, |c| c <= t, true).unwrap_or(t);
    // End: the earliest candidate after `t`.
    let mut end = resolve_bound(tz, end_local, |c| c > t, false)
        .unwrap_or_else(|| start.checked_add(step_dur).unwrap_or(start));
    // A DST fall-back between `t` and `end` can set the local clock back below the bucket start;
    // the bucket then ends at that transition (the repeated local time starts a new bucket).
    let offset = |x: Timestamp| tz.to_offset(x);
    if offset(end) != offset_t {
        // Binary search (whole seconds) for the first instant with the new offset.
        let at = |s: i64| Timestamp::from_second(s).unwrap_or(t);
        let (mut lo, mut hi) = (floor_second(t), floor_second(end));
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if offset(at(mid)) == offset_t {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let transition = at(hi);
        if transition > t && tz.to_datetime(transition) <= start_local {
            end = end.min(transition);
        }
    }
    (start, end)
}

/// Resolves a local time to UTC choosing among DST candidates with `pred`, preferring the latest
/// (`latest = true`) or earliest matching candidate. Gaps resolve to the transition instant.
fn resolve_bound(
    tz: &TimeZone,
    local: DateTime,
    pred: impl Fn(Timestamp) -> bool,
    latest: bool,
) -> Option<Timestamp> {
    match tz.to_ambiguous_timestamp(local).offset() {
        AmbiguousOffset::Unambiguous { offset } => offset.to_timestamp(local).ok(),
        AmbiguousOffset::Fold { before, after } => {
            // `before` (the pre-transition offset) gives the earlier instant.
            let a = before.to_timestamp(local).ok()?;
            let b = after.to_timestamp(local).ok()?;
            let (first, second) = if latest { (b, a) } else { (a, b) };
            if pred(first) {
                Some(first)
            } else {
                Some(second)
            }
        }
        AmbiguousOffset::Gap { .. } => Some(crate::session::resolve_local(tz, local)),
    }
}

/// Resamples a time-sorted bar series of `source` timeframe into `target` buckets of session
/// mode `mode`.
///
/// Output bars are stamped with their bucket start. For [`SessionMode::Regular`] the input
/// should contain regular-hours bars only (bars outside RTH form their own buckets, see the
/// module docs). Bars must be strictly increasing in time and
/// valid; `target` must be buildable from `source` ([`Timeframe::can_resample_from`]).
pub fn resample(
    bars: &[Bar],
    source: Timeframe,
    target: Timeframe,
    schedule: &SessionSchedule,
    mode: SessionMode,
) -> Result<Vec<Bar>, AggregateError> {
    if !target.can_resample_from(source) {
        return Err(AggregateError::IncompatibleTimeframes {
            from: source,
            target,
        });
    }
    let mut out: Vec<Bar> = Vec::new();
    let mut current: Option<(Bucket, Bar)> = None;
    let mut cache = BucketCache::default();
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
                // `bar.is_valid()` guarantees a supported timestamp.
                let bucket = bucket_cached(schedule, target, mode, bar.time, &mut cache);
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
    last_base: Option<Timestamp>,
    /// Ticks received after the last base bar, aggregated per 5s slot. They are provisional:
    /// when the base bar for a slot arrives, it replaces that slot's ticks.
    provisional: BTreeMap<Timestamp, Bar>,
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
///
/// In [`SessionMode::Regular`] the caller feeds regular-hours data only; buckets then follow the
/// RTH alignment described in the module docs, identical to [`resample`] with the same mode.
#[derive(Debug, Clone)]
pub struct BarAggregator {
    schedule: Arc<SessionSchedule>,
    timeframe: Timeframe,
    mode: SessionMode,
    /// Calendar lookups for `schedule` only.
    cache: BucketCache,
    forming: Option<Forming>,
    /// End of the last closed bucket; older data is ignored.
    closed_until: Option<Timestamp>,
}

impl BarAggregator {
    pub fn new(schedule: Arc<SessionSchedule>, timeframe: Timeframe, mode: SessionMode) -> Self {
        Self {
            schedule,
            timeframe,
            mode,
            cache: BucketCache::default(),
            forming: None,
            closed_until: None,
        }
    }

    pub fn timeframe(&self) -> Timeframe {
        self.timeframe
    }

    pub fn mode(&self) -> SessionMode {
        self.mode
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

    fn is_late(&self, t: Timestamp) -> bool {
        self.closed_until.is_some_and(|c| t < c)
    }

    /// Closes the forming bar (if any) and returns it.
    fn close_forming(&mut self) -> Option<Bar> {
        let f = self.forming.take()?;
        self.closed_until = Some(f.bucket.end);
        Some(f.view)
    }

    /// Prepares the forming bucket for data at `t`. Returns `None` if `t` is too old.
    fn roll_to(&mut self, t: Timestamp, closed: &mut Vec<Bar>) -> Option<()> {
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
        let bucket = bucket_guarded(
            &self.schedule,
            self.timeframe,
            self.mode,
            t,
            &mut self.cache,
        );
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
        // The base bar supersedes ticks of its own (and earlier) slots. `bar.is_valid()`
        // guarantees a supported timestamp, so these additions cannot overflow.
        let keep = f
            .provisional
            .split_off(&(bar.time + SignedDuration::from_secs(1)));
        f.provisional = keep;
        f.rebuild_view();
        let bucket_end = f.bucket.end;
        if bar.time + SignedDuration::from_secs(BASE_BAR_SECONDS) >= bucket_end {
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
    pub fn push_tick(&mut self, time: Timestamp, price: f64, size: f64) -> BarUpdate {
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
        let slot = floor_to(time, BASE_BAR_SECONDS);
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
    pub fn on_time(&mut self, now: Timestamp) -> BarUpdate {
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
    use crate::time::time_zone;

    fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
        jiff::civil::date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn mins(n: i64) -> SignedDuration {
        SignedDuration::from_mins(n)
    }

    fn secs(n: i64) -> SignedDuration {
        SignedDuration::from_secs(n)
    }

    fn tz(name: &str) -> TimeZone {
        time_zone(name).unwrap()
    }

    fn bar5(t: Timestamp, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar::new(t, o, h, l, c, v)
    }

    fn stocks() -> Arc<SessionSchedule> {
        Arc::new(SessionSchedule::us_equities())
    }

    #[test]
    fn hourly_buckets_align_to_local_clock() {
        let s = SessionSchedule::us_equities();
        // 2026-06-16 10:17 EDT = 14:17 UTC.
        let b = bucket_for(
            &s,
            Timeframe::Hour1,
            SessionMode::Extended,
            utc(2026, 6, 16, 14, 17, 0),
        );
        assert_eq!(b.start, utc(2026, 6, 16, 14, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 16, 15, 0, 0));
        // RTH open 09:30 falls in the clock-aligned 09:00 bucket.
        let b = bucket_for(
            &s,
            Timeframe::Hour1,
            SessionMode::Extended,
            utc(2026, 6, 16, 13, 30, 0),
        );
        assert_eq!(b.start, utc(2026, 6, 16, 13, 0, 0));
        // 4h buckets: 04:00-08:00, 08:00-12:00 local.
        let b = bucket_for(
            &s,
            Timeframe::Hour4,
            SessionMode::Extended,
            utc(2026, 6, 16, 13, 30, 0),
        );
        assert_eq!(b.start, utc(2026, 6, 16, 12, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 16, 16, 0, 0));
    }

    #[test]
    fn first_bucket_of_futures_session_is_clipped() {
        let s = SessionSchedule::cme_equity_futures();
        // Sunday 17:30 CDT = 22:30 UTC. Clock 4h bucket would be 16:00-20:00 CDT; clipped to 17:00.
        let b = bucket_for(
            &s,
            Timeframe::Hour4,
            SessionMode::Extended,
            utc(2026, 6, 14, 22, 30, 0),
        );
        assert_eq!(b.start, utc(2026, 6, 14, 22, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 15, 1, 0, 0));
        // Monday 16:30 CDT is in the break; its bucket belongs to the old day and is clipped at
        // 17:00 (day boundary).
        let b = bucket_for(
            &s,
            Timeframe::Hour4,
            SessionMode::Extended,
            utc(2026, 6, 15, 21, 30, 0),
        );
        assert_eq!(b.start, utc(2026, 6, 15, 21, 0, 0));
        assert_eq!(b.end, utc(2026, 6, 15, 22, 0, 0));
    }

    #[test]
    fn daily_weekly_monthly_buckets_follow_trading_date() {
        let s = SessionSchedule::cme_equity_futures();
        // Sunday 18:00 CDT belongs to Monday 2026-06-15.
        let t = utc(2026, 6, 14, 23, 0, 0);
        let d = bucket_for(&s, Timeframe::Day1, SessionMode::Extended, t);
        assert_eq!(d.start, utc(2026, 6, 14, 22, 0, 0));
        assert_eq!(d.end, utc(2026, 6, 15, 22, 0, 0));
        let w = bucket_for(&s, Timeframe::Week1, SessionMode::Extended, t);
        assert_eq!(w.start, utc(2026, 6, 14, 22, 0, 0)); // Monday's day start
        assert_eq!(w.end, utc(2026, 6, 21, 22, 0, 0));
        // 2026-06-30 18:00 CDT belongs to July 1 -> July bucket.
        let m = bucket_for(
            &s,
            Timeframe::Month1,
            SessionMode::Extended,
            utc(2026, 6, 30, 23, 0, 0),
        );
        assert_eq!(m.start, utc(2026, 6, 30, 22, 0, 0));
        assert_eq!(m.end, utc(2026, 7, 31, 22, 0, 0));
    }

    #[test]
    fn resample_matches_uncached_bucket_for() {
        // `resample` memoizes calendar lookups; it must group exactly like per-bar
        // `bucket_for` in both modes, including across DST changes (New York and Lord Howe's
        // 30-minute shift) and with IB early-close overrides.
        let tmpl = SessionSchedule::always_open().template().clone();
        let schedules = [
            SessionSchedule::us_equities(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::new("ny24", tz("America/New_York"), tmpl.clone()).unwrap(),
            SessionSchedule::new("lh24", tz("Australia/Lord_Howe"), tmpl).unwrap(),
            ny_rth_overnight(),
            stocks_with_early_close(),
            stocks_presidents_day(),
            cme_presidents_day(),
        ];
        let starts = [
            utc(2026, 3, 6, 0, 0, 0),
            utc(2026, 4, 3, 0, 0, 0),
            utc(2026, 10, 2, 0, 0, 0),
            utc(2026, 10, 30, 0, 0, 0),
            utc(2026, 11, 25, 0, 0, 0),
            utc(2026, 2, 13, 0, 0, 0),
        ];
        for (s, mode) in schedules
            .iter()
            .flat_map(|s| [SessionMode::Extended, SessionMode::Regular].map(|m| (s, m)))
        {
            for start in starts {
                let bars: Vec<Bar> = (0..(4 * 24 * 60 / 7))
                    .map(|i| bar5(start + mins(7 * i), 1.0, 2.0, 0.5, 1.5, 1.0))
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
                                let k = bucket_for(s, tf, mode, b.time);
                                let mut first = *b;
                                first.time = k.start;
                                expected.push(first);
                                last = Some(k);
                            }
                        }
                    }
                    let got = resample(&bars, Timeframe::Min1, tf, s, mode).unwrap();
                    assert_eq!(got, expected, "{} {mode:?} {tf} from {start}", s.name());
                }
            }
        }
    }

    #[test]
    fn dst_fall_back_hour_forms_two_buckets() {
        // Use the 24x7 schedule in New York time to see the repeated hour.
        let tmpl = SessionSchedule::always_open().template().clone();
        let s = SessionSchedule::new("ny24", tz("America/New_York"), tmpl).unwrap();
        // 2026-11-01: 01:30 EDT = 05:30 UTC, 01:30 EST = 06:30 UTC.
        let a = bucket_for(
            &s,
            Timeframe::Hour1,
            SessionMode::Extended,
            utc(2026, 11, 1, 5, 30, 0),
        );
        let b = bucket_for(
            &s,
            Timeframe::Hour1,
            SessionMode::Extended,
            utc(2026, 11, 1, 6, 30, 0),
        );
        assert_eq!(a.start, utc(2026, 11, 1, 5, 0, 0));
        assert_eq!(a.end, utc(2026, 11, 1, 6, 0, 0));
        assert_eq!(b.start, utc(2026, 11, 1, 6, 0, 0));
        assert_eq!(b.end, utc(2026, 11, 1, 7, 0, 0));
        // Spring forward 2026-03-08: 4h bucket 00:00-04:00 local is 3 real hours.
        let c = bucket_for(
            &s,
            Timeframe::Hour4,
            SessionMode::Extended,
            utc(2026, 3, 8, 7, 30, 0),
        ); // 03:30 EDT
        assert_eq!(c.start, utc(2026, 3, 8, 5, 0, 0)); // 00:00 EST
        assert_eq!(c.end, utc(2026, 3, 8, 8, 0, 0)); // 04:00 EDT
                                                     // Daily bucket on the fall-back day is 25h long.
        let d = bucket_for(
            &s,
            Timeframe::Day1,
            SessionMode::Extended,
            utc(2026, 11, 1, 12, 0, 0),
        );
        assert_eq!(
            d.end.duration_since(d.start),
            SignedDuration::from_hours(25)
        );
    }

    #[test]
    fn buckets_partition_time_across_dst_changes() {
        let tmpl = SessionSchedule::always_open().template().clone();
        let schedules = [
            SessionSchedule::new("ny24", tz("America/New_York"), tmpl).unwrap(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::us_equities(),
            ny_rth_overnight(),
            stocks_with_early_close(),
            stocks_presidents_day(),
            cme_presidents_day(),
        ];
        for (s, mode) in schedules
            .iter()
            .flat_map(|s| [SessionMode::Extended, SessionMode::Regular].map(|m| (s, m)))
        {
            for (start, end) in [
                (utc(2026, 3, 6, 0, 0, 0), utc(2026, 3, 10, 0, 0, 0)),
                (utc(2026, 10, 30, 0, 0, 0), utc(2026, 11, 3, 0, 0, 0)),
                (utc(2026, 11, 26, 0, 0, 0), utc(2026, 11, 28, 0, 0, 0)),
                (utc(2026, 2, 13, 0, 0, 0), utc(2026, 2, 19, 0, 0, 0)),
            ] {
                for tf in Timeframe::ALL {
                    let mut t = start;
                    let mut prev: Option<Bucket> = None;
                    while t < end {
                        let b = bucket_for(s, tf, mode, t);
                        let ctx = || format!("{} {mode:?} {tf} {t}: {prev:?} -> {b:?}", s.name());
                        assert!(b.contains(t), "{}", ctx());
                        if mode.is_regular() && tf.is_intraday() {
                            // No intraday RTH bucket straddles a regular-session boundary.
                            assert_eq!(
                                s.is_regular_hours(b.start),
                                s.is_regular_hours(t),
                                "{}",
                                ctx()
                            );
                        }
                        if let Some(p) = prev {
                            if p != b {
                                assert!(b.start >= p.end, "{}", ctx());
                            }
                        }
                        prev = Some(b);
                        t += mins(5);
                    }
                }
            }
        }
    }

    #[test]
    fn aggregator_builds_minute_bars_from_5s_bars() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        let mut last = BarUpdate::default();
        for i in 0..12 {
            let p = 100.0 + i as f64;
            last = agg.push_bar(&bar5(t0 + secs(5 * i), p, p + 0.5, p - 0.5, p + 0.2, 10.0));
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
        let u = agg.push_bar(&bar5(t0 + secs(30), 1.0, 1.0, 1.0, 1.0, 1.0));
        assert!(!u.changed);
    }

    #[test]
    fn next_bucket_closes_previous_and_gaps_do_not_fabricate() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_bar(&bar5(t0, 10.0, 11.0, 9.0, 10.5, 1.0));
        // Next data 3 minutes later: one closed bar, no empty bars in between.
        let u = agg.push_bar(&bar5(t0 + mins(3), 12.0, 12.0, 12.0, 12.0, 2.0));
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].time, t0);
        assert_eq!(u.forming.unwrap().time, t0 + mins(3));
    }

    #[test]
    fn sparse_bar_can_close_two_buckets() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_bar(&bar5(t0, 10.0, 10.0, 10.0, 10.0, 1.0));
        let u = agg.push_bar(&bar5(t0 + secs(115), 11.0, 11.0, 11.0, 11.0, 1.0));
        assert_eq!(u.closed.len(), 2);
        assert_eq!(u.closed[0].time, t0);
        assert_eq!(u.closed[1].time, t0 + mins(1));
        assert!(u.forming.is_none());
    }

    #[test]
    fn ticks_are_replaced_by_base_bar() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        let u = agg.push_tick(t0 + secs(1), 100.0, 5.0);
        assert!(u.changed && u.closed.is_empty());
        agg.push_tick(t0 + secs(2), 101.0, 5.0);
        let u = agg.push_tick(t0 + secs(6), 102.0, 1.0); // next slot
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
        let u = agg.push_tick(t0 + secs(3), 50.0, 100.0);
        assert!(!u.changed);
        assert_eq!(agg.forming().unwrap().low, 99.5);
        // Base bar for slot 5 replaces the slot-5 tick.
        let u = agg.push_bar(&bar5(t0 + secs(5), 101.0, 102.0, 101.0, 101.5, 4.0));
        let f = u.forming.unwrap();
        assert_eq!((f.close, f.volume), (101.5, 16.0));
    }

    #[test]
    fn tick_in_new_bucket_closes_forming() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Min1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 14, 0, 0);
        agg.push_tick(t0, 10.0, 1.0);
        let u = agg.push_tick(t0 + secs(61), 11.0, 1.0);
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].close, 10.0);
        assert_eq!(u.forming.unwrap().open, 11.0);
        // Invalid input is ignored.
        assert!(!agg.push_tick(t0 + secs(62), f64::NAN, 1.0).changed);
        assert!(
            !agg.push_bar(&bar5(t0 + secs(65), 1.0, 0.5, 1.0, 1.0, 1.0))
                .changed
        );
    }

    #[test]
    fn on_time_closes_ended_bucket() {
        let mut agg = BarAggregator::new(stocks(), Timeframe::Hour1, SessionMode::Extended);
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
        let mut agg = BarAggregator::new(s, Timeframe::Day1, SessionMode::Extended);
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
                    t0 + secs(5 * i),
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
            let batch =
                resample(&bars, Timeframe::Sec5, tf, &sched, SessionMode::Extended).unwrap();
            let mut agg = BarAggregator::new(sched.clone(), tf, SessionMode::Extended);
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
            Date::new(2026, 6, 1).unwrap(),
            Date::new(2026, 7, 31).unwrap(),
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
        let weeks = resample(
            &bars,
            Timeframe::Day1,
            Timeframe::Week1,
            &sched,
            SessionMode::Extended,
        )
        .unwrap();
        assert_eq!(weeks.len(), 9);
        assert_eq!(weeks[0].volume, 5.0);
        let months = resample(
            &bars,
            Timeframe::Day1,
            Timeframe::Month1,
            &sched,
            SessionMode::Extended,
        )
        .unwrap();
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
        let b = bar5(t0 - secs(5), 1.0, 1.0, 1.0, 1.0, 1.0);
        assert_eq!(
            resample(
                &[a, b],
                Timeframe::Sec5,
                Timeframe::Min1,
                &sched,
                SessionMode::Extended
            ),
            Err(AggregateError::Unsorted { index: 1 })
        );
        let bad = bar5(t0, f64::NAN, 1.0, 1.0, 1.0, 1.0);
        assert_eq!(
            resample(
                &[bad],
                Timeframe::Sec5,
                Timeframe::Min1,
                &sched,
                SessionMode::Extended
            ),
            Err(AggregateError::InvalidBar { index: 0 })
        );
        assert!(matches!(
            resample(
                &[a],
                Timeframe::Min2,
                Timeframe::Min3,
                &sched,
                SessionMode::Extended
            ),
            Err(AggregateError::IncompatibleTimeframes { .. })
        ));
        assert_eq!(
            resample(
                &[],
                Timeframe::Sec5,
                Timeframe::Min1,
                &sched,
                SessionMode::Extended
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn extreme_timestamps_do_not_panic() {
        let extremes = [Timestamp::MIN, Timestamp::MAX];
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
                    let _ = bucket_for(&s, tf, SessionMode::Extended, t);
                    let mut agg = BarAggregator::new(s.clone(), tf, SessionMode::Extended);
                    let bar = bar5(t, 1.0, 1.0, 1.0, 1.0, 1.0);
                    assert!(!agg.push_bar(&bar).changed);
                    assert!(!agg.push_tick(t, 1.0, 1.0).changed);
                    assert_eq!(
                        resample(&[bar], Timeframe::Sec5, tf, &s, SessionMode::Extended),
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

    /// New York, trading around the clock every day, RTH 01:30–05:00 local: RTH spans the DST
    /// transitions at 02:00.
    fn ny_rth_overnight() -> SessionSchedule {
        let mut tmpl = SessionSchedule::always_open().template().clone();
        tmpl.regular = vec![crate::session::LocalSpan::new(
            crate::session::DayTime::new(0, 1, 30),
            crate::session::DayTime::new(0, 5, 0),
        )];
        SessionSchedule::new("ny-rth-overnight", tz("America/New_York"), tmpl).unwrap()
    }

    /// US equities with IB hours for Thanksgiving week 2026: closed Thursday, Black Friday
    /// RTH 09:30–13:00 EST (early close), extended hours until 17:00.
    fn stocks_with_early_close() -> SessionSchedule {
        let mut s = SessionSchedule::us_equities();
        let th = "20261126:CLOSED;20261127:0400-20261127:1700";
        let lh = "20261126:CLOSED;20261127:0930-20261127:1300";
        s.apply_ib_hours(th, lh).unwrap();
        s
    }

    /// US equities with IB hours closing Presidents' Day, Monday 2026-02-16.
    fn stocks_presidents_day() -> SessionSchedule {
        let mut s = SessionSchedule::us_equities();
        s.apply_ib_hours("20260216:CLOSED", "20260216:CLOSED")
            .unwrap();
        s
    }

    /// CME futures with Monday 2026-02-16 closed (its session would start Sunday 17:00 CT).
    fn cme_presidents_day() -> SessionSchedule {
        let mut s = SessionSchedule::cme_equity_futures();
        s.set_override(
            Date::constant(2026, 2, 16),
            crate::session::DayOverride::Closed,
        );
        s
    }

    fn rth(s: &SessionSchedule, tf: Timeframe, t: Timestamp) -> (Timestamp, Timestamp) {
        let b = bucket_for(s, tf, SessionMode::Regular, t);
        (b.start, b.end)
    }

    fn ext(s: &SessionSchedule, tf: Timeframe, t: Timestamp) -> (Timestamp, Timestamp) {
        let b = bucket_for(s, tf, SessionMode::Extended, t);
        (b.start, b.end)
    }

    #[test]
    fn weekly_bars_start_at_first_session_after_monday_holiday() {
        // Presidents' Day week 2026 (EST, UTC-5): Monday closed, so the week starts Tuesday
        // 04:00 EST (extended) / 09:30 EST (RTH) and still ends at next Monday's 04:00 EST.
        let s = stocks_presidents_day();
        let wed = utc(2026, 2, 18, 15, 0, 0);
        let next_monday = utc(2026, 2, 23, 9, 0, 0);
        assert_eq!(
            ext(&s, Timeframe::Week1, wed),
            (utc(2026, 2, 17, 9, 0, 0), next_monday)
        );
        assert_eq!(
            rth(&s, Timeframe::Week1, wed),
            (utc(2026, 2, 17, 14, 30, 0), next_monday)
        );
        // Tuesday's first minute is in the week; the holiday itself forms its own bucket (no
        // data is expected there), so buckets still partition time.
        assert_eq!(
            ext(&s, Timeframe::Week1, utc(2026, 2, 17, 9, 0, 0)).0,
            utc(2026, 2, 17, 9, 0, 0)
        );
        assert_eq!(
            ext(&s, Timeframe::Week1, utc(2026, 2, 16, 15, 0, 0)),
            (utc(2026, 2, 16, 9, 0, 0), utc(2026, 2, 17, 9, 0, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Week1, utc(2026, 2, 16, 15, 0, 0)),
            (utc(2026, 2, 16, 9, 0, 0), utc(2026, 2, 17, 14, 30, 0))
        );
        // The plain template (no holiday) keeps Monday.
        let plain = SessionSchedule::us_equities();
        assert_eq!(
            ext(&plain, Timeframe::Week1, wed).0,
            utc(2026, 2, 16, 9, 0, 0)
        );
        // CME: Tuesday's trading date starts Monday 17:00 CST; its RTH opens Tuesday 08:30 CST.
        let cme = cme_presidents_day();
        assert_eq!(
            ext(&cme, Timeframe::Week1, wed),
            (utc(2026, 2, 16, 23, 0, 0), utc(2026, 2, 22, 23, 0, 0))
        );
        assert_eq!(
            rth(&cme, Timeframe::Week1, wed).0,
            utc(2026, 2, 17, 14, 30, 0)
        );
        // Daily bars from the calendar resample into weeks stamped Monday, Tuesday, Monday.
        let days = s.trading_days(Date::constant(2026, 2, 9), Date::constant(2026, 2, 27));
        let bars: Vec<Bar> = days
            .iter()
            .map(|d| bar5(d.start, 1.0, 2.0, 0.5, 1.5, 1.0))
            .collect();
        let weeks = resample(
            &bars,
            Timeframe::Day1,
            Timeframe::Week1,
            &s,
            SessionMode::Extended,
        )
        .unwrap();
        let stamps: Vec<_> = weeks.iter().map(|b| (b.time, b.volume)).collect();
        assert_eq!(
            stamps,
            [
                (utc(2026, 2, 9, 9, 0, 0), 5.0),
                (utc(2026, 2, 17, 9, 0, 0), 4.0),
                (utc(2026, 2, 23, 9, 0, 0), 5.0),
            ]
        );
    }

    #[test]
    fn weekly_bars_of_weeks_with_monday_session_are_unchanged() {
        // Thanksgiving week 2026: Thursday closed, Monday open -> the week starts Monday.
        let s = stocks_with_early_close();
        let fri = utc(2026, 11, 27, 15, 0, 0);
        assert_eq!(
            ext(&s, Timeframe::Week1, fri),
            (utc(2026, 11, 23, 9, 0, 0), utc(2026, 11, 30, 9, 0, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Week1, fri).0,
            utc(2026, 11, 23, 14, 30, 0)
        );
    }

    #[test]
    fn fully_closed_week_falls_back_to_template_monday() {
        let mut s = SessionSchedule::us_equities();
        for day in 28..=31 {
            s.set_override(
                Date::constant(2026, 12, day),
                crate::session::DayOverride::Closed,
            );
        }
        s.set_override(
            Date::constant(2027, 1, 1),
            crate::session::DayOverride::Closed,
        );
        let wed = utc(2026, 12, 30, 15, 0, 0);
        let next_monday = utc(2027, 1, 4, 9, 0, 0);
        assert_eq!(
            ext(&s, Timeframe::Week1, wed),
            (utc(2026, 12, 28, 9, 0, 0), next_monday)
        );
        // RTH: the template's 09:30 open on that Monday.
        assert_eq!(
            rth(&s, Timeframe::Week1, wed),
            (utc(2026, 12, 28, 14, 30, 0), next_monday)
        );
        // January 2027 starts on a closed Friday and a weekend: the month starts Monday Jan 4.
        let jan5 = utc(2027, 1, 5, 15, 0, 0);
        assert_eq!(
            ext(&s, Timeframe::Month1, jan5),
            (utc(2027, 1, 4, 9, 0, 0), utc(2027, 2, 1, 9, 0, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Month1, jan5).0,
            utc(2027, 1, 4, 14, 30, 0)
        );
        // December 2026 starts on a Tuesday with a session.
        assert_eq!(
            ext(&s, Timeframe::Month1, utc(2026, 12, 15, 15, 0, 0)).0,
            utc(2026, 12, 1, 9, 0, 0)
        );
    }

    #[test]
    fn weekly_and_monthly_live_aggregation_matches_resample_around_holidays() {
        // 1-minute bars over Presidents' Day week and the turn of the month (Feb -> Mar 2026),
        // in both modes; live aggregation and resample must agree for every long timeframe.
        for sched in [stocks_presidents_day(), cme_presidents_day()] {
            let sched = Arc::new(sched);
            for mode in [SessionMode::Extended, SessionMode::Regular] {
                let mut bars = Vec::new();
                let mut t = utc(2026, 2, 12, 0, 0, 0);
                let mut i = 0u64;
                while t < utc(2026, 3, 4, 0, 0, 0) {
                    let keep = if mode.is_regular() {
                        sched.is_regular_hours(t)
                    } else {
                        sched.is_trading(t)
                    };
                    if keep {
                        let p = 100.0 + ((i * 7) % 13) as f64 * 0.1;
                        bars.push(bar5(t, p, p + 0.3, p - 0.2, p + 0.1, (i % 5) as f64));
                        i += 1;
                    }
                    t += mins(1);
                }
                for tf in [Timeframe::Day1, Timeframe::Week1, Timeframe::Month1] {
                    let batch = resample(&bars, Timeframe::Min1, tf, &sched, mode).unwrap();
                    let mut agg = BarAggregator::new(sched.clone(), tf, mode);
                    let mut live = Vec::new();
                    for b in &bars {
                        live.extend(agg.push_bar(b).closed);
                    }
                    live.extend(agg.forming().copied());
                    assert_eq!(batch, live, "{} {mode:?} {tf}", sched.name());
                    if tf == Timeframe::Week1 {
                        // The holiday week's bar starts at Tuesday's session.
                        let open = if mode.is_regular() {
                            sched.regular_spans(Date::constant(2026, 2, 17))[0].start
                        } else {
                            sched.day_start_utc(Date::constant(2026, 2, 17))
                        };
                        assert!(
                            batch.iter().any(|b| b.time == open),
                            "{} {mode:?}: {batch:?}",
                            sched.name()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rth_intraday_buckets_start_at_regular_open() {
        let s = SessionSchedule::us_equities();
        // Tuesday 2026-06-16, EDT (UTC-4): RTH 13:30-20:00 UTC.
        let h = |hh, mm| utc(2026, 6, 16, hh, mm, 0);
        // 1h: 09:30-10:00, 10:00-11:00, ..., 15:00-16:00.
        assert_eq!(rth(&s, Timeframe::Hour1, h(13, 30)), (h(13, 30), h(14, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, h(13, 59)), (h(13, 30), h(14, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, h(14, 0)), (h(14, 0), h(15, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, h(19, 59)), (h(19, 0), h(20, 0)));
        // 30m: 09:30-10:00 ... 15:30-16:00.
        assert_eq!(rth(&s, Timeframe::Min30, h(13, 45)), (h(13, 30), h(14, 0)));
        assert_eq!(rth(&s, Timeframe::Min30, h(19, 45)), (h(19, 30), h(20, 0)));
        // 4h: 09:30-12:00, 12:00-16:00.
        assert_eq!(rth(&s, Timeframe::Hour4, h(13, 30)), (h(13, 30), h(16, 0)));
        assert_eq!(rth(&s, Timeframe::Hour4, h(19, 0)), (h(16, 0), h(20, 0)));
        // Minute buckets are unaffected by an on-grid open.
        assert_eq!(rth(&s, Timeframe::Min1, h(13, 30)), (h(13, 30), h(13, 31)));
        // Outside RTH: clipped to the pre-/post-market segment, never straddling the open/close.
        assert_eq!(rth(&s, Timeframe::Hour1, h(13, 10)), (h(13, 0), h(13, 30)));
        assert_eq!(rth(&s, Timeframe::Hour4, h(12, 10)), (h(12, 0), h(13, 30)));
        assert_eq!(rth(&s, Timeframe::Hour1, h(20, 30)), (h(20, 0), h(21, 0)));
        // Extended mode keeps the plain clock grid.
        let ext = bucket_for(&s, Timeframe::Hour1, SessionMode::Extended, h(13, 30));
        assert_eq!((ext.start, ext.end), (h(13, 0), h(14, 0)));
        // The US index schedule (day start = RTH open) gets the same 09:30 first bucket.
        let idx = SessionSchedule::us_index();
        assert_eq!(
            rth(&idx, Timeframe::Hour1, h(13, 30)),
            (h(13, 30), h(14, 0))
        );
        // CME futures RTH 08:30-15:00 CT (13:30-20:00 UTC in summer).
        let cme = SessionSchedule::cme_equity_futures();
        assert_eq!(
            rth(&cme, Timeframe::Hour1, h(13, 40)),
            (h(13, 30), h(14, 0))
        );
        assert_eq!(rth(&cme, Timeframe::Hour4, h(14, 0)), (h(13, 30), h(17, 0)));
        assert_eq!(rth(&cme, Timeframe::Hour4, h(19, 0)), (h(17, 0), h(20, 0)));
    }

    #[test]
    fn rth_buckets_follow_dst_changes() {
        let s = SessionSchedule::us_equities();
        // Friday 2026-03-06 (EST) and Monday 2026-03-09 (EDT) around the March change.
        let fri = |hh, mm| utc(2026, 3, 6, hh, mm, 0);
        let mon = |hh, mm| utc(2026, 3, 9, hh, mm, 0);
        assert_eq!(
            rth(&s, Timeframe::Hour1, fri(14, 45)),
            (fri(14, 30), fri(15, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Hour1, fri(20, 30)),
            (fri(20, 0), fri(21, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Hour1, mon(13, 45)),
            (mon(13, 30), mon(14, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Hour4, mon(13, 45)),
            (mon(13, 30), mon(16, 0))
        );
        // November change: Friday 2026-10-30 (EDT) and Monday 2026-11-02 (EST).
        let fri = |hh, mm| utc(2026, 10, 30, hh, mm, 0);
        let mon = |hh, mm| utc(2026, 11, 2, hh, mm, 0);
        assert_eq!(
            rth(&s, Timeframe::Min30, fri(13, 30)),
            (fri(13, 30), fri(14, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Min30, mon(14, 30)),
            (mon(14, 30), mon(15, 0))
        );
        assert_eq!(
            rth(&s, Timeframe::Hour4, mon(17, 0)),
            (mon(17, 0), mon(21, 0))
        );

        // RTH spanning the transition itself (01:30-05:00 New York).
        let s = ny_rth_overnight();
        // Spring forward 2026-03-08: 01:30 EST = 06:30 UTC, 02:00 EST jumps to 03:00 EDT.
        let d = |hh, mm| utc(2026, 3, 8, hh, mm, 0);
        assert_eq!(rth(&s, Timeframe::Hour1, d(6, 45)), (d(6, 30), d(7, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, d(7, 15)), (d(7, 0), d(8, 0))); // 03:00 EDT
        assert_eq!(rth(&s, Timeframe::Hour1, d(8, 59)), (d(8, 0), d(9, 0))); // close 05:00 EDT
        assert_eq!(rth(&s, Timeframe::Hour4, d(6, 30)), (d(6, 30), d(8, 0))); // until 04:00 EDT
                                                                              // Fall back 2026-11-01: 01:30 EDT = 05:30 UTC; 01:00-02:00 local happens twice.
        let d = |hh, mm| utc(2026, 11, 1, hh, mm, 0);
        assert_eq!(rth(&s, Timeframe::Hour1, d(5, 45)), (d(5, 30), d(6, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, d(6, 15)), (d(6, 0), d(7, 0))); // 01:00 EST
        assert_eq!(rth(&s, Timeframe::Hour1, d(9, 30)), (d(9, 0), d(10, 0))); // close 05:00 EST
                                                                              // The 00:00-04:00 local 4h bucket contains the repeated hour (5 real hours, as in
                                                                              // extended mode); RTH clips only its start to 01:30 EDT.
        assert_eq!(rth(&s, Timeframe::Hour4, d(5, 30)), (d(5, 30), d(9, 0)));
        assert_eq!(rth(&s, Timeframe::Hour4, d(6, 30)), (d(5, 30), d(9, 0)));
        assert_eq!(rth(&s, Timeframe::Hour4, d(9, 30)), (d(9, 0), d(10, 0))); // 04:00 EST-close
    }

    #[test]
    fn rth_buckets_honour_ib_early_close() {
        let s = stocks_with_early_close();
        // Black Friday 2026-11-27, EST (UTC-5): RTH 14:30-18:00 UTC.
        let h = |hh, mm| utc(2026, 11, 27, hh, mm, 0);
        assert_eq!(rth(&s, Timeframe::Hour1, h(14, 30)), (h(14, 30), h(15, 0)));
        assert_eq!(rth(&s, Timeframe::Hour1, h(17, 59)), (h(17, 0), h(18, 0)));
        assert_eq!(rth(&s, Timeframe::Min30, h(17, 45)), (h(17, 30), h(18, 0)));
        assert_eq!(rth(&s, Timeframe::Hour4, h(15, 0)), (h(14, 30), h(17, 0)));
        assert_eq!(rth(&s, Timeframe::Hour4, h(17, 0)), (h(17, 0), h(18, 0)));
        // After the early close the 13:00-14:00 local hour is a separate (non-RTH) bucket.
        assert_eq!(rth(&s, Timeframe::Hour1, h(18, 30)), (h(18, 0), h(19, 0)));
        // Without the override the template close (16:00) would apply.
        let plain = SessionSchedule::us_equities();
        assert_eq!(
            rth(&plain, Timeframe::Hour4, h(17, 0)),
            (h(17, 0), h(21, 0))
        );
        // The live aggregator closes the last RTH bar at the early close.
        let mut agg = BarAggregator::new(Arc::new(s), Timeframe::Hour1, SessionMode::Regular);
        agg.push_bar(&bar5(h(17, 50), 10.0, 10.0, 10.0, 10.0, 1.0));
        assert_eq!(agg.forming().map(|b| b.time), Some(h(17, 0)));
        assert!(!agg.on_time(h(17, 59)).changed);
        let u = agg.on_time(h(18, 0));
        assert_eq!(u.closed.len(), 1);
        assert_eq!(u.closed[0].time, h(17, 0));
    }

    #[test]
    fn rth_daily_and_longer_buckets_start_at_regular_open() {
        let s = SessionSchedule::us_equities();
        let t = utc(2026, 6, 16, 15, 0, 0); // Tuesday 11:00 EDT
                                            // Daily: 09:30 EDT until the next trading-day start (Wednesday 04:00 EDT).
        assert_eq!(
            rth(&s, Timeframe::Day1, t),
            (utc(2026, 6, 16, 13, 30, 0), utc(2026, 6, 17, 8, 0, 0))
        );
        // Pre-market before the open is its own (non-RTH) bucket.
        assert_eq!(
            rth(&s, Timeframe::Day1, utc(2026, 6, 16, 12, 0, 0)),
            (utc(2026, 6, 16, 8, 0, 0), utc(2026, 6, 16, 13, 30, 0))
        );
        // Weekly: Monday 09:30; monthly: June 1 (a Monday) 09:30.
        assert_eq!(rth(&s, Timeframe::Week1, t).0, utc(2026, 6, 15, 13, 30, 0));
        assert_eq!(rth(&s, Timeframe::Month1, t).0, utc(2026, 6, 1, 13, 30, 0));
        // August 2026 starts on a Saturday: the month starts at its first session, Monday
        // August 3 09:30 EDT.
        assert_eq!(
            rth(&s, Timeframe::Month1, utc(2026, 8, 3, 15, 0, 0)).0,
            utc(2026, 8, 3, 13, 30, 0)
        );
        // Thanksgiving week with Thursday closed: the RTH week still starts Monday 09:30 EST.
        let ec = stocks_with_early_close();
        assert_eq!(
            rth(&ec, Timeframe::Week1, utc(2026, 11, 27, 15, 0, 0)),
            (utc(2026, 11, 23, 14, 30, 0), utc(2026, 11, 30, 9, 0, 0))
        );
        // CME futures: the RTH daily bar starts 08:30 CT on the trading date, not 17:00 the
        // evening before.
        let cme = SessionSchedule::cme_equity_futures();
        assert_eq!(
            rth(&cme, Timeframe::Day1, utc(2026, 6, 15, 15, 0, 0)),
            (utc(2026, 6, 15, 13, 30, 0), utc(2026, 6, 15, 22, 0, 0))
        );
        // The 24x7 schedule (RTH = whole day) is unchanged by the mode.
        let all = SessionSchedule::always_open();
        assert_eq!(
            bucket_for(&all, Timeframe::Day1, SessionMode::Regular, t),
            bucket_for(&all, Timeframe::Day1, SessionMode::Extended, t)
        );
        // Extended mode keeps the trading-day start.
        let ext = bucket_for(&s, Timeframe::Day1, SessionMode::Extended, t);
        assert_eq!(ext.start, utc(2026, 6, 16, 8, 0, 0));
    }

    /// RTH-only 5s bars of `s` in `[from, to)`.
    fn rth_bars(s: &SessionSchedule, from: Timestamp, to: Timestamp) -> Vec<Bar> {
        let mut out = Vec::new();
        let mut t = from;
        let mut i = 0u64;
        while t < to {
            if s.is_regular_hours(t) {
                let p = 100.0 + ((i * 7) % 13) as f64 * 0.1;
                out.push(bar5(t, p, p + 0.3, p - 0.2, p + 0.1, (i % 5) as f64));
                i += 1;
            }
            t += secs(5);
        }
        out
    }

    #[test]
    fn rth_resample_matches_live_aggregation() {
        for (sched, from, to) in [
            (
                stocks(),
                utc(2026, 6, 15, 0, 0, 0),
                utc(2026, 6, 18, 0, 0, 0),
            ),
            (
                Arc::new(stocks_with_early_close()),
                utc(2026, 11, 25, 0, 0, 0),
                utc(2026, 11, 28, 0, 0, 0),
            ),
            (
                Arc::new(ny_rth_overnight()),
                utc(2026, 10, 31, 0, 0, 0),
                utc(2026, 11, 2, 0, 0, 0),
            ),
        ] {
            let bars = rth_bars(&sched, from, to);
            for tf in [
                Timeframe::Min1,
                Timeframe::Min30,
                Timeframe::Hour1,
                Timeframe::Hour4,
                Timeframe::Day1,
            ] {
                let batch =
                    resample(&bars, Timeframe::Sec5, tf, &sched, SessionMode::Regular).unwrap();
                let mut agg = BarAggregator::new(sched.clone(), tf, SessionMode::Regular);
                let mut live = Vec::new();
                for b in &bars {
                    live.extend(agg.push_bar(b).closed);
                }
                live.extend(agg.forming().copied());
                assert_eq!(batch, live, "{} {tf}", sched.name());
                assert!(
                    batch.iter().all(|b| sched.is_regular_hours(b.time)),
                    "{} {tf}: every RTH bar is stamped inside RTH",
                    sched.name()
                );
            }
        }
        // Concrete stamps for Black Friday 1h bars: 09:30, 10:00, 11:00, 12:00 EST.
        let sched = stocks_with_early_close();
        let bars = rth_bars(
            &sched,
            utc(2026, 11, 27, 0, 0, 0),
            utc(2026, 11, 28, 0, 0, 0),
        );
        let hourly = resample(
            &bars,
            Timeframe::Sec5,
            Timeframe::Hour1,
            &sched,
            SessionMode::Regular,
        )
        .unwrap();
        let stamps: Vec<_> = hourly.iter().map(|b| b.time).collect();
        assert_eq!(
            stamps,
            [
                utc(2026, 11, 27, 14, 30, 0),
                utc(2026, 11, 27, 15, 0, 0),
                utc(2026, 11, 27, 16, 0, 0),
                utc(2026, 11, 27, 17, 0, 0),
            ]
        );
        // The first bar holds exactly the 30 minutes 09:30-10:00.
        assert_eq!(
            hourly[0].volume,
            bars[..360].iter().map(|b| b.volume).sum::<f64>()
        );
    }

    #[test]
    fn rth_extreme_timestamps_do_not_panic() {
        let s = Arc::new(stocks_with_early_close());
        for t in [Timestamp::MIN, Timestamp::MAX] {
            for tf in Timeframe::ALL {
                let b = bucket_for(&s, tf, SessionMode::Regular, t);
                assert_eq!(b.start, t);
                let mut agg = BarAggregator::new(s.clone(), tf, SessionMode::Regular);
                assert!(!agg.push_tick(t, 1.0, 1.0).changed);
                assert!(!agg.push_bar(&bar5(t, 1.0, 1.0, 1.0, 1.0, 1.0)).changed);
            }
        }
    }
}
