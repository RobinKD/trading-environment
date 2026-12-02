//! Chart timeframes.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Bar timeframe. `Sec5` is the base resolution of IB real-time bars; everything else is built
/// locally from it (live) or requested from history.
///
/// Variants are declared in increasing order, so `Ord` sorts from shortest to longest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Timeframe {
    Sec5,
    Min1,
    Min2,
    Min3,
    Min5,
    Min10,
    Min15,
    Min30,
    Hour1,
    Hour2,
    Hour4,
    Day1,
    Week1,
    Month1,
}

/// Error returned when parsing a timeframe label fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown timeframe `{0}`")]
pub struct TimeframeParseError(pub String);

impl Timeframe {
    /// All timeframes, shortest first.
    pub const ALL: [Timeframe; 14] = [
        Timeframe::Sec5,
        Timeframe::Min1,
        Timeframe::Min2,
        Timeframe::Min3,
        Timeframe::Min5,
        Timeframe::Min10,
        Timeframe::Min15,
        Timeframe::Min30,
        Timeframe::Hour1,
        Timeframe::Hour2,
        Timeframe::Hour4,
        Timeframe::Day1,
        Timeframe::Week1,
        Timeframe::Month1,
    ];

    /// Length in seconds for intraday timeframes, `None` for daily and longer.
    pub fn intraday_seconds(self) -> Option<u32> {
        Some(match self {
            Timeframe::Sec5 => 5,
            Timeframe::Min1 => 60,
            Timeframe::Min2 => 120,
            Timeframe::Min3 => 180,
            Timeframe::Min5 => 300,
            Timeframe::Min10 => 600,
            Timeframe::Min15 => 900,
            Timeframe::Min30 => 1800,
            Timeframe::Hour1 => 3600,
            Timeframe::Hour2 => 7200,
            Timeframe::Hour4 => 14400,
            Timeframe::Day1 | Timeframe::Week1 | Timeframe::Month1 => return None,
        })
    }

    /// `true` for timeframes shorter than a day.
    pub fn is_intraday(self) -> bool {
        self.intraday_seconds().is_some()
    }

    /// Approximate length in seconds (a month counts as 30.44 days); for estimates only.
    pub fn nominal_seconds(self) -> u64 {
        match self {
            Timeframe::Day1 => 86_400,
            Timeframe::Week1 => 7 * 86_400,
            Timeframe::Month1 => 2_629_746,
            tf => u64::from(tf.intraday_seconds().unwrap_or(0)),
        }
    }

    /// Short label: `5s`, `1m`, ..., `4h`, `1D`, `1W`, `1M`.
    pub fn label(self) -> &'static str {
        match self {
            Timeframe::Sec5 => "5s",
            Timeframe::Min1 => "1m",
            Timeframe::Min2 => "2m",
            Timeframe::Min3 => "3m",
            Timeframe::Min5 => "5m",
            Timeframe::Min10 => "10m",
            Timeframe::Min15 => "15m",
            Timeframe::Min30 => "30m",
            Timeframe::Hour1 => "1h",
            Timeframe::Hour2 => "2h",
            Timeframe::Hour4 => "4h",
            Timeframe::Day1 => "1D",
            Timeframe::Week1 => "1W",
            Timeframe::Month1 => "1M",
        }
    }

    /// Whether bars of `self` can be built exactly from bars of `source`.
    ///
    /// Intraday targets need an intraday source whose length divides theirs; daily needs an
    /// intraday or daily source; weekly and monthly can be built from daily (or shorter) bars,
    /// but not from each other.
    pub fn can_resample_from(self, source: Timeframe) -> bool {
        match (self.intraday_seconds(), source.intraday_seconds()) {
            (Some(t), Some(s)) => t >= s && t % s == 0,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => {
                self == source
                    || (source == Timeframe::Day1
                        && matches!(self, Timeframe::Week1 | Timeframe::Month1))
            }
        }
    }
}

impl fmt::Display for Timeframe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Timeframe {
    type Err = TimeframeParseError;

    /// Parses the labels produced by [`Timeframe::label`] (`1m` is a minute, `1M` a month).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Timeframe::ALL
            .into_iter()
            .find(|tf| tf.label() == s)
            .ok_or_else(|| TimeframeParseError(s.chars().take(16).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_round_trip() {
        for tf in Timeframe::ALL {
            assert_eq!(tf.label().parse::<Timeframe>(), Ok(tf));
        }
        assert!("7m".parse::<Timeframe>().is_err());
    }

    #[test]
    fn ordering_is_by_length() {
        for w in Timeframe::ALL.windows(2) {
            assert!(w[0] < w[1]);
            assert!(w[0].nominal_seconds() < w[1].nominal_seconds());
        }
    }

    #[test]
    fn resample_compatibility() {
        use Timeframe::*;
        assert!(Min1.can_resample_from(Sec5));
        assert!(Hour1.can_resample_from(Min15));
        assert!(!Min3.can_resample_from(Min2));
        assert!(!Min1.can_resample_from(Min5));
        assert!(Day1.can_resample_from(Min1));
        assert!(Week1.can_resample_from(Day1));
        assert!(Month1.can_resample_from(Day1));
        assert!(!Month1.can_resample_from(Week1));
        assert!(!Hour1.can_resample_from(Day1));
        assert!(Day1.can_resample_from(Day1));
    }
}
