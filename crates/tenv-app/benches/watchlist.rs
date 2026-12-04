//! Benchmarks for the watchlist panel's per-frame work: row ordering and a whole headless egui
//! frame of a 500-row panel with live quotes, plus quote event handling.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use egui::{pos2, RawInput, Rect};
use tenv_app::sink::CommandSink;
use tenv_app::watchlist::{display_order, Column, SortState, WatchlistPanel};
use tenv_core::{Command, ContractRef, Event, Quote, RequestId};
use tenv_store::{Watchlist, WatchlistEntry, WatchlistItem, WatchlistSummary};

/// Hands out request ids and drops commands.
#[derive(Default)]
struct NullSink(Cell<u64>);

impl CommandSink for NullSink {
    fn next_id(&self) -> RequestId {
        self.0.set(self.0.get() + 1);
        RequestId(self.0.get())
    }

    fn send(&self, _command: Command) {}
}

const ROWS: usize = 500;

/// A full watchlist: a section every 25 rows, the rest stocks with live quotes.
fn panel(sink: &NullSink) -> WatchlistPanel {
    let entries = (0..ROWS)
        .map(|i| WatchlistEntry {
            id: i as i64 + 1,
            item: if i % 25 == 0 {
                WatchlistItem::Section(format!("Section {i}"))
            } else {
                // Pseudo-random names so the symbol sort has work to do.
                let n = (i * 7919) % 100_000;
                WatchlistItem::Symbol(ContractRef::stock(format!("S{n:05}"), "NASDAQ"))
            },
        })
        .collect();
    let mut p = WatchlistPanel::new(1);
    p.on_connected(sink);
    p.set_list(
        Some(&Watchlist {
            id: 1,
            name: "Big".into(),
            entries,
        }),
        sink,
    );
    let reqs: Vec<RequestId> = p
        .rows()
        .iter()
        .filter_map(|r| r.symbol().and_then(|s| s.req))
        .collect();
    for (k, req) in reqs.into_iter().enumerate() {
        let x = ((k * 37) % 101) as f64;
        p.handle_event(Event::Quote {
            req_id: req,
            quote: Quote {
                last: Some(100.0 + x),
                prev_close: Some(100.0 + (x * 13.0) % 50.0),
                volume: Some(1e6 + x * 1e4),
                ..Quote::default()
            },
        });
    }
    p
}

fn order(c: &mut Criterion) {
    let sink = NullSink::default();
    let p = panel(&sink);
    let mut g = c.benchmark_group("watchlist");
    for (name, sort) in [
        ("display_order_manual", SortState::Manual),
        (
            "display_order_symbol",
            SortState::By {
                column: Column::Symbol,
                descending: false,
            },
        ),
        (
            "display_order_change_pct",
            SortState::By {
                column: Column::ChangePct,
                descending: true,
            },
        ),
    ] {
        g.bench_function(name, |b| {
            b.iter(|| display_order(black_box(p.rows()), black_box(sort)))
        });
    }
    g.finish();
}

fn frame(c: &mut Criterion) {
    let sink = NullSink::default();
    let lists = [WatchlistSummary {
        id: 1,
        name: "Big".into(),
    }];
    let mut g = c.benchmark_group("watchlist");
    for (name, sort) in [
        ("frame_500_rows_manual", SortState::Manual),
        (
            "frame_500_rows_by_symbol",
            SortState::By {
                column: Column::Symbol,
                descending: false,
            },
        ),
        (
            "frame_500_rows_by_change_pct",
            SortState::By {
                column: Column::ChangePct,
                descending: true,
            },
        ),
    ] {
        let mut p = panel(&sink);
        p.set_sort(sort);
        let ctx = egui::Context::default();
        let run = |ctx: &egui::Context, p: &mut WatchlistPanel| {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 900.0))),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| p.ui(ui, &sink, &lists, true))
                .drop_without_applying_deltas();
        };
        // Warm up fonts and layout caches.
        for _ in 0..3 {
            run(&ctx, &mut p);
        }
        g.bench_function(name, |b| b.iter(|| run(&ctx, &mut p)));
    }
    g.finish();
}

fn quotes(c: &mut Criterion) {
    let sink = NullSink::default();
    let mut p = panel(&sink);
    let reqs: Vec<RequestId> = p
        .rows()
        .iter()
        .filter_map(|r| r.symbol().and_then(|s| s.req))
        .collect();
    let mut g = c.benchmark_group("watchlist");
    g.bench_function("quote_event_x480", |b| {
        b.iter(|| {
            for (k, req) in reqs.iter().enumerate() {
                p.handle_event(Event::Quote {
                    req_id: *req,
                    quote: Quote {
                        last: Some(100.0 + k as f64),
                        ..Quote::default()
                    },
                });
            }
        })
    });
    g.finish();
}

criterion_group!(benches, order, frame, quotes);
criterion_main!(benches);
