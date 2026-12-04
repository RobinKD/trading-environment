//! Bar cache: completed historical bars and the time ranges they cover.
//!
//! A series is identified by [`SeriesKey`] (contract identity, timeframe, RTH flag). Each stored
//! history response records the range `[start, end)` it covers; bars may be absent inside it
//! (closed sessions, no trades), so "no bar" inside a covered range means "there is none", not
//! "unknown". Ranges are merged when they overlap or touch, and
//! [`Store::missing_ranges`] tells the history path which parts of a request still have to be
//! fetched.
//!
//! Only completed bars are stored: [`Store::put_bars`] drops every bar at or after
//! `complete_before` (the start of the bucket forming "now", see [`forming_cutoff`]) and clips
//! the recorded coverage there, so the forming bar is always re-requested.
//!
//! Writes are idempotent: a response replaces the stored bars inside its covered range.
//! Times are stored in whole Unix seconds (IB bars are second-aligned).
//!
//! Wiring this into the history request path is part of the TWS backend (increment 4); the
//! mock is never cached.

use jiff::Timestamp;
use rusqlite::{params, OptionalExtension, Transaction};
use tenv_core::{
    bucket_for, Bar, ContractKey, ContractRef, SessionMode, SessionSchedule, Timeframe,
};

use crate::ranges::{merge, subtract, Span, TimeRange};
use crate::{Result, Store, StoreError};

/// Identity of a cached bar series.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SeriesKey {
    pub contract: ContractKey,
    pub timeframe: Timeframe,
    pub regular_hours_only: bool,
}

impl SeriesKey {
    pub fn new(contract: &ContractRef, timeframe: Timeframe, regular_hours_only: bool) -> Self {
        Self {
            contract: contract.key(),
            timeframe,
            regular_hours_only,
        }
    }

    fn contract_text(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.contract)?)
    }
}

/// The start of the bar forming at `now`: bars at or after it are not complete yet. Pass it as
/// `complete_before` to [`Store::put_bars`].
pub fn forming_cutoff(
    schedule: &SessionSchedule,
    timeframe: Timeframe,
    regular_hours_only: bool,
    now: Timestamp,
) -> Timestamp {
    let mode = SessionMode::from_regular_hours_only(regular_hours_only);
    bucket_for(schedule, timeframe, mode, now).start
}

fn series_id(tx: &Transaction<'_>, key: &SeriesKey, create: bool) -> Result<Option<i64>> {
    let contract = key.contract_text()?;
    let tf = key.timeframe.label();
    let rth = i64::from(key.regular_hours_only);
    let found: Option<i64> = tx
        .query_row(
            "SELECT id FROM bar_series WHERE contract_key = ?1 AND timeframe = ?2 AND rth = ?3",
            params![contract, tf, rth],
            |r| r.get(0),
        )
        .optional()?;
    if found.is_some() || !create {
        return Ok(found);
    }
    tx.execute(
        "INSERT INTO bar_series (contract_key, timeframe, rth) VALUES (?1, ?2, ?3)",
        params![contract, tf, rth],
    )?;
    Ok(Some(tx.last_insert_rowid()))
}

/// Bars per multi-row `INSERT` (9 parameters each, far below SQLite's 32766-parameter limit).
/// One statement per 100 bars instead of one per bar makes storing a large history response
/// about 40% faster.
const INSERT_CHUNK: usize = 100;

/// `INSERT OR REPLACE` of `rows` bars. SQLite applies the rows in order, so a later bar with
/// the same time replaces an earlier one, as with one statement per bar.
fn insert_sql(rows: usize) -> String {
    let mut sql = String::from(
        "INSERT OR REPLACE INTO bars (series_id, time, open, high, low, close, volume, wap, count) \
         VALUES ",
    );
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str("(?,?,?,?,?,?,?,?,?)");
    }
    sql
}

fn ranges_of(tx: &Transaction<'_>, series: i64) -> Result<Vec<Span>> {
    let mut stmt = tx.prepare(
        "SELECT start_time, end_time FROM bar_ranges WHERE series_id = ?1 ORDER BY start_time",
    )?;
    let v = stmt
        .query_map(params![series], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<Span>>>()?;
    Ok(v)
}

fn row_to_bar(r: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, Bar)> {
    let t: i64 = r.get(0)?;
    let count: Option<i64> = r.get(7)?;
    Ok((
        t,
        Bar {
            time: Timestamp::UNIX_EPOCH,
            open: r.get(1)?,
            high: r.get(2)?,
            low: r.get(3)?,
            close: r.get(4)?,
            volume: r.get(5)?,
            wap: r.get(6)?,
            count: count.and_then(|c| u64::try_from(c).ok()),
        },
    ))
}

impl Store {
    /// Stores one history response: `bars` covering `covered`. Bars at or after
    /// `complete_before` (still forming) are dropped and the recorded coverage ends there; bars
    /// outside the covered range, invalid bars and bars not on a whole second are skipped. The
    /// stored bars inside the (clipped) range are replaced, so repeating a write is a no-op.
    /// Returns the number of bars stored.
    pub fn put_bars(
        &mut self,
        key: &SeriesKey,
        bars: &[Bar],
        covered: TimeRange,
        complete_before: Timestamp,
    ) -> Result<usize> {
        let end = covered.end.min(complete_before);
        let Some(range) = TimeRange::new(covered.start, end) else {
            return Ok(0);
        };
        let Some((s, e)) = range.inner_seconds() else {
            return Ok(0);
        };
        let tx = self.conn_mut().transaction()?;
        let series = series_id(&tx, key, true)?
            .ok_or(StoreError::Corrupt("bar series not created".into()))?;
        tx.execute(
            "DELETE FROM bars WHERE series_id = ?1 AND time >= ?2 AND time < ?3",
            params![series, s, e],
        )?;
        let keep: Vec<(i64, &Bar)> = bars
            .iter()
            .filter_map(|b| {
                let t = b.time.as_second();
                let ok = b.is_valid() && b.time.subsec_nanosecond() == 0 && t >= s && t < e;
                ok.then_some((t, b))
            })
            .collect();
        for chunk in keep.chunks(INSERT_CHUNK) {
            let mut stmt = tx.prepare_cached(&insert_sql(chunk.len()))?;
            for (k, (t, b)) in chunk.iter().enumerate() {
                let i = k * 9 + 1;
                let count = b.count.map(|c| i64::try_from(c).unwrap_or(i64::MAX));
                stmt.raw_bind_parameter(i, series)?;
                stmt.raw_bind_parameter(i + 1, t)?;
                stmt.raw_bind_parameter(i + 2, b.open)?;
                stmt.raw_bind_parameter(i + 3, b.high)?;
                stmt.raw_bind_parameter(i + 4, b.low)?;
                stmt.raw_bind_parameter(i + 5, b.close)?;
                stmt.raw_bind_parameter(i + 6, b.volume)?;
                stmt.raw_bind_parameter(i + 7, b.wap)?;
                stmt.raw_bind_parameter(i + 8, count)?;
            }
            stmt.raw_execute()?;
        }
        let stored = keep.len();
        let skipped = bars.len() - stored;
        if skipped > 0 {
            tracing::debug!("bar cache: skipped {skipped} bars outside {s}..{e} or invalid");
        }
        // Merge the new coverage with every range it overlaps or touches.
        let mut touching: Vec<Span> = {
            let mut stmt = tx.prepare(
                "SELECT start_time, end_time FROM bar_ranges
                 WHERE series_id = ?1 AND start_time <= ?3 AND end_time >= ?2",
            )?;
            let rows = stmt
                .query_map(params![series, s, e], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<Span>>>()?;
            rows
        };
        tx.execute(
            "DELETE FROM bar_ranges WHERE series_id = ?1 AND start_time <= ?3 AND end_time >= ?2",
            params![series, s, e],
        )?;
        touching.push((s, e));
        merge(&mut touching);
        for (a, b) in touching {
            tx.execute(
                "INSERT INTO bar_ranges (series_id, start_time, end_time) VALUES (?1, ?2, ?3)",
                params![series, a, b],
            )?;
        }
        tx.commit()?;
        Ok(stored)
    }

    /// Cached bars with `range.start <= time < range.end`, oldest first.
    pub fn cached_bars(&mut self, key: &SeriesKey, range: TimeRange) -> Result<Vec<Bar>> {
        let (s, e) = range.outer_seconds();
        let tx = self.conn_mut().transaction()?;
        let Some(series) = series_id(&tx, key, false)? else {
            return Ok(Vec::new());
        };
        let mut stmt = tx.prepare(
            "SELECT time, open, high, low, close, volume, wap, count FROM bars
             WHERE series_id = ?1 AND time >= ?2 AND time < ?3 ORDER BY time",
        )?;
        let rows = stmt
            .query_map(params![series, s, e], row_to_bar)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (t, mut bar) in rows {
            let Ok(time) = Timestamp::from_second(t) else {
                tracing::warn!("bar cache: skipping bar with invalid time {t}");
                continue;
            };
            bar.time = time;
            if bar.is_valid() && range.contains(time) {
                out.push(bar);
            } else if !bar.is_valid() {
                tracing::warn!("bar cache: skipping invalid bar at {time}");
            }
        }
        Ok(out)
    }

    /// The covered ranges of a series, sorted and disjoint.
    pub fn cached_ranges(&mut self, key: &SeriesKey) -> Result<Vec<TimeRange>> {
        let tx = self.conn_mut().transaction()?;
        let Some(series) = series_id(&tx, key, false)? else {
            return Ok(Vec::new());
        };
        let mut spans = ranges_of(&tx, series)?;
        merge(&mut spans);
        Ok(spans
            .into_iter()
            .filter_map(TimeRange::from_seconds)
            .collect())
    }

    /// The parts of `want` that are not covered by the cache, oldest first: what still has to
    /// be requested from the backend.
    pub fn missing_ranges(&mut self, key: &SeriesKey, want: TimeRange) -> Result<Vec<TimeRange>> {
        let covered: Vec<Span> = self
            .cached_ranges(key)?
            .iter()
            .filter_map(TimeRange::inner_seconds)
            .collect();
        let (ws, we) = want.outer_seconds();
        Ok(subtract((ws, we), &covered)
            .into_iter()
            .filter_map(|(s, e)| {
                // Keep the caller's exact bounds at the ends of the request.
                let start = if s == ws {
                    want.start
                } else {
                    Timestamp::from_second(s).ok()?
                };
                let end = if e == we {
                    want.end
                } else {
                    Timestamp::from_second(e).ok()?
                };
                TimeRange::new(start, end)
            })
            .collect())
    }

    /// Removes a series' bars and coverage.
    pub fn clear_bars(&mut self, key: &SeriesKey) -> Result<()> {
        let tx = self.conn_mut().transaction()?;
        if let Some(series) = series_id(&tx, key, false)? {
            tx.execute("DELETE FROM bar_series WHERE id = ?1", params![series])?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    fn t(min: i64) -> Timestamp {
        Timestamp::from_second(1_781_599_980 + min * 60).unwrap()
    }

    fn r(a: i64, b: i64) -> TimeRange {
        TimeRange::new(t(a), t(b)).unwrap()
    }

    fn bar(min: i64, c: f64) -> Bar {
        Bar::new(t(min), c, c + 1.0, c - 1.0, c, 100.0)
    }

    fn key() -> SeriesKey {
        SeriesKey::new(
            &ContractRef::stock("AAPL", "NASDAQ"),
            Timeframe::Min1,
            false,
        )
    }

    fn mins(v: &[Bar]) -> Vec<i64> {
        v.iter()
            .map(|b| (b.time.as_second() - t(0).as_second()) / 60)
            .collect()
    }

    #[test]
    fn put_and_query() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        assert!(s.cached_bars(&k, r(0, 100)).unwrap().is_empty());
        assert_eq!(s.missing_ranges(&k, r(0, 100)).unwrap(), vec![r(0, 100)]);
        // Bars at 0..10 except a gap at 5 (no trades): the range still counts as covered.
        let bars: Vec<Bar> = (0..10).filter(|m| *m != 5).map(|m| bar(m, 10.0)).collect();
        assert_eq!(s.put_bars(&k, &bars, r(0, 10), t(1000)).unwrap(), 9);
        assert_eq!(
            mins(&s.cached_bars(&k, r(0, 100)).unwrap()),
            [0, 1, 2, 3, 4, 6, 7, 8, 9]
        );
        assert_eq!(mins(&s.cached_bars(&k, r(3, 7)).unwrap()), [3, 4, 6]);
        assert_eq!(s.missing_ranges(&k, r(0, 100)).unwrap(), vec![r(10, 100)]);
        assert!(s.missing_ranges(&k, r(2, 8)).unwrap().is_empty());
        // Idempotent.
        assert_eq!(s.put_bars(&k, &bars, r(0, 10), t(1000)).unwrap(), 9);
        assert_eq!(s.cached_bars(&k, r(0, 100)).unwrap().len(), 9);
        assert_eq!(s.cached_ranges(&k).unwrap(), vec![r(0, 10)]);
        // Other timeframe / RTH flag / contract are separate series.
        let k2 = SeriesKey {
            regular_hours_only: true,
            ..key()
        };
        assert!(s.cached_bars(&k2, r(0, 100)).unwrap().is_empty());
    }

    #[test]
    fn ranges_merge_and_bars_are_replaced() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        s.put_bars(&k, &[bar(0, 1.0), bar(1, 1.0)], r(0, 2), t(1000))
            .unwrap();
        s.put_bars(&k, &[bar(20, 1.0)], r(20, 21), t(1000)).unwrap();
        s.put_bars(&k, &[bar(40, 1.0)], r(40, 41), t(1000)).unwrap();
        assert_eq!(
            s.missing_ranges(&k, r(0, 50)).unwrap(),
            vec![r(2, 20), r(21, 40), r(41, 50)]
        );
        // Adjacent range merges; an overlapping one replaces the bars inside it.
        s.put_bars(&k, &[bar(2, 1.0)], r(2, 3), t(1000)).unwrap();
        s.put_bars(&k, &[bar(1, 5.0), bar(19, 5.0)], r(1, 25), t(1000))
            .unwrap();
        assert_eq!(s.cached_ranges(&k).unwrap(), vec![r(0, 25), r(40, 41)]);
        let got = s.cached_bars(&k, r(0, 50)).unwrap();
        assert_eq!(mins(&got), [0, 1, 19, 40]);
        assert_eq!(got[1].close, 5.0, "replaced");
        // A range bridging two ranges merges all three.
        s.put_bars(&k, &[], r(25, 40), t(1000)).unwrap();
        assert_eq!(s.cached_ranges(&k).unwrap(), vec![r(0, 41)]);
        s.clear_bars(&k).unwrap();
        assert!(s.cached_ranges(&k).unwrap().is_empty());
        assert!(s.cached_bars(&k, r(0, 50)).unwrap().is_empty());
    }

    #[test]
    fn forming_bar_is_never_stored() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        let bars: Vec<Bar> = (0..10).map(|m| bar(m, 1.0)).collect();
        // "Now" is inside minute 9: bar 9 is forming.
        let now = t(9) + SignedDuration::from_secs(30);
        let sched = SessionSchedule::always_open();
        let cut = forming_cutoff(&sched, Timeframe::Min1, false, now);
        assert_eq!(cut, t(9));
        assert_eq!(s.put_bars(&k, &bars, r(0, 10), cut).unwrap(), 9);
        assert_eq!(s.cached_ranges(&k).unwrap(), vec![r(0, 9)]);
        assert_eq!(s.missing_ranges(&k, r(0, 10)).unwrap(), vec![r(9, 10)]);
        // Cut-off before the range: nothing recorded.
        assert_eq!(s.put_bars(&k, &bars, r(20, 30), t(15)).unwrap(), 0);
        assert_eq!(s.cached_ranges(&k).unwrap(), vec![r(0, 9)]);
    }

    #[test]
    fn invalid_and_out_of_range_bars_are_skipped() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        let mut nan = bar(2, 1.0);
        nan.close = f64::NAN;
        let mut subsec = bar(3, 1.0);
        subsec.time += SignedDuration::from_millis(500);
        let mut full = bar(4, 1.0);
        full.wap = Some(1.5);
        full.count = Some(42);
        let n = s
            .put_bars(
                &k,
                &[bar(1, 1.0), nan, subsec, full, bar(50, 1.0)],
                r(0, 10),
                t(1000),
            )
            .unwrap();
        assert_eq!(n, 2);
        let got = s.cached_bars(&k, r(0, 100)).unwrap();
        assert_eq!(got, vec![bar(1, 1.0), full]);
    }

    #[test]
    fn large_responses_span_several_insert_chunks() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        let n = INSERT_CHUNK as i64 * 2 + 37;
        let mut bars: Vec<Bar> = (0..n).map(|m| bar(m, m as f64 + 10.0)).collect();
        // Invalid bars on both sides of a chunk boundary are skipped, not stored.
        let boundary = INSERT_CHUNK;
        bars[boundary - 1].close = f64::NAN;
        bars[boundary + 1].low = bars[boundary + 1].high + 1.0;
        // A repeated time inside one chunk and across a boundary: the later bar wins.
        bars.push(bar(3, 99.0));
        bars.push(bar(n - 1, 77.0));
        let stored = s.put_bars(&k, &bars, r(0, n), t(100_000)).unwrap();
        assert_eq!(stored, bars.len() - 2);
        let got = s.cached_bars(&k, r(0, n)).unwrap();
        assert_eq!(got.len(), n as usize - 2);
        let expected: Vec<i64> = (0..n)
            .filter(|m| *m != boundary as i64 - 1 && *m != boundary as i64 + 1)
            .collect();
        assert_eq!(mins(&got), expected);
        assert_eq!(got[3].close, 99.0);
        assert_eq!(got.last().unwrap().close, 77.0);
        assert_eq!(got[10], bar(10, 20.0));
        // Exactly one chunk, and fewer than one.
        for len in [INSERT_CHUNK as i64, 1] {
            let k2 = SeriesKey {
                timeframe: Timeframe::Min5,
                ..key()
            };
            s.clear_bars(&k2).unwrap();
            let v: Vec<Bar> = (0..len).map(|m| bar(m, 1.0)).collect();
            assert_eq!(
                s.put_bars(&k2, &v, r(0, len), t(100_000)).unwrap(),
                len as usize
            );
            assert_eq!(s.cached_bars(&k2, r(0, len)).unwrap(), v);
        }
    }

    #[test]
    fn missing_ranges_keep_sub_second_request_bounds() {
        let mut s = Store::open_in_memory().unwrap();
        let k = key();
        s.put_bars(&k, &[], r(10, 20), t(1000)).unwrap();
        let start = t(0) + SignedDuration::from_millis(250);
        let end = t(30) + SignedDuration::from_millis(250);
        let want = TimeRange::new(start, end).unwrap();
        assert_eq!(
            s.missing_ranges(&k, want).unwrap(),
            vec![
                TimeRange::new(start, t(10)).unwrap(),
                TimeRange::new(t(20), end).unwrap()
            ]
        );
    }
}
