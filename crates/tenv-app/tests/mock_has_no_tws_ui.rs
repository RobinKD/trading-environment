//! On `--mock` nothing of the TWS connection shows: no LIVE / PAPER badge in any state, no
//! trading mode, no saved connection settings, and the connection menu's actions are refused
//! (the menu itself is only drawn for [`BackendKind::Tws`]).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tenv_app::connection::{self, account_badge};
use tenv_app::TradingApp;
use tenv_core::{
    BackendHandle, BackendKind, ConnectionConfig, ConnectionState, MarketDataBackend, TradingMode,
};
use tenv_mock::{MockBackend, MockConfig};
use tenv_store::Store;

#[test]
fn no_badge_for_the_mock_in_any_state() {
    let states = [
        ConnectionState::Disconnected,
        ConnectionState::Connecting,
        ConnectionState::Connected {
            server_version: 0,
            backend: BackendKind::Mock,
        },
        ConnectionState::Reconnecting { attempt: 3 },
        ConnectionState::LinkLost { server_version: 0 },
    ];
    for port in [7497, 7496, 4001, 4002] {
        let config = ConnectionConfig {
            port,
            ..ConnectionConfig::default()
        };
        for mode in [TradingMode::Unknown, TradingMode::Paper, TradingMode::Live] {
            for state in &states {
                assert!(
                    account_badge(BackendKind::Mock, &config, mode, state).is_none(),
                    "{port} {mode:?} {state:?}"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mock_session_has_no_trading_mode_or_saved_connection() {
    let mock = MockBackend::new(MockConfig {
        start_time: Some("2026-03-04T15:00:00Z".parse::<Timestamp>().unwrap()),
        ..MockConfig::default()
    })
    .unwrap();
    let (handle, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let _task = tokio::spawn(mock.run(ctx));
    let mut app = TradingApp::new(handle, Store::open_in_memory().unwrap(), None, &[], false);
    assert_eq!(app.backend_kind(), BackendKind::Mock);
    assert_eq!(app.connection_config(), &ConnectionConfig::default());
    for _ in 0..100 {
        app.drain_events();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(
        app.state().connection(),
        ConnectionState::Connected {
            backend: BackendKind::Mock,
            ..
        }
    ));
    assert_eq!(app.state().trading_mode(), TradingMode::Unknown);
    assert!(account_badge(
        app.backend_kind(),
        app.connection_config(),
        app.state().trading_mode(),
        app.state().connection(),
    )
    .is_none());
    assert!(app.connect_from_form().is_err());
    assert_eq!(app.store().setting(connection::SETTINGS_KEY).unwrap(), None);
}
