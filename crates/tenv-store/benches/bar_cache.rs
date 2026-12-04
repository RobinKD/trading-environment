//! Benchmarks for the bar cache (storing history responses and reading them back) and for
//! opening the database, on a file-backed WAL database as the app uses it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use jiff::Timestamp;
use tenv_core::{Bar, ContractRef, Timeframe};
use tenv_store::{SeriesKey, Store, TimeRange, WatchlistItem};

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "tenv-store-bench-{tag}-{}-{nanos}",
            std::process::id()
        ));
        tenv_store::paths::ensure_dir(&p).unwrap();
        Self(p)
    }

    fn db(&self) -> PathBuf {
        self.0.join(tenv_store::DB_FILE_NAME)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 2026-01-05 00:00 UTC.
const T0: i64 = 1_767_571_200;
/// "Now" for `complete_before`: far in the future, so every bar counts as complete.
const NOW: i64 = T0 + 4_000_000_000;

fn ts(s: i64) -> Timestamp {
    Timestamp::from_second(s).unwrap()
}

/// `n` one-minute bars from `T0 + offset_min` minutes, a zig-zag path.
fn bars(offset_min: i64, n: usize) -> Vec<Bar> {
    (0..n as i64)
        .map(|i| {
            let p = 100.0 + ((i % 50) as f64 - 25.0) * 0.1;
            let mut b = Bar::new(
                ts(T0 + (offset_min + i) * 60),
                p,
                p + 0.5,
                p - 0.5,
                p,
                1000.0,
            );
            b.wap = Some(p);
            b.count = Some(42);
            b
        })
        .collect()
}

fn range_min(a: i64, b: i64) -> TimeRange {
    TimeRange::new(ts(T0 + a * 60), ts(T0 + b * 60)).unwrap()
}

fn key() -> SeriesKey {
    SeriesKey::new(
        &ContractRef::stock("AAPL", "NASDAQ"),
        Timeframe::Min1,
        false,
    )
}

/// 20 days of extended-hours 1-minute bars: one large history response.
const PUT_N: usize = 20 * 960;
/// One year of extended-hours 1-minute bars.
const YEAR_N: usize = 250 * 960;

fn put(c: &mut Criterion) {
    let mut g = c.benchmark_group("bar_cache");
    g.sample_size(20);
    let dir = TempDir::new("put");
    let mut store = Store::open(&dir.db()).unwrap();
    let k = key();
    let mut round = 0i64;
    g.bench_function("put_bars_20d_1m_new_range", |b| {
        b.iter_batched(
            || {
                // A new range each time, after the previous ones (the cache keeps growing).
                round += 1;
                let off = round * PUT_N as i64 * 2;
                (bars(off, PUT_N), range_min(off, off + PUT_N as i64))
            },
            |(v, r)| store.put_bars(&k, black_box(&v), r, ts(NOW)).unwrap(),
            BatchSize::LargeInput,
        )
    });
    let r = range_min(-1_000_000, -1_000_000 + PUT_N as i64);
    let same = bars(-1_000_000, PUT_N);
    store.put_bars(&k, &same, r, ts(NOW)).unwrap();
    g.bench_function("put_bars_20d_1m_rewrite", |b| {
        b.iter(|| store.put_bars(&k, black_box(&same), r, ts(NOW)).unwrap())
    });
    g.finish();
}

fn get(c: &mut Criterion) {
    let mut g = c.benchmark_group("bar_cache");
    g.sample_size(20);
    let dir = TempDir::new("get");
    let mut store = Store::open(&dir.db()).unwrap();
    let k = key();
    // One year stored as responses of 20 days each.
    for chunk in 0..(YEAR_N / PUT_N) as i64 {
        let off = chunk * PUT_N as i64;
        store
            .put_bars(
                &k,
                &bars(off, PUT_N),
                range_min(off, off + PUT_N as i64),
                ts(NOW),
            )
            .unwrap();
    }
    let all = range_min(0, YEAR_N as i64);
    let recent = range_min((YEAR_N - PUT_N) as i64, YEAR_N as i64);
    g.bench_function("cached_bars_1y_1m", |b| {
        b.iter(|| store.cached_bars(&k, black_box(all)).unwrap().len())
    });
    g.bench_function("cached_bars_20d_of_1y_1m", |b| {
        b.iter(|| store.cached_bars(&k, black_box(recent)).unwrap().len())
    });
    g.bench_function("missing_ranges", |b| {
        b.iter(|| store.missing_ranges(&k, black_box(all)).unwrap().len())
    });
    g.finish();
}

fn open(c: &mut Criterion) {
    let mut g = c.benchmark_group("store");
    g.sample_size(20);
    let dir = TempDir::new("open");
    let path = dir.db();
    drop(Store::open(&path).unwrap());
    g.bench_function("open_existing", |b| {
        b.iter(|| Store::open(black_box(&path)).unwrap())
    });
    g.bench_function("open_in_memory_and_seed", |b| {
        b.iter(|| {
            let mut s = Store::open_in_memory().unwrap();
            s.seed_default_watchlist().unwrap();
            s
        })
    });
    g.finish();
}

fn watchlist(c: &mut Criterion) {
    let mut g = c.benchmark_group("store");
    g.sample_size(20);
    let dir = TempDir::new("wl");
    let mut store = Store::open(&dir.db()).unwrap();
    let id = store.create_watchlist("Big").unwrap();
    let items: Vec<WatchlistItem> = (0..499)
        .map(|i| WatchlistItem::Symbol(ContractRef::stock(format!("S{i:04}"), "NASDAQ")))
        .collect();
    store.add_items(id, &items, None).unwrap();
    g.bench_function("watchlist_read_499", |b| {
        b.iter(|| store.watchlist(black_box(id)).unwrap())
    });
    let mut n = 0;
    g.bench_function("watchlist_add_remove_at_top_499", |b| {
        b.iter(|| {
            n += 1;
            let item = WatchlistItem::Symbol(ContractRef::stock(format!("X{n}"), "NASDAQ"));
            let new = store.add_item(id, &item, Some(0)).unwrap();
            store.remove_item(new).unwrap();
        })
    });
    let first = store.watchlist(id).unwrap().unwrap().entries[0].id;
    let mut down = true;
    g.bench_function("watchlist_move_499", |b| {
        b.iter(|| {
            store.move_item(first, if down { 1 } else { 0 }).unwrap();
            down = !down;
        })
    });
    g.finish();
}

criterion_group!(benches, put, get, open, watchlist);
criterion_main!(benches);
