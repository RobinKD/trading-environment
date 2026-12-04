//! Golden behaviour of unlinked chart panels against the real mock backend: each panel loads
//! its own symbol with the same history as before symbol linking existed, and a symbol the user
//! picks in one unlinked chart changes only that chart (no link group, nothing passed on).
//!
//! The history hashes were computed on the approved state before increment 3 (no linking) and
//! must stay the same: linking is opt-in and must not change what an unlinked chart shows.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tenv_app::linking::LinkGroup;
use tenv_app::panel::PanelId;
use tenv_app::state::AppState;
use tenv_core::{BackendHandle, Command, ConnectionConfig, MarketDataBackend, Timeframe};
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
            Ok(Some(ev)) => {
                state.apply(ev, &*handle);
                // What the app does after each batch of events.
                state.propagate_links(&*handle);
            }
            Ok(None) => panic!("backend stopped"),
            Err(_) => {}
        }
    }
    panic!("condition not reached");
}

fn symbol(state: &AppState, id: PanelId) -> Option<String> {
    state
        .panel(id)
        .and_then(|p| p.contract())
        .map(|c| c.symbol.clone())
}

fn bars(state: &AppState, id: PanelId) -> usize {
    state.panel(id).map_or(0, |p| p.chart().series().len())
}

/// Count and hash of the panel's bars that end at least an hour before the mock's start time
/// (pure history; live bars depend on how far paused time has advanced).
fn history(state: &AppState, id: PanelId) -> (usize, u64) {
    let cutoff = start() - jiff::SignedDuration::from_hours(1);
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    let mut n = 0;
    for b in state.panel(id).unwrap().chart().series().bars() {
        if b.time >= cutoff {
            continue;
        }
        n += 1;
        h.write(&b.time.as_second().to_le_bytes());
        for v in [b.open, b.high, b.low, b.close, b.volume] {
            h.write(&v.to_bits().to_le_bytes());
        }
    }
    (n, h.0)
}

/// FNV-1a, stable across Rust versions (unlike `DefaultHasher`).
struct Fnv(u64);

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn unlinked_charts_load_and_change_symbols_independently() {
    let mock = MockBackend::new(MockConfig {
        start_time: Some(start()),
        ..MockConfig::default()
    })
    .unwrap();
    let (mut handle, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let task = tokio::spawn(mock.run(ctx));

    let mut state = AppState::new(false);
    let a = state.add_panel_with_symbol("AAPL", Timeframe::Min5, &handle);
    let b = state.add_panel_with_symbol("SPY", Timeframe::Day1, &handle);
    for id in [a, b] {
        assert_eq!(state.panel(id).unwrap().link(), LinkGroup::None);
    }
    handle
        .send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    pump(&mut state, &mut handle, |s| {
        bars(s, a) > 100 && bars(s, b) > 100
    })
    .await;
    assert_eq!(symbol(&state, a).as_deref(), Some("AAPL"));
    assert_eq!(symbol(&state, b).as_deref(), Some("SPY"));
    let spy_before = history(&state, b);
    assert_eq!(history(&state, a), (2_676, 0xda09_a3ce_536a_21df));
    assert_eq!(spy_before, (523, 0x9210_9f24_fa11_d01d));

    // The user types MSFT into the first chart: only that chart changes.
    state.panel_mut(a).unwrap().request_symbol("MSFT", &handle);
    pump(&mut state, &mut handle, |s| {
        symbol(s, a).as_deref() == Some("MSFT") && bars(s, a) > 100
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    pump(&mut state, &mut handle, |s| bars(s, a) > 100).await;
    assert_eq!(symbol(&state, b).as_deref(), Some("SPY"));
    assert_eq!(history(&state, b), spy_before);
    assert_eq!(history(&state, a), (2_676, 0x865b_277e_a227_cae1));
    assert_eq!(state.lines().map(|l| l.used), Some(2));

    handle.send(Command::Shutdown).unwrap();
    task.await.unwrap();
}
