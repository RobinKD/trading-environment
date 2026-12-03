//! "Nice" axis tick steps and number formatting.

use std::fmt::Write as _;

/// The smallest step of the form `{1, 2, 2.5, 5} x 10^k` that is `>= raw`. Returns `None` for
/// non-finite or non-positive input.
pub fn nice_step(raw: f64) -> Option<f64> {
    if !(raw.is_finite() && raw > 0.0) {
        return None;
    }
    let exp = raw.log10().floor();
    let base = 10f64.powf(exp);
    if !(base.is_finite() && base > 0.0) {
        return None;
    }
    let f = raw / base;
    let m = if f <= 1.0 + 1e-9 {
        1.0
    } else if f <= 2.0 + 1e-9 {
        2.0
    } else if f <= 2.5 + 1e-9 {
        2.5
    } else if f <= 5.0 + 1e-9 {
        5.0
    } else {
        10.0
    };
    Some(m * base)
}

/// Tick positions for the value range `[min, max]` with roughly `target` ticks: a nice step
/// and the first tick (a multiple of the step `>= min`). Iterate with [`PriceTicks::iter`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceTicks {
    pub first: f64,
    pub step: f64,
    pub max: f64,
}

/// Upper bound on generated ticks, whatever the input.
pub const MAX_TICKS: usize = 200;

impl PriceTicks {
    pub fn new(min: f64, max: f64, target: usize) -> Option<Self> {
        if !(min.is_finite() && max.is_finite() && max > min) || target == 0 {
            return None;
        }
        let step = nice_step((max - min) / target as f64)?;
        let first = (min / step).ceil() * step;
        first.is_finite().then_some(Self { first, step, max })
    }

    /// The tick values, ascending (at most [`MAX_TICKS`]).
    pub fn iter(&self) -> impl Iterator<Item = f64> + '_ {
        (0..MAX_TICKS)
            .map(move |k| self.first + k as f64 * self.step)
            .take_while(move |v| *v <= self.max + self.step * 1e-9)
    }

    /// Decimals needed to show the ticks exactly.
    pub fn decimals(&self) -> usize {
        decimals_for_step(self.step)
    }
}

/// Number of decimals needed to print multiples of `step` exactly (`2.5e-k` needs one more
/// than `1e-k`).
pub fn decimals_for_step(step: f64) -> usize {
    if !(step.is_finite() && step > 0.0) {
        return 2;
    }
    for d in 0..=10usize {
        let scaled = step * 10f64.powi(d as i32);
        if (scaled - scaled.round()).abs() < 1e-6 * scaled.max(1.0) {
            return d;
        }
    }
    10
}

/// Default decimals for prices around `reference` when the tick size is unknown.
pub fn default_price_decimals(reference: f64) -> usize {
    let a = reference.abs();
    if !a.is_finite() || a >= 1.0 {
        2
    } else if a >= 0.01 {
        4
    } else {
        6
    }
}

/// Writes `v` with `decimals` decimals into `buf` (cleared first).
pub fn format_price(buf: &mut String, v: f64, decimals: usize) {
    buf.clear();
    let _ = write!(buf, "{v:.decimals$}");
}

/// Writes a compact volume (`950`, `12.3K`, `4.56M`, `1.2B`) into `buf` (cleared first).
pub fn format_volume(buf: &mut String, v: f64) {
    buf.clear();
    let a = v.abs();
    let _ = if !a.is_finite() {
        write!(buf, "-")
    } else if a >= 1e9 {
        write!(buf, "{:.2}B", v / 1e9)
    } else if a >= 1e6 {
        write!(buf, "{:.2}M", v / 1e6)
    } else if a >= 1e4 {
        write!(buf, "{:.1}K", v / 1e3)
    } else {
        write!(buf, "{v:.0}")
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9 * b.abs().max(1.0)
    }

    #[test]
    fn nice_steps() {
        let cases = [
            (0.7, 1.0),
            (1.0, 1.0),
            (1.3, 2.0),
            (2.2, 2.5),
            (3.0, 5.0),
            (7.0, 10.0),
            (0.013, 0.02),
            (0.24, 0.25),
            (4200.0, 5000.0),
            (12.0, 20.0),
        ];
        for (raw, want) in cases {
            assert!(close(nice_step(raw).unwrap(), want), "{raw}");
        }
        assert_eq!(nice_step(0.0), None);
        assert_eq!(nice_step(-1.0), None);
        assert_eq!(nice_step(f64::NAN), None);
    }

    #[test]
    fn ticks_cover_range_on_multiples() {
        let t = PriceTicks::new(101.3, 108.9, 8).unwrap();
        assert!(close(t.step, 1.0));
        let v: Vec<f64> = t.iter().collect();
        assert_eq!(v.len(), 7);
        assert!(close(v[0], 102.0));
        assert!(close(*v.last().unwrap(), 108.0));
        assert_eq!(t.decimals(), 0);
        let t = PriceTicks::new(0.1234, 0.1299, 5).unwrap();
        assert!(close(t.step, 0.002));
        assert_eq!(t.decimals(), 3);
        assert!(t.iter().all(|x| (0.1234..=0.1299 + 1e-12).contains(&x)));
        assert!(PriceTicks::new(1.0, 1.0, 5).is_none());
        assert!(PriceTicks::new(2.0, 1.0, 5).is_none());
        assert!(PriceTicks::new(1.0, f64::INFINITY, 5).is_none());
        assert!(PriceTicks::new(1.0, 2.0, 0).is_none());
        // Pathological ranges are capped.
        let t = PriceTicks::new(-1e300, 1e300, 1000).unwrap();
        assert!(t.iter().count() <= MAX_TICKS);
    }

    #[test]
    fn decimals() {
        assert_eq!(decimals_for_step(5.0), 0);
        assert_eq!(decimals_for_step(0.5), 1);
        assert_eq!(decimals_for_step(0.25), 2);
        assert_eq!(decimals_for_step(0.025), 3);
        assert_eq!(decimals_for_step(0.0001), 4);
        assert_eq!(default_price_decimals(243.1), 2);
        assert_eq!(default_price_decimals(0.5), 4);
        assert_eq!(default_price_decimals(0.001), 6);
    }

    #[test]
    fn formatting() {
        let mut s = String::new();
        format_price(&mut s, 101.256, 2);
        assert_eq!(s, "101.26");
        format_volume(&mut s, 950.0);
        assert_eq!(s, "950");
        format_volume(&mut s, 12_345.0);
        assert_eq!(s, "12.3K");
        format_volume(&mut s, 4_560_000.0);
        assert_eq!(s, "4.56M");
        format_volume(&mut s, 1.2e9);
        assert_eq!(s, "1.20B");
        format_volume(&mut s, f64::NAN);
        assert_eq!(s, "-");
    }
}
