//! App logic against the real mock backend, in-process and headless: symbols resolve, history
//! and live bars reach the panels, delayed data is flagged, scroll-back extends the series and
//! closing a panel releases its market-data line.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tenv_app::panel::PanelId;
use tenv_app::state::AppState;
use tenv_core::{
    BackendHandle, Command, ConnectionConfig, MarketDataBackend, MarketDataType, Timeframe,
};
use tenv_mock::{MockBackend, MockConfig};

/// Wednesday 2026-03-04 15:00 UTC: US stocks and CME futures are open.
fn start() -> Timestamp {
    "2026-03-04T15:00:00Z".parse().unwrap()
}

async fn pump(state: &mut AppState, handle: &mut BackendHandle, until: impl Fn(&AppState) -> bool) {
    for _ in 0..10_000 {
        if until(state) {
            return;
        }
        match tokio::time::timeout(Duration::from_secs(5), handle.recv()).await {
            Ok(Some(ev)) => state.apply(ev, &*handle),
            Ok(None) => panic!("backend stopped"),
            Err(_) => {}
        }
    }
    panic!("condition not reached");
}

fn bars(state: &AppState, id: PanelId) -> usize {
    state.panel(id).map_or(0, |p| p.chart().series().len())
}

#[tokio::test(start_paused = true)]
async fn panels_load_and_release_lines() {
    let mock = MockBackend::new(MockConfig {
        start_time: Some(start()),
        ..MockConfig::default()
    })
    .unwrap();
    let (mut handle, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let task = tokio::spawn(mock.run(ctx));

    let mut state = AppState::new(false);
    let aapl = state.add_panel_with_symbol("AAPL", Timeframe::Min5, &handle);
    let nq = state.add_panel_with_symbol("NQ", Timeframe::Min15, &handle);
    handle
        .send(Command::Connect(ConnectionConfig::default()))
        .unwrap();

    pump(&mut state, &mut handle, |s| {
        bars(s, aapl) > 100
            && bars(s, nq) > 100
            && s.panel(nq).and_then(|p| p.market_data_type()) == Some(MarketDataType::Delayed)
    })
    .await;
    assert!(state.is_connected());
    assert_eq!(state.lines().map(|l| l.used), Some(2));
    let p = state.panel(aapl).unwrap();
    assert_eq!(p.contract().map(|c| c.symbol.as_str()), Some("AAPL"));
    assert_eq!(p.market_data_type(), Some(MarketDataType::RealTime));
    // Extended hours are flagged on the 5-minute stock chart (pre-market bars exist).
    assert!(p.chart().series().meta().iter().any(|m| !m.rth));
    assert!(p.chart().series().meta().iter().any(|m| m.rth));

    // Live bars keep arriving.
    let before = state.panel(aapl).unwrap().chart().series().last().copied();
    tokio::time::sleep(Duration::from_secs(600)).await;
    pump(&mut state, &mut handle, |s| {
        s.panel(aapl).unwrap().chart().series().last().copied() != before
    })
    .await;

    // Scroll-back prepends older bars.
    let n = bars(&state, aapl);
    let oldest = state
        .panel(aapl)
        .and_then(|p| p.chart().series().first_time())
        .unwrap();
    if let Some(p) = state.panel_mut(aapl) {
        p.request_older(oldest, &handle);
    }
    pump(&mut state, &mut handle, |s| {
        s.panel(aapl)
            .and_then(|p| p.chart().series().first_time())
            .is_some_and(|t| t < oldest)
    })
    .await;
    assert!(bars(&state, aapl) >= n + 500);

    // Timeframe change keeps one line per panel.
    if let Some(p) = state.panel_mut(aapl) {
        p.set_timeframe(Timeframe::Hour1, &handle);
    }
    pump(&mut state, &mut handle, |s| {
        s.panel(aapl).is_some_and(|p| {
            p.chart().series().timeframe() == Timeframe::Hour1 && p.chart().series().len() > 50
        })
    })
    .await;
    assert_eq!(state.lines().map(|l| l.used), Some(2));

    // Closing a panel releases its line.
    state.remove_panel(nq, &handle);
    pump(&mut state, &mut handle, |s| {
        s.lines().map(|l| l.used) == Some(1)
    })
    .await;

    handle.send(Command::Shutdown).unwrap();
    task.await.unwrap();
}
