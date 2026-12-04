//! Half-open time ranges and the interval arithmetic of the bar cache.

use jiff::Timestamp;

/// A half-open time range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeRange {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl TimeRange {
    /// `[start, end)`; `None` if empty or reversed.
    pub fn new(start: Timestamp, end: Timestamp) -> Option<Self> {
        (start < end).then_some(Self { start, end })
    }

    pub fn contains(&self, t: Timestamp) -> bool {
        self.start <= t && t < self.end
    }

    /// The whole seconds inside the range: start rounded up, end rounded down. Used for coverage
    /// that is recorded, so it never claims more than was covered.
    pub(crate) fn inner_seconds(&self) -> Option<Span> {
        let mut s = self.start.as_second();
        if self.start.subsec_nanosecond() > 0 {
            s = s.saturating_add(1);
        }
        let e = self.end.as_second();
        (s < e).then_some((s, e))
    }

    /// The whole seconds covering the range: start rounded down, end rounded up. Used for
    /// queries, so a request is never reported as covered when part of it is not.
    pub(crate) fn outer_seconds(&self) -> Span {
        let s = self.start.as_second();
        let mut e = self.end.as_second();
        if self.end.subsec_nanosecond() > 0 {
            e = e.saturating_add(1);
        }
        (s, e)
    }

    pub(crate) fn from_seconds((s, e): Span) -> Option<Self> {
        Self::new(
            Timestamp::from_second(s).ok()?,
            Timestamp::from_second(e).ok()?,
        )
    }
}

/// `[start, end)` in Unix seconds.
pub(crate) type Span = (i64, i64);

/// Sorts spans and merges overlapping or adjacent ones; drops empty ones.
pub(crate) fn merge(spans: &mut Vec<Span>) {
    spans.retain(|(s, e)| s < e);
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for &(s, e) in spans.iter() {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    *spans = out;
}

/// The parts of `want` not covered by `covered` (which must be sorted and merged).
pub(crate) fn subtract(want: Span, covered: &[Span]) -> Vec<Span> {
    let (mut cur, end) = want;
    let mut out = Vec::new();
    if cur >= end {
        return out;
    }
    for &(s, e) in covered {
        if e <= cur {
            continue;
        }
        if s >= end {
            break;
        }
        if s > cur {
            out.push((cur, s));
        }
        cur = cur.max(e);
        if cur >= end {
            return out;
        }
    }
    out.push((cur, end));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_overlapping_and_adjacent() {
        let mut v = vec![(10, 20), (0, 5), (5, 7), (15, 30), (40, 50), (8, 8), (9, 3)];
        merge(&mut v);
        assert_eq!(v, vec![(0, 7), (10, 30), (40, 50)]);
        let mut v = vec![];
        merge(&mut v);
        assert!(v.is_empty());
        let mut v = vec![(0, 100), (10, 20)];
        merge(&mut v);
        assert_eq!(v, vec![(0, 100)]);
    }

    #[test]
    fn subtract_ranges() {
        let cov = [(10, 20), (30, 40)];
        assert_eq!(subtract((0, 50), &cov), vec![(0, 10), (20, 30), (40, 50)]);
        assert_eq!(subtract((10, 20), &cov), vec![]);
        assert_eq!(subtract((12, 35), &cov), vec![(20, 30)]);
        assert_eq!(subtract((0, 5), &cov), vec![(0, 5)]);
        assert_eq!(subtract((45, 50), &cov), vec![(45, 50)]);
        assert_eq!(subtract((15, 15), &cov), vec![]);
        assert_eq!(subtract((0, 50), &[]), vec![(0, 50)]);
        assert_eq!(subtract((20, 30), &cov), vec![(20, 30)]);
    }

    #[test]
    fn rounding_to_seconds() {
        let t = |s: i64, ns: i32| Timestamp::new(s, ns).unwrap();
        let r = TimeRange::new(t(10, 500), t(20, 500)).unwrap();
        assert_eq!(r.inner_seconds(), Some((11, 20)));
        assert_eq!(r.outer_seconds(), (10, 21));
        let tiny = TimeRange::new(t(10, 1), t(10, 2)).unwrap();
        assert_eq!(tiny.inner_seconds(), None);
        assert!(TimeRange::new(t(5, 0), t(5, 0)).is_none());
        assert!(r.contains(t(15, 0)) && !r.contains(t(20, 500)));
    }

    #[test]
    fn randomized_subtract_matches_bitmap() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % m) as i64
        };
        for _ in 0..500 {
            let mut cov: Vec<Span> = (0..next(6))
                .map(|_| {
                    let s = next(100);
                    (s, s + next(20))
                })
                .collect();
            merge(&mut cov);
            let a = next(100);
            let want = (a, a + next(50));
            let got = subtract(want, &cov);
            for t in 0..200 {
                let in_want = want.0 <= t && t < want.1;
                let in_cov = cov.iter().any(|(s, e)| *s <= t && t < *e);
                let in_got = got.iter().any(|(s, e)| *s <= t && t < *e);
                assert_eq!(
                    in_got,
                    in_want && !in_cov,
                    "t={t} want={want:?} cov={cov:?}"
                );
            }
            assert!(got.windows(2).all(|w| w[0].1 < w[1].0));
        }
    }
}
