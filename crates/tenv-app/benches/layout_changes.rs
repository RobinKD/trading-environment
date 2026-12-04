//! Benchmarks for the Layout menu's per-frame work: capturing the current layout and comparing
//! it with the last saved one (`TradingApp::layout_has_changes`), plus the stored-layout list.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, Criterion};
use tenv_app::layout;
use tenv_app::TradingApp;
use tenv_core::BackendHandle;
use tenv_store::Store;

/// The app with `panels` panels (every eighth a watchlist) and eight saved layouts.
fn app_with(panels: usize) -> (TradingApp, tenv_core::BackendContext) {
    let (handle, ctx) = BackendHandle::in_process(1 << 16, Arc::new(|| {}));
    let store = Store::open_in_memory().unwrap();
    let mut app = TradingApp::new(handle, store, None, &[], false);
    let mut n = app.dock().iter_all_tabs().count();
    let mut k = 0;
    while n < panels {
        if k % 8 == 7 {
            app.new_watchlist();
        } else {
            app.new_chart();
        }
        k += 1;
        n += 1;
    }
    for i in 0..8 {
        app.save_layout_as(&format!("Layout {i}")).unwrap();
    }
    (app, ctx)
}

fn bench(c: &mut Criterion) {
    let mut g = c.benchmark_group("layout_menu");
    for panels in [3usize, 64] {
        let (app, _ctx) = app_with(panels);
        assert!(!app.layout_has_changes());
        g.bench_function(format!("has_changes_{panels}"), |b| {
            b.iter(|| black_box(app.layout_has_changes()))
        });
        g.bench_function(format!("capture_{panels}"), |b| {
            b.iter(|| black_box(layout::capture(app.state(), app.dock())))
        });
        g.bench_function(format!("store_layouts_{panels}"), |b| {
            b.iter(|| black_box(app.store().layouts().unwrap()))
        });
    }
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
