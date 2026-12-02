//! Top-of-book quote snapshot.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A quote snapshot. Every field is optional because sources fill them in gradually (IB sends
/// individual tick types) and some instruments lack some fields (indices have no bid/ask/volume).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub last: Option<f64>,
    pub bid_size: Option<f64>,
    pub ask_size: Option<f64>,
    pub last_size: Option<f64>,
    /// Cumulative volume of the current trading day.
    pub volume: Option<f64>,
    /// Close of the previous trading day.
    pub prev_close: Option<f64>,
    /// Session open/high/low of the current trading day.
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    /// Time of the last trade.
    pub last_time: Option<DateTime<Utc>>,
}

impl Quote {
    /// `last - prev_close`.
    pub fn change(&self) -> Option<f64> {
        let v = self.last? - self.prev_close?;
        v.is_finite().then_some(v)
    }

    /// Change in percent of the previous close; `None` when the previous close is zero.
    pub fn change_pct(&self) -> Option<f64> {
        let prev = self.prev_close?;
        if prev == 0.0 {
            return None;
        }
        let v = self.change()? / prev * 100.0;
        v.is_finite().then_some(v)
    }

    /// `(bid + ask) / 2`.
    pub fn mid(&self) -> Option<f64> {
        Some((self.bid? + self.ask?) / 2.0)
    }

    /// `ask - bid`.
    pub fn spread(&self) -> Option<f64> {
        Some(self.ask? - self.bid?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        let q = Quote {
            bid: Some(99.0),
            ask: Some(101.0),
            last: Some(102.0),
            prev_close: Some(100.0),
            ..Quote::default()
        };
        assert_eq!(q.change(), Some(2.0));
        assert_eq!(q.change_pct(), Some(2.0));
        assert_eq!(q.mid(), Some(100.0));
        assert_eq!(q.spread(), Some(2.0));
    }

    #[test]
    fn missing_fields_give_none() {
        let q = Quote {
            last: Some(1.0),
            prev_close: Some(0.0),
            ..Quote::default()
        };
        assert_eq!(q.change_pct(), None);
        assert_eq!(Quote::default().change(), None);
        assert_eq!(Quote::default().mid(), None);
    }
}
