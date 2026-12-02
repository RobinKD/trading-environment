//! OHLCV bars.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One OHLCV bar.
///
/// `time` is the UTC timestamp of the bar *open*. For aggregated bars it is the start of the
/// bucket (see [`crate::aggregate::bucket_for`]); for daily and longer bars it is the start of the
/// first trading day of the period as defined by the instrument's
/// [`SessionSchedule`](crate::SessionSchedule), or its regular-hours open for RTH-only series
/// ([`SessionMode::Regular`](crate::SessionMode::Regular)).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub time: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// Traded volume (shares/contracts). `0.0` when unavailable (e.g. indices).
    pub volume: f64,
    /// Volume-weighted average price, when the source provides it.
    pub wap: Option<f64>,
    /// Number of trades, when the source provides it.
    pub count: Option<u64>,
}

impl Bar {
    /// A bar with OHLCV and no WAP/count.
    pub fn new(
        time: DateTime<Utc>,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
    ) -> Self {
        Self {
            time,
            open,
            high,
            low,
            close,
            volume,
            wap: None,
            count: None,
        }
    }

    /// A bar made of a single trade.
    pub fn from_trade(time: DateTime<Utc>, price: f64, size: f64) -> Self {
        Self::new(time, price, price, price, price, size)
    }

    /// `true` if all prices are finite, `low <= open/close <= high`, volume is finite and
    /// non-negative, and `time` is in the supported range
    /// ([`is_supported_time`](crate::session::is_supported_time)).
    pub fn is_valid(&self) -> bool {
        let finite = [self.open, self.high, self.low, self.close, self.volume]
            .iter()
            .all(|v| v.is_finite());
        finite
            && self.volume >= 0.0
            && self.low <= self.high
            && self.low <= self.open.min(self.close)
            && self.high >= self.open.max(self.close)
            && self.wap.is_none_or(f64::is_finite)
            && crate::session::is_supported_time(self.time)
    }

    /// Extends this bar with a *later* bar: keeps `time` and `open`, takes `close` from `later`,
    /// widens high/low, sums volume and count, and volume-weights the WAP.
    pub fn merge(&mut self, later: &Bar) {
        self.wap = match (self.wap, later.wap) {
            (Some(a), Some(b)) => {
                let v = self.volume + later.volume;
                if v > 0.0 {
                    Some((a * self.volume + b * later.volume) / v)
                } else {
                    Some(b)
                }
            }
            _ => None,
        };
        self.count = match (self.count, later.count) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
        self.high = self.high.max(later.high);
        self.low = self.low.min(later.low);
        self.close = later.close;
        self.volume += later.volume;
    }

    /// Applies a single trade to this bar (later than everything already in it).
    pub fn apply_trade(&mut self, price: f64, size: f64) {
        self.high = self.high.max(price);
        self.low = self.low.min(price);
        self.close = price;
        self.volume += size;
        // A trade without its own WAP makes the bar WAP unknown.
        self.wap = None;
        self.count = None;
    }

    /// `(high + low + close) / 3`.
    pub fn typical_price(&self) -> f64 {
        (self.high + self.low + self.close) / 3.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(s: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(s, 0).unwrap()
    }

    #[test]
    fn merge_combines_ohlcv_and_wap() {
        let mut a = Bar {
            wap: Some(10.0),
            count: Some(3),
            ..Bar::new(t(0), 10.0, 11.0, 9.5, 10.5, 100.0)
        };
        let b = Bar {
            wap: Some(12.0),
            count: Some(2),
            ..Bar::new(t(5), 10.5, 12.5, 10.0, 12.0, 300.0)
        };
        a.merge(&b);
        assert_eq!(a.time, t(0));
        assert_eq!(a.open, 10.0);
        assert_eq!(a.high, 12.5);
        assert_eq!(a.low, 9.5);
        assert_eq!(a.close, 12.0);
        assert_eq!(a.volume, 400.0);
        assert_eq!(a.count, Some(5));
        assert!((a.wap.unwrap() - 11.5).abs() < 1e-12);
    }

    #[test]
    fn merge_with_missing_wap_drops_wap() {
        let mut a = Bar {
            wap: Some(10.0),
            ..Bar::new(t(0), 10.0, 10.0, 10.0, 10.0, 1.0)
        };
        a.merge(&Bar::new(t(5), 10.0, 10.0, 10.0, 10.0, 1.0));
        assert_eq!(a.wap, None);
        assert_eq!(a.count, None);
    }

    #[test]
    fn validity_checks() {
        assert!(Bar::new(t(0), 1.0, 2.0, 0.5, 1.5, 0.0).is_valid());
        assert!(!Bar::new(t(0), 1.0, 0.9, 0.5, 1.5, 0.0).is_valid());
        assert!(!Bar::new(t(0), f64::NAN, 2.0, 0.5, 1.5, 0.0).is_valid());
        assert!(!Bar::new(t(0), 1.0, 2.0, 0.5, 1.5, -1.0).is_valid());
        assert!(!Bar::new(t(0), 1.0, f64::INFINITY, 0.5, 1.5, 0.0).is_valid());
    }

    #[test]
    fn apply_trade_extends() {
        let mut b = Bar::from_trade(t(0), 10.0, 5.0);
        b.apply_trade(11.0, 1.0);
        b.apply_trade(9.0, 2.0);
        assert_eq!(
            (b.open, b.high, b.low, b.close, b.volume),
            (10.0, 11.0, 9.0, 9.0, 8.0)
        );
    }
}
