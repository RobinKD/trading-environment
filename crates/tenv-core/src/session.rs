//! Exchange trading sessions.
//!
//! A [`SessionSchedule`] answers three questions for an instrument:
//! - which *trading day* a timestamp belongs to ([`SessionSchedule::trading_date`]), e.g. CME
//!   futures trade from 17:00 CT on the previous calendar day,
//! - whether a timestamp is inside trading hours (incl. extended hours) or regular hours
//!   ([`SessionSchedule::is_trading`], [`SessionSchedule::is_regular_hours`]),
//! - the concrete UTC intervals of a given trading day ([`SessionSchedule::trading_day`]).
//!
//! It is data-driven: a [`WeeklyTemplate`] in the exchange's local time zone describes a normal
//! week, and per-date [`DayOverride`]s (holidays, early closes) replace it. IB's
//! `tradingHours`/`liquidHours` strings from contract details can be loaded as overrides with
//! [`SessionSchedule::apply_ib_hours`].
//!
//! The built-in defaults contain no holidays; they are reasonable approximations until IB
//! contract details provide the real calendar.

use std::collections::BTreeMap;

use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::contract::{ContractRef, SecType};
pub(crate) use crate::time::add_days;
use crate::time::{floor_second, parse_yyyymmdd, seconds_of_day, time_zone, SECS_PER_DAY};

/// Maximum accepted length of an IB trading-hours string.
pub const MAX_IB_HOURS_LEN: usize = 32 * 1024;
/// Maximum number of `;`-separated entries in an IB trading-hours string.
pub const MAX_IB_HOURS_ENTRIES: usize = 1024;
/// Maximum length in days of one interval in an IB trading-hours string.
pub const MAX_IB_SPAN_DAYS: i64 = 7;
/// First local calendar year accepted in IB trading-hours intervals (matches
/// [`MIN_SUPPORTED_TIMESTAMP`]).
const IB_MIN_YEAR: i16 = 1900;
/// Last local calendar year accepted in IB trading-hours intervals (matches
/// [`MAX_SUPPORTED_TIMESTAMP`]).
const IB_MAX_YEAR: i16 = 2199;

/// Earliest timestamp (Unix seconds, 1900-01-01T00:00:00Z) that session and aggregation code
/// treats as real market data.
pub const MIN_SUPPORTED_TIMESTAMP: i64 = -2_208_988_800;
/// End (exclusive, Unix seconds, 2200-01-01T00:00:00Z) of the supported timestamp range.
pub const MAX_SUPPORTED_TIMESTAMP: i64 = 7_258_118_400;

/// `true` if `t` lies in the supported range `[1900-01-01, 2200-01-01)` UTC.
///
/// The range is far enough from jiff's representable limits (years -9999..=9999) that time-zone
/// conversion and bucket arithmetic cannot overflow. Inputs outside it (e.g. corrupted
/// timestamps from the TWS socket) are ignored or rejected instead of panicking.
pub fn is_supported_time(t: Timestamp) -> bool {
    (MIN_SUPPORTED_TIMESTAMP..MAX_SUPPORTED_TIMESTAMP).contains(&floor_second(t))
}

/// Clamps `t` into the supported range, so calendar code never overflows.
fn clamp_supported(t: Timestamp) -> Timestamp {
    if is_supported_time(t) {
        return t;
    }
    let s = floor_second(t).clamp(MIN_SUPPORTED_TIMESTAMP, MAX_SUPPORTED_TIMESTAMP - 1);
    Timestamp::from_second(s).unwrap_or(t)
}

/// Which part of the trading day a bar series covers.
///
/// IB's `useRTH` flag: [`Regular`](Self::Regular) series contain only regular-trading-hours data
/// and their intraday bars are aligned to the regular-hours open (see
/// [`crate::aggregate`] for the exact bucket rules).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionMode {
    /// All trading hours including pre- and post-market (IB `useRTH=0`).
    #[default]
    Extended,
    /// Regular trading hours only (IB `useRTH=1`).
    Regular,
}

impl SessionMode {
    /// `Regular` if `regular_hours_only`, else `Extended` (maps protocol flags).
    pub fn from_regular_hours_only(regular_hours_only: bool) -> Self {
        if regular_hours_only {
            SessionMode::Regular
        } else {
            SessionMode::Extended
        }
    }

    /// `true` for [`SessionMode::Regular`].
    pub fn is_regular(self) -> bool {
        self == SessionMode::Regular
    }
}

/// Errors from building or loading session definitions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("trading-day start offset must be -1 or 0 days, got {0}")]
    InvalidDayStart(i8),
    #[error("span {index} is empty or reversed")]
    EmptySpan { index: usize },
    #[error("span {index} lies outside the 24h trading day")]
    SpanOutsideDay { index: usize },
    #[error("spans overlap or are not sorted (span {index})")]
    UnsortedSpans { index: usize },
    #[error("no trading weekday configured")]
    NoTradingDays,
    #[error("IB hours string too long or has too many entries")]
    IbHoursTooLarge,
    #[error("invalid IB hours entry `{0}`")]
    InvalidIbHours(String),
    #[error(transparent)]
    UnknownTimeZone(#[from] crate::time::UnknownTimeZone),
    #[error("time zone has no IANA name (fixed offsets and POSIX rules are not supported)")]
    NotIanaTimeZone,
    #[error("schedule name is empty, too long or contains control characters")]
    InvalidName,
    #[error("too many day overrides (max {MAX_OVERRIDES})")]
    TooManyOverrides,
    #[error("invalid override for {date}: {reason}")]
    InvalidOverride { date: Date, reason: &'static str },
}

/// Maximum length of a schedule name.
pub const MAX_SCHEDULE_NAME_LEN: usize = 128;
/// Maximum number of per-date overrides a deserialized schedule may carry (about 25 years of
/// trading dates).
pub const MAX_OVERRIDES: usize = 10_000;
/// Maximum number of trading or regular spans of one override day.
pub const MAX_OVERRIDE_SPANS: usize = 64;

/// A local wall-clock time relative to a trading date: `day_offset` calendar days from the
/// trading date (−1 = previous day, 0 = same day, 1 = next day) at `time`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DayTime {
    pub day_offset: i8,
    pub time: Time,
}

impl DayTime {
    /// `day_offset` days from the trading date at `hour:minute`. Out-of-range hour/minute values
    /// fall back to midnight.
    pub fn new(day_offset: i8, hour: u32, minute: u32) -> Self {
        Self {
            day_offset,
            time: Self::hm(hour, minute).unwrap_or(Time::midnight()),
        }
    }

    fn hm(hour: u32, minute: u32) -> Option<Time> {
        let h = i8::try_from(hour).ok()?;
        let m = i8::try_from(minute).ok()?;
        Time::new(h, m, 0, 0).ok()
    }

    /// The local wall-clock date and time of this point for trading date `date`.
    pub fn on(self, date: Date) -> DateTime {
        add_days(date, i64::from(self.day_offset)).to_datetime(self.time)
    }

    /// Seconds relative to midnight of the trading date (used for ordering checks).
    fn offset_seconds(self) -> i64 {
        i64::from(self.day_offset) * SECS_PER_DAY + seconds_of_day(self.time)
    }
}

/// A half-open local interval `[start, end)` relative to a trading date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LocalSpan {
    pub start: DayTime,
    pub end: DayTime,
}

impl LocalSpan {
    pub fn new(start: DayTime, end: DayTime) -> Self {
        Self { start, end }
    }
}

/// A half-open UTC interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UtcSpan {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl UtcSpan {
    /// `start <= t < end`.
    pub fn contains(&self, t: Timestamp) -> bool {
        self.start <= t && t < self.end
    }
}

/// The normal weekly shape of an exchange's sessions, in exchange-local time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeeklyTemplate {
    /// Which trading dates (by weekday of the *trading date*, Monday = index 0) have a session.
    /// CME futures trading on Sunday evening belong to Monday's trading date.
    pub trading_weekdays: [bool; 7],
    /// When a trading day begins; everything from here until the next day's start belongs to
    /// this trading date. `day_offset` must be −1 or 0.
    pub day_start: DayTime,
    /// All trading intervals including extended hours, sorted and non-overlapping.
    pub trading: Vec<LocalSpan>,
    /// Regular trading hours (RTH), sorted and non-overlapping.
    pub regular: Vec<LocalSpan>,
}

const MON_FRI: [bool; 7] = [true, true, true, true, true, false, false];

impl WeeklyTemplate {
    fn validate(&self) -> Result<(), SessionError> {
        if !(-1..=0).contains(&self.day_start.day_offset) {
            return Err(SessionError::InvalidDayStart(self.day_start.day_offset));
        }
        if !self.trading_weekdays.iter().any(|d| *d) {
            return Err(SessionError::NoTradingDays);
        }
        let lo = self.day_start.offset_seconds();
        let hi = lo + SECS_PER_DAY;
        for spans in [&self.trading, &self.regular] {
            let mut prev_end = i64::MIN;
            for (index, s) in spans.iter().enumerate() {
                let (a, b) = (s.start.offset_seconds(), s.end.offset_seconds());
                if a >= b {
                    return Err(SessionError::EmptySpan { index });
                }
                if a < lo || b > hi {
                    return Err(SessionError::SpanOutsideDay { index });
                }
                if a < prev_end {
                    return Err(SessionError::UnsortedSpans { index });
                }
                prev_end = b;
            }
        }
        Ok(())
    }
}

/// Replaces the template for one trading date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DayOverride {
    /// No session on this date (holiday).
    Closed,
    /// Explicit intervals (e.g. an early close), sorted.
    Hours {
        trading: Vec<UtcSpan>,
        regular: Vec<UtcSpan>,
    },
}

/// The concrete UTC layout of one trading day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradingDay {
    /// The trading date (label).
    pub date: Date,
    /// Start of the trading day (boundary used for daily bars).
    pub start: Timestamp,
    /// Start of the next calendar trading date's day (exclusive end).
    pub end: Timestamp,
    /// Trading intervals including extended hours.
    pub trading: Vec<UtcSpan>,
    /// Regular-hours intervals.
    pub regular: Vec<UtcSpan>,
}

/// Session definition of one exchange/instrument class.
///
/// The time zone is an IANA zone (serialized as its name, e.g. `"America/New_York"`). Built-in
/// schedules resolve it once at construction; hot paths never look zones up by name.
///
/// Deserialization validates the data like [`SessionSchedule::new`] does, plus the overrides
/// (see [`SessionSchedule::validate`]), so a schedule loaded from storage or the network can
/// never hold reversed, unsorted or absurdly long spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ScheduleRepr")]
pub struct SessionSchedule {
    name: String,
    #[serde(with = "iana_tz")]
    timezone: TimeZone,
    template: WeeklyTemplate,
    overrides: BTreeMap<Date, DayOverride>,
}

/// Unvalidated wire form of [`SessionSchedule`] (same field names, so the serialized format is
/// unchanged).
#[derive(Deserialize)]
struct ScheduleRepr {
    name: String,
    #[serde(with = "iana_tz")]
    timezone: TimeZone,
    template: WeeklyTemplate,
    overrides: BTreeMap<Date, DayOverride>,
}

impl TryFrom<ScheduleRepr> for SessionSchedule {
    type Error = SessionError;

    fn try_from(r: ScheduleRepr) -> Result<Self, SessionError> {
        let s = SessionSchedule {
            name: r.name,
            timezone: r.timezone,
            template: r.template,
            overrides: r.overrides,
        };
        s.validate()?;
        Ok(s)
    }
}

impl SessionSchedule {
    /// Checks the whole schedule: the name, the template (as [`new`](Self::new) does), the time
    /// zone and every override. Override dates must lie in the supported calendar range; their
    /// spans must be non-empty, inside the supported time range, at most [`MAX_IB_SPAN_DAYS`]
    /// long, start within a day of their trading date, and be sorted and non-overlapping.
    ///
    /// Deserialization runs this check; [`set_override`](Self::set_override) does not.
    pub fn validate(&self) -> Result<(), SessionError> {
        if self.name.trim().is_empty()
            || self.name.len() > MAX_SCHEDULE_NAME_LEN
            || self.name.chars().any(char::is_control)
        {
            return Err(SessionError::InvalidName);
        }
        self.template.validate()?;
        if self.timezone.iana_name().is_none() {
            return Err(SessionError::NotIanaTimeZone);
        }
        if self.overrides.len() > MAX_OVERRIDES {
            return Err(SessionError::TooManyOverrides);
        }
        let max_len = SignedDuration::from_hours(24 * MAX_IB_SPAN_DAYS);
        for (date, day) in &self.overrides {
            let bad = |reason| SessionError::InvalidOverride {
                date: *date,
                reason,
            };
            if !(IB_MIN_YEAR..=IB_MAX_YEAR).contains(&date.year()) {
                return Err(bad("date outside the supported range"));
            }
            let DayOverride::Hours { trading, regular } = day else {
                continue;
            };
            // Loose window around the trading date: IB intervals are filed under the trading
            // date of their start, which may precede the template day start (early open).
            let lo = self.day_start_utc(add_days(*date, -1));
            let hi = self.day_start_utc(add_days(*date, 2));
            for spans in [trading, regular] {
                if spans.len() > MAX_OVERRIDE_SPANS {
                    return Err(bad("too many spans"));
                }
                let mut prev_end: Option<Timestamp> = None;
                for span in spans {
                    if !(is_supported_time(span.start) && is_supported_time(span.end)) {
                        return Err(bad("span outside the supported time range"));
                    }
                    if span.start >= span.end {
                        return Err(bad("empty or reversed span"));
                    }
                    if span.end - span.start > max_len {
                        return Err(bad("span too long"));
                    }
                    if span.start < lo || span.start >= hi {
                        return Err(bad("span far from its trading date"));
                    }
                    if prev_end.is_some_and(|e| span.start < e) {
                        return Err(bad("spans overlap or are not sorted"));
                    }
                    prev_end = Some(span.end);
                }
            }
        }
        Ok(())
    }

    /// Builds a schedule after validating the template. `timezone` must be an IANA zone (see
    /// [`crate::time::time_zone`]), so the schedule can be serialized by name.
    pub fn new(
        name: impl Into<String>,
        timezone: TimeZone,
        template: WeeklyTemplate,
    ) -> Result<Self, SessionError> {
        template.validate()?;
        if timezone.iana_name().is_none() {
            return Err(SessionError::NotIanaTimeZone);
        }
        Ok(Self {
            name: name.into(),
            timezone,
            template,
            overrides: BTreeMap::new(),
        })
    }

    /// [`new`](Self::new) with the time zone given by IANA name (e.g. IB's `timeZoneId`
    /// `"America/Chicago"`); an unknown name is an error.
    pub fn with_time_zone_name(
        name: impl Into<String>,
        time_zone_name: &str,
        template: WeeklyTemplate,
    ) -> Result<Self, SessionError> {
        Self::new(name, time_zone(time_zone_name)?, template)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn timezone(&self) -> &TimeZone {
        &self.timezone
    }

    pub fn template(&self) -> &WeeklyTemplate {
        &self.template
    }

    pub fn overrides(&self) -> &BTreeMap<Date, DayOverride> {
        &self.overrides
    }

    /// Sets (or replaces) the override for `date`.
    pub fn set_override(&mut self, date: Date, day: DayOverride) {
        self.overrides.insert(date, day);
    }

    /// Converts a local [`DayTime`] relative to `date` to UTC (DST-safe, see [`resolve_local`]).
    pub fn local_to_utc(&self, date: Date, at: DayTime) -> Timestamp {
        resolve_local(&self.timezone, at.on(date))
    }

    /// Start of trading date `date` according to the template (ignores overrides, so it is a
    /// stable bucket boundary).
    pub fn day_start_utc(&self, date: Date) -> Timestamp {
        self.local_to_utc(date, self.template.day_start)
    }

    /// The trading date a timestamp belongs to: the date `D` with
    /// `day_start(D) <= t < day_start(D + 1)` (compared in local wall-clock time).
    ///
    /// Timestamps outside the supported range ([`is_supported_time`]) are clamped into it.
    pub fn trading_date(&self, t: Timestamp) -> Date {
        let t = clamp_supported(t);
        self.trading_date_of_local(self.timezone.to_datetime(t))
    }

    /// [`trading_date`](Self::trading_date) for a time already converted to this schedule's
    /// local wall-clock time.
    pub(crate) fn trading_date_of_local(&self, local: DateTime) -> Date {
        let start = self.template.day_start;
        let base = add_days(local.date(), -i64::from(start.day_offset));
        if local.time() >= start.time {
            base
        } else {
            add_days(base, -1)
        }
    }

    /// Whether the template (ignoring overrides) has a session on trading date `date`.
    fn template_trades_on(&self, date: Date) -> bool {
        let i = usize::try_from(date.weekday().to_monday_zero_offset()).unwrap_or(0);
        self.template
            .trading_weekdays
            .get(i)
            .copied()
            .unwrap_or(false)
    }

    /// Whether trading date `date` has a session; same as `trading_day(date).is_some()` but
    /// without any time-zone conversions.
    pub fn has_session(&self, date: Date) -> bool {
        match self.overrides.get(&date) {
            Some(DayOverride::Closed) => false,
            Some(DayOverride::Hours { .. }) => true,
            None => self.template_trades_on(date),
        }
    }

    /// The UTC layout of trading date `date`, or `None` if there is no session (weekend or
    /// holiday).
    pub fn trading_day(&self, date: Date) -> Option<TradingDay> {
        let start = self.day_start_utc(date);
        let end = self.day_start_utc(add_days(date, 1));
        match self.overrides.get(&date) {
            Some(DayOverride::Closed) => None,
            Some(DayOverride::Hours { trading, regular }) => {
                let first = trading.first().map_or(start, |s| s.start.min(start));
                let last = trading.last().map_or(end, |s| s.end.max(end));
                Some(TradingDay {
                    date,
                    start: first,
                    end: last,
                    trading: trading.clone(),
                    regular: regular.clone(),
                })
            }
            None => {
                if !self.template_trades_on(date) {
                    return None;
                }
                let conv = |spans: &[LocalSpan]| {
                    spans
                        .iter()
                        .map(|s| UtcSpan {
                            start: self.local_to_utc(date, s.start),
                            end: self.local_to_utc(date, s.end),
                        })
                        .filter(|s| s.start < s.end)
                        .collect::<Vec<_>>()
                };
                Some(TradingDay {
                    date,
                    start,
                    end,
                    trading: conv(&self.template.trading),
                    regular: conv(&self.template.regular),
                })
            }
        }
    }

    /// Regular-hours intervals of trading date `date` (IB `liquidHours` overrides take
    /// precedence over the template); empty if there is no session. Cheaper than
    /// [`trading_day`](Self::trading_day) because extended-hours spans are not converted.
    pub fn regular_spans(&self, date: Date) -> Vec<UtcSpan> {
        self.spans_of(date, true)
    }

    /// Trading intervals including extended hours of trading date `date` (IB `tradingHours`
    /// overrides take precedence over the template); empty if there is no session. Cheaper than
    /// [`trading_day`](Self::trading_day) because regular-hours spans are not converted.
    pub fn trading_spans(&self, date: Date) -> Vec<UtcSpan> {
        self.spans_of(date, false)
    }

    fn spans_of(&self, date: Date, regular: bool) -> Vec<UtcSpan> {
        match self.overrides.get(&date) {
            Some(DayOverride::Closed) => Vec::new(),
            Some(DayOverride::Hours {
                trading,
                regular: rth,
            }) => {
                if regular {
                    rth.clone()
                } else {
                    trading.clone()
                }
            }
            None if self.template_trades_on(date) => {
                let spans = if regular {
                    &self.template.regular
                } else {
                    &self.template.trading
                };
                spans
                    .iter()
                    .map(|s| UtcSpan {
                        start: self.local_to_utc(date, s.start),
                        end: self.local_to_utc(date, s.end),
                    })
                    .filter(|s| s.start < s.end)
                    .collect()
            }
            None => Vec::new(),
        }
    }

    /// All trading days with `from <= date <= to`, in order.
    pub fn trading_days(&self, from: Date, to: Date) -> Vec<TradingDay> {
        let mut out = Vec::new();
        let mut d = from;
        while d <= to {
            if let Some(day) = self.trading_day(d) {
                out.push(day);
            }
            match d.tomorrow() {
                Ok(n) => d = n,
                Err(_) => break,
            }
        }
        out
    }

    fn contains(&self, t: Timestamp, regular: bool) -> bool {
        if !is_supported_time(t) {
            return false;
        }
        // Check the trading date of `t` and the following one: an override may start a day
        // earlier than the template's day start.
        let date = self.trading_date(t);
        [date, add_days(date, 1)]
            .into_iter()
            .any(|d| match self.overrides.get(&d) {
                Some(DayOverride::Closed) => false,
                Some(DayOverride::Hours {
                    trading,
                    regular: rth,
                }) => {
                    let spans = if regular { rth } else { trading };
                    spans.iter().any(|s| s.contains(t))
                }
                None => {
                    if d != date || !self.template_trades_on(d) {
                        return false;
                    }
                    let spans = if regular {
                        &self.template.regular
                    } else {
                        &self.template.trading
                    };
                    spans.iter().any(|s| {
                        self.local_to_utc(d, s.start) <= t && t < self.local_to_utc(d, s.end)
                    })
                }
            })
    }

    /// Whether `t` is inside trading hours, including extended hours.
    pub fn is_trading(&self, t: Timestamp) -> bool {
        self.contains(t, false)
    }

    /// Whether `t` is inside regular trading hours (used for extended-hours shading).
    pub fn is_regular_hours(&self, t: Timestamp) -> bool {
        self.contains(t, true)
    }

    /// Loads IB contract-details `tradingHours` and `liquidHours` strings as per-date overrides.
    ///
    /// Supports the current IB format (`20240115:0400-20240115:2000;20240116:CLOSED;...`),
    /// times in this schedule's time zone (IB's `timeZoneId`). Each interval is labelled with the
    /// trading date of its start. Returns the number of trading dates updated.
    pub fn apply_ib_hours(
        &mut self,
        trading_hours: &str,
        liquid_hours: &str,
    ) -> Result<usize, SessionError> {
        #[derive(Default)]
        struct Acc {
            closed: bool,
            trading: Vec<UtcSpan>,
            regular: Vec<UtcSpan>,
        }
        let mut days: BTreeMap<Date, Acc> = BTreeMap::new();
        for (is_regular, text) in [(false, trading_hours), (true, liquid_hours)] {
            for entry in parse_ib_hours(text)? {
                match entry {
                    IbEntry::Closed(date) => {
                        if !is_regular {
                            days.entry(date).or_default().closed = true;
                        }
                    }
                    IbEntry::Span(a, b) => {
                        let span = UtcSpan {
                            start: resolve_local(&self.timezone, a),
                            end: resolve_local(&self.timezone, b),
                        };
                        if span.start >= span.end {
                            continue;
                        }
                        let acc = days.entry(self.trading_date(span.start)).or_default();
                        if is_regular {
                            acc.regular.push(span);
                        } else {
                            acc.trading.push(span);
                        }
                    }
                }
            }
        }
        let count = days.len();
        for (date, mut acc) in days {
            let day = if acc.trading.is_empty() && acc.regular.is_empty() {
                if acc.closed {
                    DayOverride::Closed
                } else {
                    continue;
                }
            } else {
                if acc.trading.is_empty() {
                    acc.trading = acc.regular.clone();
                }
                coalesce(&mut acc.trading);
                coalesce(&mut acc.regular);
                DayOverride::Hours {
                    trading: acc.trading,
                    regular: acc.regular,
                }
            };
            self.overrides.insert(date, day);
        }
        Ok(count)
    }

    // ----- built-in defaults -------------------------------------------------------------

    /// US stocks/ETFs: 04:00–20:00 ET incl. pre/post-market, RTH 09:30–16:00 ET, trading day
    /// starts 04:00 ET.
    pub fn us_equities() -> Self {
        Self::builtin(
            "US equities",
            NEW_YORK,
            MON_FRI,
            DayTime::new(0, 4, 0),
            vec![LocalSpan::new(
                DayTime::new(0, 4, 0),
                DayTime::new(0, 20, 0),
            )],
            vec![LocalSpan::new(
                DayTime::new(0, 9, 30),
                DayTime::new(0, 16, 0),
            )],
        )
    }

    /// US cash indices (SPX, NDX, VIX): 09:30–16:00 ET.
    pub fn us_index() -> Self {
        let rth = vec![LocalSpan::new(
            DayTime::new(0, 9, 30),
            DayTime::new(0, 16, 0),
        )];
        Self::builtin(
            "US index",
            NEW_YORK,
            MON_FRI,
            DayTime::new(0, 9, 30),
            rth.clone(),
            rth,
        )
    }

    /// CME Globex equity-index futures (ES, NQ): 17:00 CT previous day – 16:00 CT
    /// (= 18:00–17:00 ET), RTH 08:30–15:00 CT.
    pub fn cme_equity_futures() -> Self {
        Self::globex("CME Globex", CHICAGO, (17, 0), (16, 0), (8, 30), (15, 0))
    }

    /// CBOT financial futures (ZN, ZB, YM): 17:00 CT previous day – 16:00 CT, RTH 07:20–14:00 CT.
    pub fn cbot_futures() -> Self {
        Self::globex("CBOT", CHICAGO, (17, 0), (16, 0), (7, 20), (14, 0))
    }

    /// NYMEX energy futures (CL, NG): 18:00 ET previous day – 17:00 ET, RTH 09:00–14:30 ET.
    pub fn nymex_futures() -> Self {
        Self::globex("NYMEX", NEW_YORK, (18, 0), (17, 0), (9, 0), (14, 30))
    }

    /// COMEX metals futures (GC, SI): 18:00 ET previous day – 17:00 ET, RTH 08:20–13:30 ET.
    pub fn comex_futures() -> Self {
        Self::globex("COMEX", NEW_YORK, (18, 0), (17, 0), (8, 20), (13, 30))
    }

    /// 24×7 in UTC (trading day = UTC calendar day). Useful for tests and the mock.
    pub fn always_open() -> Self {
        let all = vec![LocalSpan::new(DayTime::new(0, 0, 0), DayTime::new(1, 0, 0))];
        Self::builtin(
            "24x7",
            "UTC",
            [true; 7],
            DayTime::new(0, 0, 0),
            all.clone(),
            all,
        )
    }

    /// The default schedule for a contract, by security type and exchange.
    pub fn default_for(contract: &ContractRef) -> Self {
        match contract.sec_type {
            SecType::Stock => Self::us_equities(),
            SecType::Index => Self::us_index(),
            SecType::Future | SecType::ContinuousFuture => {
                match contract.exchange.to_ascii_uppercase().as_str() {
                    "CBOT" | "ECBOT" => Self::cbot_futures(),
                    "NYMEX" => Self::nymex_futures(),
                    "COMEX" => Self::comex_futures(),
                    _ => Self::cme_equity_futures(),
                }
            }
        }
    }

    fn globex(
        name: &str,
        tz: &str,
        open: (u32, u32),
        close: (u32, u32),
        rth_open: (u32, u32),
        rth_close: (u32, u32),
    ) -> Self {
        let start = DayTime::new(-1, open.0, open.1);
        Self::builtin(
            name,
            tz,
            MON_FRI,
            start,
            vec![LocalSpan::new(start, DayTime::new(0, close.0, close.1))],
            vec![LocalSpan::new(
                DayTime::new(0, rth_open.0, rth_open.1),
                DayTime::new(0, rth_close.0, rth_close.1),
            )],
        )
    }

    /// Built-in templates are statically valid; they bypass validation (covered by tests).
    fn builtin(
        name: &str,
        tz: &str,
        trading_weekdays: [bool; 7],
        day_start: DayTime,
        trading: Vec<LocalSpan>,
        regular: Vec<LocalSpan>,
    ) -> Self {
        Self {
            name: name.into(),
            timezone: builtin_time_zone(tz),
            template: WeeklyTemplate {
                trading_weekdays,
                day_start,
                trading,
                regular,
            },
            overrides: BTreeMap::new(),
        }
    }
}

const NEW_YORK: &str = "America/New_York";
const CHICAGO: &str = "America/Chicago";

/// Resolves the time zone of a built-in schedule. The bundled tzdb (always compiled in) contains
/// every built-in zone, so the UTC fallback is unreachable in practice; it only keeps the
/// constructors infallible.
fn builtin_time_zone(name: &str) -> TimeZone {
    time_zone(name).unwrap_or_else(|e| {
        tracing::error!("{e}; falling back to UTC");
        TimeZone::UTC
    })
}

/// Serde for [`SessionSchedule::timezone`]: the IANA name, resolved with
/// [`crate::time::time_zone`] (system tzdb, then the bundled copy) when deserializing.
mod iana_tz {
    use jiff::tz::TimeZone;
    use serde::{de, ser, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(tz: &TimeZone, se: S) -> Result<S::Ok, S::Error> {
        match tz.iana_name() {
            Some(name) => se.serialize_str(name),
            None => Err(ser::Error::custom("time zone has no IANA name")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<TimeZone, D::Error> {
        let name = <std::borrow::Cow<'de, str>>::deserialize(de)?;
        crate::time::time_zone(&name).map_err(de::Error::custom)
    }
}

/// Converts a local wall-clock time to UTC.
///
/// - Ambiguous times (DST fall-back) resolve to the *earlier* instant.
/// - Non-existent times (DST spring-forward gap) resolve to the first valid instant after the
///   gap, i.e. the transition itself.
/// - Local times without a representable UTC instant (only near jiff's year ±9999 limits)
///   saturate to [`Timestamp::MIN`]/[`Timestamp::MAX`]; this never panics.
pub fn resolve_local(tz: &TimeZone, local: DateTime) -> Timestamp {
    let resolved = match tz.to_ambiguous_timestamp(local).offset() {
        AmbiguousOffset::Unambiguous { offset } | AmbiguousOffset::Fold { before: offset, .. } => {
            offset.to_timestamp(local).ok()
        }
        AmbiguousOffset::Gap { before, after } => gap_transition(tz, local, before, after),
    };
    resolved.unwrap_or_else(|| local_as_utc(local))
}

/// The transition instant of the DST gap containing `local`.
///
/// The gap covers the local times `[T + before, T + after)` for transition `T`, so `T` lies in
/// `(local - after, local - before]`: it is the first transition to `after` following
/// `local - after`.
fn gap_transition(
    tz: &TimeZone,
    local: DateTime,
    before: Offset,
    after: Offset,
) -> Option<Timestamp> {
    let lo = after.to_timestamp(local).ok()?;
    let hi = before.to_timestamp(local).ok()?;
    tz.following(lo)
        .take(4)
        .map(|tr| (tr.timestamp(), tr.offset()))
        .take_while(|(t, _)| *t <= hi)
        .find(|(_, off)| *off == after)
        .map(|(t, _)| t)
}

/// `local` read as UTC, saturating at jiff's timestamp limits (last-resort fallback).
/// Sorts spans and merges overlapping ones, so overrides are always sorted and
/// non-overlapping (what [`SessionSchedule::validate`] requires).
fn coalesce(spans: &mut Vec<UtcSpan>) {
    spans.sort_by_key(|s| (s.start, s.end));
    let mut out: Vec<UtcSpan> = Vec::with_capacity(spans.len());
    for s in spans.drain(..) {
        match out.last_mut() {
            Some(last) if s.start < last.end => last.end = last.end.max(s.end),
            _ => out.push(s),
        }
    }
    *spans = out;
}

fn local_as_utc(local: DateTime) -> Timestamp {
    Offset::UTC
        .to_timestamp(local)
        .unwrap_or(if local.year() < 0 {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        })
}

enum IbEntry {
    Closed(Date),
    Span(DateTime, DateTime),
}

fn parse_ib_hours(text: &str) -> Result<Vec<IbEntry>, SessionError> {
    if text.len() > MAX_IB_HOURS_LEN {
        return Err(SessionError::IbHoursTooLarge);
    }
    let mut out = Vec::new();
    for raw in text.split(';') {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if out.len() >= MAX_IB_HOURS_ENTRIES {
            return Err(SessionError::IbHoursTooLarge);
        }
        let bad = || SessionError::InvalidIbHours(entry.chars().take(40).collect());
        if let Some(date) = entry.strip_suffix(":CLOSED") {
            let d = parse_yyyymmdd(date).ok_or_else(bad)?;
            out.push(IbEntry::Closed(d));
            continue;
        }
        let (a, b) = entry.split_once('-').ok_or_else(bad)?;
        let parse = |s: &str| parse_ib_datetime(s).ok_or_else(bad);
        let (start, end) = (parse(a)?, parse(b)?);
        // Spans outside the supported calendar range would be filed under a clamped trading
        // date (see `trading_date`) and stretch that day over centuries.
        if !(IB_MIN_YEAR..=IB_MAX_YEAR).contains(&start.year())
            || !(IB_MIN_YEAR..=IB_MAX_YEAR).contains(&end.year())
        {
            return Err(bad());
        }
        // A session is at most a day or two long; a longer span would become one trading day
        // covering months or centuries, and consumers iterating its minutes would hang.
        let max_span = SignedDuration::from_secs(MAX_IB_SPAN_DAYS * SECS_PER_DAY);
        if end.duration_since(start) > max_span {
            return Err(bad());
        }
        out.push(IbEntry::Span(start, end));
    }
    Ok(out)
}

/// Parses `YYYYMMDD:HHMM` (IB trading-hours format).
fn parse_ib_datetime(s: &str) -> Option<DateTime> {
    let (date, time) = s.split_once(':')?;
    let tb = time.as_bytes();
    if tb.len() != 4 || !tb.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let num = |r: std::ops::Range<usize>| time.get(r)?.parse::<i8>().ok();
    let t = Time::new(num(0..2)?, num(2..4)?, 0, 0).ok()?;
    Some(parse_yyyymmdd(date)?.to_datetime(t))
}

/// Monday of the ISO week containing `date`.
pub fn week_monday(date: Date) -> Date {
    add_days(date, -i64::from(date.weekday().to_monday_zero_offset()))
}

/// First day of the trading week containing trading date `date`: the Saturday on or before it.
///
/// Trading weeks run Saturday–Friday, so weekend data starts the week of the following Monday
/// (see [`crate::aggregate`]).
pub fn week_start(date: Date) -> Date {
    // Monday = 0 ... Saturday = 5, Sunday = 6  ->  days since Saturday.
    let since_saturday = (date.weekday().to_monday_zero_offset() + 2) % 7;
    add_days(date, -i64::from(since_saturday))
}

/// First day of the month containing `date`.
pub fn month_first(date: Date) -> Date {
    date.first_of_month()
}

/// First day of the month after the one containing `date`.
pub fn next_month_first(date: Date) -> Date {
    add_days(date.last_of_month(), 1)
}

/// `true` if `w` is Saturday or Sunday.
pub fn is_weekend(w: Weekday) -> bool {
    matches!(w, Weekday::Saturday | Weekday::Sunday)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        jiff::civil::date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn date(y: i16, m: i8, d: i8) -> Date {
        Date::new(y, m, d).unwrap()
    }

    fn tz(name: &str) -> TimeZone {
        time_zone(name).unwrap()
    }

    #[test]
    fn builtins_are_valid() {
        for s in [
            SessionSchedule::us_equities(),
            SessionSchedule::us_index(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::cbot_futures(),
            SessionSchedule::nymex_futures(),
            SessionSchedule::comex_futures(),
            SessionSchedule::always_open(),
        ] {
            assert!(s.template.validate().is_ok(), "{}", s.name);
        }
    }

    #[test]
    fn template_validation_errors() {
        let mut t = SessionSchedule::us_equities().template.clone();
        t.day_start.day_offset = -2;
        assert_eq!(
            SessionSchedule::new("x", TimeZone::UTC, t.clone()),
            Err(SessionError::InvalidDayStart(-2))
        );
        t.day_start.day_offset = 0;
        t.trading = vec![LocalSpan::new(DayTime::new(0, 3, 0), DayTime::new(0, 5, 0))];
        assert_eq!(
            SessionSchedule::new("x", TimeZone::UTC, t.clone()),
            Err(SessionError::SpanOutsideDay { index: 0 })
        );
        t.trading = vec![LocalSpan::new(DayTime::new(0, 6, 0), DayTime::new(0, 5, 0))];
        assert_eq!(
            SessionSchedule::new("x", TimeZone::UTC, t.clone()),
            Err(SessionError::EmptySpan { index: 0 })
        );
        t.trading = vec![
            LocalSpan::new(DayTime::new(0, 6, 0), DayTime::new(0, 9, 0)),
            LocalSpan::new(DayTime::new(0, 8, 0), DayTime::new(0, 10, 0)),
        ];
        assert_eq!(
            SessionSchedule::new("x", TimeZone::UTC, t.clone()),
            Err(SessionError::UnsortedSpans { index: 1 })
        );
        t.trading = vec![];
        t.trading_weekdays = [false; 7];
        assert_eq!(
            SessionSchedule::new("x", TimeZone::UTC, t),
            Err(SessionError::NoTradingDays)
        );
    }

    #[test]
    fn us_equities_regular_and_extended_hours() {
        let s = SessionSchedule::us_equities();
        // 2026-06-16 is a Tuesday, EDT (UTC-4).
        assert!(s.is_regular_hours(utc(2026, 6, 16, 13, 30))); // 09:30 ET
        assert!(!s.is_regular_hours(utc(2026, 6, 16, 13, 29)));
        assert!(s.is_trading(utc(2026, 6, 16, 13, 29))); // pre-market
        assert!(s.is_trading(utc(2026, 6, 16, 8, 0))); // 04:00 ET
        assert!(!s.is_trading(utc(2026, 6, 16, 7, 59)));
        assert!(!s.is_regular_hours(utc(2026, 6, 16, 20, 0))); // 16:00 ET
        assert!(s.is_trading(utc(2026, 6, 16, 23, 59))); // 19:59 ET
        assert!(!s.is_trading(utc(2026, 6, 17, 0, 0))); // 20:00 ET
                                                        // Winter (EST, UTC-5).
        assert!(s.is_regular_hours(utc(2026, 1, 13, 14, 30)));
        assert!(!s.is_regular_hours(utc(2026, 1, 13, 13, 30)));
        // Saturday.
        assert!(!s.is_trading(utc(2026, 6, 20, 15, 0)));
    }

    #[test]
    fn cme_trading_day_starts_previous_evening() {
        let s = SessionSchedule::cme_equity_futures();
        // Sunday 2026-06-14 17:00 CDT = 22:00 UTC belongs to Monday 2026-06-15.
        assert_eq!(s.trading_date(utc(2026, 6, 14, 22, 0)), date(2026, 6, 15));
        assert!(s.is_trading(utc(2026, 6, 14, 22, 0)));
        assert!(!s.is_trading(utc(2026, 6, 14, 21, 59)));
        // Monday 16:00 CDT close, 16:00-17:00 maintenance break.
        assert!(s.is_trading(utc(2026, 6, 15, 20, 59)));
        assert!(!s.is_trading(utc(2026, 6, 15, 21, 30)));
        assert_eq!(s.trading_date(utc(2026, 6, 15, 22, 0)), date(2026, 6, 16));
        // Friday close; Friday evening is Saturday's (closed) trading date.
        assert!(!s.is_trading(utc(2026, 6, 19, 22, 30)));
        assert!(s.trading_day(date(2026, 6, 20)).is_none());
        let mon = s.trading_day(date(2026, 6, 15)).unwrap();
        assert_eq!(mon.start, utc(2026, 6, 14, 22, 0));
        assert_eq!(mon.end, utc(2026, 6, 15, 22, 0));
        assert_eq!(mon.trading[0].end, utc(2026, 6, 15, 21, 0));
        assert_eq!(mon.regular[0].start, utc(2026, 6, 15, 13, 30));
    }

    #[test]
    fn trading_day_handles_dst_transitions() {
        let s = SessionSchedule::us_equities();
        // DST starts Sunday 2026-03-08; Friday before is EST, Monday after is EDT.
        let fri = s.trading_day(date(2026, 3, 6)).unwrap();
        let mon = s.trading_day(date(2026, 3, 9)).unwrap();
        assert_eq!(fri.regular[0].start, utc(2026, 3, 6, 14, 30));
        assert_eq!(mon.regular[0].start, utc(2026, 3, 9, 13, 30));
        // CME day spanning the DST change: starts Sunday 17:00 CDT (already DST).
        let c = SessionSchedule::cme_equity_futures();
        let d = c.trading_day(date(2026, 3, 9)).unwrap();
        assert_eq!(d.start, utc(2026, 3, 8, 22, 0));
        // Nov 1 2026 fall back: Monday Nov 2 starts Sunday 17:00 CST = 23:00 UTC.
        let d = c.trading_day(date(2026, 11, 2)).unwrap();
        assert_eq!(d.start, utc(2026, 11, 1, 23, 0));
    }

    #[test]
    fn resolve_local_gap_and_ambiguity() {
        let ny = tz("America/New_York");
        // 02:30 on 2026-03-08 does not exist -> transition instant 03:00 EDT = 07:00 UTC.
        let gap = date(2026, 3, 8).at(2, 30, 0, 0);
        assert_eq!(resolve_local(&ny, gap), utc(2026, 3, 8, 7, 0));
        // 01:30 on 2026-11-01 happens twice -> earlier (EDT) = 05:30 UTC.
        let amb = date(2026, 11, 1).at(1, 30, 0, 0);
        assert_eq!(resolve_local(&ny, amb), utc(2026, 11, 1, 5, 30));
    }

    #[test]
    fn has_session_matches_trading_day() {
        let mut eq = SessionSchedule::us_equities();
        eq.set_override(date(2026, 7, 3), DayOverride::Closed);
        eq.set_override(
            date(2026, 7, 4), // a Saturday opened by an override
            DayOverride::Hours {
                trading: vec![],
                regular: vec![],
            },
        );
        for s in [
            eq,
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::always_open(),
        ] {
            let mut d = date(2025, 12, 25);
            while d < date(2027, 1, 10) {
                assert_eq!(
                    s.has_session(d),
                    s.trading_day(d).is_some(),
                    "{} {d}",
                    s.name
                );
                d = d.tomorrow().unwrap();
            }
        }
    }

    #[test]
    fn overrides_close_a_day() {
        let mut s = SessionSchedule::us_equities();
        s.set_override(date(2026, 7, 3), DayOverride::Closed);
        assert!(s.trading_day(date(2026, 7, 3)).is_none());
        assert!(!s.is_trading(utc(2026, 7, 3, 15, 0)));
        assert_eq!(s.trading_days(date(2026, 6, 29), date(2026, 7, 5)).len(), 4);
    }

    #[test]
    fn ib_hours_are_loaded_as_overrides() {
        let mut s = SessionSchedule::us_equities();
        let th = "20261124:0400-20261124:2000;20261126:CLOSED;20261127:0400-20261127:1700";
        let lh = "20261124:0930-20261124:1600;20261126:CLOSED;20261127:0930-20261127:1300";
        assert_eq!(s.apply_ib_hours(th, lh).unwrap(), 3);
        assert!(s.trading_day(date(2026, 11, 26)).is_none());
        // Early close on Black Friday: RTH ends 13:00 EST = 18:00 UTC.
        assert!(s.is_regular_hours(utc(2026, 11, 27, 17, 59)));
        assert!(!s.is_regular_hours(utc(2026, 11, 27, 18, 0)));
        assert!(!s.is_trading(utc(2026, 11, 27, 22, 0)));
        // Futures-style overnight span is labelled with the next trading date.
        let mut f = SessionSchedule::cme_equity_futures();
        f.apply_ib_hours("20261129:1700-20261130:1600", "20261130:0830-20261130:1500")
            .unwrap();
        let day = f.trading_day(date(2026, 11, 30)).unwrap();
        assert_eq!(day.trading[0].start, utc(2026, 11, 29, 23, 0));
        assert!(f.is_trading(utc(2026, 11, 29, 23, 30)));
    }

    #[test]
    fn ib_hours_rejects_garbage() {
        let mut s = SessionSchedule::us_equities();
        assert!(matches!(
            s.apply_ib_hours("20261124:04-xx", ""),
            Err(SessionError::InvalidIbHours(_))
        ));
        let huge = "20261124:CLOSED;".repeat(MAX_IB_HOURS_ENTRIES + 1);
        assert_eq!(
            s.apply_ib_hours(&huge, ""),
            Err(SessionError::IbHoursTooLarge)
        );
    }

    #[test]
    fn ib_hours_rejects_overlong_spans() {
        let mut s = SessionSchedule::us_equities();
        // One "session" spanning three centuries would become a single trading day.
        assert!(matches!(
            s.apply_ib_hours("19000101:0000-21991231:2359", ""),
            Err(SessionError::InvalidIbHours(_))
        ));
        assert!(matches!(
            s.apply_ib_hours("", "20261124:0930-20270101:1600"),
            Err(SessionError::InvalidIbHours(_))
        ));
        assert!(s.overrides().is_empty());
        // Overnight sessions (FX, futures) are still accepted.
        assert_eq!(s.apply_ib_hours("20261123:1715-20261124:1700", ""), Ok(1));
    }

    #[test]
    fn ib_hours_rejects_spans_outside_supported_range() {
        let mut s = SessionSchedule::us_equities();
        // A short span in year 9999 would be filed under the clamped trading date 2199-12-31,
        // whose TradingDay would then end in 9999 (a day lasting millennia).
        for bad in [
            "99991230:0900-99991230:1600",
            "00010101:0930-00010101:1600",
            "18991231:0930-18991231:1600",
            "22000101:0930-22000101:1600",
            "21991231:2300-22000101:0100",
        ] {
            assert!(
                matches!(
                    s.apply_ib_hours(bad, ""),
                    Err(SessionError::InvalidIbHours(_))
                ),
                "{bad}"
            );
            assert!(
                matches!(
                    s.apply_ib_hours("", bad),
                    Err(SessionError::InvalidIbHours(_))
                ),
                "{bad}"
            );
        }
        assert!(s.overrides().is_empty());
        assert!(s
            .trading_day(date(2199, 12, 31))
            .is_some_and(|d| { d.end.duration_since(d.start) <= SignedDuration::from_hours(48) }));
        // The edges of the supported calendar range are still accepted.
        assert_eq!(
            s.apply_ib_hours(
                "19000102:0930-19000102:1600;21991230:0930-21991230:1600",
                ""
            ),
            Ok(2)
        );
    }

    #[test]
    fn default_for_maps_exchanges() {
        let es = ContractRef::continuous_future("ES", "CME");
        assert_eq!(SessionSchedule::default_for(&es).name(), "CME Globex");
        let cl = ContractRef::future("CL", "NYMEX", "202701", "1000").unwrap();
        assert_eq!(SessionSchedule::default_for(&cl).name(), "NYMEX");
        let gc = ContractRef::continuous_future("GC", "COMEX");
        assert_eq!(SessionSchedule::default_for(&gc).name(), "COMEX");
        let spx = ContractRef::index("SPX", "CBOE");
        assert_eq!(SessionSchedule::default_for(&spx).name(), "US index");
        let aapl = ContractRef::stock("AAPL", "NASDAQ");
        assert_eq!(SessionSchedule::default_for(&aapl).name(), "US equities");
    }

    #[test]
    fn always_open_covers_everything() {
        let s = SessionSchedule::always_open();
        assert!(s.is_trading(utc(2026, 6, 20, 3, 0)));
        assert!(s.is_regular_hours(utc(2026, 6, 21, 23, 59)));
        assert_eq!(s.trading_date(utc(2026, 6, 21, 23, 59)), date(2026, 6, 21));
    }

    #[test]
    fn calendar_helpers() {
        assert_eq!(week_monday(date(2026, 12, 6)), date(2026, 11, 30));
        // Trading weeks start on Saturday: Sat 2026-12-05 .. Fri 2026-12-11.
        for d in 5..=11 {
            assert_eq!(week_start(date(2026, 12, d)), date(2026, 12, 5), "{d}");
        }
        assert_eq!(week_start(date(2026, 12, 4)), date(2026, 11, 28));
        assert_eq!(week_start(date(2026, 12, 12)), date(2026, 12, 12));
        assert_eq!(month_first(date(2026, 12, 6)), date(2026, 12, 1));
        assert_eq!(next_month_first(date(2026, 12, 6)), date(2027, 1, 1));
        assert!(is_weekend(Weekday::Sunday));
    }

    #[test]
    fn regular_spans_use_overrides_and_template() {
        let mut s = SessionSchedule::us_equities();
        let th = "20261126:CLOSED;20261127:0400-20261127:1700";
        let lh = "20261126:CLOSED;20261127:0930-20261127:1300";
        s.apply_ib_hours(th, lh).unwrap();
        // Template day (EST): 09:30-16:00.
        let mon = s.regular_spans(date(2026, 11, 23));
        assert_eq!(
            mon,
            vec![UtcSpan {
                start: utc(2026, 11, 23, 14, 30),
                end: utc(2026, 11, 23, 21, 0)
            }]
        );
        assert_eq!(mon, s.trading_day(date(2026, 11, 23)).unwrap().regular);
        // Holiday, weekend and early close.
        assert!(s.regular_spans(date(2026, 11, 26)).is_empty());
        assert!(s.regular_spans(date(2026, 11, 28)).is_empty());
        assert_eq!(
            s.regular_spans(date(2026, 11, 27)),
            vec![UtcSpan {
                start: utc(2026, 11, 27, 14, 30),
                end: utc(2026, 11, 27, 18, 0)
            }]
        );
    }

    #[test]
    fn trading_spans_use_overrides_and_template() {
        let mut s = SessionSchedule::us_equities();
        let th = "20261126:CLOSED;20261127:0400-20261127:1700";
        let lh = "20261126:CLOSED;20261127:0930-20261127:1300";
        s.apply_ib_hours(th, lh).unwrap();
        for d in [23, 26, 27, 28] {
            let d = date(2026, 11, d);
            assert_eq!(
                s.trading_spans(d),
                s.trading_day(d).map(|t| t.trading).unwrap_or_default(),
                "{d}"
            );
        }
        assert_eq!(
            s.trading_spans(date(2026, 11, 27)),
            vec![UtcSpan {
                start: utc(2026, 11, 27, 9, 0),
                end: utc(2026, 11, 27, 22, 0)
            }]
        );
        // CME: Monday's session opens Sunday 17:00 CDT.
        let cme = SessionSchedule::cme_equity_futures();
        assert_eq!(
            cme.trading_spans(date(2026, 6, 15)),
            vec![UtcSpan {
                start: utc(2026, 6, 14, 22, 0),
                end: utc(2026, 6, 15, 21, 0)
            }]
        );
    }

    #[test]
    fn calendar_lookups_on_extreme_dates_do_not_panic() {
        // RTH ending late in the evening: near Date::MAX the local time has no UTC
        // equivalent, which used to overflow the DST-gap walk in `resolve_local`.
        let mut tmpl = SessionSchedule::always_open().template().clone();
        tmpl.regular = vec![LocalSpan::new(
            DayTime::new(0, 9, 30),
            DayTime::new(0, 23, 0),
        )];
        tmpl.trading = tmpl.regular.clone();
        let late = SessionSchedule::new("late", tz("America/New_York"), tmpl).unwrap();
        for s in [
            late,
            SessionSchedule::us_equities(),
            SessionSchedule::cme_equity_futures(),
        ] {
            for d in [Date::MIN, Date::MAX] {
                let _ = s.regular_spans(d);
                let _ = s.trading_spans(d);
                let _ = s.trading_day(d);
                let _ = s.day_start_utc(d);
            }
        }
        for local in [DateTime::MIN, DateTime::MAX] {
            let _ = resolve_local(&tz("America/New_York"), local);
            let _ = resolve_local(&tz("Asia/Tokyo"), local);
        }
    }

    #[test]
    fn resolve_local_gap_is_the_exact_transition() {
        // Lord Howe shifts by 30 minutes: 02:00 LHST (+10:30) jumps to 02:30 LHDT (+11) on
        // 2026-10-04, so 02:15 resolves to 02:00 +10:30 = 15:30 UTC the day before.
        let lh = tz("Australia/Lord_Howe");
        let gap = date(2026, 10, 4).at(2, 15, 0, 0);
        assert_eq!(resolve_local(&lh, gap), utc(2026, 10, 3, 15, 30));
        // Samoa skipped 2011-12-30 entirely (UTC-10 -> UTC+14 at local midnight): any time on
        // that day resolves to the transition, 2011-12-30 00:00 -10 = 10:00 UTC.
        let apia = tz("Pacific/Apia");
        let skipped = date(2011, 12, 30).at(12, 0, 0, 0);
        assert_eq!(resolve_local(&apia, skipped), utc(2011, 12, 30, 10, 0));
        // Chicago spring forward 2026-03-08 02:00 CST -> 03:00 CDT (08:00 UTC).
        let chi = tz("America/Chicago");
        for m in [0, 1, 59] {
            let t = date(2026, 3, 8).at(2, m, 0, 0);
            assert_eq!(resolve_local(&chi, t), utc(2026, 3, 8, 8, 0), "02:{m:02}");
        }
        assert_eq!(
            resolve_local(&chi, date(2026, 3, 8).at(3, 0, 0, 0)),
            utc(2026, 3, 8, 8, 0)
        );
        assert_eq!(
            resolve_local(&chi, date(2026, 3, 8).at(1, 59, 0, 0)),
            utc(2026, 3, 8, 7, 59)
        );
    }

    #[test]
    fn time_zones_must_be_iana_and_known() {
        let tmpl = SessionSchedule::us_equities().template().clone();
        let fixed = TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(
            SessionSchedule::new("x", fixed, tmpl.clone()),
            Err(SessionError::NotIanaTimeZone)
        );
        assert!(matches!(
            SessionSchedule::with_time_zone_name("x", "Nowhere/Atlantis", tmpl.clone()),
            Err(SessionError::UnknownTimeZone(_))
        ));
        let s = SessionSchedule::with_time_zone_name("x", "America/Chicago", tmpl).unwrap();
        assert_eq!(s.timezone().iana_name(), Some("America/Chicago"));
        for s in [
            SessionSchedule::us_equities(),
            SessionSchedule::us_index(),
            SessionSchedule::cme_equity_futures(),
            SessionSchedule::cbot_futures(),
            SessionSchedule::nymex_futures(),
            SessionSchedule::comex_futures(),
            SessionSchedule::always_open(),
        ] {
            let name = s.timezone().iana_name().unwrap_or_default().to_owned();
            assert!(
                ["America/New_York", "America/Chicago", "UTC"].contains(&name.as_str()),
                "{}: {name}",
                s.name()
            );
        }
    }

    #[test]
    fn schedules_round_trip_through_serde_with_iana_names() {
        let mut s = SessionSchedule::us_equities();
        s.apply_ib_hours(
            "20261126:CLOSED;20261127:0400-20261127:1700",
            "20261126:CLOSED;20261127:0930-20261127:1300",
        )
        .unwrap();
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""timezone":"America/New_York""#), "{json}");
        let back: SessionSchedule = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
        assert_eq!(
            back.trading_day(date(2026, 11, 27)),
            s.trading_day(date(2026, 11, 27))
        );
        // Unknown or non-IANA zones are rejected, never panic.
        for bad in ["Nowhere/Atlantis", "+05:00", "EST5EDT,M3.2.0,M11.1.0", ""] {
            let j = json.replace("America/New_York", bad);
            assert!(
                serde_json::from_str::<SessionSchedule>(&j).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn deserialize_rejects_invalid_schedules() {
        let mut s = SessionSchedule::us_equities();
        s.apply_ib_hours("20261127:0400-20261127:1700", "20261127:0930-20261127:1300")
            .unwrap();
        let good = serde_json::to_value(&s).unwrap();
        assert!(serde_json::from_value::<SessionSchedule>(good.clone()).is_ok());
        let reject = |what: &str, edit: &dyn Fn(&mut serde_json::Value)| {
            let mut v = good.clone();
            edit(&mut v);
            assert!(
                serde_json::from_value::<SessionSchedule>(v).is_err(),
                "{what} accepted"
            );
        };
        let span = |a: &str, b: &str| serde_json::json!({ "start": a, "end": b });
        let hours = |trading: serde_json::Value| serde_json::json!({ "Hours": { "trading": trading, "regular": [] } });
        reject("empty name", &|v| v["name"] = "".into());
        reject("control char in name", &|v| v["name"] = "a\u{7}b".into());
        reject("long name", &|v| v["name"] = "x".repeat(200).into());
        reject("bad template day start", &|v| {
            v["template"]["day_start"]["day_offset"] = 3.into();
        });
        reject("reversed template span", &|v| {
            v["template"]["regular"][0]["start"]["time"] = "17:00:00".into();
        });
        reject("no trading weekday", &|v| {
            v["template"]["trading_weekdays"] =
                serde_json::json!([false, false, false, false, false, false, false]);
        });
        reject("reversed override span", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([span(
                "2026-11-27T22:00:00Z",
                "2026-11-27T09:00:00Z"
            )]));
        });
        reject("overlapping override spans", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([
                span("2026-11-27T09:00:00Z", "2026-11-27T15:00:00Z"),
                span("2026-11-27T14:00:00Z", "2026-11-27T22:00:00Z"),
            ]));
        });
        reject("unsorted override spans", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([
                span("2026-11-27T16:00:00Z", "2026-11-27T22:00:00Z"),
                span("2026-11-27T09:00:00Z", "2026-11-27T10:00:00Z"),
            ]));
        });
        reject("century-long span", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([span(
                "2026-11-27T09:00:00Z",
                "2126-11-27T09:00:00Z"
            )]));
        });
        reject("span far from its date", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([span(
                "2026-06-01T09:00:00Z",
                "2026-06-01T10:00:00Z"
            )]));
        });
        reject("unsupported time", &|v| {
            v["overrides"]["2026-11-27"] = hours(serde_json::json!([span(
                "2500-01-01T09:00:00Z",
                "2500-01-01T10:00:00Z"
            )]));
        });
        reject("override date out of range", &|v| {
            v["overrides"]["2999-01-01"] = "Closed".into();
        });
        reject("too many overrides", &|v| {
            let mut map = serde_json::Map::new();
            let mut d = date(1990, 1, 1);
            for _ in 0..=MAX_OVERRIDES {
                map.insert(d.to_string(), "Closed".into());
                d = d.tomorrow().unwrap();
            }
            v["overrides"] = serde_json::Value::Object(map);
        });
        // Touching spans and empty "open" days are fine.
        let mut v = good.clone();
        v["overrides"]["2026-11-27"] = hours(serde_json::json!([
            span("2026-11-27T09:00:00Z", "2026-11-27T14:00:00Z"),
            span("2026-11-27T14:00:00Z", "2026-11-27T22:00:00Z"),
        ]));
        v["overrides"]["2026-11-28"] = hours(serde_json::json!([]));
        assert!(serde_json::from_value::<SessionSchedule>(v).is_ok());
    }

    #[test]
    fn ib_hours_with_overlapping_entries_are_merged() {
        let mut s = SessionSchedule::us_equities();
        s.apply_ib_hours(
            "20261127:0400-20261127:1200;20261127:1100-20261127:1700",
            "20261127:0930-20261127:1300",
        )
        .unwrap();
        match s.overrides().get(&date(2026, 11, 27)) {
            Some(DayOverride::Hours { trading, .. }) => {
                assert_eq!(trading.len(), 1);
                assert_eq!(trading[0].start, utc(2026, 11, 27, 9, 0));
                assert_eq!(trading[0].end, utc(2026, 11, 27, 22, 0));
            }
            o => panic!("{o:?}"),
        }
        assert!(s.validate().is_ok());
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<SessionSchedule>(&json).unwrap(), s);
    }

    #[test]
    fn session_mode_from_flag() {
        assert_eq!(SessionMode::default(), SessionMode::Extended);
        assert_eq!(
            SessionMode::from_regular_hours_only(true),
            SessionMode::Regular
        );
        assert!(!SessionMode::from_regular_hours_only(false).is_regular());
    }
}
