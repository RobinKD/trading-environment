//! Golden values of the mock price generator.
//!
//! Mock history and live data must stay identical for the same seed (charts, screenshots and
//! tests rely on it). These values were produced by the last approved revision and must only
//! change on purpose.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiff::civil::Date;
use tenv_core::Bar;
use tenv_mock::path::PathGen;
use tenv_mock::Universe;

/// FNV-1a, stable across Rust versions (unlike `DefaultHasher`).
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn u64(&mut self, v: u64) {
        for b in v.to_le_bytes() {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn bar(&mut self, b: &Bar) {
        self.u64(b.time.as_second() as u64);
        for v in [b.open, b.high, b.low, b.close, b.volume] {
            self.u64(v.to_bits());
        }
    }

    fn opt_bar(&mut self, b: Option<Bar>) {
        match b {
            Some(b) => self.bar(&b),
            None => self.u64(u64::MAX),
        }
    }
}

const DATES: [(i16, i8, i8); 6] = [
    (2000, 1, 3),   // first mock date
    (2013, 5, 7),   // far from the anchor
    (2026, 3, 9),   // Monday after the US DST change
    (2026, 6, 16),  // ordinary Tuesday
    (2026, 11, 2),  // Monday after the US DST change
    (2026, 11, 27), // Black Friday (template session, no holiday in the mock)
];

/// Digest of every instrument's minute bars, daily bars (extended and RTH) and previous close
/// on [`DATES`], with seed 7 and the universe of 2026-12-02.
fn digests() -> Vec<(String, u64)> {
    let u = Universe::standard(Date::constant(2026, 12, 2), false);
    let mut g = PathGen::new(7);
    let mut out = Vec::new();
    for (i, inst) in u.instruments().iter().enumerate() {
        let mut h = Fnv::new();
        for (y, m, d) in DATES {
            let date = Date::constant(y, m, d);
            match g.day_bars(i, inst, date) {
                Some(day) => {
                    for (b, rth) in day.bars.iter().zip(&day.regular) {
                        h.bar(b);
                        h.u64(u64::from(*rth));
                    }
                }
                None => h.u64(u64::MAX),
            }
            h.opt_bar(g.daily_bar(i, inst, date, false));
            h.opt_bar(g.daily_bar(i, inst, date, true));
            h.u64(g.prev_close(i, inst, date).map_or(u64::MAX, f64::to_bits));
        }
        out.push((inst.contract.display_name(), h.0));
    }
    out
}

#[test]
fn mock_path_is_unchanged_for_seed_7() {
    let got = digests();
    let expected: &[(&str, u64)] = &[
        ("AAPL", 0x2db6ae538d054ce9),
        ("MSFT", 0x8fae219d2145e73a),
        ("NVDA", 0x339b014686b44328),
        ("AMZN", 0xdbe8f8656a80323d),
        ("GOOGL", 0x50dfea14d5405092),
        ("META", 0xc56c008433371554),
        ("TSLA", 0x2fd45ccb11f3a6c7),
        ("AMD", 0xa9afe98f177559aa),
        ("JPM", 0x57a6ef4efd22953a),
        ("SPY", 0x7fe4f19c68129a35),
        ("QQQ", 0x1c4f1074ed6a5b40),
        ("IWM", 0xb94fae88c578e0f0),
        ("DIA", 0xb41c06341ce3de16),
        ("ESZ6", 0xd0c75f4c5f6352a7),
        ("ES (cont.)", 0xd0c75f4c5f6352a7),
        ("NQZ6", 0x602a442c3e2da509),
        ("NQ (cont.)", 0x602a442c3e2da509),
        ("CLF7", 0x4195ff92ed1cc2d2),
        ("CL (cont.)", 0x4195ff92ed1cc2d2),
        ("GCZ6", 0xc70bf3bc2efccb36),
        ("GC (cont.)", 0xc70bf3bc2efccb36),
        ("SPX", 0x88793896704068e4),
        ("NDX", 0x36e79e05eb595017),
        ("VIX", 0x6f9fdfb51819d0bc),
        // Added in increment 3 (default watchlist); appended so the entries above are unchanged.
        ("XOM", 0x4b8bf30e7e962669),
        ("CVX", 0x9d1cc706208e694b),
        ("XLE", 0xa859b766d9162523),
        ("UNH", 0x850468e9f4653108),
        ("LLY", 0xe60cb24918af76c2),
        ("JNJ", 0xded541105051cf30),
        ("XLV", 0x3cab882b06681fe7),
        ("GS", 0x07e0432e40498587),
        ("XLF", 0x7aa3ac4b3e61e2df),
        ("PG", 0x9a4f2c6b3c9d8e88),
        ("KO", 0xc3607c472c76f9cf),
        ("WMT", 0x317dc92469a98767),
        ("COST", 0x43ff0f503b205cc0),
        ("XLP", 0xe7781158458f045b),
        ("IBIT", 0x2677294d52414be9),
        ("COIN", 0xc7cc4fc998020156),
        ("MSTR", 0x3638e7e4c705a846),
    ];
    let got_ref: Vec<(&str, u64)> = got.iter().map(|(n, h)| (n.as_str(), *h)).collect();
    assert_eq!(got_ref, expected, "{got:#x?}");
}

#[test]
fn mock_aapl_daily_bars_match_reference() {
    let u = Universe::standard(Date::constant(2026, 12, 2), false);
    let mut g = PathGen::new(7);
    let (i, aapl) = u
        .instruments()
        .iter()
        .enumerate()
        .find(|(_, x)| x.contract.symbol == "AAPL")
        .unwrap();
    let date = Date::constant(2026, 6, 16);
    let ext = g.daily_bar(i, aapl, date, false).unwrap();
    // 04:00 EDT, 277.12 / 279.32 / 272.94 / 273.82, 50 838 146 shares.
    assert_eq!(ext.time.as_second(), 1_781_596_800);
    assert_eq!(
        (ext.open, ext.high, ext.low, ext.close, ext.volume),
        (277.12, 279.32, 272.94, 273.82, 50_838_146.0)
    );
    let rth = g.daily_bar(i, aapl, date, true).unwrap();
    // 09:30 EDT.
    assert_eq!(rth.time.as_second(), 1_781_616_600);
    assert_eq!(
        (rth.open, rth.high, rth.low, rth.close, rth.volume),
        (278.34, 279.32, 274.26, 274.33, 48_483_096.0)
    );
    assert_eq!(g.prev_close(i, aapl, date), Some(276.36));
    let day = g.day_bars(i, aapl, date).unwrap();
    assert_eq!(day.bars.len(), 960);
}
