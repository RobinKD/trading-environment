//! Watchlists, symbol linking and layouts against the real mock backend and an in-memory store,
//! headless: quotes reach the watchlist rows and count as market-data lines (shared between
//! panels), chart symbol changes and watchlist clicks follow the link groups, and a layout saved
//! to the store reopens with the same panels and subscriptions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tenv_app::layout::{self, PanelLayout};
use tenv_app::linking::LinkGroup;
use tenv_app::panel::PanelId;
use tenv_app::state::AppState;
use tenv_app::watchlist::WatchlistAction;
use tenv_core::{
    BackendHandle, Command, ConnectionConfig, ContractRef, MarketDataBackend, Timeframe,
};
use tenv_mock::{MockBackend, MockConfig};
use tenv_store::Store;

/// Wednesday 2026-03-04 15:00 UTC: US stocks and CME futures are open.
fn start() -> Timestamp {
    "2026-03-04T15:00:00Z".parse().unwrap()
}

async fn pump(state: &mut AppState, handle: &mut BackendHandle, until: impl Fn(&AppState) -> bool) {
    for _ in 0..50_000 {
        if until(state) {
            return;
        }
        match tokio::time::timeout(Duration::from_secs(5), handle.recv()).await {
            Ok(Some(ev)) => state.apply(ev, &*handle),
            Ok(None) => panic!("backend stopped"),
            Err(_) => {}
        }
    }
    let wls: Vec<_> = state.watchlists().map(|w| quoted(state, w.id())).collect();
    let missing: Vec<String> = state
        .watchlists()
        .flat_map(|w| {
            w.rows()
                .iter()
                .filter_map(|r| r.symbol())
                .filter(|r| r.quote.last.is_none())
                .map(|r| format!("{} {:?}", r.contract.symbol, r.error))
                .collect::<Vec<_>>()
        })
        .collect();
    panic!(
        "condition not reached: lines {:?}, watchlists {wls:?}, missing {missing:?}",
        state.lines()
    );
}

/// Symbol rows of watchlist `id` and how many of them have a last price.
fn quoted(state: &AppState, id: PanelId) -> (usize, usize) {
    let w = state.watchlist(id).unwrap();
    let rows: Vec<_> = w.rows().iter().filter_map(|r| r.symbol()).collect();
    let with_last = rows.iter().filter(|r| r.quote.last.is_some()).count();
    (rows.len(), with_last)
}

fn all_quoted(state: &AppState, id: PanelId) -> bool {
    let (n, q) = quoted(state, id);
    n > 0 && n == q
}

fn symbol(state: &AppState, id: PanelId) -> Option<String> {
    state
        .panel(id)
        .and_then(|p| p.contract())
        .map(|c| c.symbol.clone())
}

fn lines(state: &AppState) -> usize {
    state.lines().map_or(0, |l| l.used)
}

fn has_bars(state: &AppState, id: PanelId) -> bool {
    state
        .panel(id)
        .is_some_and(|p| !p.chart().series().is_empty())
}

#[tokio::test(start_paused = true)]
async fn watchlist_quotes_linking_and_layouts() {
    let mock = MockBackend::new(MockConfig {
        start_time: Some(start()),
        ..MockConfig::default()
    })
    .unwrap();
    let (mut handle, ctx) = BackendHandle::in_process(16_384, Arc::new(|| {}));
    let task = tokio::spawn(mock.run(ctx));

    let mut store = Store::open_in_memory().unwrap();
    assert!(store.seed_default_watchlist().unwrap().is_some());
    let symbols = store.watchlists().unwrap();
    let default_list = store.watchlist(symbols[0].id).unwrap().unwrap();
    let n_symbols = default_list.contracts().count();
    assert_eq!(n_symbols, 34);

    let mut state = AppState::new(false);
    let wl = state.add_watchlist_panel(None, LinkGroup::Red, &store, &handle);
    let red_a = state.add_panel_with_symbol("AAPL", Timeframe::Min5, &handle);
    let red_b = state.add_panel_with_symbol("SPY", Timeframe::Day1, &handle);
    let plain = state.add_panel_with_symbol("QQQ", Timeframe::Hour1, &handle);
    for id in [red_a, red_b] {
        state.panel_mut(id).unwrap().set_link(LinkGroup::Red);
    }
    handle
        .send(Command::Connect(ConnectionConfig::default()))
        .unwrap();

    // Every symbol of the default list (stocks, ETFs, VIX, continuous futures) gets quotes.
    pump(&mut state, &mut handle, |s| {
        all_quoted(s, wl) && [red_a, red_b, plain].iter().all(|id| has_bars(s, *id))
    })
    .await;
    assert_eq!(quoted(&state, wl).0, n_symbols);
    // Quote lines count against the limit next to the three charts' bar lines.
    pump(&mut state, &mut handle, |s| lines(s) == n_symbols + 3).await;

    // A second panel on the same list shares the quote lines.
    let wl2 = state.add_watchlist_panel(None, LinkGroup::None, &store, &handle);
    pump(&mut state, &mut handle, |s| all_quoted(s, wl2)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    pump(&mut state, &mut handle, |s| lines(s) == n_symbols + 3).await;

    // A symbol the user picks in a red chart moves the other red chart, not the unlinked one.
    let msft = ContractRef::stock("MSFT", "NASDAQ");
    state
        .panel_mut(red_a)
        .unwrap()
        .load_by_user(msft, "MICROSOFT", &handle);
    state.propagate_links(&handle);
    assert_eq!(symbol(&state, red_a).as_deref(), Some("MSFT"));
    assert_eq!(symbol(&state, red_b).as_deref(), Some("MSFT"));
    assert_eq!(symbol(&state, plain).as_deref(), Some("QQQ"));
    // The follower does not pass it on again.
    assert!(state
        .panel_mut(red_b)
        .unwrap()
        .take_symbol_change()
        .is_none());

    // A row click in the red watchlist loads both red charts, keeping their timeframes.
    let nvda = ContractRef::stock("NVDA", "NASDAQ");
    state
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::Open(nvda.clone()));
    assert!(state
        .process_watchlist_actions(&mut store, &handle)
        .is_empty());
    assert_eq!(symbol(&state, red_a).as_deref(), Some("NVDA"));
    assert_eq!(symbol(&state, red_b).as_deref(), Some("NVDA"));
    assert_eq!(state.panel(red_a).unwrap().timeframe(), Timeframe::Min5);
    assert_eq!(state.panel(red_b).unwrap().timeframe(), Timeframe::Day1);
    assert_eq!(symbol(&state, plain).as_deref(), Some("QQQ"));

    // The unlinked watchlist loads into the most recently focused chart.
    state.set_last_chart(plain);
    let amd = ContractRef::stock("AMD", "NASDAQ");
    state
        .watchlist_mut(wl2)
        .unwrap()
        .push_action(WatchlistAction::Open(amd));
    assert!(state
        .process_watchlist_actions(&mut store, &handle)
        .is_empty());
    assert_eq!(symbol(&state, plain).as_deref(), Some("AMD"));
    assert_eq!(symbol(&state, red_a).as_deref(), Some("NVDA"));

    // Removing a symbol from the list drops its row in both panels and releases its line.
    // The two red charts both show NVDA and share its real-time-bar line (AMD is the third chart).
    let chart_lines = 2;
    let xom = state
        .watchlist(wl)
        .unwrap()
        .rows()
        .iter()
        .find(|r| r.symbol().is_some_and(|s| s.contract.symbol == "XOM"))
        .unwrap()
        .item;
    state
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::RemoveItem(xom));
    state.process_watchlist_actions(&mut store, &handle);
    // Nothing happens before the user confirms: rows and the quote line stay.
    let asked = state.take_confirmation_requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].message, "Remove XOM from Default?");
    for id in [wl, wl2] {
        assert_eq!(quoted(&state, id).0, n_symbols);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    pump(&mut state, &mut handle, |s| {
        lines(s) == n_symbols + chart_lines
    })
    .await;
    state.apply_confirmed(&asked[0].action, &mut store, &handle);
    for id in [wl, wl2] {
        assert_eq!(quoted(&state, id).0, n_symbols - 1);
    }
    pump(&mut state, &mut handle, |s| {
        lines(s) == n_symbols - 1 + chart_lines
    })
    .await;

    // Layout round trip through the store: same panels, links and symbols, re-subscribed.
    let mut dock = egui_dock::DockState::new(vec![wl, wl2]);
    let [_, right] =
        dock.main_surface_mut()
            .split_right(egui_dock::NodeIndex::root(), 0.3, vec![red_a, red_b]);
    dock.main_surface_mut().split_below(right, 0.5, vec![plain]);
    layout::save_named(&state, &dock, &store, "Work").unwrap();
    assert_eq!(store.last_layout().unwrap().as_deref(), Some("Work"));
    let saved = layout::capture(&state, &dock).unwrap();
    assert_eq!(saved.panels.len(), 5);

    let dock = layout::load_named(&mut state, &store, "Work", &handle).unwrap();
    assert_eq!(dock.iter_all_tabs().count(), 5);
    assert_eq!(state.watchlists().count(), 2);
    assert_eq!(state.panels().count(), 3);
    let reloaded = layout::capture(&state, &dock).unwrap();
    // Panel ids are new, everything else is the same.
    let strip = |l: &layout::Layout| -> Vec<String> {
        l.panels
            .iter()
            .map(|p| match p {
                PanelLayout::Chart(c) => format!(
                    "chart {:?} {:?} {:?}",
                    c.contract.as_ref().map(|c| c.symbol.clone()),
                    c.timeframe,
                    c.link
                ),
                PanelLayout::Watchlist(w) => format!("watchlist {:?} {:?}", w.list, w.link),
            })
            .collect()
    };
    assert_eq!(strip(&reloaded), strip(&saved));
    let red_charts: Vec<PanelId> = state
        .panels()
        .filter(|p| p.link() == LinkGroup::Red)
        .map(|p| p.id())
        .collect();
    assert_eq!(red_charts.len(), 2);
    let new_wl = state
        .watchlists()
        .find(|w| w.link() == LinkGroup::Red)
        .unwrap()
        .id();
    pump(&mut state, &mut handle, |s| {
        all_quoted(s, new_wl) && s.panels().all(|p| !p.chart().series().is_empty())
    })
    .await;
    // The old panels' lines were released and the new ones took their place.
    tokio::time::sleep(Duration::from_secs(2)).await;
    pump(&mut state, &mut handle, |s| {
        lines(s) == n_symbols - 1 + chart_lines
    })
    .await;

    // Closing everything releases every line.
    state.remove_all_panels(&handle);
    pump(&mut state, &mut handle, |s| lines(s) == 0).await;

    handle.send(Command::Shutdown).unwrap();
    task.await.unwrap();
}
