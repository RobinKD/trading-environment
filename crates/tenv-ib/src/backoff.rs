//! Reconnect pacing: capped Fibonacci backoff (1, 2, 3, 5, 8, 13, 21, 30, 30, ... seconds), the
//! same curve `ibapi` uses for its own reconnects.

use std::time::Duration;

/// Longest wait between two connection attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Wait before reconnect attempt `attempt` (counting from 1). Attempt 0 (the first connect) is
/// immediate.
pub fn backoff(attempt: u32) -> Duration {
    if attempt == 0 {
        return Duration::ZERO;
    }
    let (mut a, mut b) = (1u64, 2u64);
    for _ in 1..attempt {
        let next = a.saturating_add(b);
        a = b;
        b = next;
        if a >= MAX_BACKOFF.as_secs() {
            return MAX_BACKOFF;
        }
    }
    Duration::from_secs(a).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fibonacci_capped_at_30s() {
        let secs: Vec<u64> = (0..12).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, [0, 1, 2, 3, 5, 8, 13, 21, 30, 30, 30, 30]);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }
}
