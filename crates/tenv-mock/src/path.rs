//! Deterministic synthetic price paths.
//!
//! Layers, each a pure function of `(seed, instrument, time)`:
//! 1. **Daily closes**: a GARCH(1,1)-style random walk of log prices (volatility clustering) with
//!    a mild pull towards the anchor level, generated forward from 2000-01-03 and normalized so
//!    the instrument trades near its anchor price on 2025-01-02.
//! 2. **Minute bars**: per trading day, a variance-weighted Brownian bridge from the day's open
//!    to its close over all session minutes (U-shaped intraday activity, quieter extended hours).
//! 3. **5-second bars**: each minute split into 12 bars that aggregate exactly back to it.
//! 4. **Ticks**: each 5-second bar as 5 trades (one per second) that aggregate exactly to it.
//!
//! Because every layer aggregates exactly into the one above, history at any timeframe and live
//! data (5s bars + ticks) are mutually consistent, and scroll-back always returns the same bars.

use std::collections::HashMap;
use std::sync::Arc;

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use tenv_core::time::floor_second;
use tenv_core::{bar_time, resample, Bar, SessionMode, Timeframe};

use crate::rng::{hash_str, seed_of, Rng};
use crate::universe::Instrument;

/// First date with mock data.
pub fn epoch() -> Date {
    const EPOCH: Date = Date::constant(2000, 1, 3);
    EPOCH
}

/// Date at which each instrument trades near its configured anchor price.
fn anchor_date() -> Date {
    const ANCHOR: Date = Date::constant(2025, 1, 2);
    ANCHOR
}

/// Last date the generator will produce (guards against absurd requests).
fn horizon() -> Date {
    const HORIZON: Date = Date::constant(2100, 1, 1);
    HORIZON
}

/// Days since 0000-12-31 in the proleptic Gregorian calendar (0001-01-01 is day 1), the value
/// chrono's `num_days_from_ce` returned. Part of every per-day seed, so it must never change:
/// a different value would silently change all generated mock data.
fn days_from_ce(date: Date) -> i64 {
    const CE: Date = Date::constant(1, 1, 1);
    date.duration_since(CE).as_secs().div_euclid(86_400) + 1
}

const GARCH_ALPHA: f64 = 0.06;
const GARCH_BETA: f64 = 0.92;
const DAY_CACHE_LIMIT: usize = 128;

/// One instrument's daily log-price series.
#[derive(Debug, Default)]
struct DailySeries {
    dates: Vec<Date>,
    /// Cumulative log level after each day's close.
    level: Vec<f64>,
    /// Daily volatility used for each day.
    sigma: Vec<f64>,
    variance: f64,
}

/// One trading day of minute bars.
#[derive(Debug)]
pub struct DayBars {
    pub date: Date,
    pub bars: Vec<Bar>,
    /// Whether each minute is in regular trading hours.
    pub regular: Vec<bool>,
}

/// Generator with caches. All outputs are deterministic for a given seed.
#[derive(Debug)]
pub struct PathGen {
    seed: u64,
    series: HashMap<String, DailySeries>,
    days: HashMap<(usize, Date), Arc<DayBars>>,
    daily: HashMap<(usize, Date, bool), Option<Bar>>,
}

fn round_to(v: f64, tick: f64) -> f64 {
    let r = (v / tick).round() * tick;
    // Strip binary noise such as 243.17000000000002.
    (r * 1e8).round() / 1e8
}

impl PathGen {
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            series: HashMap::new(),
            days: HashMap::new(),
            daily: HashMap::new(),
        }
    }

    fn day_seed(&self, key: &str, date: Date, salt: u64) -> u64 {
        seed_of(&[self.seed, hash_str(key), days_from_ce(date) as u64, salt])
    }

    /// Extends the daily series of `inst` to cover `until` (inclusive).
    fn ensure_series(&mut self, inst: &Instrument, until: Date) {
        let until = until.max(anchor_date()).min(horizon());
        let seed = self.seed;
        let s = self.series.entry(inst.path_key.clone()).or_default();
        let var0 = inst.annual_vol.powi(2) / 252.0;
        let omega = var0 * (1.0 - GARCH_ALPHA - GARCH_BETA);
        if s.dates.is_empty() {
            s.variance = var0;
        }
        let mut d = match s.dates.last() {
            Some(last) => last.tomorrow().unwrap_or(*last),
            None => epoch(),
        };
        while d <= until {
            if inst.schedule.has_session(d) {
                let prev = s.level.last().copied().unwrap_or(0.0);
                let sigma = s.variance.sqrt();
                let mut rng = Rng::new(seed_of(&[
                    seed,
                    hash_str(&inst.path_key),
                    days_from_ce(d) as u64,
                    1,
                ]));
                let shock = sigma * rng.normal();
                let r = shock - inst.mean_reversion * prev - 0.5 * sigma * sigma;
                s.dates.push(d);
                s.level.push(prev + r);
                s.sigma.push(sigma);
                s.variance = omega + GARCH_ALPHA * shock * shock + GARCH_BETA * s.variance;
            }
            match d.tomorrow() {
                Ok(n) => d = n,
                Err(_) => break,
            }
        }
    }

    /// (open, close, daily sigma) for a trading date, or `None` if no session / out of range.
    fn day_params(&mut self, inst: &Instrument, date: Date) -> Option<(f64, f64, f64)> {
        if date < epoch() || date > horizon() {
            return None;
        }
        self.ensure_series(inst, date);
        let s = self.series.get(&inst.path_key)?;
        let i = s.dates.binary_search(&date).ok()?;
        let a = s.dates.binary_search(&anchor_date()).unwrap_or_else(|p| p);
        let anchor_level = s.level.get(a).copied().unwrap_or(0.0);
        let price = |lvl: f64| inst.anchor_price * (lvl - anchor_level).exp();
        let close = price(s.level[i]);
        let sigma = s.sigma[i];
        let prev_close = if i > 0 { price(s.level[i - 1]) } else { close };
        let mut rng = Rng::new(self.day_seed(&inst.path_key, date, 2));
        let open = prev_close * (0.15 * sigma * rng.normal()).exp();
        Some((open, close, sigma))
    }

    /// Minute bars of one trading day (cached), or `None` if there is no session.
    pub fn day_bars(&mut self, idx: usize, inst: &Instrument, date: Date) -> Option<Arc<DayBars>> {
        if let Some(d) = self.days.get(&(idx, date)) {
            return Some(d.clone());
        }
        let day = inst.schedule.trading_day(date)?;
        let (open, close, sigma) = self.day_params(inst, date)?;
        // Minute grid with variance/volume weights.
        let mut times = Vec::new();
        let mut regular = Vec::new();
        let mut var_w = Vec::new();
        let mut vol_w = Vec::new();
        for span in &day.trading {
            let mut t = span.start;
            while t < span.end {
                let rth = day.regular.iter().find(|r| r.contains(t));
                let (vw, qw) = match rth {
                    Some(r) => {
                        let len = (r.end - r.start).as_secs().max(1) as f64;
                        let x = (t - r.start).as_secs() as f64 / len;
                        let u = (2.0 * x - 1.0).powi(2);
                        (0.6 + 1.4 * u, 0.5 + 2.0 * u)
                    }
                    None => (0.2, 0.04),
                };
                times.push(t);
                regular.push(rth.is_some());
                var_w.push(vw);
                vol_w.push(qw);
                t += SignedDuration::from_mins(1);
            }
        }
        let n = times.len();
        if n == 0 {
            return None;
        }
        let total_var: f64 = var_w.iter().sum();
        let total_vol: f64 = vol_w.iter().sum();
        let mut rng = Rng::new(self.day_seed(&inst.path_key, date, 3));
        // Random walk increments scaled so the day's variance is sigma^2.
        let steps: Vec<f64> = var_w
            .iter()
            .map(|w| sigma * (w / total_var).sqrt() * rng.normal())
            .collect();
        let (a, b) = (open.ln(), close.ln());
        let walk_end: f64 = steps.iter().sum();
        let mut x = Vec::with_capacity(n + 1);
        let (mut w, mut v) = (0.0, 0.0);
        x.push(a);
        for i in 0..n {
            w += steps[i];
            v += var_w[i];
            // Variance-weighted bridge pinned at ln(open) and ln(close).
            x.push(a + w - (v / total_var) * (walk_end - (b - a)));
        }
        let tick = inst.tick_size;
        let mut bars = Vec::with_capacity(n);
        for i in 0..n {
            let o = round_to(x[i].exp(), tick).max(tick);
            let c = round_to(x[i + 1].exp(), tick).max(tick);
            let s = sigma * (var_w[i] / total_var).sqrt();
            let h = round_to(o.max(c) * (0.6 * s * rng.normal().abs()).exp(), tick).max(o.max(c));
            let l = round_to(o.min(c) * (-0.6 * s * rng.normal().abs()).exp(), tick)
                .min(o.min(c))
                .max(tick.min(o.min(c)));
            let volume = if inst.has_volume() {
                (inst.daily_volume * vol_w[i] / total_vol * (0.35 * rng.normal() - 0.06).exp())
                    .round()
                    .max(0.0)
            } else {
                0.0
            };
            bars.push(Bar::new(times[i], o, h, l, c, volume));
        }
        let out = Arc::new(DayBars {
            date,
            bars,
            regular,
        });
        if self.days.len() >= DAY_CACHE_LIMIT {
            self.days.clear();
        }
        self.days.insert((idx, date), out.clone());
        Some(out)
    }

    /// Splits a minute bar into 12 five-second bars that aggregate exactly back to it.
    pub fn split_minute(&self, inst: &Instrument, minute: &Bar) -> [Bar; 12] {
        let mut rng = Rng::new(seed_of(&[
            self.seed,
            hash_str(&inst.path_key),
            floor_second(minute.time) as u64,
            4,
        ]));
        let tick = inst.tick_size;
        let (o, h, l, c) = (minute.open, minute.high, minute.low, minute.close);
        let mut p = [0.0f64; 13];
        p[0] = o;
        p[12] = c;
        let spread = (h - l).max(0.0);
        for (k, pk) in p.iter_mut().enumerate().take(12).skip(1) {
            let lin = o + (c - o) * k as f64 / 12.0;
            let noise = rng.normal() * spread * 0.25 * ((k * (12 - k)) as f64).sqrt() / 6.0;
            *pk = round_to((lin + noise).clamp(l, h), tick).clamp(l, h);
        }
        let ih = rng.below(12) as usize;
        let mut il = rng.below(12) as usize;
        if il == ih {
            il = (ih + 6) % 12;
        }
        // Integer volume split.
        let weights: Vec<f64> = (0..12).map(|_| 0.5 + rng.next_f64()).collect();
        let wsum: f64 = weights.iter().sum();
        let mut vols = [0.0f64; 12];
        let mut assigned = 0.0;
        for k in 0..11 {
            vols[k] = (minute.volume * weights[k] / wsum).floor();
            assigned += vols[k];
        }
        vols[11] = (minute.volume - assigned).max(0.0);
        std::array::from_fn(|k| {
            let (so, sc) = (p[k], p[k + 1]);
            let mut b = Bar::new(
                minute.time + SignedDuration::from_secs(5 * k as i64),
                so,
                so.max(sc),
                so.min(sc),
                sc,
                vols[k],
            );
            if k == ih {
                b.high = h;
            }
            if k == il {
                b.low = l;
            }
            b
        })
    }

    /// The 5 trades (one per second) making up a 5-second bar; they aggregate exactly to it.
    pub fn ticks(&self, inst: &Instrument, bar: &Bar) -> [(f64, f64); 5] {
        let mut rng = Rng::new(seed_of(&[
            self.seed,
            hash_str(&inst.path_key),
            floor_second(bar.time) as u64,
            5,
        ]));
        let (first, second) = if rng.below(2) == 0 {
            (bar.high, bar.low)
        } else {
            (bar.low, bar.high)
        };
        let mid = round_to((second + bar.close) / 2.0, inst.tick_size).clamp(bar.low, bar.high);
        let prices = [bar.open, first, second, mid, bar.close];
        let base = (bar.volume / 5.0).floor();
        let mut sizes = [base; 5];
        sizes[4] = (bar.volume - base * 4.0).max(0.0);
        std::array::from_fn(|k| (prices[k], sizes[k]))
    }

    /// Bars at `base` resolution (`Sec5` or `Min1`) with `from <= time` and
    /// `time + length <= limit`. Minutes that are only partly before `limit` contribute their
    /// completed 5-second bars (so the result can end with a partial minute).
    pub fn intraday(
        &mut self,
        idx: usize,
        inst: &Instrument,
        from: Timestamp,
        limit: Timestamp,
        base: Timeframe,
        regular_only: bool,
    ) -> Vec<Bar> {
        let mut out = Vec::new();
        if from >= limit {
            return out;
        }
        let first = inst.schedule.trading_date(from);
        let last = inst.schedule.trading_date(limit);
        let mut d = first;
        while d <= last {
            if let Some(day) = self.day_bars(idx, inst, d) {
                for (bar, rth) in day.bars.iter().zip(&day.regular) {
                    if regular_only && !rth {
                        continue;
                    }
                    let end = bar.time + SignedDuration::from_mins(1);
                    if end <= from || bar.time >= limit {
                        continue;
                    }
                    if base == Timeframe::Min1 && bar.time >= from && end <= limit {
                        out.push(*bar);
                    } else {
                        for sub in self.split_minute(inst, bar) {
                            if sub.time >= from && sub.time + SignedDuration::from_secs(5) <= limit
                            {
                                out.push(sub);
                            }
                        }
                    }
                }
            }
            match d.tomorrow() {
                Ok(n) => d = n,
                Err(_) => break,
            }
        }
        out
    }

    /// The complete daily bar of trading date `date` (cached), stamped with [`bar_time`] of its
    /// first minute (the start of the session containing it).
    pub fn daily_bar(
        &mut self,
        idx: usize,
        inst: &Instrument,
        date: Date,
        regular_only: bool,
    ) -> Option<Bar> {
        if let Some(b) = self.daily.get(&(idx, date, regular_only)) {
            return *b;
        }
        let bar = self.day_bars(idx, inst, date).and_then(|day| {
            let mut acc: Option<Bar> = None;
            for (b, rth) in day.bars.iter().zip(&day.regular) {
                if regular_only && !rth {
                    continue;
                }
                match &mut acc {
                    Some(a) => a.merge(b),
                    None => acc = Some(*b),
                }
            }
            acc.map(|mut a| {
                let mode = SessionMode::from_regular_hours_only(regular_only);
                a.time = bar_time(&inst.schedule, Timeframe::Day1, mode, a.time);
                a
            })
        });
        self.daily.insert((idx, date, regular_only), bar);
        bar
    }

    /// Daily bars for trading dates in `[first, last]`, with data strictly before `now` (the
    /// current day is partial and not cached).
    pub fn daily_bars(
        &mut self,
        idx: usize,
        inst: &Instrument,
        first: Date,
        last: Date,
        now: Timestamp,
        regular_only: bool,
    ) -> Vec<Bar> {
        let mut out = Vec::new();
        let mut d = first.max(epoch());
        let last = last.min(horizon());
        while d <= last {
            let day_end = inst.schedule.day_start_utc(d.tomorrow().unwrap_or(d));
            if day_end <= now {
                out.extend(self.daily_bar(idx, inst, d, regular_only));
            } else {
                let start = inst.schedule.day_start_utc(d);
                let partial = self.intraday(idx, inst, start, now, Timeframe::Min1, regular_only);
                if let Ok(mut bars) = resample(
                    &partial,
                    Timeframe::Sec5,
                    Timeframe::Day1,
                    &inst.schedule,
                    SessionMode::from_regular_hours_only(regular_only),
                ) {
                    out.append(&mut bars);
                }
            }
            match d.tomorrow() {
                Ok(n) => d = n,
                Err(_) => break,
            }
        }
        out
    }

    /// The last trade at or before `t`: `(time, price)` of the latest minute close in the 10 days
    /// up to `t`.
    pub fn last_price_before(
        &mut self,
        idx: usize,
        inst: &Instrument,
        t: Timestamp,
    ) -> Option<(Timestamp, f64)> {
        let mut d = inst.schedule.trading_date(t);
        for _ in 0..10 {
            if let Some(day) = self.day_bars(idx, inst, d) {
                if let Some(b) = day
                    .bars
                    .iter()
                    .rev()
                    .find(|b| b.time + SignedDuration::from_mins(1) <= t)
                {
                    return Some((b.time + SignedDuration::from_mins(1), b.close));
                }
            }
            d = d.yesterday().ok()?;
        }
        None
    }

    /// Close of the last complete trading day before trading date `date`.
    pub fn prev_close(&mut self, idx: usize, inst: &Instrument, date: Date) -> Option<f64> {
        let mut d = date.yesterday().ok()?;
        for _ in 0..10 {
            if let Some(b) = self.daily_bar(idx, inst, d, false) {
                return Some(b.close);
            }
            d = d.yesterday().ok()?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::universe::Universe;

    fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
        jiff::civil::date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn days_from_ce_matches_chrono() {
        // Reference values of chrono's `NaiveDate::num_days_from_ce` (seed input).
        assert_eq!(days_from_ce(Date::constant(1, 1, 1)), 1);
        assert_eq!(days_from_ce(Date::constant(1970, 1, 1)), 719_163);
        assert_eq!(days_from_ce(Date::constant(2000, 1, 3)), 730_122);
        assert_eq!(days_from_ce(Date::constant(2026, 12, 2)), 739_952);
        assert_eq!(days_from_ce(Date::constant(0, 12, 31)), 0);
    }

    fn setup() -> (Universe, PathGen) {
        (
            Universe::standard(Date::new(2026, 12, 2).unwrap(), false),
            PathGen::new(7),
        )
    }

    fn inst<'a>(u: &'a Universe, sym: &str) -> (usize, &'a Instrument) {
        let i = u
            .instruments()
            .iter()
            .position(|i| i.contract.symbol == sym)
            .unwrap();
        (i, &u.instruments()[i])
    }

    #[test]
    fn minute_bars_are_valid_and_respect_sessions() {
        let (u, mut g) = setup();
        let (i, aapl) = inst(&u, "AAPL");
        let date = Date::new(2026, 6, 16).unwrap();
        let day = g.day_bars(i, aapl, date).unwrap();
        assert_eq!(day.bars.len(), 16 * 60); // 04:00-20:00
        assert_eq!(day.regular.iter().filter(|r| **r).count(), 390);
        for w in day.bars.windows(2) {
            assert!(w[0].is_valid());
            assert_eq!(w[0].close, w[1].open, "minute closes chain into opens");
            assert!(aapl.schedule.is_trading(w[0].time));
        }
        // Extended hours trade less than regular hours.
        let ext: f64 = day
            .bars
            .iter()
            .zip(&day.regular)
            .filter(|(_, r)| !**r)
            .map(|(b, _)| b.volume)
            .sum();
        let rth: f64 = day
            .bars
            .iter()
            .zip(&day.regular)
            .filter(|(_, r)| **r)
            .map(|(b, _)| b.volume)
            .sum();
        assert!(ext < rth / 4.0);
        // Weekend: no bars.
        assert!(g
            .day_bars(i, aapl, Date::new(2026, 6, 20).unwrap())
            .is_none());
    }

    #[test]
    fn prices_are_plausible_around_anchor() {
        let (u, mut g) = setup();
        for sym in ["AAPL", "ES", "VIX", "CL"] {
            let (i, it) = inst(&u, sym);
            let b = g.daily_bar(i, it, anchor_date(), false).unwrap();
            assert!(
                (b.close / it.anchor_price - 1.0).abs() < 0.1,
                "{sym}: {} vs {}",
                b.close,
                it.anchor_price
            );
            // Twenty years earlier the price is still positive and within a sane range.
            let old = g
                .daily_bar(i, it, Date::new(2005, 3, 1).unwrap(), false)
                .unwrap();
            assert!(
                old.close > it.anchor_price / 50.0 && old.close < it.anchor_price * 50.0,
                "{sym} {}",
                old.close
            );
        }
    }

    #[test]
    fn deterministic_across_generators_and_order() {
        let (u, mut g1) = setup();
        let mut g2 = PathGen::new(7);
        let mut g3 = PathGen::new(8);
        let (i, es) = inst(&u, "ES");
        let d = Date::new(2026, 3, 10).unwrap();
        // g2 generates a later date first.
        g2.day_bars(i, es, Date::new(2026, 11, 10).unwrap());
        let a = g1.day_bars(i, es, d).unwrap();
        let b = g2.day_bars(i, es, d).unwrap();
        let c = g3.day_bars(i, es, d).unwrap();
        assert_eq!(a.bars, b.bars);
        assert_ne!(a.bars, c.bars);
    }

    #[test]
    fn futures_and_contfut_share_prices() {
        let (u, mut g) = setup();
        let fut = u
            .instruments()
            .iter()
            .position(|i| i.contract.symbol == "ES" && i.contract.expiry.is_some())
            .unwrap();
        let cont = u
            .instruments()
            .iter()
            .position(|i| i.contract.symbol == "ES" && i.contract.expiry.is_none())
            .unwrap();
        let d = Date::new(2026, 3, 10).unwrap();
        let a = g.daily_bar(fut, &u.instruments()[fut], d, false);
        let b = g.daily_bar(cont, &u.instruments()[cont], d, false);
        assert_eq!(a, b);
    }

    #[test]
    fn splits_and_ticks_aggregate_exactly() {
        let (u, mut g) = setup();
        let (i, nq) = inst(&u, "NQ");
        let day = g.day_bars(i, nq, Date::new(2026, 6, 16).unwrap()).unwrap();
        for m in day.bars.iter().take(300) {
            let subs = g.split_minute(nq, m);
            let mut agg = subs[0];
            for s in &subs[1..] {
                assert!(s.is_valid(), "{s:?}");
                agg.merge(s);
            }
            assert_eq!(
                (agg.open, agg.high, agg.low, agg.close, agg.volume),
                (m.open, m.high, m.low, m.close, m.volume)
            );
            for s in &subs {
                let ticks = g.ticks(nq, s);
                let mut b = Bar::from_trade(s.time, ticks[0].0, ticks[0].1);
                for (p, q) in &ticks[1..] {
                    b.apply_trade(*p, *q);
                }
                assert_eq!(
                    (b.open, b.high, b.low, b.close, b.volume),
                    (s.open, s.high, s.low, s.close, s.volume)
                );
            }
        }
    }

    #[test]
    fn indices_have_no_volume() {
        let (u, mut g) = setup();
        let (i, spx) = inst(&u, "SPX");
        let day = g.day_bars(i, spx, Date::new(2026, 6, 16).unwrap()).unwrap();
        assert_eq!(day.bars.len(), 390);
        assert!(day.bars.iter().all(|b| b.volume == 0.0));
    }

    #[test]
    fn intraday_partial_minute_and_daily_consistency() {
        let (u, mut g) = setup();
        let (i, aapl) = inst(&u, "AAPL");
        let from = utc(2026, 6, 16, 14, 0, 0);
        let limit = utc(2026, 6, 16, 14, 2, 20);
        let m = g.intraday(i, aapl, from, limit, Timeframe::Min1, false);
        assert_eq!(m.len(), 2 + 4); // two full minutes + four 5s bars
        assert_eq!(m[2].time, utc(2026, 6, 16, 14, 2, 0));
        // Daily bar equals the aggregate of the day's minutes.
        let date = Date::new(2026, 6, 16).unwrap();
        let d = g.daily_bar(i, aapl, date, false).unwrap();
        let day = g.day_bars(i, aapl, date).unwrap();
        assert_eq!(d.open, day.bars[0].open);
        assert_eq!(d.close, day.bars.last().unwrap().close);
        assert_eq!(d.volume, day.bars.iter().map(|b| b.volume).sum::<f64>());
        assert_eq!(
            g.prev_close(i, aapl, Date::new(2026, 6, 17).unwrap()),
            Some(d.close)
        );
        // Before the epoch there is nothing.
        assert!(g
            .daily_bar(i, aapl, Date::new(1999, 6, 1).unwrap(), false)
            .is_none());
    }
}
