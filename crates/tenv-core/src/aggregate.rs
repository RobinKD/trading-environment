//! Bar aggregation: building higher timeframes from 5-second bars and ticks.
//!
//! Every aggregated bar has a **bucket** (the half-open range `[start, end)` of timestamps that
//! belong to it, see [`bucket_for`]) and a **stamp** (its [`Bar::time`], see [`bar_time`]). For
//! intraday timeframes the stamp is the bucket start. For daily and longer timeframes the stamp
//! depends on *when the period's data starts*, so it cannot be derived from the bucket alone:
//! always stamp with [`bar_time`] of the bar's earliest data (as [`resample`] and
//! [`BarAggregator`] do), never with `bucket_for(..).start`.
//!
//! # Intraday buckets (up to 4h)
//!
//! - Buckets align to the exchange's *local wall clock*: a 1h bucket covers 10:00–11:00 local, a
//!   4h bucket 08:00–12:00, and so on, computed from local midnight. A bucket never crosses a
//!   trading-day boundary: it is clipped to the trading day's start and end. The first bucket of
//!   a session can therefore be **partial** and is stamped with the clipped start (e.g. a 4h
//!   bucket of a CME future that would start at 16:00 CT starts at the 17:00 CT day start). In
//!   [`SessionMode::Extended`], when a session opens off the grid (US stocks RTH 09:30 with 1h
//!   bars), the bucket is still the clock-aligned 09:00–10:00 one; only trading-day boundaries
//!   clip.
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
//!
//! # Daily, weekly and monthly bars
//!
//! **Membership** is by trading date ([`SessionSchedule::trading_date`]), in both session modes:
//!
//! - **Daily** = one trading date (e.g. CME futures from 17:00 CT of the previous calendar day).
//! - **Weekly** = the trading dates of one trading week, **Saturday–Friday**
//!   ([`week_start`]): weekend data belongs to the week of the
//!   following Monday, so a week with weekend data starts on the weekend. CME's Sunday-evening
//!   session already belongs to Monday's trading date; CME data after the Friday close (trading
//!   date Saturday) would also start the next week.
//! - **Monthly** = the trading dates of one calendar month.
//!
//! The bucket runs from the template trading-day start ([`SessionSchedule::day_start_utc`]) of
//! the period's first calendar date to that of the next period's first date. Periods partition
//! time by trading date only: holidays, weekends and pre-market data never form buckets of their
//! own, and data on such days simply belongs to its period.
//!
//! The **stamp** is the start of the session that contains the period's **first data** (its
//! earliest bar or tick), looked up in the spans of that data's trading date (override-aware, so
//! IB `tradingHours`/`liquidHours` apply):
//!
//! - [`SessionMode::Extended`]: the trading span (including extended hours) containing the first
//!   data (US stocks 04:00 ET; CME futures the evening open, e.g. Sunday 17:00 CT for a week). If
//!   no span of that trading date contains it (a closed day, a weekend without sessions, a gap
//!   such as after-hours outside the scheduled spans), the template trading-day start of that
//!   trading date.
//! - [`SessionMode::Regular`]: the regular span containing the first data (09:30 ET stocks,
//!   08:30 CT CME equity futures). Otherwise the date's first regular span start (the template's
//!   RTH open if the date has no regular span, the trading-day start if the template has no RTH
//!   either), but never later than the first data itself.
//! - Finally the stamp is clamped to `[bucket.start, first data]`, so it always lies inside the
//!   bucket and never after the data.
//!
//! So a day whose open IB delays (e.g. an afternoon open after a holiday) is stamped at the
//! actual, later open; a day whose open IB moves earlier is stamped at that earlier open (still
//! never after the data, and never before the template trading-day start, which bounds
//! membership); a day with only an early close, or without override, is stamped at its normal
//! session start even when its first data comes later in that session (a stock's first RTH bar
//! at 11:00 is stamped 09:30, a CME future's first data at 02:00 CT the 17:00 CT evening open).
//!
//! Consequences: a week whose Monday is a holiday without data starts at Tuesday's session; a
//! week (or month) whose data starts with CME's Sunday-evening session is stamped that Sunday
//! 17:00 CT; data on a weekend or holiday starts its period at that day's trading-day start (a
//! stock or 24x7 week with Saturday data is stamped that Saturday and holds the following
//! Monday–Friday); a week without weekend data starts at its first weekday session; a
//! month starting on a Saturday starts at its first trading day's session. A day with no data
//! never starts a period and a period with no data produces no bar. Stamping is idempotent
//! (`bar_time(bar_time(t)) == bar_time(t)` for the same timeframe), and a daily bar's stamp lies
//! in the same session as its first data, so daily bars resample into the same weekly and
//! monthly stamps as the intraday data they were built from.
//!
//! Gaps produce no bars: buckets exist only when data falls into them.

use std::collections::BTreeMap;
use std::sync::Arc;

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use crate::bar::Bar;
use crate::session::{
    add_days, is_supported_time, month_first, next_month_first, resolve_local, week_start, DayTime,
    SessionMode, SessionSchedule, UtcSpan,
};
use crate::time::{floor_second, floor_to, seconds_of_day};
use crate::timeframe::Timeframe;

/// Length of IB real-time bars, the base resolution for [`BarAggregator::push_bar`].
pub const BASE_BAR_SECONDS: i64 = 5;

/// Maximum number of 5-second slots of provisional ticks a forming bar keeps (one hour). When
/// ticks arrive without base bars (e.g. the real-time-bar stream stalls), older slots are folded
/// into the committed part of the bar so memory stays bounded; see [`BarAggregator::push_tick`].
pub const MAX_PROVISIONAL_SLOTS: usize = 720;

/// A half-open aggregation bucket `[start, end)`: the timestamps that belong to one bar.
///
/// For intraday timeframes `start` is also the bar's stamp. For daily and longer timeframes it is
/// only the start of the membership period; the bar's stamp comes from [`bar_time`].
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
/// module docs for alignment and membership).
///
/// For daily and longer timeframes `start` is the membership start, **not** the bar's stamp; use
/// [`bar_time`] for that.
///
/// For timestamps outside the supported range ([`is_supported_time`]) a one-second bucket
/// starting at `t` is returned instead of risking overflow.
pub fn bucket_for(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
) -> Bucket {
    locate_guarded(
        schedule,
        tf,
        mode,
        t,
        Want::Bucket,
        &mut BucketCache::one_shot(),
    )
    .bucket
}

/// The stamp ([`Bar::time`]) of the `tf` bar in session mode `mode` whose **earliest data** is at
/// `first` (see the module docs for the rules).
///
/// The result lies in `[bucket_for(.., first).start, first]`. For intraday timeframes it equals
/// the bucket start; for daily and longer timeframes it is the start of the session containing
/// `first`. Passing a timestamp that is not the period's earliest data gives the stamp the bar
/// would have if its data started there.
///
/// For timestamps outside the supported range ([`is_supported_time`]) `first` itself is returned.
pub fn bar_time(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    first: Timestamp,
) -> Timestamp {
    locate_guarded(
        schedule,
        tf,
        mode,
        first,
        Want::Stamp,
        &mut BucketCache::one_shot(),
    )
    .stamp
}

/// Where a timestamp `t` falls: its bucket and the stamp of a bar whose earliest data is `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Located {
    bucket: Bucket,
    stamp: Timestamp,
}

/// What [`locate_cached`] must compute: the stamp of daily and longer bars needs extra calendar
/// lookups that [`bucket_for`] does not need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// Only the bucket; `Located::stamp` is the bucket start.
    Bucket,
    /// The bucket and the data-driven stamp.
    Stamp,
}

/// [`bucket_for`] and [`bar_time`] together, reusing `cache` (which must only ever be used with
/// one schedule).
fn locate_guarded(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
    want: Want,
    cache: &mut BucketCache,
) -> Located {
    if !is_supported_time(t) {
        return Located {
            bucket: Bucket {
                start: t,
                end: t.checked_add(SignedDuration::from_secs(1)).unwrap_or(t),
            },
            stamp: t,
        };
    }
    locate_cached(schedule, tf, mode, t, want, cache)
}

/// A UTC range over which a time zone has one fixed UTC offset (no transition inside it).
#[derive(Debug, Clone, Copy)]
struct OffsetRange {
    /// The whole range `[from, until)`: every instant in it has `offset`.
    from: Timestamp,
    until: Timestamp,
    /// The part of the range at least [`OffsetRange::MARGIN`] away from both ends, where a local
    /// time converted with `offset` is guaranteed to be unambiguous.
    safe_from: Timestamp,
    safe_until: Timestamp,
    offset: Offset,
}

impl OffsetRange {
    /// More than the largest possible difference between two UTC offsets (jiff bounds offsets to
    /// ±25:59:59, so two of them differ by less than 52 hours).
    const MARGIN: SignedDuration = SignedDuration::from_hours(72);

    /// The range between the transitions around `t`.
    #[cold]
    fn around(tz: &TimeZone, t: Timestamp) -> Self {
        // `preceding` is strictly before its argument; a transition exactly at `t` belongs here.
        let after_t = t.checked_add(SignedDuration::from_nanos(1)).unwrap_or(t);
        let from = tz
            .preceding(after_t)
            .next()
            .map_or(Timestamp::MIN, |tr| tr.timestamp());
        let until = tz
            .following(t)
            .next()
            .map_or(Timestamp::MAX, |tr| tr.timestamp());
        Self {
            from,
            until,
            safe_from: from.checked_add(Self::MARGIN).unwrap_or(Timestamp::MAX),
            safe_until: until.checked_sub(Self::MARGIN).unwrap_or(Timestamp::MIN),
            offset: tz.to_offset(t),
        }
    }

    fn contains(&self, t: Timestamp) -> bool {
        self.from <= t && t < self.until
    }
}

/// [`SessionSchedule::local_to_utc`] with the fixed offset of the most recent conversion's
/// transition-free range, skipping the time-zone lookup for most conversions of a series.
///
/// Same result as `local_to_utc`: if `local` read with the range's offset gives an instant `c`
/// at least [`OffsetRange::MARGIN`] inside the range, then `c` has that offset, and any other
/// instant showing the same local time would have a different offset and lie less than the
/// margin away from `c`, i.e. still inside the range: a contradiction. So `local` is unambiguous
/// and [`resolve_local`] returns exactly `c`. Anything else takes the full conversion.
#[derive(Debug, Clone, Default)]
enum LocalToUtc {
    /// Always the full conversion: finding the range costs more than the few conversions of a
    /// single [`bucket_for`] or [`bar_time`] call save.
    Uncached,
    /// No conversion yet.
    #[default]
    Empty,
    Range(OffsetRange),
}

impl LocalToUtc {
    /// `tz.to_offset(t)`, from the cached range when it contains `t`.
    fn offset_at(&self, tz: &TimeZone, t: Timestamp) -> Offset {
        match self {
            Self::Range(range) if range.contains(t) => range.offset,
            _ => tz.to_offset(t),
        }
    }

    fn convert(&mut self, schedule: &SessionSchedule, date: Date, at: DayTime) -> Timestamp {
        if let Self::Uncached = self {
            return schedule.local_to_utc(date, at);
        }
        let local = at.on(date);
        if let Self::Range(range) = self {
            if let Ok(c) = range.offset.to_timestamp(local) {
                if range.safe_from <= c && c < range.safe_until {
                    return c;
                }
            }
        }
        let tz = schedule.timezone();
        let t = resolve_local(tz, local);
        if !matches!(self, Self::Range(range) if range.contains(t)) {
            *self = Self::Range(OffsetRange::around(tz, t));
        }
        t
    }
}

/// Remembers the last two [`SessionSchedule::day_start_utc`] results. Consecutive buckets of a
/// sorted series share trading days (and a day's end is the next day's start), so
/// [`resample`] reuses them instead of repeating the local-to-UTC conversions.
#[derive(Debug, Clone, Default)]
struct DayStartCache {
    entries: [Option<(Date, Timestamp)>; 2],
}

impl DayStartCache {
    fn get(&mut self, schedule: &SessionSchedule, conv: &mut LocalToUtc, date: Date) -> Timestamp {
        for (d, t) in self.entries.iter().flatten() {
            if *d == date {
                return *t;
            }
        }
        let t = conv.convert(schedule, date, schedule.template().day_start);
        self.entries = [self.entries[1], Some((date, t))];
        t
    }
}

/// The session spans of the most recently requested trading date.
#[derive(Debug, Clone, Default)]
struct SpanCache(Option<(Date, Vec<UtcSpan>)>);

impl SpanCache {
    fn get(&mut self, date: Date, load: impl FnOnce() -> Vec<UtcSpan>) -> &[UtcSpan] {
        if self.0.as_ref().is_none_or(|(d, _)| *d != date) {
            self.0 = Some((date, load()));
        }
        self.0.as_ref().map_or(&[], |(_, spans)| spans.as_slice())
    }
}

/// Memoized calendar lookups for bucket computation: the current fixed-offset range of the time
/// zone (local-to-UTC conversions), trading-day starts, the regular spans of the most recent
/// trading date (RTH intraday clipping and RTH stamps) and its trading spans (extended-hours
/// stamps of daily and longer bars).
#[derive(Debug, Clone, Default)]
struct BucketCache {
    conv: LocalToUtc,
    days: DayStartCache,
    regular: SpanCache,
    trading: SpanCache,
}

impl BucketCache {
    /// A cache for a single lookup (see [`LocalToUtc::Uncached`]).
    fn one_shot() -> Self {
        Self {
            conv: LocalToUtc::Uncached,
            ..Self::default()
        }
    }

    fn day_start(&mut self, schedule: &SessionSchedule, date: Date) -> Timestamp {
        self.days.get(schedule, &mut self.conv, date)
    }

    fn regular_spans(&mut self, schedule: &SessionSchedule, date: Date) -> &[UtcSpan] {
        self.regular.get(date, || schedule.regular_spans(date))
    }

    fn trading_spans(&mut self, schedule: &SessionSchedule, date: Date) -> &[UtcSpan] {
        self.trading.get(date, || schedule.trading_spans(date))
    }

    /// Unclamped stamp of a daily or longer bar whose first data is `t`, on trading date `date`
    /// (see the module docs).
    fn session_start(
        &mut self,
        schedule: &SessionSchedule,
        mode: SessionMode,
        date: Date,
        t: Timestamp,
    ) -> Timestamp {
        if mode.is_regular() {
            let spans = self.regular_spans(schedule, date);
            if let Some(span) = spans.iter().find(|s| s.contains(t)) {
                return span.start;
            }
            let open = match spans.first() {
                Some(span) => span.start,
                None => match schedule.template().regular.first() {
                    Some(first) => self.conv.convert(schedule, date, first.start),
                    None => self.day_start(schedule, date),
                },
            };
            open.min(t)
        } else if !schedule.overrides().contains_key(&date) {
            self.template_trading_start(schedule, date, t)
        } else {
            match self
                .trading_spans(schedule, date)
                .iter()
                .find(|s| s.contains(t))
            {
                Some(span) => span.start,
                None => self.day_start(schedule, date),
            }
        }
    }

    /// Extended-hours stamp for a trading date without override: the same result as searching
    /// [`SessionSchedule::trading_spans`], but without allocating and with at most one
    /// local-to-UTC conversion per span (a span starting at the template day start reuses the
    /// cached day start). Weekly and monthly resampling start a bucket every few input bars, so
    /// this lookup is on their hot path.
    fn template_trading_start(
        &mut self,
        schedule: &SessionSchedule,
        date: Date,
        t: Timestamp,
    ) -> Timestamp {
        let day_start = self.day_start(schedule, date);
        if !schedule.has_session(date) {
            return day_start;
        }
        let template = schedule.template();
        for span in &template.trading {
            let end = self.conv.convert(schedule, date, span.end);
            if t >= end {
                continue;
            }
            // Spans are sorted and disjoint: `t` is in this span or in the gap before it.
            let start = if span.start == template.day_start {
                day_start
            } else {
                self.conv.convert(schedule, date, span.start)
            };
            return if start <= t { start } else { day_start };
        }
        day_start
    }
}

/// [`locate_guarded`] for a supported `t` ([`is_supported_time`]); same result for any cache
/// contents, as long as the cache is only used with one schedule.
fn locate_cached(
    schedule: &SessionSchedule,
    tf: Timeframe,
    mode: SessionMode,
    t: Timestamp,
    want: Want,
    cache: &mut BucketCache,
) -> Located {
    let tz = schedule.timezone();
    // One time-zone lookup for `t`; the local time follows from the fixed offset.
    let offset_t = cache.conv.offset_at(tz, t);
    let local_t = offset_t.to_datetime(t);
    let date = schedule.trading_date_of_local(local_t);
    let (start, end, stamp) = match tf.intraday_seconds() {
        Some(step) => {
            let mut lo = cache.day_start(schedule, date);
            let mut hi = cache.day_start(schedule, add_days(date, 1));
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
            let start = s.max(lo);
            (start, e.min(hi), start)
        }
        None => {
            let (first, next) = match tf {
                Timeframe::Week1 => {
                    let sat = week_start(date);
                    (sat, add_days(sat, 7))
                }
                Timeframe::Month1 => (month_first(date), next_month_first(date)),
                _ => (date, add_days(date, 1)),
            };
            let start = cache.day_start(schedule, first);
            let end = cache.day_start(schedule, next);
            let stamp = match want {
                Want::Stamp => cache.session_start(schedule, mode, date, t),
                Want::Bucket => start,
            };
            (start, end, stamp)
        }
    };
    if start <= t && t < end {
        Located {
            bucket: Bucket { start, end },
            stamp: stamp.max(start).min(t),
        }
    } else {
        // Defensive fallback for pathological time-zone data: an epoch-aligned bucket.
        let step = tf.nominal_seconds().max(1) as i64;
        let start = floor_to(t, step);
        Located {
            bucket: Bucket {
                start,
                end: start
                    .checked_add(SignedDuration::from_secs(step))
                    .unwrap_or(start),
            },
            stamp: start,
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
/// Each output bar is stamped with [`bar_time`] of the first input bar in its bucket (the bucket
/// start for intraday targets). For [`SessionMode::Regular`] the input should contain
/// regular-hours bars only (see the module docs for how other bars are bucketed). Bars must be
/// strictly increasing in time and valid; `target` must be buildable from `source`
/// ([`Timeframe::can_resample_from`]).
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
                // `bar.is_valid()` guarantees a supported timestamp. The input is sorted, so this
                // bar is the earliest data of its bucket.
                let at = locate_cached(schedule, target, mode, bar.time, Want::Stamp, &mut cache);
                let mut first = *bar;
                first.time = at.stamp;
                current = Some((at.bucket, first));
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
    /// Earliest data time currently in the bar (the first committed base bar or the first
    /// provisional tick slot, whichever is earlier). Only tracked for daily and longer
    /// timeframes; intraday stamps do not depend on it.
    first_data: Timestamp,
    /// The bar's stamp: [`bar_time`] of `first_data`.
    stamp: Timestamp,
    /// Aggregate of the base (5s) bars received for this bucket.
    committed: Option<Bar>,
    /// Start time of the last committed base bar.
    last_base: Option<Timestamp>,
    /// Ticks received after the last base bar, aggregated per 5s slot. They are provisional:
    /// when the base bar for a slot arrives, it replaces that slot's ticks.
    provisional: BTreeMap<Timestamp, Bar>,
    /// `committed` merged with `provisional`, stamped with `stamp`.
    view: Bar,
}

/// Live aggregator for one timeframe.
///
/// Feed it IB 5-second bars with [`push_bar`](Self::push_bar) and trades with
/// [`push_tick`](Self::push_tick). Ticks update the forming bar immediately; when the 5-second
/// bar covering those ticks arrives it *replaces* them, so volume is never double counted. Call
/// [`on_time`](Self::on_time) periodically to close a bar whose bucket has ended without new
/// data (e.g. at the session close).
///
/// The forming bar is stamped like [`resample`] would stamp it: with [`bar_time`] of its earliest
/// data. For daily and longer timeframes the stamp therefore comes from the first data received;
/// if a tick for an *earlier* 5s slot of the same bucket arrives later (out of order, but after
/// the last base bar, which is the only out-of-order data accepted), the stamp is recomputed and
/// can move earlier (e.g. from a session's RTH open back to its pre-market start in extended
/// mode). Base bars older than the last base bar are ignored, so they never move the stamp. A
/// base bar replaces the provisional ticks of its own and earlier slots; if that removes the
/// earliest data, the stamp follows the new earliest data.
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

    /// Bucket (membership range) of the current forming bar. For daily and longer timeframes its
    /// start is not the bar's stamp; see [`forming`](Self::forming) for that.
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
        let at = locate_guarded(
            &self.schedule,
            self.timeframe,
            self.mode,
            t,
            Want::Stamp,
            &mut self.cache,
        );
        self.forming = Some(Forming {
            bucket: at.bucket,
            first_data: t,
            stamp: at.stamp,
            committed: None,
            last_base: None,
            provisional: BTreeMap::new(),
            view: Bar::new(at.stamp, 0.0, 0.0, 0.0, 0.0, 0.0),
        });
        Some(())
    }

    /// Recomputes the forming bar's view (and, if its earliest data changed, its stamp).
    fn rebuild_view(&mut self) {
        let Some(f) = self.forming.as_mut() else {
            return;
        };
        let mut parts = f.committed.iter().chain(f.provisional.values());
        let Some(first) = parts.next() else {
            return;
        };
        let mut v = *first;
        for p in parts {
            v.merge(p);
        }
        // Intraday stamps are the bucket start, independent of the data: skip the lookup on the
        // per-tick hot path.
        if !self.timeframe.is_intraday() {
            // `committed` starts with the first base bar; provisional slots are keyed by time.
            let earliest = match (f.committed.as_ref(), f.provisional.keys().next()) {
                (Some(c), Some(p)) => c.time.min(*p),
                (Some(c), None) => c.time,
                (None, Some(p)) => *p,
                (None, None) => f.first_data,
            };
            if earliest != f.first_data && f.bucket.contains(earliest) {
                f.first_data = earliest;
                f.stamp = locate_guarded(
                    &self.schedule,
                    self.timeframe,
                    self.mode,
                    earliest,
                    Want::Stamp,
                    &mut self.cache,
                )
                .stamp;
            }
        }
        v.time = f.stamp;
        f.view = v;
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
        let bucket_end = f.bucket.end;
        self.rebuild_view();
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
        // Bound memory: fold the oldest slots into the committed part as if their base bars had
        // arrived. Base bars for those slots are then ignored (like any base bar not newer than
        // the last one), so volume is still never double counted.
        while f.provisional.len() > MAX_PROVISIONAL_SLOTS {
            let Some((t, oldest)) = f.provisional.pop_first() else {
                break;
            };
            match &mut f.committed {
                Some(c) => c.merge(&oldest),
                None => f.committed = Some(oldest),
            }
            f.last_base = Some(t);
        }
        self.rebuild_view();
        BarUpdate {
            closed,
            forming: self.forming_bar(),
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
        // Trading week Saturday 06-13 .. Friday 06-19: Saturday's day start (Friday 17:00 CDT)
        // to the next Saturday's (Friday 06-19 17:00 CDT).
        assert_eq!(w.start, utc(2026, 6, 12, 22, 0, 0));
        assert_eq!(w.end, utc(2026, 6, 19, 22, 0, 0));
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
        // `bucket_for` (and stamp like `bar_time` of each bucket's first bar) in both modes, including across DST changes (New York and Lord Howe's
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
                                first.time = bar_time(s, tf, mode, b.time);
                                assert!(k.start <= first.time && first.time <= b.time);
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
    fn provisional_ticks_without_base_bars_are_bounded() {
        // A daily bar fed only ticks, one per 5s slot, for six hours.
        let mut agg = BarAggregator::new(stocks(), Timeframe::Day1, SessionMode::Extended);
        let t0 = utc(2026, 6, 16, 13, 30, 0);
        let n = 6 * 720;
        for k in 0..n {
            let price = 100.0 + (k % 50) as f64 * 0.1;
            agg.push_tick(t0 + secs(5 * k), price, 1.0);
        }
        let f = agg.forming.as_ref().unwrap();
        assert_eq!(f.provisional.len(), MAX_PROVISIONAL_SLOTS);
        let v = agg.forming().copied().unwrap();
        // Nothing lost: every tick is in the bar exactly once.
        assert_eq!(v.volume, n as f64);
        assert_eq!(v.open, 100.0);
        assert_eq!(v.low, 100.0);
        assert!((v.high - 104.9).abs() < 1e-9);
        // The stamp still comes from the first data (the 04:00 EDT session start).
        assert_eq!(v.time, utc(2026, 6, 16, 8, 0, 0));
        // A late base bar for a folded slot is ignored (no double counting) ...
        let u = agg.push_bar(&bar5(t0, 1.0, 1.0, 1.0, 1.0, 1000.0));
        assert!(!u.changed);
        assert_eq!(agg.forming().unwrap().volume, n as f64);
        // ... while one for a still-provisional slot replaces the provisional ticks of its own
        // and earlier slots, as usual.
        let last_slot = t0 + secs(5 * (n - 1));
        let u = agg.push_bar(&bar5(last_slot, 104.0, 104.0, 104.0, 104.0, 3.0));
        assert!(u.changed);
        let expected = (n - MAX_PROVISIONAL_SLOTS as i64) as f64 + 3.0;
        assert_eq!(agg.forming().unwrap().volume, expected);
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

    #[test]
    fn cached_local_to_utc_matches_full_conversion() {
        // Zones with DST (incl. Lord Howe's 30-minute shift, southern-hemisphere transitions and
        // a skipped calendar day in Apia), and without.
        let zones = [
            "America/New_York",
            "America/Chicago",
            "Europe/London",
            "Australia/Lord_Howe",
            "Pacific/Apia",
            "Asia/Tokyo",
            "UTC",
        ];
        // Local times inside DST gaps and folds as well as ordinary ones.
        let times = [
            DayTime::new(-1, 17, 0),
            DayTime::new(0, 0, 0),
            DayTime::new(0, 1, 30),
            DayTime::new(0, 2, 0),
            DayTime::new(0, 2, 15),
            DayTime::new(0, 2, 30),
            DayTime::new(0, 3, 0),
            DayTime::new(0, 9, 30),
            DayTime::new(0, 23, 59),
            DayTime::new(1, 0, 0),
        ];
        let template = SessionSchedule::always_open().template().clone();
        for name in zones {
            let sched = SessionSchedule::new(name, tz(name), template.clone()).unwrap();
            let mut conv = LocalToUtc::default();
            // Forward and backward through each day, so the cached range is sometimes the one
            // after a transition when converting a local time in its gap or fold.
            let mut check = |date: Date| {
                for at in times.iter().chain(times.iter().rev()).copied() {
                    assert_eq!(
                        conv.convert(&sched, date, at),
                        sched.local_to_utc(date, at),
                        "{name} {date} {at:?}"
                    );
                }
            };
            // Every day of a few years (sorted, as in resampling), then jumps back and forth.
            let first = Date::new(2010, 1, 1).unwrap();
            for i in 0..3 * 366 {
                check(add_days(first, i));
            }
            for i in 0..400 {
                check(add_days(first, (i * 7919) % 6000 - 1000));
            }
            // Extremes of jiff's range.
            for d in [
                Date::MIN,
                add_days(Date::MIN, 3),
                Date::MAX,
                add_days(Date::MAX, -3),
            ] {
                check(d);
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

    fn ext_stamp(s: &SessionSchedule, tf: Timeframe, first: Timestamp) -> Timestamp {
        bar_time(s, tf, SessionMode::Extended, first)
    }

    fn rth_stamp(s: &SessionSchedule, tf: Timeframe, first: Timestamp) -> Timestamp {
        bar_time(s, tf, SessionMode::Regular, first)
    }

    /// Resamples `bars` (1-minute) into `tf` and returns `(stamp, volume)` per bar.
    fn stamps_of(
        s: &SessionSchedule,
        bars: &[Bar],
        tf: Timeframe,
        mode: SessionMode,
    ) -> Vec<(Timestamp, f64)> {
        resample(bars, Timeframe::Min1, tf, s, mode)
            .unwrap()
            .iter()
            .map(|b| (b.time, b.volume))
            .collect()
    }

    /// One 1-minute bar of volume 1 at each of `times`.
    fn minute_bars(times: &[Timestamp]) -> Vec<Bar> {
        times
            .iter()
            .map(|&t| bar5(t, 1.0, 2.0, 0.5, 1.5, 1.0))
            .collect()
    }

    #[test]
    fn long_buckets_partition_by_trading_date_only() {
        // Presidents' Day week 2026 (EST, UTC-5) with Monday closed: the weekly bucket is still
        // the whole trading week (Saturday-Friday) of trading dates, Saturday 02-14 04:00 to
        // Saturday 02-21 04:00, in both modes; the weekend before the Monday belongs to it.
        let s = stocks_presidents_day();
        let week = (utc(2026, 2, 14, 9, 0, 0), utc(2026, 2, 21, 9, 0, 0));
        for t in [
            utc(2026, 2, 14, 15, 0, 0), // Saturday
            utc(2026, 2, 15, 15, 0, 0), // Sunday
            utc(2026, 2, 16, 15, 0, 0), // closed Monday
            utc(2026, 2, 17, 9, 0, 0),
            utc(2026, 2, 18, 15, 0, 0),
            utc(2026, 2, 20, 23, 0, 0), // Friday after-hours
        ] {
            assert_eq!(ext(&s, Timeframe::Week1, t), week, "{t}");
            assert_eq!(rth(&s, Timeframe::Week1, t), week, "{t}");
        }
        // The following weekend starts the next week.
        assert_eq!(
            ext(&s, Timeframe::Week1, utc(2026, 2, 22, 12, 0, 0)).0,
            utc(2026, 2, 21, 9, 0, 0)
        );
        // Daily RTH buckets cover the whole trading date (pre-market included).
        let eq = SessionSchedule::us_equities();
        let day = (utc(2026, 6, 16, 8, 0, 0), utc(2026, 6, 17, 8, 0, 0));
        assert_eq!(rth(&eq, Timeframe::Day1, utc(2026, 6, 16, 12, 0, 0)), day);
        assert_eq!(rth(&eq, Timeframe::Day1, utc(2026, 6, 16, 15, 0, 0)), day);
        // Months: CME's 2026-06-30 18:00 CDT session belongs to July 1.
        let cme = SessionSchedule::cme_equity_futures();
        assert_eq!(
            ext(&cme, Timeframe::Month1, utc(2026, 6, 30, 23, 0, 0)),
            (utc(2026, 6, 30, 22, 0, 0), utc(2026, 7, 31, 22, 0, 0))
        );
    }

    #[test]
    fn week_after_monday_holiday_without_data_starts_tuesday() {
        // Presidents' Day week: no Monday data, so the week starts with Tuesday's session.
        let s = stocks_presidents_day();
        let tue_ext = utc(2026, 2, 17, 9, 0, 0); // 04:00 EST
        let tue_rth = utc(2026, 2, 17, 14, 30, 0); // 09:30 EST
        assert_eq!(ext_stamp(&s, Timeframe::Week1, tue_ext), tue_ext);
        assert_eq!(rth_stamp(&s, Timeframe::Week1, tue_rth), tue_rth);
        // First data later in Tuesday's session still stamps the session start.
        let tue_noon = utc(2026, 2, 17, 17, 0, 0);
        assert_eq!(ext_stamp(&s, Timeframe::Week1, tue_noon), tue_ext);
        assert_eq!(rth_stamp(&s, Timeframe::Week1, tue_noon), tue_rth);
        // Calendar daily bars resample into weeks stamped Monday, Tuesday, Monday.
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
                (tue_ext, 4.0),
                (utc(2026, 2, 23, 9, 0, 0), 5.0),
            ]
        );
        // CME with Monday 2026-02-16 closed: Tuesday's session opens Monday 17:00 CST (RTH
        // Tuesday 08:30 CST).
        let cme = cme_presidents_day();
        assert_eq!(
            ext_stamp(&cme, Timeframe::Week1, utc(2026, 2, 17, 15, 0, 0)),
            utc(2026, 2, 16, 23, 0, 0)
        );
        assert_eq!(
            rth_stamp(&cme, Timeframe::Week1, utc(2026, 2, 17, 15, 0, 0)),
            utc(2026, 2, 17, 14, 30, 0)
        );
    }

    #[test]
    fn data_on_a_closed_day_starts_its_period() {
        // IB says Presidents' Day is closed, but bars exist on it: the week (and the day) start
        // at Monday's trading-day start in extended mode.
        let s = stocks_presidents_day();
        let mon_start = utc(2026, 2, 16, 9, 0, 0); // 04:00 EST
        let mon_10 = utc(2026, 2, 16, 15, 0, 0); // 10:00 EST
        let mon_8 = utc(2026, 2, 16, 13, 0, 0); // 08:00 EST
        for tf in [Timeframe::Day1, Timeframe::Week1, Timeframe::Month1] {
            assert_eq!(ext_stamp(&s, tf, mon_10), mon_start, "{tf}");
            assert_eq!(ext_stamp(&s, tf, mon_8), mon_start, "{tf}");
            // RTH: the template's 09:30 open of that date, but never after the data.
            assert_eq!(
                rth_stamp(&s, tf, mon_10),
                utc(2026, 2, 16, 14, 30, 0),
                "{tf}"
            );
            assert_eq!(rth_stamp(&s, tf, mon_8), mon_8, "{tf}");
        }
        let bars = minute_bars(&[
            mon_10,
            utc(2026, 2, 17, 15, 0, 0),
            utc(2026, 2, 18, 15, 0, 0),
        ]);
        assert_eq!(
            stamps_of(&s, &bars, Timeframe::Week1, SessionMode::Extended),
            [(mon_start, 3.0)]
        );
        // The CME schedule with the Monday closed: data in the Sunday evening (Monday's trading
        // date) stamps the template day start, Sunday 17:00 CST.
        let cme = cme_presidents_day();
        assert_eq!(
            ext_stamp(&cme, Timeframe::Week1, utc(2026, 2, 16, 1, 0, 0)),
            utc(2026, 2, 15, 23, 0, 0)
        );
    }

    #[test]
    fn cme_week_starts_sunday_evening_when_it_has_data() {
        let cme = SessionSchedule::cme_equity_futures();
        // Week of Monday 2026-06-15 (CDT, UTC-5): Sunday 17:00 CDT = 18:00 EDT = 22:00 UTC.
        let sunday_open = utc(2026, 6, 14, 22, 0, 0);
        let bars = minute_bars(&[
            sunday_open,
            utc(2026, 6, 15, 14, 0, 0),
            utc(2026, 6, 16, 14, 0, 0),
        ]);
        assert_eq!(
            stamps_of(&cme, &bars, Timeframe::Week1, SessionMode::Extended),
            [(sunday_open, 3.0)]
        );
        // RTH series: Monday 08:30 CDT.
        let rth_bars = minute_bars(&[utc(2026, 6, 15, 14, 0, 0), utc(2026, 6, 16, 14, 0, 0)]);
        assert_eq!(
            stamps_of(&cme, &rth_bars, Timeframe::Week1, SessionMode::Regular),
            [(utc(2026, 6, 15, 13, 30, 0), 2.0)]
        );
        // Data starting Monday morning is still inside the session that opened Sunday evening.
        assert_eq!(
            ext_stamp(&cme, Timeframe::Week1, utc(2026, 6, 15, 7, 0, 0)),
            sunday_open
        );
        // The weekly bucket ends at Friday 17:00 CDT (the start of Saturday's trading date),
        // right after the Friday close; the next week's data starts Sunday 17:00 CDT.
        assert_eq!(
            ext(&cme, Timeframe::Week1, sunday_open).1,
            utc(2026, 6, 19, 22, 0, 0)
        );
    }

    #[test]
    fn month_starting_sunday_with_cme_evening_data_is_stamped_sunday() {
        // March 2026 starts on Sunday; CME's Sunday 17:00 CST (= 18:00 EST = 23:00 UTC) session
        // belongs to Monday March 2, so it opens March.
        let cme = SessionSchedule::cme_equity_futures();
        let sunday_open = utc(2026, 3, 1, 23, 0, 0);
        let bars = minute_bars(&[
            utc(2026, 2, 27, 15, 0, 0), // Friday Feb 27: February
            sunday_open,
            utc(2026, 3, 2, 15, 0, 0),
        ]);
        assert_eq!(
            stamps_of(&cme, &bars, Timeframe::Month1, SessionMode::Extended),
            [(utc(2026, 2, 26, 23, 0, 0), 1.0), (sunday_open, 2.0)]
        );
        // The monthly bucket starts at the template day start of March 1 (Saturday 17:00 CST).
        assert_eq!(
            ext(&cme, Timeframe::Month1, sunday_open),
            (utc(2026, 2, 28, 23, 0, 0), utc(2026, 3, 31, 22, 0, 0))
        );
        // RTH: Monday March 2, 08:30 CST.
        assert_eq!(
            rth_stamp(&cme, Timeframe::Month1, utc(2026, 3, 2, 15, 0, 0)),
            utc(2026, 3, 2, 14, 30, 0)
        );
    }

    #[test]
    fn month_starting_saturday_starts_at_first_trading_day() {
        // August 2026 starts on Saturday; the first stock data is Monday August 3 (EDT).
        let s = SessionSchedule::us_equities();
        let mon = utc(2026, 8, 3, 8, 0, 0); // 04:00 EDT
        assert_eq!(ext_stamp(&s, Timeframe::Month1, mon), mon);
        assert_eq!(
            ext_stamp(&s, Timeframe::Month1, utc(2026, 8, 3, 15, 0, 0)),
            mon
        );
        assert_eq!(
            rth_stamp(&s, Timeframe::Month1, utc(2026, 8, 3, 15, 0, 0)),
            utc(2026, 8, 3, 13, 30, 0)
        );
        // A month whose first data is mid-month (e.g. a new listing) starts there.
        assert_eq!(
            ext_stamp(&s, Timeframe::Month1, utc(2026, 8, 19, 15, 0, 0)),
            utc(2026, 8, 19, 8, 0, 0)
        );
        // Stock data on Saturday August 1 (outside any session) starts the month at that day's
        // trading-day start (Saturday 04:00 EDT).
        assert_eq!(
            ext_stamp(&s, Timeframe::Month1, utc(2026, 8, 1, 14, 0, 0)),
            utc(2026, 8, 1, 8, 0, 0)
        );
    }

    #[test]
    fn weekend_data_starts_its_period_in_a_24x7_schedule() {
        let s = SessionSchedule::always_open();
        // Weekend data starts the week of the following Monday: data from Saturday 2026-06-20
        // through Friday 06-26 is one week stamped Saturday 00:00 UTC; Saturday 06-27 starts the
        // next one.
        let sat = utc(2026, 6, 20, 0, 0, 0);
        let bars = minute_bars(&[
            utc(2026, 6, 19, 23, 59, 0), // Friday: previous week
            utc(2026, 6, 20, 13, 37, 0),
            utc(2026, 6, 21, 1, 0, 0),
            utc(2026, 6, 22, 12, 0, 0),
            utc(2026, 6, 26, 23, 59, 0),
            utc(2026, 6, 27, 0, 0, 0),
        ]);
        for mode in [SessionMode::Extended, SessionMode::Regular] {
            assert_eq!(
                stamps_of(&s, &bars, Timeframe::Week1, mode),
                [
                    (utc(2026, 6, 19, 0, 0, 0), 1.0),
                    (sat, 4.0),
                    (utc(2026, 6, 27, 0, 0, 0), 1.0)
                ]
            );
            assert_eq!(
                bucket_for(&s, Timeframe::Week1, mode, utc(2026, 6, 24, 0, 0, 0)),
                Bucket {
                    start: sat,
                    end: utc(2026, 6, 27, 0, 0, 0)
                }
            );
        }
        // Without weekend data the week starts at its first weekday data (Monday 00:00).
        let weekdays = minute_bars(&[utc(2026, 6, 22, 9, 0, 0), utc(2026, 6, 23, 9, 0, 0)]);
        assert_eq!(
            stamps_of(&s, &weekdays, Timeframe::Week1, SessionMode::Extended),
            [(utc(2026, 6, 22, 0, 0, 0), 2.0)]
        );
        // November 2026 starts on Sunday: Sunday data stamps the month at November 1 00:00.
        assert_eq!(
            ext_stamp(&s, Timeframe::Month1, utc(2026, 11, 1, 5, 0, 0)),
            utc(2026, 11, 1, 0, 0, 0)
        );
        // Stocks: Saturday data (no session) starts the week of the following Monday, stamped at
        // Saturday's trading-day start (04:00 EDT); Sunday and Monday data join it.
        let eq = SessionSchedule::us_equities();
        let bars = minute_bars(&[
            utc(2026, 6, 19, 15, 0, 0), // Friday: previous week (stamped Monday 06-15 04:00)
            utc(2026, 6, 20, 15, 0, 0),
            utc(2026, 6, 21, 15, 0, 0),
            utc(2026, 6, 22, 15, 0, 0),
        ]);
        assert_eq!(
            stamps_of(&eq, &bars, Timeframe::Week1, SessionMode::Extended),
            [
                (utc(2026, 6, 19, 8, 0, 0), 1.0),
                (utc(2026, 6, 20, 8, 0, 0), 3.0)
            ]
        );
        // RTH: Saturday 11:00 has no regular span; the template 09:30 open of that Saturday.
        assert_eq!(
            stamps_of(&eq, &bars[1..], Timeframe::Week1, SessionMode::Regular),
            [(utc(2026, 6, 20, 13, 30, 0), 3.0)]
        );
        // The stock week bucket: Saturday 04:00 to the next Saturday 04:00 EDT.
        assert_eq!(
            ext(&eq, Timeframe::Week1, utc(2026, 6, 22, 15, 0, 0)),
            (utc(2026, 6, 20, 8, 0, 0), utc(2026, 6, 27, 8, 0, 0))
        );
    }

    #[test]
    fn day_without_data_never_starts_a_period() {
        // Thanksgiving week 2026 (Thursday closed): data only Wednesday and Friday.
        let s = stocks_with_early_close();
        let bars = minute_bars(&[utc(2026, 11, 25, 15, 0, 0), utc(2026, 11, 27, 15, 0, 0)]);
        assert_eq!(
            stamps_of(&s, &bars, Timeframe::Week1, SessionMode::Extended),
            [(utc(2026, 11, 25, 9, 0, 0), 2.0)]
        );
        assert_eq!(
            stamps_of(&s, &bars, Timeframe::Week1, SessionMode::Regular),
            [(utc(2026, 11, 25, 14, 30, 0), 2.0)]
        );
        // Daily: one bar per date with data, none for the holiday.
        assert_eq!(
            stamps_of(&s, &bars, Timeframe::Day1, SessionMode::Regular),
            [
                (utc(2026, 11, 25, 14, 30, 0), 1.0),
                (utc(2026, 11, 27, 14, 30, 0), 1.0)
            ]
        );
    }

    #[test]
    fn rth_stamp_of_data_outside_regular_hours_is_clamped() {
        let s = SessionSchedule::us_equities();
        // Pre-market 08:00 EDT as the first data of an RTH daily bar: the RTH open (09:30) would
        // be after the data, so the stamp is the data time itself.
        let pre = utc(2026, 6, 16, 12, 0, 0);
        assert_eq!(rth_stamp(&s, Timeframe::Day1, pre), pre);
        // After-hours 17:00 EDT: the date's RTH open.
        assert_eq!(
            rth_stamp(&s, Timeframe::Day1, utc(2026, 6, 16, 21, 0, 0)),
            utc(2026, 6, 16, 13, 30, 0)
        );
        // Early close (IB liquid hours): data after 13:00 EST stamps the 09:30 open.
        let ec = stocks_with_early_close();
        assert_eq!(
            rth_stamp(&ec, Timeframe::Day1, utc(2026, 11, 27, 19, 0, 0)),
            utc(2026, 11, 27, 14, 30, 0)
        );
        // Extended mode: after-hours data outside the 04:00-20:00 span stamps the day start.
        assert_eq!(
            ext_stamp(&s, Timeframe::Day1, utc(2026, 6, 17, 1, 0, 0)),
            utc(2026, 6, 16, 8, 0, 0)
        );
    }

    #[test]
    fn long_stamps_are_bounded_and_idempotent() {
        let tmpl = SessionSchedule::always_open().template().clone();
        let schedules = [
            SessionSchedule::us_equities(),
            SessionSchedule::us_index(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::nymex_futures(),
            SessionSchedule::new("ny24", tz("America/New_York"), tmpl).unwrap(),
            ny_rth_overnight(),
            stocks_with_early_close(),
            stocks_presidents_day(),
            cme_presidents_day(),
        ];
        for (s, mode) in schedules
            .iter()
            .flat_map(|s| [SessionMode::Extended, SessionMode::Regular].map(|m| (s, m)))
        {
            for (from, to) in [
                (utc(2026, 2, 13, 0, 0, 0), utc(2026, 2, 19, 0, 0, 0)),
                (utc(2026, 3, 6, 0, 0, 0), utc(2026, 3, 10, 0, 0, 0)),
                (utc(2026, 10, 30, 0, 0, 0), utc(2026, 11, 3, 0, 0, 0)),
                (utc(2026, 11, 25, 0, 0, 0), utc(2026, 11, 30, 0, 0, 0)),
            ] {
                let mut t = from;
                while t < to {
                    for tf in Timeframe::ALL {
                        let b = bucket_for(s, tf, mode, t);
                        let st = bar_time(s, tf, mode, t);
                        let ctx = || format!("{} {mode:?} {tf} {t}", s.name());
                        assert!(b.start <= st && st <= t, "{}: {st} {b:?}", ctx());
                        assert_eq!(bar_time(s, tf, mode, st), st, "{}", ctx());
                        if tf.is_intraday() {
                            assert_eq!(st, b.start, "{}", ctx());
                        } else {
                            // A daily bar's stamp leads to the same weekly/monthly stamp.
                            let d = bar_time(s, Timeframe::Day1, mode, t);
                            assert_eq!(bar_time(s, tf, mode, d), st, "{}", ctx());
                        }
                    }
                    t += mins(13);
                }
            }
        }
    }

    #[test]
    fn extended_stamp_matches_trading_span_search() {
        // The template fast path must equal a plain search of `trading_spans`, including across
        // DST changes and with schedules whose spans do not start at the day start.
        let tmpl = SessionSchedule::always_open().template().clone();
        let mut split = SessionSchedule::us_equities().template().clone();
        split.trading = vec![
            crate::session::LocalSpan::new(
                crate::session::DayTime::new(0, 4, 30),
                crate::session::DayTime::new(0, 11, 0),
            ),
            crate::session::LocalSpan::new(
                crate::session::DayTime::new(0, 12, 0),
                crate::session::DayTime::new(0, 20, 0),
            ),
        ];
        let schedules = [
            SessionSchedule::us_equities(),
            SessionSchedule::us_index(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::new("lh24", tz("Australia/Lord_Howe"), tmpl).unwrap(),
            SessionSchedule::new("split", tz("America/New_York"), split).unwrap(),
            ny_rth_overnight(),
            stocks_with_early_close(),
        ];
        for s in &schedules {
            for (from, to) in [
                (utc(2026, 3, 6, 0, 0, 0), utc(2026, 3, 10, 0, 0, 0)),
                (utc(2026, 4, 3, 0, 0, 0), utc(2026, 4, 6, 0, 0, 0)),
                (utc(2026, 10, 2, 0, 0, 0), utc(2026, 10, 5, 0, 0, 0)),
                (utc(2026, 10, 30, 0, 0, 0), utc(2026, 11, 3, 0, 0, 0)),
                (utc(2026, 11, 25, 0, 0, 0), utc(2026, 11, 29, 0, 0, 0)),
            ] {
                let mut t = from;
                while t < to {
                    let date = s.trading_date(t);
                    let reference = s
                        .trading_spans(date)
                        .iter()
                        .find(|sp| sp.contains(t))
                        .map_or_else(|| s.day_start_utc(date), |sp| sp.start);
                    let b = bucket_for(s, Timeframe::Day1, SessionMode::Extended, t);
                    assert_eq!(
                        ext_stamp(s, Timeframe::Day1, t),
                        reference.max(b.start).min(t),
                        "{} {t}",
                        s.name()
                    );
                    t += mins(10);
                }
            }
        }
    }

    #[test]
    fn daily_bars_resample_into_the_same_long_bars_as_minutes() {
        // Minute data -> weekly/monthly must equal minute -> daily -> weekly/monthly, including
        // weekend and holiday data and CME's Sunday evening.
        for (sched, mode) in [
            (stocks_presidents_day(), SessionMode::Extended),
            (stocks_presidents_day(), SessionMode::Regular),
            (cme_presidents_day(), SessionMode::Extended),
            (cme_presidents_day(), SessionMode::Regular),
            (SessionSchedule::always_open(), SessionMode::Extended),
        ] {
            // Every 37 minutes from Feb 10 to Mar 10: covers weekends, the holiday and Mar 1.
            let mut bars = Vec::new();
            let mut t = utc(2026, 2, 10, 0, 0, 0);
            while t < utc(2026, 3, 10, 0, 0, 0) {
                bars.push(bar5(t, 1.0, 2.0, 0.5, 1.5, 1.0));
                t += mins(37);
            }
            let daily = resample(&bars, Timeframe::Min1, Timeframe::Day1, &sched, mode).unwrap();
            for tf in [Timeframe::Week1, Timeframe::Month1] {
                let direct = resample(&bars, Timeframe::Min1, tf, &sched, mode).unwrap();
                let via_daily = resample(&daily, Timeframe::Day1, tf, &sched, mode).unwrap();
                assert_eq!(direct, via_daily, "{} {mode:?} {tf}", sched.name());
            }
        }
    }

    #[test]
    fn live_long_bar_stamp_follows_earliest_data() {
        let s = stocks();
        // Daily extended bar, Tuesday 2026-06-16 (EDT). The first tick is at 10:00:02.
        let mut agg = BarAggregator::new(s.clone(), Timeframe::Day1, SessionMode::Extended);
        let u = agg.push_tick(utc(2026, 6, 16, 14, 0, 2), 100.0, 1.0);
        assert_eq!(u.forming.unwrap().time, utc(2026, 6, 16, 8, 0, 0));
        // RTH daily: the first data is a tick at 09:45, stamped 09:30.
        let mut rth = BarAggregator::new(s.clone(), Timeframe::Day1, SessionMode::Regular);
        rth.push_tick(utc(2026, 6, 16, 13, 45, 2), 100.0, 1.0);
        assert_eq!(rth.forming().unwrap().time, utc(2026, 6, 16, 13, 30, 0));
        // An earlier pre-market tick arrives late (out of order): the stamp moves earlier.
        let u = rth.push_tick(utc(2026, 6, 16, 13, 10, 1), 99.0, 1.0);
        assert!(u.changed);
        assert_eq!(u.forming.unwrap().time, utc(2026, 6, 16, 13, 10, 0));
        // Weekly extended: Wednesday data first, then (out of order) Monday data of the same
        // week -> the stamp moves from Wednesday 04:00 to Monday 04:00.
        let mut wk = BarAggregator::new(s.clone(), Timeframe::Week1, SessionMode::Extended);
        wk.push_tick(utc(2026, 6, 17, 15, 0, 0), 100.0, 1.0);
        assert_eq!(wk.forming().unwrap().time, utc(2026, 6, 17, 8, 0, 0));
        wk.push_tick(utc(2026, 6, 15, 15, 0, 0), 101.0, 1.0);
        assert_eq!(wk.forming().unwrap().time, utc(2026, 6, 15, 8, 0, 0));
        // A base bar supersedes the ticks of its own and earlier slots (here Monday's tick), so
        // the earliest data is now the base bar on Tuesday.
        let u = wk.push_bar(&bar5(utc(2026, 6, 16, 15, 0, 0), 1.0, 1.0, 1.0, 1.0, 1.0));
        assert_eq!(u.forming.unwrap().time, utc(2026, 6, 16, 8, 0, 0));
        // Older base bars are ignored and cannot move the stamp.
        let u = wk.push_bar(&bar5(utc(2026, 6, 15, 15, 0, 0), 1.0, 1.0, 1.0, 1.0, 1.0));
        assert!(!u.changed);
        assert_eq!(wk.forming().unwrap().time, utc(2026, 6, 16, 8, 0, 0));
        // Intraday stamps never move: they are the bucket start.
        let mut h1 = BarAggregator::new(s, Timeframe::Hour1, SessionMode::Extended);
        h1.push_tick(utc(2026, 6, 16, 14, 30, 0), 1.0, 1.0);
        h1.push_tick(utc(2026, 6, 16, 14, 10, 0), 1.0, 1.0);
        assert_eq!(h1.forming().unwrap().time, utc(2026, 6, 16, 14, 0, 0));
    }

    #[test]
    fn live_long_bars_match_resample_with_weekend_and_holiday_data() {
        // Sparse 1-minute bars around the clock (weekends and the closed Monday included),
        // fed live as bars and as ticks; both must agree with resample.
        for sched in [
            stocks_presidents_day(),
            cme_presidents_day(),
            SessionSchedule::always_open(),
        ] {
            let sched = Arc::new(sched);
            let mut bars = Vec::new();
            let mut t = utc(2026, 2, 12, 0, 0, 0);
            let mut i = 0u64;
            while t < utc(2026, 3, 4, 0, 0, 0) {
                let p = 100.0 + ((i * 7) % 13) as f64 * 0.1;
                bars.push(bar5(t, p, p + 0.3, p - 0.2, p + 0.1, (i % 5) as f64));
                i += 1;
                t += mins(53);
            }
            for mode in [SessionMode::Extended, SessionMode::Regular] {
                for tf in [Timeframe::Day1, Timeframe::Week1, Timeframe::Month1] {
                    let batch = resample(&bars, Timeframe::Min1, tf, &sched, mode).unwrap();
                    let mut agg = BarAggregator::new(sched.clone(), tf, mode);
                    let mut live = Vec::new();
                    for b in &bars {
                        live.extend(agg.push_bar(b).closed);
                    }
                    live.extend(agg.forming().copied());
                    assert_eq!(batch, live, "{} {mode:?} {tf}", sched.name());
                    // Ticks (one per bar, at the bar time): same stamps and grouping.
                    let mut agg = BarAggregator::new(sched.clone(), tf, mode);
                    let mut ticked = Vec::new();
                    for b in &bars {
                        ticked.extend(agg.push_tick(b.time, b.close, b.volume).closed);
                    }
                    ticked.extend(agg.forming().copied());
                    let stamps = |v: &[Bar]| v.iter().map(|b| b.time).collect::<Vec<_>>();
                    assert_eq!(
                        stamps(&batch),
                        stamps(&ticked),
                        "{} {mode:?} {tf}",
                        sched.name()
                    );
                }
            }
        }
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
    fn rth_daily_and_longer_bars_are_stamped_at_regular_open() {
        let s = SessionSchedule::us_equities();
        let t = utc(2026, 6, 16, 15, 0, 0); // Tuesday 11:00 EDT
                                            // Daily: stamped 09:30 EDT; the bucket is the whole trading date (04:00 to Wednesday
                                            // 04:00 EDT).
        assert_eq!(
            rth_stamp(&s, Timeframe::Day1, t),
            utc(2026, 6, 16, 13, 30, 0)
        );
        assert_eq!(
            rth(&s, Timeframe::Day1, t),
            (utc(2026, 6, 16, 8, 0, 0), utc(2026, 6, 17, 8, 0, 0))
        );
        // Weekly: Monday 09:30; monthly: June 1 (a Monday) 09:30, when the data starts there.
        let mon = utc(2026, 6, 15, 13, 30, 0);
        assert_eq!(rth_stamp(&s, Timeframe::Week1, mon), mon);
        let june1 = utc(2026, 6, 1, 13, 30, 0);
        assert_eq!(rth_stamp(&s, Timeframe::Month1, june1), june1);
        // Thanksgiving week with Thursday closed and Monday data: Monday 09:30 EST.
        let ec = stocks_with_early_close();
        let mon = utc(2026, 11, 23, 14, 30, 0);
        assert_eq!(rth_stamp(&ec, Timeframe::Week1, mon), mon);
        assert_eq!(
            ext_stamp(&ec, Timeframe::Week1, utc(2026, 11, 23, 9, 0, 0)),
            utc(2026, 11, 23, 9, 0, 0)
        );
        // CME futures: the RTH daily bar starts 08:30 CT on the trading date, not 17:00 the
        // evening before.
        let cme = SessionSchedule::cme_equity_futures();
        assert_eq!(
            rth_stamp(&cme, Timeframe::Day1, utc(2026, 6, 15, 15, 0, 0)),
            utc(2026, 6, 15, 13, 30, 0)
        );
        // The 24x7 schedule (RTH = whole day) is unchanged by the mode.
        let all = SessionSchedule::always_open();
        assert_eq!(
            bucket_for(&all, Timeframe::Day1, SessionMode::Regular, t),
            bucket_for(&all, Timeframe::Day1, SessionMode::Extended, t)
        );
        assert_eq!(
            rth_stamp(&all, Timeframe::Day1, t),
            ext_stamp(&all, Timeframe::Day1, t)
        );
        // Extended mode stamps the trading-day start.
        assert_eq!(ext_stamp(&s, Timeframe::Day1, t), utc(2026, 6, 16, 8, 0, 0));
    }

    /// Asserts the daily and weekly stamps of first data `first` in both session modes, through
    /// [`bar_time`], [`resample`] (of 1-minute bars) and the live [`BarAggregator`].
    fn assert_long_stamps(
        s: &SessionSchedule,
        first: Timestamp,
        extended: Timestamp,
        regular: Timestamp,
    ) {
        let shared = Arc::new(s.clone());
        // A second bar later in the same day must not change anything.
        let bars = minute_bars(&[first, first + mins(60)]);
        for (mode, want) in [
            (SessionMode::Extended, extended),
            (SessionMode::Regular, regular),
        ] {
            for tf in [Timeframe::Day1, Timeframe::Week1] {
                let ctx = format!("{} {tf} {mode:?} {first}", s.name());
                assert_eq!(bar_time(s, tf, mode, first), want, "{ctx}");
                assert_eq!(stamps_of(s, &bars, tf, mode), vec![(want, 2.0)], "{ctx}");
                let mut agg = BarAggregator::new(shared.clone(), tf, mode);
                for b in &bars {
                    agg.push_bar(b);
                }
                assert_eq!(agg.forming().map(|b| b.time), Some(want), "{ctx}");
            }
        }
    }

    #[test]
    fn delayed_open_override_day_is_stamped_at_the_actual_open() {
        // Owner's rule: when IB delays a day's open (e.g. an afternoon open after a holiday),
        // daily bars, and weekly bars whose first data is that day, are stamped at the actual
        // (override) open, in both session modes.
        // Stocks, Monday 2026-06-15 (EDT, UTC-4), opening at 13:00 ET instead of 04:00/09:30.
        let mut stocks = SessionSchedule::us_equities();
        stocks
            .apply_ib_hours("20260615:1300-20260615:2000", "20260615:1300-20260615:1600")
            .unwrap();
        let open = utc(2026, 6, 15, 17, 0, 0);
        assert_long_stamps(&stocks, open, open, open);
        assert_long_stamps(&stocks, open + mins(5), open, open);
        // CME, Monday 2026-06-15 (CDT, UTC-5), opening at 12:00 CT instead of Sunday 17:00 CT
        // (RTH 08:30).
        let mut cme = SessionSchedule::cme_equity_futures();
        cme.apply_ib_hours("20260615:1200-20260615:1600", "20260615:1200-20260615:1500")
            .unwrap();
        let open = utc(2026, 6, 15, 17, 0, 0);
        assert_long_stamps(&cme, open, open, open);
        assert_long_stamps(&cme, open + mins(10), open, open);
    }

    #[test]
    fn early_close_override_day_is_stamped_at_the_normal_start() {
        // Black Friday 2026-11-27 (EST, UTC-5), RTH closes 13:00, extended hours 17:00: the open
        // is unchanged, so the stamps are the normal 04:00 / 09:30 ET.
        let stocks = stocks_with_early_close();
        let (ext, rth) = (utc(2026, 11, 27, 9, 0, 0), utc(2026, 11, 27, 14, 30, 0));
        // First data at 11:00 ET.
        assert_long_stamps(&stocks, utc(2026, 11, 27, 16, 0, 0), ext, rth);
        // First data at 13:30 ET, after the early RTH close: still the normal starts.
        assert_long_stamps(&stocks, utc(2026, 11, 27, 18, 30, 0), ext, rth);
        // CME, Friday 2026-11-27 (CST, UTC-6): normal Thursday 17:00 CT open, early close 12:15.
        let mut cme = SessionSchedule::cme_equity_futures();
        cme.apply_ib_hours("20261126:1700-20261127:1215", "20261127:0830-20261127:1215")
            .unwrap();
        let (ext, rth) = (utc(2026, 11, 26, 23, 0, 0), utc(2026, 11, 27, 14, 30, 0));
        // First data at 10:00 CT.
        assert_long_stamps(&cme, utc(2026, 11, 27, 16, 0, 0), ext, rth);
        // Extended only: first data at 02:00 CT is still the Thursday-evening session.
        assert_eq!(
            ext_stamp(&cme, Timeframe::Day1, utc(2026, 11, 27, 8, 0, 0)),
            ext
        );
    }

    #[test]
    fn regular_day_with_late_first_data_is_stamped_at_the_normal_start() {
        // Stocks, Tuesday 2026-06-16 (EDT, UTC-4), first bar at 11:00 ET: 04:00 / 09:30 ET.
        let stocks = SessionSchedule::us_equities();
        assert_long_stamps(
            &stocks,
            utc(2026, 6, 16, 15, 0, 0),
            utc(2026, 6, 16, 8, 0, 0),
            utc(2026, 6, 16, 13, 30, 0),
        );
        // CME, Tuesday 2026-06-16 (CDT, UTC-5), first data at 11:00 CT: the Monday 17:00 CT
        // session start (extended) and the 08:30 CT RTH open.
        let cme = SessionSchedule::cme_equity_futures();
        assert_long_stamps(
            &cme,
            utc(2026, 6, 16, 16, 0, 0),
            utc(2026, 6, 15, 22, 0, 0),
            utc(2026, 6, 16, 13, 30, 0),
        );
        // Extended, first data at 02:00 CT: also the Monday 17:00 CT session start.
        for tf in [Timeframe::Day1, Timeframe::Week1] {
            assert_eq!(
                ext_stamp(&cme, tf, utc(2026, 6, 16, 7, 0, 0)),
                utc(2026, 6, 15, 22, 0, 0)
            );
        }
    }

    #[test]
    fn early_open_override_day_is_stamped_at_the_actual_open() {
        // Stocks RTH opening at 09:00 ET instead of 09:30 on Wednesday 2026-06-17 (EDT).
        let mut stocks = SessionSchedule::us_equities();
        stocks
            .apply_ib_hours("20260617:0400-20260617:2000", "20260617:0900-20260617:1600")
            .unwrap();
        let open = utc(2026, 6, 17, 13, 0, 0);
        let rth_stamp_of =
            |t| [Timeframe::Day1, Timeframe::Week1].map(|tf| rth_stamp(&stocks, tf, t));
        assert_eq!(rth_stamp_of(open), [open; 2]);
        assert_eq!(rth_stamp_of(open + mins(10)), [open; 2]);
        // Pre-market data before the early open is not after its stamp.
        let pre = open - mins(10);
        assert_eq!(rth_stamp_of(pre), [pre; 2]);
        // Extended: a template whose trading hours start at 07:00 ET, after the 04:00 day start,
        // with IB opening at 05:00 ET on that date.
        let mut tmpl = SessionSchedule::us_equities().template().clone();
        tmpl.trading = vec![crate::session::LocalSpan::new(
            crate::session::DayTime::new(0, 7, 0),
            crate::session::DayTime::new(0, 20, 0),
        )];
        let mut late = SessionSchedule::new("late", tz("America/New_York"), tmpl).unwrap();
        late.apply_ib_hours("20260617:0500-20260617:2000", "20260617:0930-20260617:1600")
            .unwrap();
        let open = utc(2026, 6, 17, 9, 0, 0);
        for tf in [Timeframe::Day1, Timeframe::Week1] {
            assert_eq!(ext_stamp(&late, tf, open), open);
            assert_eq!(ext_stamp(&late, tf, open + mins(30)), open);
        }
        // Without the override the normal 07:00 open does not contain 05:30, so the stamp falls
        // back to the 04:00 trading-day start.
        let normal =
            SessionSchedule::new("late", tz("America/New_York"), late.template().clone()).unwrap();
        assert_eq!(
            ext_stamp(&normal, Timeframe::Day1, open + mins(30)),
            utc(2026, 6, 17, 8, 0, 0)
        );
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
