//! Time-axis labels.
//!
//! The time axis is bar-index based (no gaps for nights and weekends). Each bar carries a
//! [`TimeMark`]: the most significant calendar boundary crossed since the previous bar, computed
//! once when the bar arrives. Per frame, [`select_labels`] picks labels greedily from the most
//! significant mark down, skipping any that would come closer than a minimum spacing to one
//! already placed. Zooming out therefore drops minute labels first, then hours, days, months.

use std::fmt::Write as _;

use jiff::civil::{DateTime, Weekday};

/// Significance of the boundary at a bar, ordered from least to most significant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeMark {
    None,
    Minute,
    Min5,
    Min15,
    Min30,
    Hour,
    Hour6,
    Day,
    Month,
    Year,
}

impl TimeMark {
    /// All marks that get labels, most significant first.
    pub const LABELLED: [TimeMark; 9] = [
        TimeMark::Year,
        TimeMark::Month,
        TimeMark::Day,
        TimeMark::Hour6,
        TimeMark::Hour,
        TimeMark::Min30,
        TimeMark::Min15,
        TimeMark::Min5,
        TimeMark::Minute,
    ];

    /// The boundary crossed going from `prev` to `cur` (local times). The first bar (no
    /// predecessor) gets the mark of the boundary it sits on.
    pub fn between(prev: Option<DateTime>, cur: DateTime) -> TimeMark {
        let Some(prev) = prev else {
            return Self::aligned(cur);
        };
        if prev.year() != cur.year() {
            return TimeMark::Year;
        }
        if prev.month() != cur.month() {
            return TimeMark::Month;
        }
        if prev.day() != cur.day() {
            return TimeMark::Day;
        }
        let mp = minute_of_day(prev);
        let mc = minute_of_day(cur);
        for (mark, step) in INTRADAY_STEPS {
            if mp / step != mc / step {
                return mark;
            }
        }
        TimeMark::None
    }

    /// Mark of the boundary `t` sits on exactly.
    fn aligned(t: DateTime) -> TimeMark {
        let m = minute_of_day(t);
        if t.second() != 0 || t.subsec_nanosecond() != 0 {
            return TimeMark::None;
        }
        if m == 0 {
            return match (t.month(), t.day()) {
                (1, 1) => TimeMark::Year,
                (_, 1) => TimeMark::Month,
                _ => TimeMark::Day,
            };
        }
        INTRADAY_STEPS
            .into_iter()
            .find(|(_, step)| m % step == 0)
            .map_or(TimeMark::None, |(mark, _)| mark)
    }
}

const INTRADAY_STEPS: [(TimeMark, i32); 6] = [
    (TimeMark::Hour6, 360),
    (TimeMark::Hour, 60),
    (TimeMark::Min30, 30),
    (TimeMark::Min15, 15),
    (TimeMark::Min5, 5),
    (TimeMark::Minute, 1),
];

fn minute_of_day(t: DateTime) -> i32 {
    i32::from(t.hour()) * 60 + i32::from(t.minute())
}

/// A chosen label: bar index, its mark and screen x.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeLabel {
    pub index: usize,
    pub mark: TimeMark,
    pub x: f32,
    /// `false` while selecting for a boundary that did not fit; such entries still keep less
    /// significant labels away and are removed before [`select_labels`] returns.
    shown: bool,
}

/// Picks labels among bars `range` (inclusive) so that no two are closer than `min_spacing`
/// pixels, preferring more significant marks. A boundary that does not fit also keeps less
/// significant labels away from its position, so e.g. a weekly chart never shows a stray day
/// number where a month label was left out. `marks(i)` gives the mark of bar `i`, `x(i)` its
/// screen position. The result (sorted by x) is written into `out`, which is cleared first and
/// can be reused across frames to avoid allocation.
pub fn select_labels(
    range: std::ops::RangeInclusive<usize>,
    min_spacing: f32,
    marks: impl Fn(usize) -> TimeMark,
    x: impl Fn(usize) -> f32,
    out: &mut Vec<TimeLabel>,
) {
    out.clear();
    if range.is_empty() {
        return;
    }
    for level in TimeMark::LABELLED {
        for i in range.clone() {
            if marks(i) != level {
                continue;
            }
            let xi = x(i);
            let pos = out.partition_point(|l| l.x < xi);
            // Shown labels and suppressed boundaries of more significant levels block.
            let blocks = |l: &TimeLabel| l.shown || l.mark > level;
            let left_ok = out[..pos]
                .iter()
                .rev()
                .take_while(|l| xi - l.x < min_spacing)
                .all(|l| !blocks(l));
            let right_ok = out[pos..]
                .iter()
                .take_while(|l| l.x - xi < min_spacing)
                .all(|l| !blocks(l));
            out.insert(
                pos,
                TimeLabel {
                    index: i,
                    mark: level,
                    x: xi,
                    shown: left_ok && right_ok,
                },
            );
        }
    }
    out.retain(|l| l.shown);
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn month_name(t: DateTime) -> &'static str {
    let i = usize::try_from(t.month() - 1).unwrap_or(0);
    MONTHS.get(i).copied().unwrap_or("?")
}

fn weekday_name(w: Weekday) -> &'static str {
    match w {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

/// Writes the axis label for a bar at local time `t` with mark `mark` into `buf` (cleared first).
pub fn format_axis_label(buf: &mut String, t: DateTime, mark: TimeMark, intraday: bool) {
    buf.clear();
    let _ = match mark {
        TimeMark::Year => write!(buf, "{}", t.year()),
        TimeMark::Month => write!(buf, "{}", month_name(t)),
        TimeMark::Day if intraday => write!(buf, "{} {}", weekday_name(t.weekday()), t.day()),
        TimeMark::Day => write!(buf, "{}", t.day()),
        _ => write!(buf, "{:02}:{:02}", t.hour(), t.minute()),
    };
}

/// Writes the crosshair time label for a bar at local time `t` into `buf` (cleared first).
/// `timeframe_secs` is the intraday bar length (`None` for daily and longer bars); `monthly`
/// selects the month-only format.
pub fn format_crosshair_label(
    buf: &mut String,
    t: DateTime,
    timeframe_secs: Option<u32>,
    monthly: bool,
) {
    buf.clear();
    let yy = t.year().rem_euclid(100);
    let _ = if monthly {
        write!(buf, "{} {}", month_name(t), t.year())
    } else {
        write!(
            buf,
            "{} {} {} '{:02}",
            weekday_name(t.weekday()),
            t.day(),
            month_name(t),
            yy
        )
    };
    if let Some(secs) = timeframe_secs {
        let _ = write!(buf, "  {:02}:{:02}", t.hour(), t.minute());
        if secs < 60 {
            let _ = write!(buf, ":{:02}", t.second());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn dt(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> DateTime {
        date(y, mo, d).at(h, mi, 0, 0)
    }

    #[test]
    fn marks_between_bars() {
        use TimeMark::*;
        let m = |a, b| TimeMark::between(Some(a), b);
        assert_eq!(m(dt(2025, 12, 31, 15, 0), dt(2026, 1, 2, 9, 30)), Year);
        assert_eq!(m(dt(2026, 2, 27, 15, 0), dt(2026, 3, 2, 9, 30)), Month);
        assert_eq!(m(dt(2026, 3, 2, 15, 55), dt(2026, 3, 3, 4, 0)), Day);
        assert_eq!(m(dt(2026, 3, 2, 11, 55), dt(2026, 3, 2, 12, 0)), Hour6);
        assert_eq!(m(dt(2026, 3, 2, 10, 55), dt(2026, 3, 2, 11, 0)), Hour);
        assert_eq!(m(dt(2026, 3, 2, 9, 25), dt(2026, 3, 2, 9, 30)), Min30);
        assert_eq!(m(dt(2026, 3, 2, 9, 40), dt(2026, 3, 2, 9, 45)), Min15);
        assert_eq!(m(dt(2026, 3, 2, 9, 34), dt(2026, 3, 2, 9, 35)), Min5);
        assert_eq!(m(dt(2026, 3, 2, 9, 31), dt(2026, 3, 2, 9, 32)), Minute);
        assert_eq!(
            m(
                date(2026, 3, 2).at(9, 31, 5, 0),
                date(2026, 3, 2).at(9, 31, 10, 0)
            ),
            None
        );
        // 1-hour bars starting at :30 still mark the hour they cross.
        assert_eq!(m(dt(2026, 3, 2, 9, 30), dt(2026, 3, 2, 10, 30)), Hour);
    }

    #[test]
    fn first_bar_gets_aligned_mark() {
        use TimeMark::*;
        assert_eq!(TimeMark::between(Option::None, dt(2026, 1, 1, 0, 0)), Year);
        assert_eq!(TimeMark::between(Option::None, dt(2026, 3, 1, 0, 0)), Month);
        assert_eq!(TimeMark::between(Option::None, dt(2026, 3, 4, 0, 0)), Day);
        assert_eq!(
            TimeMark::between(Option::None, dt(2026, 3, 4, 9, 30)),
            Min30
        );
        assert_eq!(
            TimeMark::between(Option::None, dt(2026, 3, 4, 9, 31)),
            Minute
        );
        assert_eq!(
            TimeMark::between(Option::None, date(2026, 3, 4).at(9, 31, 5, 0)),
            None
        );
    }

    #[test]
    fn selection_prefers_significant_marks_and_respects_spacing() {
        // 100 bars, 10 px apart. Day mark at 50, hour marks every 12 bars, minute elsewhere.
        let marks = |i: usize| {
            if i == 50 {
                TimeMark::Day
            } else if i.is_multiple_of(12) {
                TimeMark::Hour
            } else {
                TimeMark::Minute
            }
        };
        let x = |i: usize| i as f32 * 10.0;
        let mut out = Vec::new();
        select_labels(0..=99, 80.0, marks, x, &mut out);
        assert!(out.iter().any(|l| l.index == 50 && l.mark == TimeMark::Day));
        // Hour 48 is too close to the day label (20 px).
        assert!(!out.iter().any(|l| l.index == 48));
        for w in out.windows(2) {
            assert!(w[1].x - w[0].x >= 80.0, "{w:?}");
            assert!(w[0].index < w[1].index);
        }
        // Wide spacing: only the most significant labels survive.
        select_labels(0..=99, 2000.0, marks, x, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].index, 50);
        // Tight spacing: every bar gets a label.
        select_labels(0..=99, 5.0, marks, x, &mut out);
        assert_eq!(out.len(), 100);
        #[allow(clippy::reversed_empty_ranges)]
        select_labels(5..=4, 5.0, marks, x, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn suppressed_boundaries_keep_lesser_labels_away() {
        // Weekly-like: month marks every 4 bars (40 px), day marks in between.
        let marks = |i: usize| {
            if i.is_multiple_of(4) {
                TimeMark::Month
            } else {
                TimeMark::Day
            }
        };
        let x = |i: usize| i as f32 * 10.0;
        let mut out = Vec::new();
        select_labels(0..=20, 72.0, marks, x, &mut out);
        // Months at 0, 80, 160 fit; months at 40, 120, 200 do not, and no day label may take
        // their place.
        let idx: Vec<usize> = out.iter().map(|l| l.index).collect();
        assert_eq!(idx, vec![0, 8, 16]);
        assert!(out.iter().all(|l| l.mark == TimeMark::Month));
    }

    #[test]
    fn label_formats() {
        let mut s = String::new();
        let t = dt(2026, 3, 3, 9, 35);
        format_axis_label(&mut s, t, TimeMark::Year, true);
        assert_eq!(s, "2026");
        format_axis_label(&mut s, t, TimeMark::Month, false);
        assert_eq!(s, "Mar");
        format_axis_label(&mut s, t, TimeMark::Day, true);
        assert_eq!(s, "Tue 3");
        format_axis_label(&mut s, t, TimeMark::Day, false);
        assert_eq!(s, "3");
        format_axis_label(&mut s, t, TimeMark::Min5, true);
        assert_eq!(s, "09:35");
        format_crosshair_label(&mut s, t, Some(300), false);
        assert_eq!(s, "Tue 3 Mar '26  09:35");
        format_crosshair_label(&mut s, date(2026, 3, 3).at(9, 35, 5, 0), Some(5), false);
        assert_eq!(s, "Tue 3 Mar '26  09:35:05");
        format_crosshair_label(&mut s, t, None, false);
        assert_eq!(s, "Tue 3 Mar '26");
        format_crosshair_label(&mut s, t, None, true);
        assert_eq!(s, "Mar 2026");
    }
}
