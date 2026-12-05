//! The chart's bar series: closed bars plus an optional forming (last) bar, with per-bar metadata
//! precomputed when data arrives (regular-hours flag, local time, time-axis mark), so rendering
//! never converts time zones or evaluates sessions per bar per frame.

use std::sync::Arc;

use jiff::civil::DateTime;
use jiff::Timestamp;
use tenv_core::{Bar, BarUpdate, SessionSchedule, Timeframe, UtcSpan};

use crate::timelabels::TimeMark;

/// Per-bar data derived once on insertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarMeta {
    /// Bar starts inside regular trading hours (always `true` for daily and longer bars).
    pub rth: bool,
    /// Local time used for labels: the exchange wall-clock time for intraday bars, midnight of
    /// the trading date for daily and longer bars.
    pub local: DateTime,
    /// Highest calendar boundary crossed between the previous bar and this one.
    pub mark: TimeMark,
}

/// Classifies timestamps as regular trading hours, caching the regular-hours spans of the last
/// trading day looked up. Gives the same answer as [`SessionSchedule::is_regular_hours`] but
/// costs a range check for consecutive bars of the same day.
#[derive(Debug, Clone)]
pub struct RthClassifier {
    schedule: Arc<SessionSchedule>,
    /// `[start, end)` of the cached trading day and the regular spans that can contain times in
    /// it (those of the day itself and of the next day, whose override may start early).
    cached: Option<(Timestamp, Timestamp, Vec<UtcSpan>)>,
}

impl RthClassifier {
    pub fn new(schedule: Arc<SessionSchedule>) -> Self {
        Self {
            schedule,
            cached: None,
        }
    }

    pub fn schedule(&self) -> &Arc<SessionSchedule> {
        &self.schedule
    }

    /// Whether `t` lies inside regular trading hours.
    pub fn is_regular(&mut self, t: Timestamp) -> bool {
        if !tenv_core::is_supported_time(t) {
            return false;
        }
        let hit = matches!(&self.cached, Some((s, e, _)) if *s <= t && t < *e);
        if !hit {
            let date = self.schedule.trading_date(t);
            let next = tenv_core::time::add_days(date, 1);
            let start = self.schedule.day_start_utc(date);
            let end = self.schedule.day_start_utc(next);
            let mut spans = self.schedule.regular_spans(date);
            spans.extend(self.schedule.regular_spans(next));
            // `trading_date` compares wall-clock times; guard against a DST edge putting `t`
            // outside the computed UTC range by falling back to an exact, uncached check.
            if !(start <= t && t < end) {
                self.cached = None;
                return self.schedule.is_regular_hours(t);
            }
            self.cached = Some((start, end, spans));
        }
        match &self.cached {
            Some((_, _, spans)) => spans.iter().any(|s| s.contains(t)),
            None => false,
        }
    }
}

/// What [`BarSeries::apply_update`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeriesChange {
    /// Bars appended at the end.
    pub appended: usize,
    /// Bars inserted before the previous last bar (shifting indices of later bars).
    pub inserted: usize,
    /// An existing bar was replaced.
    pub replaced: bool,
}

impl SeriesChange {
    pub fn any(&self) -> bool {
        self.appended > 0 || self.inserted > 0 || self.replaced
    }
}

/// Most bars a series takes from history and scroll-back (about 55 MB with metadata). Older bars
/// beyond it are not loaded, so scrolling back (or a huge history answer from the data source)
/// cannot grow memory without bound.
pub const MAX_BARS: usize = 500_000;

/// Bars of one instrument and timeframe, oldest first, strictly increasing in time.
#[derive(Debug, Clone)]
pub struct BarSeries {
    timeframe: Timeframe,
    bars: Vec<Bar>,
    meta: Vec<BarMeta>,
    /// The last bar is still forming.
    last_forming: bool,
    rth: RthClassifier,
}

impl BarSeries {
    pub fn new(timeframe: Timeframe, schedule: Arc<SessionSchedule>) -> Self {
        Self {
            timeframe,
            bars: Vec::new(),
            meta: Vec::new(),
            last_forming: false,
            rth: RthClassifier::new(schedule),
        }
    }

    pub fn timeframe(&self) -> Timeframe {
        self.timeframe
    }

    pub fn schedule(&self) -> &Arc<SessionSchedule> {
        self.rth.schedule()
    }

    pub fn len(&self) -> usize {
        self.bars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bars.is_empty()
    }

    pub fn bars(&self) -> &[Bar] {
        &self.bars
    }

    pub fn meta(&self) -> &[BarMeta] {
        &self.meta
    }

    pub fn get(&self, i: usize) -> Option<&Bar> {
        self.bars.get(i)
    }

    pub fn last(&self) -> Option<&Bar> {
        self.bars.last()
    }

    pub fn first_time(&self) -> Option<Timestamp> {
        self.bars.first().map(|b| b.time)
    }

    /// Whether the last bar is still forming.
    pub fn last_is_forming(&self) -> bool {
        self.last_forming
    }

    /// `true` if any bar has volume (indices have none: the volume pane is then hidden).
    pub fn has_volume(&self) -> bool {
        self.bars.iter().rev().take(512).any(|b| b.volume > 0.0)
    }

    /// Replaces the session schedule (e.g. with the exchange's actual hours from contract
    /// details) and recomputes the per-bar metadata. No-op if `schedule` is the same.
    pub fn set_schedule(&mut self, schedule: Arc<SessionSchedule>) {
        if Arc::ptr_eq(self.rth.schedule(), &schedule) || **self.rth.schedule() == *schedule {
            return;
        }
        self.rth = RthClassifier::new(schedule);
        self.rebuild_meta();
    }

    /// Removes all bars.
    pub fn clear(&mut self) {
        self.bars.clear();
        self.meta.clear();
        self.last_forming = false;
    }

    /// Replaces the series with `history` (oldest first; invalid bars are dropped, unsorted or
    /// duplicate input is normalized). Bars already held that are at or after the last
    /// history bar (live updates that arrived first) are kept, because they are newer.
    pub fn set_history(&mut self, history: Vec<Bar>) {
        let newest_hist = history
            .iter()
            .filter(|b| b.is_valid())
            .map(|b| b.time)
            .max();
        let keep_from = match newest_hist {
            Some(t) => self.bars.partition_point(|b| b.time < t),
            None => 0,
        };
        let live: Vec<Bar> = self.bars.drain(keep_from..).collect();
        let live_forming = self.last_forming;
        let mut bars: Vec<Bar> = history.into_iter().filter(Bar::is_valid).collect();
        bars.sort_by_key(|b| b.time);
        dedup_keep_last(&mut bars);
        if bars.len() > MAX_BARS {
            bars.drain(..bars.len() - MAX_BARS);
        }
        self.bars = bars;
        self.last_forming = false;
        self.rebuild_meta();
        let n = live.len();
        for (k, bar) in live.into_iter().enumerate() {
            self.upsert(bar, live_forming && k + 1 == n);
        }
    }

    /// Prepends older bars (scroll-back). Only bars strictly older than the current first bar
    /// are taken. Returns the number of bars inserted at the front.
    pub fn prepend(&mut self, older: &[Bar]) -> usize {
        let limit = self.first_time();
        let mut add: Vec<Bar> = older
            .iter()
            .filter(|b| b.is_valid() && limit.is_none_or(|t| b.time < t))
            .copied()
            .collect();
        if add.is_empty() {
            return 0;
        }
        add.sort_by_key(|b| b.time);
        dedup_keep_last(&mut add);
        // Keep the newest of the older bars that still fit under the cap; none fit = history
        // exhausted for the scroll-back trigger.
        let room = MAX_BARS.saturating_sub(self.bars.len());
        if add.len() > room {
            add.drain(..add.len() - room);
        }
        if add.is_empty() {
            return 0;
        }
        let n = add.len();
        let mut meta = Vec::with_capacity(n);
        let mut prev: Option<DateTime> = None;
        for b in &add {
            let m = self.make_meta(b.time, prev);
            prev = Some(m.local);
            meta.push(m);
        }
        // In place: grows the existing buffers (no fresh copy of the whole series).
        self.bars.splice(0..0, add);
        self.meta.splice(0..0, meta);
        // The old first bar now has a predecessor: recompute its mark.
        self.refresh_mark(n);
        n
    }

    /// Applies a live update: closed bars, then the forming bar.
    pub fn apply_update(&mut self, update: &BarUpdate) -> SeriesChange {
        let mut change = SeriesChange::default();
        for bar in &update.closed {
            merge_change(&mut change, self.upsert(*bar, false));
        }
        if let Some(f) = update.forming {
            merge_change(&mut change, self.upsert(f, true));
        }
        change
    }

    /// Inserts or replaces one bar by timestamp.
    pub fn upsert(&mut self, bar: Bar, forming: bool) -> SeriesChange {
        if !bar.is_valid() {
            return SeriesChange::default();
        }
        let last_time = self.bars.last().map(|b| b.time);
        match last_time {
            None => {
                self.push(bar);
                self.last_forming = forming;
                SeriesChange {
                    appended: 1,
                    ..Default::default()
                }
            }
            Some(t) if bar.time > t => {
                self.push(bar);
                self.last_forming = forming;
                SeriesChange {
                    appended: 1,
                    ..Default::default()
                }
            }
            Some(t) if bar.time == t => {
                if let Some(last) = self.bars.last_mut() {
                    *last = bar;
                }
                self.last_forming = forming;
                SeriesChange {
                    replaced: true,
                    ..Default::default()
                }
            }
            Some(_) => match self.bars.binary_search_by_key(&bar.time, |b| b.time) {
                Ok(i) => {
                    self.bars[i] = bar;
                    SeriesChange {
                        replaced: true,
                        ..Default::default()
                    }
                }
                Err(i) => {
                    let prev = i.checked_sub(1).map(|p| self.meta[p].local);
                    let m = self.make_meta(bar.time, prev);
                    self.bars.insert(i, bar);
                    self.meta.insert(i, m);
                    self.refresh_mark(i + 1);
                    SeriesChange {
                        inserted: 1,
                        ..Default::default()
                    }
                }
            },
        }
    }

    /// Index of the last bar with `time <= t`, if any.
    pub fn index_at_or_before(&self, t: Timestamp) -> Option<usize> {
        self.bars.partition_point(|b| b.time <= t).checked_sub(1)
    }

    fn push(&mut self, bar: Bar) {
        let prev = self.meta.last().map(|m| m.local);
        let m = self.make_meta(bar.time, prev);
        self.bars.push(bar);
        self.meta.push(m);
    }

    fn rebuild_meta(&mut self) {
        self.meta.clear();
        self.meta.reserve(self.bars.len());
        let mut prev = None;
        for i in 0..self.bars.len() {
            let m = self.make_meta(self.bars[i].time, prev);
            prev = Some(m.local);
            self.meta.push(m);
        }
    }

    fn refresh_mark(&mut self, i: usize) {
        if i < self.meta.len() {
            let prev = i.checked_sub(1).map(|p| self.meta[p].local);
            self.meta[i].mark = TimeMark::between(prev, self.meta[i].local);
        }
    }

    fn make_meta(&mut self, t: Timestamp, prev: Option<DateTime>) -> BarMeta {
        let intraday = self.timeframe.is_intraday();
        let rth = !intraday || self.rth.is_regular(t);
        let sched = self.rth.schedule();
        let local = if intraday {
            sched.timezone().to_datetime(t)
        } else {
            sched
                .trading_date(t)
                .to_datetime(jiff::civil::Time::midnight())
        };
        BarMeta {
            rth,
            local,
            mark: TimeMark::between(prev, local),
        }
    }
}

fn merge_change(acc: &mut SeriesChange, c: SeriesChange) {
    acc.appended += c.appended;
    acc.inserted += c.inserted;
    acc.replaced |= c.replaced;
}

/// Removes consecutive bars with equal timestamps, keeping the last of each run.
fn dedup_keep_last(bars: &mut Vec<Bar>) {
    if bars.len() < 2 {
        return;
    }
    let mut out = 0;
    for i in 0..bars.len() {
        if out > 0 && bars[out - 1].time == bars[i].time {
            bars[out - 1] = bars[i];
        } else {
            bars[out] = bars[i];
            out += 1;
        }
    }
    bars.truncate(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::SignedDuration;

    fn ny(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> Timestamp {
        date(y, mo, d)
            .at(h, mi, 0, 0)
            .in_tz("America/New_York")
            .unwrap()
            .timestamp()
    }

    fn bar(t: Timestamp, c: f64) -> Bar {
        Bar::new(t, c, c + 1.0, c - 1.0, c, 100.0)
    }

    fn stock_series(tf: Timeframe) -> BarSeries {
        BarSeries::new(tf, Arc::new(SessionSchedule::us_equities()))
    }

    #[test]
    fn set_schedule_recomputes_rth_flags() {
        let mut s = stock_series(Timeframe::Min5);
        // 2026-03-05 (Thursday) 10:00 ET is regular hours by the template.
        let t = ny(2026, 3, 5, 10, 0);
        s.set_history(vec![bar(t, 10.0)]);
        assert!(s.meta()[0].rth);
        // The exchange reports the day as closed for regular trading (e.g. a holiday with only
        // an extended session).
        let mut sched = SessionSchedule::us_equities();
        sched
            .apply_ib_hours("20260305:0400-20260305:2000", "20260305:CLOSED")
            .unwrap();
        s.set_schedule(Arc::new(sched));
        assert!(!s.meta()[0].rth);
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn rth_flags_match_schedule() {
        let sched = Arc::new(SessionSchedule::us_equities());
        let mut c = RthClassifier::new(sched.clone());
        // Every 5 minutes over a week including a weekend.
        let mut t = ny(2026, 3, 5, 0, 0);
        let end = ny(2026, 3, 11, 0, 0);
        let mut n = 0;
        while t < end {
            assert_eq!(c.is_regular(t), sched.is_regular_hours(t), "at {t}");
            t += SignedDuration::from_mins(5);
            n += 1;
        }
        assert!(n > 1000);
        // DST switch (2026-03-08) and futures with a previous-evening day start.
        let fut = Arc::new(SessionSchedule::cme_equity_futures());
        let mut c = RthClassifier::new(fut.clone());
        let mut t = ny(2026, 3, 6, 0, 0);
        while t < ny(2026, 3, 10, 0, 0) {
            assert_eq!(c.is_regular(t), fut.is_regular_hours(t), "at {t}");
            t += SignedDuration::from_mins(15);
        }
    }

    #[test]
    fn meta_precomputed_on_insert() {
        let mut s = stock_series(Timeframe::Min5);
        s.set_history(vec![
            bar(ny(2026, 3, 5, 9, 25), 10.0),
            bar(ny(2026, 3, 5, 9, 30), 11.0),
            bar(ny(2026, 3, 5, 16, 0), 12.0),
        ]);
        let rth: Vec<bool> = s.meta().iter().map(|m| m.rth).collect();
        assert_eq!(rth, vec![false, true, false]);
        assert_eq!(s.meta()[1].local.hour(), 9);
        assert_eq!(s.meta()[1].mark, TimeMark::Min30);
        // Daily bars are always "regular" and labelled by trading date.
        let mut d = stock_series(Timeframe::Day1);
        d.set_history(vec![bar(ny(2026, 3, 5, 4, 0), 1.0)]);
        assert!(d.meta()[0].rth);
        assert_eq!(d.meta()[0].local.date(), date(2026, 3, 5));
    }

    #[test]
    fn history_is_normalized_and_keeps_newer_live_bars() {
        let mut s = stock_series(Timeframe::Min1);
        let t = |m: i8| ny(2026, 3, 5, 10, m);
        // Live updates arrived before history.
        s.upsert(bar(t(5), 5.0), false);
        s.upsert(bar(t(6), 6.0), true);
        let mut bad = bar(t(1), 1.0);
        bad.high = 0.0;
        s.set_history(vec![
            bar(t(3), 3.0),
            bar(t(2), 2.0),
            bad,
            bar(t(4), 4.0),
            bar(t(4), 4.5),
            bar(t(5), 4.9), // partial, superseded by the live bar
        ]);
        let closes: Vec<f64> = s.bars().iter().map(|b| b.close).collect();
        assert_eq!(closes, vec![2.0, 3.0, 4.5, 5.0, 6.0]);
        assert!(s.last_is_forming());
        assert_eq!(s.meta().len(), s.len());
    }

    #[test]
    fn upsert_appends_replaces_and_inserts() {
        let mut s = stock_series(Timeframe::Min1);
        let t = |m: i8| ny(2026, 3, 5, 10, m);
        assert_eq!(s.upsert(bar(t(1), 1.0), true).appended, 1);
        assert!(s.upsert(bar(t(1), 1.5), true).replaced);
        let c = s.apply_update(&BarUpdate {
            closed: vec![bar(t(1), 1.7)],
            forming: Some(bar(t(2), 2.0)),
            changed: true,
        });
        assert_eq!(c.appended, 1);
        assert!(c.replaced);
        assert_eq!(s.len(), 2);
        assert_eq!(s.bars()[0].close, 1.7);
        assert!(s.last_is_forming());
        assert_eq!(s.upsert(bar(t(0), 0.5), false).inserted, 1);
        assert_eq!(s.bars()[0].close, 0.5);
        assert_eq!(s.meta().len(), 3);
        let mut bad = bar(t(9), 1.0);
        bad.close = f64::NAN;
        assert!(!s.upsert(bad, false).any());
    }

    #[test]
    fn prepend_takes_only_older_bars() {
        let mut s = stock_series(Timeframe::Day1);
        let d = |day: i8| ny(2026, 3, day, 0, 0);
        s.set_history(vec![bar(d(10), 10.0), bar(d(11), 11.0)]);
        let n = s.prepend(&[bar(d(9), 9.0), bar(d(6), 6.0), bar(d(10), 99.0)]);
        assert_eq!(n, 2);
        let closes: Vec<f64> = s.bars().iter().map(|b| b.close).collect();
        assert_eq!(closes, vec![6.0, 9.0, 10.0, 11.0]);
        assert_eq!(s.meta()[2].mark, TimeMark::Day);
        assert_eq!(s.prepend(&[]), 0);
        assert_eq!(s.index_at_or_before(d(10)), Some(2));
        assert_eq!(s.index_at_or_before(d(1)), None);
    }

    #[test]
    fn series_size_is_capped() {
        // A data source that keeps answering scroll-back with older bars must not grow the
        // series (and memory) without bound.
        let t0 = Timestamp::from_second(1_767_000_000).unwrap();
        let at = |k: i64| t0 + SignedDuration::from_secs(5 * k);
        let mut s = BarSeries::new(Timeframe::Sec5, Arc::new(SessionSchedule::always_open()));
        let n = i64::try_from(MAX_BARS).unwrap();
        // An oversized history keeps its newest bars.
        s.set_history((-n - 10..10).map(|k| bar(at(k), 1.0)).collect());
        assert_eq!(s.len(), MAX_BARS);
        assert_eq!(s.last().map(|b| b.time), Some(at(9)));
        assert_eq!(s.first_time(), Some(at(-n + 10)));
        // Full: scroll-back adds nothing (the trigger then treats history as exhausted).
        assert_eq!(s.prepend(&[bar(at(-n - 100), 1.0)]), 0);
        assert_eq!(s.len(), MAX_BARS);
        // Partly full: only the newest older bars that fit are taken.
        s.set_history((0..n - 3).map(|k| bar(at(k), 1.0)).collect());
        let older: Vec<Bar> = (-10..0).map(|k| bar(at(k), 1.0)).collect();
        assert_eq!(s.prepend(&older), 3);
        assert_eq!(s.len(), MAX_BARS);
        assert_eq!(s.first_time(), Some(at(-3)));
        assert_eq!(s.meta().len(), MAX_BARS);
    }

    #[test]
    fn volume_detection() {
        let mut s = stock_series(Timeframe::Day1);
        assert!(!s.has_volume());
        let mut b = bar(ny(2026, 3, 5, 0, 0), 1.0);
        b.volume = 0.0;
        s.upsert(b, false);
        assert!(!s.has_volume());
        s.upsert(bar(ny(2026, 3, 6, 0, 0), 1.0), false);
        assert!(s.has_volume());
    }
}
