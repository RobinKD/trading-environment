//! Market-data type selection and the real-time -> delayed fallback.
//!
//! TWS's market data type is a global session setting (`reqMarketDataType`). IB serves live data
//! whenever the account is entitled to it, even when *delayed* data is requested ("If live data
//! is available a user will always receive it"). So the backend asks for
//! [`MarketDataType::Delayed`] (or [`MarketDataType::DelayedFrozen`] for a frozen preference)
//! and learns per line which type TWS actually serves from the market-data-type tick (and the
//! 10167 advisory). Real-time-entitled instruments (the owner's US stocks) then stream
//! real-time, the others (futures, indices) delayed, without a failed request first.
//!
//! [`MdtTracker`] follows one line: the effective type to report, and whether an entitlement
//! error should be retried with delayed data (for a preference that requested real-time only) or
//! is final.

use tenv_core::MarketDataType;

use crate::errors::{entitlement, Entitlement, DISPLAYING_DELAYED};

/// The type to request from TWS for a user preference: delayed variants, so TWS falls back to
/// delayed data by itself where the account has no real-time permission.
pub fn request_type(preference: MarketDataType) -> MarketDataType {
    if preference.is_frozen() {
        MarketDataType::DelayedFrozen
    } else {
        MarketDataType::Delayed
    }
}

/// The delayed variant of `t`.
fn delayed(t: MarketDataType) -> MarketDataType {
    if t.is_frozen() {
        MarketDataType::DelayedFrozen
    } else {
        MarketDataType::Delayed
    }
}

/// What to do after a line ended with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// Request the line again with this (delayed) type.
    Retry(MarketDataType),
    /// The error is final for this line.
    Fail,
}

/// Market-data type state of one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdtTracker {
    requested: MarketDataType,
    effective: Option<MarketDataType>,
}

impl MdtTracker {
    /// A line requested with `requested`.
    pub fn new(requested: MarketDataType) -> Self {
        Self {
            requested,
            effective: None,
        }
    }

    pub fn requested(&self) -> MarketDataType {
        self.requested
    }

    /// The type TWS serves, once known.
    pub fn effective(&self) -> Option<MarketDataType> {
        self.effective
    }

    /// TWS reported the line's type (market-data-type tick). Returns the new effective type if
    /// it changed.
    pub fn on_type(&mut self, t: MarketDataType) -> Option<MarketDataType> {
        if self.effective == Some(t) {
            return None;
        }
        self.effective = Some(t);
        Some(t)
    }

    /// A data tick arrived; `delayed` tells whether it was a delayed tick type. Settles the
    /// effective type if TWS sent no type tick (yet).
    pub fn on_data(&mut self, is_delayed: bool) -> Option<MarketDataType> {
        match self.effective {
            Some(_) => None,
            None => {
                let t = if is_delayed {
                    delayed(self.requested)
                } else if self.requested.is_frozen() {
                    MarketDataType::Frozen
                } else {
                    MarketDataType::RealTime
                };
                self.on_type(t)
            }
        }
    }

    /// A non-fatal notice for the line (10167: delayed data follows).
    pub fn on_notice(&mut self, code: i32) -> Option<MarketDataType> {
        if code == DISPLAYING_DELAYED && !self.effective.is_some_and(MarketDataType::is_delayed) {
            return self.on_type(delayed(self.requested));
        }
        None
    }

    /// The line ended with TWS error `code`: retry delayed (once, if real-time was requested and
    /// delayed data exists) or give up.
    pub fn on_error(&mut self, code: i32) -> Fallback {
        match entitlement(code) {
            Some(Entitlement::DelayedAvailable) if !self.requested.is_delayed() => {
                let t = delayed(self.requested);
                *self = Self::new(t);
                Fallback::Retry(t)
            }
            _ => Fallback::Fail,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MarketDataType::*;

    #[test]
    fn requests_delayed_variants() {
        assert_eq!(request_type(RealTime), Delayed);
        assert_eq!(request_type(Delayed), Delayed);
        assert_eq!(request_type(Frozen), DelayedFrozen);
        assert_eq!(request_type(DelayedFrozen), DelayedFrozen);
    }

    #[test]
    fn entitled_line_reports_real_time() {
        let mut t = MdtTracker::new(Delayed);
        assert_eq!(t.effective(), None);
        assert_eq!(t.on_type(RealTime), Some(RealTime));
        assert_eq!(t.on_type(RealTime), None, "reported once");
        assert_eq!(t.on_data(false), None);
        assert_eq!(t.on_notice(10167), Some(Delayed), "TWS switched to delayed");
        assert_eq!(t.on_notice(10167), None);
    }

    #[test]
    fn type_from_data_without_type_tick() {
        let mut t = MdtTracker::new(Delayed);
        assert_eq!(t.on_data(true), Some(Delayed));
        let mut t = MdtTracker::new(Delayed);
        assert_eq!(t.on_data(false), Some(RealTime));
        let mut t = MdtTracker::new(DelayedFrozen);
        assert_eq!(t.on_data(false), Some(Frozen));
        assert_eq!(t.on_data(true), None, "settled");
    }

    #[test]
    fn real_time_request_falls_back_once() {
        let mut t = MdtTracker::new(RealTime);
        assert_eq!(t.on_error(354), Fallback::Retry(Delayed));
        assert_eq!(t.requested(), Delayed);
        assert_eq!(t.effective(), None);
        assert_eq!(t.on_error(354), Fallback::Fail, "delayed was refused too");
        let mut t = MdtTracker::new(Frozen);
        assert_eq!(t.on_error(10089), Fallback::Retry(DelayedFrozen));
        let mut t = MdtTracker::new(RealTime);
        assert_eq!(t.on_error(10186), Fallback::Fail, "no delayed data either");
        let mut t = MdtTracker::new(RealTime);
        assert_eq!(t.on_error(200), Fallback::Fail);
    }

    #[test]
    fn delayed_request_with_permission_error_fails() {
        let mut t = MdtTracker::new(request_type(RealTime));
        assert_eq!(t.on_error(10168), Fallback::Fail);
    }
}
