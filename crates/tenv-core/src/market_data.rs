//! Market-data type (real-time vs delayed vs frozen).

use std::fmt;

use serde::{Deserialize, Serialize};

/// The kind of market data a line delivers. Mirrors IB's `reqMarketDataType` codes
/// (ibapi `market_data::MarketDataType`: `Realtime = 1`, `Frozen = 2`, `Delayed = 3`,
/// `DelayedFrozen = 4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MarketDataType {
    /// Live streaming data.
    #[default]
    RealTime,
    /// Last real-time values recorded at the close (market closed).
    Frozen,
    /// Delayed data (usually 15–20 minutes), used when not entitled to real-time data.
    Delayed,
    /// Last delayed values (market closed, not entitled to real-time data).
    DelayedFrozen,
}

impl MarketDataType {
    /// IB wire code (1–4).
    pub fn ib_code(self) -> i32 {
        match self {
            MarketDataType::RealTime => 1,
            MarketDataType::Frozen => 2,
            MarketDataType::Delayed => 3,
            MarketDataType::DelayedFrozen => 4,
        }
    }

    /// Parses an IB wire code; `None` for unknown codes.
    pub fn from_ib_code(code: i32) -> Option<Self> {
        match code {
            1 => Some(MarketDataType::RealTime),
            2 => Some(MarketDataType::Frozen),
            3 => Some(MarketDataType::Delayed),
            4 => Some(MarketDataType::DelayedFrozen),
            _ => None,
        }
    }

    /// `true` for [`Delayed`](Self::Delayed) and [`DelayedFrozen`](Self::DelayedFrozen); the UI
    /// shows a "delayed" badge for these.
    pub fn is_delayed(self) -> bool {
        matches!(
            self,
            MarketDataType::Delayed | MarketDataType::DelayedFrozen
        )
    }

    /// `true` for the frozen variants.
    pub fn is_frozen(self) -> bool {
        matches!(self, MarketDataType::Frozen | MarketDataType::DelayedFrozen)
    }

    /// Short label for badges.
    pub fn label(self) -> &'static str {
        match self {
            MarketDataType::RealTime => "real-time",
            MarketDataType::Frozen => "frozen",
            MarketDataType::Delayed => "delayed",
            MarketDataType::DelayedFrozen => "delayed frozen",
        }
    }
}

impl fmt::Display for MarketDataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ib_codes_round_trip() {
        for t in [
            MarketDataType::RealTime,
            MarketDataType::Frozen,
            MarketDataType::Delayed,
            MarketDataType::DelayedFrozen,
        ] {
            assert_eq!(MarketDataType::from_ib_code(t.ib_code()), Some(t));
        }
        assert_eq!(MarketDataType::from_ib_code(0), None);
        assert!(MarketDataType::Delayed.is_delayed());
        assert!(MarketDataType::DelayedFrozen.is_delayed());
        assert!(!MarketDataType::Frozen.is_delayed());
        assert!(MarketDataType::Frozen.is_frozen());
    }
}
