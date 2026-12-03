//! Scroll-back trigger: asks for older history when the view nears the oldest loaded bar.
//!
//! At most one request is in flight; requests are debounced, a failure backs off, and an empty
//! answer marks the history as exhausted so no further requests are made.

use jiff::Timestamp;

/// State of the scroll-back trigger. Times are seconds on any monotonic clock (the chart uses
/// egui's input time).
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollBack {
    in_flight: bool,
    exhausted: bool,
    /// No request before this time (debounce / back-off).
    not_before: f64,
}

impl Default for ScrollBack {
    fn default() -> Self {
        Self {
            in_flight: false,
            exhausted: false,
            not_before: f64::NEG_INFINITY,
        }
    }
}

impl ScrollBack {
    /// Minimum time between two requests.
    pub const DEBOUNCE_SECS: f64 = 0.4;
    /// Wait after a failed request.
    pub const RETRY_SECS: f64 = 5.0;
    /// Request when fewer than this many bars are left of the view...
    pub const MIN_THRESHOLD_BARS: f64 = 20.0;
    /// ...or fewer than this fraction of the visible bar count.
    pub const THRESHOLD_FRACTION: f64 = 0.5;

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// Decides whether to request older bars. `left_index` is the fractional bar index at the
    /// plot's left edge, `visible_bars` the number of bars the plot shows, `oldest` the time of
    /// the first loaded bar. Returns the `before` timestamp of the request to issue (and marks
    /// it in flight).
    pub fn poll(
        &mut self,
        left_index: f64,
        visible_bars: f64,
        oldest: Option<Timestamp>,
        now: f64,
    ) -> Option<Timestamp> {
        let oldest = oldest?;
        if self.in_flight || self.exhausted || now < self.not_before {
            return None;
        }
        if !Self::near_edge(left_index, visible_bars) {
            return None;
        }
        self.in_flight = true;
        self.not_before = now + Self::DEBOUNCE_SECS;
        Some(oldest)
    }

    fn near_edge(left_index: f64, visible_bars: f64) -> bool {
        left_index < Self::MIN_THRESHOLD_BARS.max(visible_bars * Self::THRESHOLD_FRACTION)
    }

    /// Seconds until [`poll`](Self::poll) would issue a request that is currently held back
    /// only by the debounce or back-off, so the caller can schedule a repaint; `None` if no
    /// request is due.
    pub fn retry_in(&self, left_index: f64, visible_bars: f64, now: f64) -> Option<f64> {
        (!self.in_flight
            && !self.exhausted
            && now < self.not_before
            && Self::near_edge(left_index, visible_bars))
        .then_some(self.not_before - now)
    }

    /// The in-flight request returned `received` new (older) bars; zero means no more history.
    pub fn complete(&mut self, received: usize, now: f64) {
        self.in_flight = false;
        self.not_before = now + Self::DEBOUNCE_SECS;
        if received == 0 {
            self.exhausted = true;
        }
    }

    /// The in-flight request failed; retry later.
    pub fn fail(&mut self, now: f64) {
        self.in_flight = false;
        self.not_before = now + Self::RETRY_SECS;
    }

    /// Forgets all state (new symbol or timeframe).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Timestamp {
        Timestamp::from_second(1_700_000_000).unwrap()
    }

    #[test]
    fn requests_near_left_edge_once() {
        let mut s = ScrollBack::default();
        // Far from the edge: nothing.
        assert_eq!(s.poll(500.0, 100.0, Some(t0()), 0.0), None);
        // No data: nothing.
        assert_eq!(s.poll(0.0, 100.0, None, 0.0), None);
        // Within half a screen of the oldest bar.
        assert_eq!(s.poll(40.0, 100.0, Some(t0()), 0.0), Some(t0()));
        assert!(s.is_in_flight());
        // One in flight: nothing more.
        assert_eq!(s.poll(-10.0, 100.0, Some(t0()), 5.0), None);
        s.complete(300, 5.0);
        assert!(!s.is_in_flight());
        // Debounced.
        assert_eq!(s.poll(0.0, 100.0, Some(t0()), 5.1), None);
        assert_eq!(s.poll(0.0, 100.0, Some(t0()), 5.5), Some(t0()));
    }

    #[test]
    fn minimum_threshold_applies_to_narrow_views() {
        let mut s = ScrollBack::default();
        assert_eq!(s.poll(25.0, 10.0, Some(t0()), 0.0), None);
        assert_eq!(s.poll(19.0, 10.0, Some(t0()), 0.0), Some(t0()));
    }

    #[test]
    fn empty_answer_exhausts_and_failure_backs_off() {
        let mut s = ScrollBack::default();
        assert!(s.poll(0.0, 100.0, Some(t0()), 0.0).is_some());
        s.fail(1.0);
        assert_eq!(s.poll(0.0, 100.0, Some(t0()), 2.0), None);
        assert_eq!(s.retry_in(0.0, 100.0, 2.0), Some(4.0));
        assert_eq!(s.retry_in(500.0, 100.0, 2.0), None);
        assert!(s.poll(0.0, 100.0, Some(t0()), 6.5).is_some());
        s.complete(0, 7.0);
        assert!(s.is_exhausted());
        assert_eq!(s.poll(0.0, 100.0, Some(t0()), 100.0), None);
        s.reset();
        assert!(s.poll(0.0, 100.0, Some(t0()), 100.0).is_some());
    }
}
