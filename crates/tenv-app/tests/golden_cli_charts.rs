//! Golden start-up from `--chart` arguments: every chart opens in the order given, with its
//! symbol, timeframe and chart type, each in its own dock leaf, and nothing is requested before
//! the backend connects. Pins the pre-increment-3 behaviour of `--chart` (plus the watchlist and
//! red link of the first chart that increment 3 added) and that such a session is not saved.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use clap::Parser;
use tenv_app::linking::LinkGroup;
use tenv_app::{Args, TradingApp};
use tenv_charts::ChartType;
use tenv_core::{BackendHandle, Command, Timeframe};
use tenv_store::Store;

#[test]
fn chart_arguments_open_in_order_with_their_settings() {
    let args = Args::try_parse_from([
        "trading-environment",
        "--mock",
        "--always-open",
        "--chart",
        "AAPL:5m",
        "--chart",
        "SPY:1D:line",
        "--chart",
        "ES:1h:ohlc",
        "--chart",
        "NQ",
    ])
    .unwrap();
    assert!(args.mock && args.always_open);
    assert_eq!(args.seed, 42);
    let (handle, mut ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let store = Store::open_in_memory().unwrap();
    let app = TradingApp::new(handle, store, None, &args.charts, args.always_open);

    // Charts in argument order (panel ids are allocated in order).
    let mut charts: Vec<_> = app.state().panels().collect();
    charts.sort_by_key(|p| p.id());
    let got: Vec<(Option<&str>, Timeframe, ChartType, LinkGroup)> = charts
        .iter()
        .map(|p| {
            (
                p.pending_symbol(),
                p.timeframe(),
                p.chart().chart_type(),
                p.link(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                Some("AAPL"),
                Timeframe::Min5,
                ChartType::Candles,
                LinkGroup::Red
            ),
            (
                Some("SPY"),
                Timeframe::Day1,
                ChartType::Line,
                LinkGroup::None
            ),
            (
                Some("ES"),
                Timeframe::Hour1,
                ChartType::Ohlc,
                LinkGroup::None
            ),
            (
                Some("NQ"),
                Timeframe::Day1,
                ChartType::Candles,
                LinkGroup::None
            ),
        ]
    );
    assert_eq!(app.state().watchlists().count(), 1);

    // One leaf per panel: the watchlist and each chart.
    let leaves: Vec<usize> = app
        .dock()
        .main_surface()
        .iter()
        .filter_map(|n| n.tabs().map(<[_]>::len))
        .collect();
    assert_eq!(leaves, [1, 1, 1, 1, 1]);

    // Only the connect request goes out before the backend connects.
    let mut sent = Vec::new();
    while let Ok(c) = ctx.commands.try_recv() {
        sent.push(c);
    }
    assert!(matches!(&sent[..], [Command::Connect(_)]), "{sent:?}");

    // A `--chart` session has no layout name, so nothing is saved on exit.
    assert_eq!(app.layout_name(), None);
    let mut app = app;
    app.save_on_exit();
    assert!(app.store().layouts().unwrap().is_empty());
    assert_eq!(app.store().last_layout().unwrap(), None);
}
