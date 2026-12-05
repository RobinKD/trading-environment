//! Folding TWS market-data ticks into [`Quote`]s and trades.

use jiff::{SignedDuration, Timestamp};
use tenv_core::Quote;

use crate::api::{PriceField, QuoteTick, SizeField};

/// Accumulates the ticks of one market-data line into a [`Quote`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuoteState {
    quote: Quote,
}

/// IB sends `-1` (and sometimes `0`) for "no value" (no bid on a closed book, no close yet).
fn price_value(p: f64) -> Option<f64> {
    (p.is_finite() && p != -1.0 && p != 0.0).then_some(p)
}

fn size_value(s: f64) -> Option<f64> {
    (s.is_finite() && s >= 0.0).then_some(s)
}

impl QuoteState {
    pub fn quote(&self) -> &Quote {
        &self.quote
    }

    /// Applies a tick; returns `true` if the quote changed.
    pub fn apply(&mut self, tick: &QuoteTick) -> bool {
        let before = self.quote;
        let q = &mut self.quote;
        match *tick {
            QuoteTick::Price {
                field, price, size, ..
            } => {
                let Some(p) = price_value(price) else {
                    // A cleared bid/ask (closed book) removes the old value.
                    match field {
                        PriceField::Bid if price == -1.0 => q.bid = None,
                        PriceField::Ask if price == -1.0 => q.ask = None,
                        _ => {}
                    }
                    return self.quote != before;
                };
                let slot = match field {
                    PriceField::Bid => &mut q.bid,
                    PriceField::Ask => &mut q.ask,
                    PriceField::Last => &mut q.last,
                    PriceField::High => &mut q.high,
                    PriceField::Low => &mut q.low,
                    PriceField::Close => &mut q.prev_close,
                    PriceField::Open => &mut q.open,
                };
                *slot = Some(p);
                if let Some(s) = size.and_then(size_value) {
                    match field {
                        PriceField::Bid => q.bid_size = Some(s),
                        PriceField::Ask => q.ask_size = Some(s),
                        PriceField::Last => q.last_size = Some(s),
                        _ => {}
                    }
                }
            }
            QuoteTick::Size { field, size, .. } => {
                // Negative or non-finite sizes: delayed volume on US stocks is unreliable.
                let Some(s) = size_value(size) else {
                    return false;
                };
                match field {
                    SizeField::Bid => q.bid_size = Some(s),
                    SizeField::Ask => q.ask_size = Some(s),
                    SizeField::Last => q.last_size = Some(s),
                    SizeField::Volume => q.volume = Some(s),
                }
            }
            QuoteTick::LastTimestamp { time, .. } => q.last_time = Some(time),
            QuoteTick::MarketDataType(_) => {}
        }
        self.quote != before
    }
}

/// A trade from a tick line, for building live bars: IB sends the last price with its size.
/// Sizes of index "trades" are not trade sizes (delayed index ticks carry size 1), so callers
/// pass `with_size = false` for indices.
pub fn trade(tick: &QuoteTick, with_size: bool) -> Option<(f64, f64)> {
    match *tick {
        QuoteTick::Price {
            field: PriceField::Last,
            price,
            size,
            ..
        } => {
            let p = price_value(price)?;
            let s = if with_size {
                size.and_then(size_value).unwrap_or(0.0)
            } else {
                0.0
            };
            Some((p, s))
        }
        _ => None,
    }
}

/// Estimates how far a (delayed) tick line runs behind the clock, from the last-trade
/// timestamps TWS sends, so trades are placed at the time they happened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TradeClock {
    lag: Option<SignedDuration>,
}

/// Lags beyond this are not delays but stale last-trade times (closed market, no trades).
const MAX_LAG: SignedDuration = SignedDuration::from_secs(45 * 60);

impl TradeClock {
    /// Feeds a last-trade timestamp received at `now`.
    pub fn observe(&mut self, trade_time: Timestamp, now: Timestamp) {
        let lag = now.duration_since(trade_time);
        if lag < SignedDuration::ZERO {
            // Clock skew: treat as live.
            self.lag = Some(SignedDuration::ZERO);
        } else if lag <= MAX_LAG {
            self.lag = Some(lag);
        }
    }

    /// The estimated lag, if any timestamp was seen.
    pub fn lag(&self) -> Option<SignedDuration> {
        self.lag
    }

    /// The data time of a trade received at `now`.
    pub fn data_time(&self, now: Timestamp) -> Timestamp {
        match self.lag {
            Some(l) => now.checked_sub(l).unwrap_or(now),
            None => now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(field: PriceField, price: f64) -> QuoteTick {
        QuoteTick::Price {
            field,
            price,
            size: None,
            delayed: false,
        }
    }

    #[test]
    fn folds_ticks_into_a_quote() {
        let mut s = QuoteState::default();
        assert!(s.apply(&QuoteTick::Price {
            field: PriceField::Bid,
            price: 99.5,
            size: Some(300.0),
            delayed: false
        }));
        assert!(s.apply(&price(PriceField::Ask, 100.5)));
        assert!(s.apply(&QuoteTick::Price {
            field: PriceField::Last,
            price: 100.0,
            size: Some(5.0),
            delayed: true
        }));
        assert!(s.apply(&price(PriceField::Close, 98.0)));
        assert!(s.apply(&price(PriceField::Open, 98.5)));
        assert!(s.apply(&price(PriceField::High, 101.0)));
        assert!(s.apply(&price(PriceField::Low, 97.0)));
        assert!(s.apply(&QuoteTick::Size {
            field: SizeField::Volume,
            size: 1_000_000.0,
            delayed: false
        }));
        assert!(s.apply(&QuoteTick::Size {
            field: SizeField::Ask,
            size: 200.0,
            delayed: false
        }));
        let t = Timestamp::from_second(1_781_000_000).unwrap();
        assert!(s.apply(&QuoteTick::LastTimestamp {
            time: t,
            delayed: false
        }));
        let q = *s.quote();
        assert_eq!(q.bid, Some(99.5));
        assert_eq!(q.bid_size, Some(300.0));
        assert_eq!(q.ask, Some(100.5));
        assert_eq!(q.ask_size, Some(200.0));
        assert_eq!(q.last, Some(100.0));
        assert_eq!(q.last_size, Some(5.0));
        assert_eq!(q.prev_close, Some(98.0));
        assert_eq!(q.open, Some(98.5));
        assert_eq!(q.high, Some(101.0));
        assert_eq!(q.low, Some(97.0));
        assert_eq!(q.volume, Some(1_000_000.0));
        assert_eq!(q.last_time, Some(t));
        assert_eq!(q.change(), Some(2.0));
        // Repeated value: no change.
        assert!(!s.apply(&price(PriceField::Last, 100.0)));
        // Negative delayed volume and "no value" prices are ignored; -1 clears the bid.
        assert!(!s.apply(&QuoteTick::Size {
            field: SizeField::Volume,
            size: -235_087_060.0,
            delayed: true
        }));
        assert!(!s.apply(&price(PriceField::Last, f64::NAN)));
        assert!(!s.apply(&price(PriceField::Close, 0.0)));
        assert!(s.apply(&price(PriceField::Bid, -1.0)));
        assert_eq!(s.quote().bid, None);
        assert!(!s.apply(&QuoteTick::MarketDataType(
            tenv_core::MarketDataType::Delayed
        )));
    }

    #[test]
    fn trades_from_last_ticks() {
        let last = QuoteTick::Price {
            field: PriceField::Last,
            price: 5000.25,
            size: Some(3.0),
            delayed: true,
        };
        assert_eq!(trade(&last, true), Some((5000.25, 3.0)));
        assert_eq!(trade(&last, false), Some((5000.25, 0.0)));
        assert_eq!(trade(&price(PriceField::Bid, 1.0), true), None);
        assert_eq!(trade(&price(PriceField::Last, -1.0), true), None);
        assert_eq!(trade(&price(PriceField::Last, 7.0), true), Some((7.0, 0.0)));
    }

    #[test]
    fn trade_clock_estimates_delay() {
        let now = Timestamp::from_second(1_781_000_000).unwrap();
        let mut c = TradeClock::default();
        assert_eq!(c.data_time(now), now);
        c.observe(now - SignedDuration::from_mins(15), now);
        assert_eq!(c.lag(), Some(SignedDuration::from_mins(15)));
        assert_eq!(c.data_time(now), now - SignedDuration::from_mins(15));
        // A stale last trade (market closed) does not change the estimate.
        c.observe(now - SignedDuration::from_hours(10), now);
        assert_eq!(c.lag(), Some(SignedDuration::from_mins(15)));
        // Live data with clock skew.
        c.observe(now + SignedDuration::from_secs(2), now);
        assert_eq!(c.lag(), Some(SignedDuration::ZERO));
    }
}
