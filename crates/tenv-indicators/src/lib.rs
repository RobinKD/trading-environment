//! Pure, incremental technical indicators for live charts.
//!
//! Every indicator implements [`Indicator`]:
//! - [`update`](Indicator::update) commits a **closed** bar in O(1) (amortized) and returns the
//!   value at that bar,
//! - [`preview`](Indicator::preview) computes the value for the **forming** bar as if it closed
//!   now, without changing any state (call it on every tick),
//! - outputs are `None` during warm-up ([`warmup`](Indicator::warmup) bars),
//! - [`batch`](Indicator::batch) computes a full series from a slice and equals bar-by-bar
//!   updates.
//!
//! Bars with non-finite values used by an indicator are skipped: `update` returns `None` and
//! leaves the state untouched, `preview` returns `None`.
//!
//! Parameters are validated by the constructors; invalid ones return [`IndicatorError`].

pub mod kernel;

use std::sync::Arc;

use chrono::NaiveDate;
use tenv_core::{Bar, SessionSchedule};

use crate::kernel::{EmaK, ExtremumK, RollingStdK, SmaK};

/// Largest accepted period (guards against absurd allocations from user input).
pub const MAX_PERIOD: usize = 10_000;

/// Invalid indicator parameters.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum IndicatorError {
    #[error("`{name}` must be between 1 and {MAX_PERIOD}, got {value}")]
    InvalidPeriod { name: &'static str, value: usize },
    #[error("`{name}` must be a finite positive number, got {value}")]
    InvalidMultiplier { name: &'static str, value: f64 },
}

fn check_period(name: &'static str, value: usize) -> Result<usize, IndicatorError> {
    if (1..=MAX_PERIOD).contains(&value) {
        Ok(value)
    } else {
        Err(IndicatorError::InvalidPeriod { name, value })
    }
}

/// Common interface of all indicators.
pub trait Indicator {
    type Output: Copy + std::fmt::Debug + PartialEq;

    /// Commits a closed bar and returns the indicator value at it.
    fn update(&mut self, bar: &Bar) -> Option<Self::Output>;

    /// The value the indicator would have if `bar` closed now; never mutates state.
    fn preview(&self, bar: &Bar) -> Option<Self::Output>;

    /// Clears all state.
    fn reset(&mut self);

    /// Number of bars needed before the first `Some` output.
    fn warmup(&self) -> usize;

    /// Resets, then computes the whole series for `bars` (one output per bar).
    fn batch(&mut self, bars: &[Bar]) -> Vec<Option<Self::Output>> {
        self.reset();
        bars.iter().map(|b| self.update(b)).collect()
    }
}

/// Price input of single-series indicators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Source {
    Open,
    High,
    Low,
    #[default]
    Close,
    /// (high + low) / 2
    Hl2,
    /// (high + low + close) / 3
    Hlc3,
    /// (open + high + low + close) / 4
    Ohlc4,
    Volume,
}

impl Source {
    /// The input value for `bar`, or `None` if it is not finite.
    pub fn value(self, bar: &Bar) -> Option<f64> {
        let v = match self {
            Source::Open => bar.open,
            Source::High => bar.high,
            Source::Low => bar.low,
            Source::Close => bar.close,
            Source::Hl2 => (bar.high + bar.low) / 2.0,
            Source::Hlc3 => (bar.high + bar.low + bar.close) / 3.0,
            Source::Ohlc4 => (bar.open + bar.high + bar.low + bar.close) / 4.0,
            Source::Volume => bar.volume,
        };
        v.is_finite().then_some(v)
    }
}

fn finite_hlc(bar: &Bar) -> bool {
    bar.high.is_finite() && bar.low.is_finite() && bar.close.is_finite()
}

// ----- SMA -----------------------------------------------------------------------------------

/// Simple moving average.
#[derive(Debug, Clone)]
pub struct Sma {
    source: Source,
    period: usize,
    k: SmaK,
}

impl Sma {
    pub fn new(period: usize) -> Result<Self, IndicatorError> {
        Self::with_source(period, Source::Close)
    }

    pub fn with_source(period: usize, source: Source) -> Result<Self, IndicatorError> {
        let period = check_period("period", period)?;
        Ok(Self {
            source,
            period,
            k: SmaK::new(period),
        })
    }
}

impl Indicator for Sma {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        self.k.update(self.source.value(bar)?)
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        self.k.preview(self.source.value(bar)?)
    }

    fn reset(&mut self) {
        self.k.reset();
    }

    fn warmup(&self) -> usize {
        self.period
    }
}

// ----- EMA -----------------------------------------------------------------------------------

/// Exponential moving average, `alpha = 2 / (period + 1)`, seeded with the SMA of the first
/// `period` values (StockCharts convention; TradingView seeds with the first value, so the two
/// converge after a few multiples of `period`).
#[derive(Debug, Clone)]
pub struct Ema {
    source: Source,
    period: usize,
    k: EmaK,
}

impl Ema {
    pub fn new(period: usize) -> Result<Self, IndicatorError> {
        Self::with_source(period, Source::Close)
    }

    pub fn with_source(period: usize, source: Source) -> Result<Self, IndicatorError> {
        let period = check_period("period", period)?;
        Ok(Self {
            source,
            period,
            k: EmaK::ema(period),
        })
    }
}

impl Indicator for Ema {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        self.k.update(self.source.value(bar)?)
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        self.k.preview(self.source.value(bar)?)
    }

    fn reset(&mut self) {
        self.k.reset();
    }

    fn warmup(&self) -> usize {
        self.period
    }
}

// ----- Volume MA -----------------------------------------------------------------------------

/// Simple moving average of volume.
#[derive(Debug, Clone)]
pub struct VolumeMa(Sma);

impl VolumeMa {
    pub fn new(period: usize) -> Result<Self, IndicatorError> {
        Ok(Self(Sma::with_source(period, Source::Volume)?))
    }
}

impl Indicator for VolumeMa {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        self.0.update(bar)
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        self.0.preview(bar)
    }

    fn reset(&mut self) {
        self.0.reset();
    }

    fn warmup(&self) -> usize {
        self.0.warmup()
    }
}

// ----- Bollinger Bands -----------------------------------------------------------------------

/// Bollinger Bands output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BollingerOutput {
    pub middle: f64,
    pub upper: f64,
    pub lower: f64,
}

/// Bollinger Bands: SMA ± `multiplier` × *population* standard deviation (like TradingView).
/// Default (20, 2).
#[derive(Debug, Clone)]
pub struct Bollinger {
    source: Source,
    period: usize,
    multiplier: f64,
    k: RollingStdK,
}

impl Bollinger {
    pub fn new(period: usize, multiplier: f64) -> Result<Self, IndicatorError> {
        let period = check_period("period", period)?;
        if !(multiplier.is_finite() && multiplier > 0.0) {
            return Err(IndicatorError::InvalidMultiplier {
                name: "multiplier",
                value: multiplier,
            });
        }
        Ok(Self {
            source: Source::Close,
            period,
            multiplier,
            k: RollingStdK::new(period),
        })
    }

    pub fn with_source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }

    fn out(&self, (mean, std): (f64, f64)) -> BollingerOutput {
        BollingerOutput {
            middle: mean,
            upper: mean + self.multiplier * std,
            lower: mean - self.multiplier * std,
        }
    }
}

impl Indicator for Bollinger {
    type Output = BollingerOutput;

    fn update(&mut self, bar: &Bar) -> Option<BollingerOutput> {
        let s = self.k.update(self.source.value(bar)?)?;
        Some(self.out(s))
    }

    fn preview(&self, bar: &Bar) -> Option<BollingerOutput> {
        let s = self.k.preview(self.source.value(bar)?)?;
        Some(self.out(s))
    }

    fn reset(&mut self) {
        self.k.reset();
    }

    fn warmup(&self) -> usize {
        self.period
    }
}

// ----- RSI -----------------------------------------------------------------------------------

/// Relative Strength Index with Wilder smoothing (default 14). The first average gain/loss is the
/// simple average of the first `period` changes, so the first value appears at bar `period + 1`.
/// When there are no losses the RSI is 100; a completely flat window gives 50.
#[derive(Debug, Clone)]
pub struct Rsi {
    source: Source,
    period: usize,
    prev: Option<f64>,
    gain: EmaK,
    loss: EmaK,
}

impl Rsi {
    pub fn new(period: usize) -> Result<Self, IndicatorError> {
        let period = check_period("period", period)?;
        Ok(Self {
            source: Source::Close,
            period,
            prev: None,
            gain: EmaK::wilder(period),
            loss: EmaK::wilder(period),
        })
    }

    pub fn with_source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }

    fn rsi(gain: f64, loss: f64) -> f64 {
        if loss == 0.0 {
            if gain == 0.0 {
                50.0
            } else {
                100.0
            }
        } else {
            100.0 - 100.0 / (1.0 + gain / loss)
        }
    }
}

impl Indicator for Rsi {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        let x = self.source.value(bar)?;
        let prev = self.prev.replace(x)?;
        let ch = x - prev;
        let g = self.gain.update(ch.max(0.0));
        let l = self.loss.update((-ch).max(0.0));
        Some(Self::rsi(g?, l?))
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        let x = self.source.value(bar)?;
        let ch = x - self.prev?;
        let g = self.gain.preview(ch.max(0.0))?;
        let l = self.loss.preview((-ch).max(0.0))?;
        Some(Self::rsi(g, l))
    }

    fn reset(&mut self) {
        self.prev = None;
        self.gain.reset();
        self.loss.reset();
    }

    fn warmup(&self) -> usize {
        self.period + 1
    }
}

// ----- MACD ----------------------------------------------------------------------------------

/// MACD output. `signal` and `histogram` appear `signal_period - 1` bars after the MACD line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacdOutput {
    pub macd: f64,
    pub signal: Option<f64>,
    pub histogram: Option<f64>,
}

/// MACD: EMA(fast) − EMA(slow), signal = EMA(signal) of the MACD line. Default (12, 26, 9).
#[derive(Debug, Clone)]
pub struct Macd {
    source: Source,
    slow_period: usize,
    fast: EmaK,
    slow: EmaK,
    signal: EmaK,
}

impl Macd {
    pub fn new(fast: usize, slow: usize, signal: usize) -> Result<Self, IndicatorError> {
        let fast = check_period("fast", fast)?;
        let slow = check_period("slow", slow)?;
        let signal = check_period("signal", signal)?;
        Ok(Self {
            source: Source::Close,
            slow_period: slow.max(fast),
            fast: EmaK::ema(fast),
            slow: EmaK::ema(slow),
            signal: EmaK::ema(signal),
        })
    }

    pub fn with_source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }

    fn out(macd: f64, signal: Option<f64>) -> MacdOutput {
        MacdOutput {
            macd,
            signal,
            histogram: signal.map(|s| macd - s),
        }
    }
}

impl Indicator for Macd {
    type Output = MacdOutput;

    fn update(&mut self, bar: &Bar) -> Option<MacdOutput> {
        let x = self.source.value(bar)?;
        let f = self.fast.update(x);
        let s = self.slow.update(x);
        let macd = f? - s?;
        let signal = self.signal.update(macd);
        Some(Self::out(macd, signal))
    }

    fn preview(&self, bar: &Bar) -> Option<MacdOutput> {
        let x = self.source.value(bar)?;
        let macd = self.fast.preview(x)? - self.slow.preview(x)?;
        Some(Self::out(macd, self.signal.preview(macd)))
    }

    fn reset(&mut self) {
        self.fast.reset();
        self.slow.reset();
        self.signal.reset();
    }

    fn warmup(&self) -> usize {
        self.slow_period
    }
}

// ----- ATR -----------------------------------------------------------------------------------

/// Average True Range with Wilder smoothing (default 14). The first true range is `high - low`;
/// the first ATR is the simple average of the first `period` true ranges.
#[derive(Debug, Clone)]
pub struct Atr {
    period: usize,
    prev_close: Option<f64>,
    k: EmaK,
}

impl Atr {
    pub fn new(period: usize) -> Result<Self, IndicatorError> {
        let period = check_period("period", period)?;
        Ok(Self {
            period,
            prev_close: None,
            k: EmaK::wilder(period),
        })
    }

    fn true_range(&self, bar: &Bar) -> f64 {
        let hl = bar.high - bar.low;
        match self.prev_close {
            Some(pc) => hl.max((bar.high - pc).abs()).max((bar.low - pc).abs()),
            None => hl,
        }
    }
}

impl Indicator for Atr {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        if !finite_hlc(bar) {
            return None;
        }
        let tr = self.true_range(bar);
        self.prev_close = Some(bar.close);
        self.k.update(tr)
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        if !finite_hlc(bar) {
            return None;
        }
        self.k.preview(self.true_range(bar))
    }

    fn reset(&mut self) {
        self.prev_close = None;
        self.k.reset();
    }

    fn warmup(&self) -> usize {
        self.period
    }
}

// ----- Stochastic ----------------------------------------------------------------------------

/// Stochastic output: smoothed %K and %D (an SMA of %K, appearing `d_period - 1` bars later).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StochasticOutput {
    pub k: f64,
    pub d: Option<f64>,
}

/// Slow stochastic like TradingView's `stoch(14, 3, 3)`: raw %K over `k_period` bars, %K = SMA of
/// raw %K over `k_smoothing`, %D = SMA of %K over `d_period`. A window with `high == low` gives a
/// raw %K of 50.
#[derive(Debug, Clone)]
pub struct Stochastic {
    k_period: usize,
    k_smoothing: usize,
    highest: ExtremumK,
    lowest: ExtremumK,
    smooth: SmaK,
    d: SmaK,
}

impl Stochastic {
    pub fn new(
        k_period: usize,
        k_smoothing: usize,
        d_period: usize,
    ) -> Result<Self, IndicatorError> {
        let k_period = check_period("k_period", k_period)?;
        let k_smoothing = check_period("k_smoothing", k_smoothing)?;
        let d_period = check_period("d_period", d_period)?;
        Ok(Self {
            k_period,
            k_smoothing,
            highest: ExtremumK::max(k_period),
            lowest: ExtremumK::min(k_period),
            smooth: SmaK::new(k_smoothing),
            d: SmaK::new(d_period),
        })
    }

    fn raw(close: f64, hh: f64, ll: f64) -> f64 {
        let range = hh - ll;
        if range > 0.0 {
            100.0 * (close - ll) / range
        } else {
            50.0
        }
    }
}

impl Indicator for Stochastic {
    type Output = StochasticOutput;

    fn update(&mut self, bar: &Bar) -> Option<StochasticOutput> {
        if !finite_hlc(bar) {
            return None;
        }
        let hh = self.highest.update(bar.high);
        let ll = self.lowest.update(bar.low);
        let raw = Self::raw(bar.close, hh?, ll?);
        let k = self.smooth.update(raw)?;
        Some(StochasticOutput {
            k,
            d: self.d.update(k),
        })
    }

    fn preview(&self, bar: &Bar) -> Option<StochasticOutput> {
        if !finite_hlc(bar) {
            return None;
        }
        let raw = Self::raw(
            bar.close,
            self.highest.preview(bar.high)?,
            self.lowest.preview(bar.low)?,
        );
        let k = self.smooth.preview(raw)?;
        Some(StochasticOutput {
            k,
            d: self.d.preview(k),
        })
    }

    fn reset(&mut self) {
        self.highest.reset();
        self.lowest.reset();
        self.smooth.reset();
        self.d.reset();
    }

    fn warmup(&self) -> usize {
        self.k_period + self.k_smoothing - 1
    }
}

// ----- VWAP ----------------------------------------------------------------------------------

/// Session-anchored VWAP of the typical price `(high + low + close) / 3`, reset at the start of
/// each trading day as defined by the instrument's [`SessionSchedule`]. `None` until the session
/// has traded volume (always `None` for instruments without volume, e.g. indices).
#[derive(Debug, Clone)]
pub struct Vwap {
    schedule: Arc<SessionSchedule>,
    date: Option<NaiveDate>,
    pv: f64,
    volume: f64,
}

impl Vwap {
    pub fn new(schedule: Arc<SessionSchedule>) -> Self {
        Self {
            schedule,
            date: None,
            pv: 0.0,
            volume: 0.0,
        }
    }

    /// `(date, pv, volume)` after adding `bar`, or `None` for unusable input.
    fn step(&self, bar: &Bar) -> Option<(NaiveDate, f64, f64)> {
        if !finite_hlc(bar) || !bar.volume.is_finite() || bar.volume < 0.0 {
            return None;
        }
        let date = self.schedule.trading_date(bar.time);
        let (pv, vol) = if self.date == Some(date) {
            (self.pv, self.volume)
        } else {
            (0.0, 0.0)
        };
        Some((
            date,
            pv + bar.typical_price() * bar.volume,
            vol + bar.volume,
        ))
    }

    fn value(pv: f64, volume: f64) -> Option<f64> {
        (volume > 0.0).then(|| pv / volume)
    }
}

impl Indicator for Vwap {
    type Output = f64;

    fn update(&mut self, bar: &Bar) -> Option<f64> {
        let (date, pv, volume) = self.step(bar)?;
        self.date = Some(date);
        self.pv = pv;
        self.volume = volume;
        Self::value(pv, volume)
    }

    fn preview(&self, bar: &Bar) -> Option<f64> {
        let (_, pv, volume) = self.step(bar)?;
        Self::value(pv, volume)
    }

    fn reset(&mut self) {
        self.date = None;
        self.pv = 0.0;
        self.volume = 0.0;
    }

    fn warmup(&self) -> usize {
        1
    }
}

#[cfg(test)]
mod tests;
