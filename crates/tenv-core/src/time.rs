//! Small, overflow-safe helpers on top of [`jiff`] shared by sessions, aggregation and backends.
//!
//! - [`time_zone`] resolves IANA names: the system time-zone database (`/usr/share/zoneinfo`)
//!   first, the copy bundled into the binary as a fallback, an error for unknown names.
//! - [`floor_second`] / [`floor_to`] floor timestamps towards negative infinity (jiff's
//!   [`Timestamp::as_second`] truncates towards zero, which differs for pre-1970 instants with a
//!   fractional second).
//! - [`add_days`] adds calendar days without panicking at the edges of the representable range.

use std::sync::OnceLock;

use jiff::civil::{Date, Time};
use jiff::tz::{TimeZone, TimeZoneDatabase};
use jiff::{Span, Timestamp};

/// Seconds per civil day.
pub const SECS_PER_DAY: i64 = 86_400;

/// Maximum accepted length of a time-zone name (longest IANA name is ~32 bytes).
const MAX_TZ_NAME_LEN: usize = 64;

/// Error for a time-zone name that is not in the system or bundled IANA database.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown time zone `{0}`")]
pub struct UnknownTimeZone(pub String);

/// The bundled IANA database (compiled into the binary via jiff's `tzdb-bundle-always`).
fn bundled_db() -> &'static TimeZoneDatabase {
    static DB: OnceLock<TimeZoneDatabase> = OnceLock::new();
    DB.get_or_init(TimeZoneDatabase::bundled)
}

/// Looks up an IANA time zone such as `"America/New_York"`.
///
/// The system database (`/usr/share/zoneinfo` on Linux, or `TZDIR`) takes priority so OS tzdata
/// updates apply without a rebuild. If the system database is missing or does not know the name,
/// the bundled copy is used. Unknown names, and names that are not IANA identifiers (fixed
/// offsets, POSIX TZ strings), are an error.
pub fn time_zone(name: &str) -> Result<TimeZone, UnknownTimeZone> {
    let unknown = || UnknownTimeZone(name.chars().take(MAX_TZ_NAME_LEN).collect());
    if name.is_empty() || name.len() > MAX_TZ_NAME_LEN {
        return Err(unknown());
    }
    jiff::tz::db()
        .get(name)
        .or_else(|_| bundled_db().get(name))
        .map_err(|_| unknown())
}

/// Unix seconds of `t`, floored (so `-0.5 s` is `-1`, like `chrono::DateTime::timestamp`).
pub fn floor_second(t: Timestamp) -> i64 {
    let s = t.as_second();
    if t.subsec_nanosecond() < 0 {
        s - 1
    } else {
        s
    }
}

/// `t` floored to a multiple of `step` seconds since the Unix epoch (`step >= 1`). Returns `t`
/// unchanged if the result is not representable.
pub fn floor_to(t: Timestamp, step: i64) -> Timestamp {
    let step = step.max(1);
    let s = floor_second(t).div_euclid(step) * step;
    Timestamp::from_second(s).unwrap_or(t)
}

/// `date + n` days, or `date` unchanged if the result is outside jiff's range.
pub fn add_days(date: Date, n: i64) -> Date {
    if n == 0 {
        return date;
    }
    Span::new()
        .try_days(n)
        .and_then(|span| date.checked_add(span))
        .unwrap_or(date)
}

/// Parses exactly 8 ASCII digits `YYYYMMDD` (IB dates); `None` for anything else or an invalid
/// calendar date.
pub fn parse_yyyymmdd(s: &str) -> Option<Date> {
    let b = s.as_bytes();
    if b.len() != 8 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i16>().ok();
    let (y, m, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    Date::new(y, i8::try_from(m).ok()?, i8::try_from(d).ok()?).ok()
}

/// Seconds since midnight of a civil time (whole seconds).
pub fn seconds_of_day(t: Time) -> i64 {
    i64::from(t.hour()) * 3_600 + i64::from(t.minute()) * 60 + i64::from(t.second())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn time_zone_lookup() {
        for name in [
            "America/New_York",
            "America/Chicago",
            "Asia/Tokyo",
            "Australia/Lord_Howe",
            "UTC",
        ] {
            let tz = time_zone(name).unwrap();
            assert!(tz.iana_name().is_some(), "{name}");
        }
        assert_eq!(
            time_zone("Mars/Olympus_Mons"),
            Err(UnknownTimeZone("Mars/Olympus_Mons".into()))
        );
        assert!(time_zone("").is_err());
        assert!(time_zone(&"A/".repeat(1000)).is_err());
        // POSIX strings and offsets are not IANA names.
        assert!(time_zone("EST5EDT,M3.2.0,M11.1.0").is_err());
        assert!(time_zone("+05:00").is_err());
        assert!(time_zone("../../etc/passwd").is_err());
    }

    #[test]
    fn bundled_database_knows_the_builtin_zones() {
        for name in ["America/New_York", "America/Chicago", "UTC"] {
            assert!(bundled_db().get(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn floors_toward_negative_infinity() {
        let t = Timestamp::new(-5, -500_000_000).unwrap();
        assert_eq!(floor_second(t), -6);
        assert_eq!(floor_second(Timestamp::new(5, 500_000_000).unwrap()), 5);
        assert_eq!(floor_to(t, 5).as_second(), -10);
        assert_eq!(
            floor_to(Timestamp::from_second(62).unwrap(), 60).as_second(),
            60
        );
        assert_eq!(floor_to(Timestamp::MIN, 60), Timestamp::MIN);
    }

    #[test]
    fn add_days_saturates() {
        assert_eq!(add_days(date(2026, 2, 27), 2), date(2026, 3, 1));
        assert_eq!(add_days(date(2026, 3, 1), -1), date(2026, 2, 28));
        assert_eq!(add_days(Date::MAX, 1), Date::MAX);
        assert_eq!(add_days(Date::MIN, -1), Date::MIN);
        assert_eq!(add_days(Date::MIN, i64::MAX), Date::MIN);
    }

    #[test]
    fn parses_ib_dates_strictly() {
        assert_eq!(parse_yyyymmdd("20261124"), Some(date(2026, 11, 24)));
        assert_eq!(parse_yyyymmdd("00010101"), Some(date(1, 1, 1)));
        for bad in [
            "2026112",
            "202611245",
            "20261324",
            "20260230",
            "2026-1-1",
            "+2026112",
            "２０２６１１２４",
            "",
        ] {
            assert_eq!(parse_yyyymmdd(bad), None, "{bad}");
        }
    }

    #[test]
    fn seconds_of_day_counts_whole_seconds() {
        assert_eq!(seconds_of_day(Time::constant(9, 30, 15, 999)), 34_215);
        assert_eq!(seconds_of_day(Time::midnight()), 0);
    }
}
