//! Scalar building blocks shared by the bar indicators.
//!
//! Every kernel has an O(1) (amortized) committing `update` and a non-mutating `preview` that
//! returns what `update` would return for the same input.

use std::collections::VecDeque;

/// Recompute running sums from scratch every this many updates to stop floating-point drift.
const RESUM_EVERY: u32 = 1024;

/// Simple moving average over the last `n` values.
#[derive(Debug, Clone)]
pub struct SmaK {
    n: usize,
    buf: VecDeque<f64>,
    sum: f64,
    since_resum: u32,
}

impl SmaK {
    /// `n` must be > 0 (checked by the indicator constructors).
    pub fn new(n: usize) -> Self {
        Self {
            n,
            buf: VecDeque::with_capacity(n + 1),
            sum: 0.0,
            since_resum: 0,
        }
    }

    pub fn update(&mut self, x: f64) -> Option<f64> {
        self.buf.push_back(x);
        self.sum += x;
        if self.buf.len() > self.n {
            if let Some(old) = self.buf.pop_front() {
                self.sum -= old;
            }
        }
        self.since_resum += 1;
        if self.since_resum >= RESUM_EVERY {
            self.sum = self.buf.iter().sum();
            self.since_resum = 0;
        }
        (self.buf.len() == self.n).then(|| self.sum / self.n as f64)
    }

    /// Mirrors `update` operation by operation, so the result is bit-identical.
    pub fn preview(&self, x: f64) -> Option<f64> {
        if self.buf.len() + 1 < self.n {
            return None;
        }
        let full = self.buf.len() == self.n;
        let sum = if self.since_resum + 1 >= RESUM_EVERY {
            let skip = usize::from(full);
            self.buf
                .iter()
                .skip(skip)
                .copied()
                .chain(std::iter::once(x))
                .sum()
        } else {
            let mut s = self.sum + x;
            if full {
                s -= self.buf.front().copied().unwrap_or(0.0);
            }
            s
        };
        Some(sum / self.n as f64)
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.sum = 0.0;
        self.since_resum = 0;
    }
}

/// Exponential smoothing `v += alpha * (x - v)`, seeded with the SMA of the first `n` values.
/// With `alpha = 2 / (n + 1)` this is the classic EMA, with `alpha = 1 / n` Wilder's smoothing
/// (RMA).
#[derive(Debug, Clone)]
pub struct EmaK {
    alpha: f64,
    seed: SmaK,
    value: Option<f64>,
}

impl EmaK {
    /// EMA with `alpha = 2 / (n + 1)`.
    pub fn ema(n: usize) -> Self {
        Self::with_alpha(n, 2.0 / (n as f64 + 1.0))
    }

    /// Wilder smoothing with `alpha = 1 / n`.
    pub fn wilder(n: usize) -> Self {
        Self::with_alpha(n, 1.0 / n as f64)
    }

    fn with_alpha(n: usize, alpha: f64) -> Self {
        Self {
            alpha,
            seed: SmaK::new(n),
            value: None,
        }
    }

    pub fn update(&mut self, x: f64) -> Option<f64> {
        self.value = match self.value {
            Some(v) => Some(v + self.alpha * (x - v)),
            None => self.seed.update(x),
        };
        self.value
    }

    pub fn preview(&self, x: f64) -> Option<f64> {
        match self.value {
            Some(v) => Some(v + self.alpha * (x - v)),
            None => self.seed.preview(x),
        }
    }

    pub fn value(&self) -> Option<f64> {
        self.value
    }

    pub fn reset(&mut self) {
        self.seed.reset();
        self.value = None;
    }
}

/// Rolling mean and *population* standard deviation over the last `n` values.
///
/// Sums are kept relative to a shifting reference value to avoid catastrophic cancellation
/// (prices around 5000 with tiny variance), and recomputed periodically.
#[derive(Debug, Clone)]
pub struct RollingStdK {
    n: usize,
    buf: VecDeque<f64>,
    reference: f64,
    sum: f64,
    sum_sq: f64,
    since_resum: u32,
}

impl RollingStdK {
    pub fn new(n: usize) -> Self {
        Self {
            n,
            buf: VecDeque::with_capacity(n + 1),
            reference: 0.0,
            sum: 0.0,
            sum_sq: 0.0,
            since_resum: 0,
        }
    }

    /// `(reference, sum, sum_sq)` recomputed from scratch for a window.
    fn sums_of(window: impl Iterator<Item = f64> + Clone) -> (f64, f64, f64) {
        let len = window.clone().count().max(1) as f64;
        let r = window.clone().sum::<f64>() / len;
        let sum = window.clone().map(|x| x - r).sum();
        let sum_sq = window.map(|x| (x - r) * (x - r)).sum();
        (r, sum, sum_sq)
    }

    fn resum_due(&self) -> bool {
        self.since_resum + 1 >= self.n.max(64) as u32
    }

    fn resum(&mut self) {
        let (r, sum, sum_sq) = Self::sums_of(self.buf.iter().copied());
        self.reference = r;
        self.sum = sum;
        self.sum_sq = sum_sq;
        self.since_resum = 0;
    }

    fn stats(&self, reference: f64, sum: f64, sum_sq: f64) -> (f64, f64) {
        let n = self.n as f64;
        let mean_d = sum / n;
        let var = (sum_sq / n - mean_d * mean_d).max(0.0);
        (reference + mean_d, var.sqrt())
    }

    /// `(mean, std)` once `n` values were seen.
    pub fn update(&mut self, x: f64) -> Option<(f64, f64)> {
        if self.buf.is_empty() {
            self.reference = x;
        }
        let d = x - self.reference;
        self.buf.push_back(x);
        self.sum += d;
        self.sum_sq += d * d;
        if self.buf.len() > self.n {
            if let Some(old) = self.buf.pop_front() {
                let od = old - self.reference;
                self.sum -= od;
                self.sum_sq -= od * od;
            }
        }
        let due = self.resum_due();
        self.since_resum += 1;
        if due {
            self.resum();
        }
        (self.buf.len() == self.n).then(|| self.stats(self.reference, self.sum, self.sum_sq))
    }

    /// Mirrors `update` operation by operation, so the result is bit-identical.
    pub fn preview(&self, x: f64) -> Option<(f64, f64)> {
        if self.buf.len() + 1 < self.n {
            return None;
        }
        let full = self.buf.len() == self.n;
        if self.resum_due() {
            let window = self
                .buf
                .iter()
                .skip(usize::from(full))
                .copied()
                .chain(std::iter::once(x));
            let (r, sum, sum_sq) = Self::sums_of(window);
            return Some(self.stats(r, sum, sum_sq));
        }
        let reference = if self.buf.is_empty() {
            x
        } else {
            self.reference
        };
        let d = x - reference;
        let (mut sum, mut sum_sq) = (self.sum + d, self.sum_sq + d * d);
        if full {
            if let Some(old) = self.buf.front() {
                let od = old - reference;
                sum -= od;
                sum_sq -= od * od;
            }
        }
        Some(self.stats(reference, sum, sum_sq))
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.reference = 0.0;
        self.sum = 0.0;
        self.sum_sq = 0.0;
        self.since_resum = 0;
    }
}

/// Rolling maximum (or minimum) over the last `n` values with a monotonic deque: amortized O(1)
/// update, O(1) preview.
#[derive(Debug, Clone)]
pub struct ExtremumK {
    n: usize,
    is_max: bool,
    /// (index, value), values strictly decreasing (max) / increasing (min) from the front.
    deque: VecDeque<(u64, f64)>,
    next_index: u64,
}

impl ExtremumK {
    pub fn max(n: usize) -> Self {
        Self::new(n, true)
    }

    pub fn min(n: usize) -> Self {
        Self::new(n, false)
    }

    fn new(n: usize, is_max: bool) -> Self {
        Self {
            n,
            is_max,
            deque: VecDeque::with_capacity(n + 1),
            next_index: 0,
        }
    }

    fn better(&self, a: f64, b: f64) -> bool {
        if self.is_max {
            a >= b
        } else {
            a <= b
        }
    }

    /// The extremum of the last `n` values once `n` values were seen.
    pub fn update(&mut self, x: f64) -> Option<f64> {
        while let Some(&(_, back)) = self.deque.back() {
            if self.better(x, back) {
                self.deque.pop_back();
            } else {
                break;
            }
        }
        let i = self.next_index;
        self.deque.push_back((i, x));
        self.next_index += 1;
        let oldest = self.next_index.saturating_sub(self.n as u64);
        while let Some(&(fi, _)) = self.deque.front() {
            if fi < oldest {
                self.deque.pop_front();
            } else {
                break;
            }
        }
        (self.next_index >= self.n as u64)
            .then(|| self.deque.front().map(|&(_, v)| v))
            .flatten()
    }

    pub fn preview(&self, x: f64) -> Option<f64> {
        if self.next_index + 1 < self.n as u64 {
            return None;
        }
        // Window after adding x: indices >= next_index + 1 - n.
        let oldest = (self.next_index + 1).saturating_sub(self.n as u64);
        let current = self
            .deque
            .iter()
            .find(|(i, _)| *i >= oldest)
            .map(|&(_, v)| v);
        Some(match current {
            Some(v) if !self.better(x, v) => v,
            _ => x,
        })
    }

    pub fn reset(&mut self) {
        self.deque.clear();
        self.next_index = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sma_preview_matches_update() {
        let mut k = SmaK::new(3);
        for (i, x) in [1.0, 2.0, 3.0, 4.0, 10.0].into_iter().enumerate() {
            let p = k.preview(x);
            assert_eq!(p, k.update(x), "step {i}");
        }
        assert_eq!(k.preview(1.0), Some(5.0));
    }

    #[test]
    fn extremum_matches_naive() {
        let xs = [5.0, 3.0, 8.0, 8.0, 1.0, 2.0, 9.0, 4.0, 4.0, 0.5, 7.0];
        for n in 1..5 {
            let mut mx = ExtremumK::max(n);
            let mut mn = ExtremumK::min(n);
            for (i, &x) in xs.iter().enumerate() {
                let (pmx, pmn) = (mx.preview(x), mn.preview(x));
                let (umx, umn) = (mx.update(x), mn.update(x));
                assert_eq!(pmx, umx);
                assert_eq!(pmn, umn);
                if i + 1 >= n {
                    let w = &xs[i + 1 - n..=i];
                    assert_eq!(umx, Some(w.iter().copied().fold(f64::MIN, f64::max)));
                    assert_eq!(umn, Some(w.iter().copied().fold(f64::MAX, f64::min)));
                } else {
                    assert_eq!(umx, None);
                }
            }
        }
    }

    #[test]
    fn rolling_std_is_stable_for_large_offsets() {
        let mut k = RollingStdK::new(20);
        let mut last = None;
        for i in 0..10_000 {
            let x = 1.0e9 + (i % 2) as f64; // alternating, std = 0.5
            let p = k.preview(x);
            last = k.update(x);
            if let (Some(p), Some(u)) = (p, last) {
                assert!((p.0 - u.0).abs() < 1e-6 && (p.1 - u.1).abs() < 1e-6);
            }
        }
        let (mean, std) = last.unwrap();
        assert!((mean - (1.0e9 + 0.5)).abs() < 1e-6);
        assert!((std - 0.5).abs() < 1e-6, "{std}");
    }
}
