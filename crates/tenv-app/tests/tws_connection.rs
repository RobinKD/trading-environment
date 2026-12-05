//! The app on the TWS backend's protocol: start-up connection, the connection menu's Connect /
//! Disconnect, saved settings, and the trading-mode / link-lost states.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use tenv_app::connection::{self, ConnectionSetup};
use tenv_app::TradingApp;
use tenv_core::{
    BackendContext, BackendHandle, BackendKind, Command, ConnectionConfig, ConnectionState, Event,
    TradingMode,
};
use tenv_store::Store;

fn app(setup: ConnectionSetup) -> (TradingApp, BackendContext) {
    let (handle, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let store = Store::open_in_memory().unwrap();
    (
        TradingApp::with_connection(handle, store, None, &[], false, setup),
        ctx,
    )
}

/// Delivers `ev` as if the backend had sent it.
fn emit(ctx: &BackendContext, ev: Event) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(ctx.events.send(ev))
        .unwrap();
}

fn commands(ctx: &mut BackendContext) -> Vec<Command> {
    std::iter::from_fn(|| ctx.commands.try_recv().ok()).collect()
}

fn connects(cmds: &[Command]) -> Vec<ConnectionConfig> {
    cmds.iter()
        .filter_map(|c| match c {
            Command::Connect(c) => Some(c.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn starts_connecting_with_the_given_settings() {
    let config = ConnectionConfig {
        host: "10.1.2.3".into(),
        port: 7496,
        client_id: 9,
    };
    let (app, mut ctx) = app(ConnectionSetup::tws(config.clone()));
    assert_eq!(app.backend_kind(), BackendKind::Tws);
    assert_eq!(app.connection_config(), &config);
    assert_eq!(connects(&commands(&mut ctx)), [config]);
    // The mock connects with the defaults, as before.
    let (mock, mut ctx) = app_mock();
    assert_eq!(mock.backend_kind(), BackendKind::Mock);
    assert_eq!(connects(&commands(&mut ctx)), [ConnectionConfig::default()]);
}

#[test]
fn connection_menu_checks_saves_and_reconnects() {
    let (mut app, mut ctx) = app(ConnectionSetup::tws(ConnectionConfig::default()));
    commands(&mut ctx);
    // Invalid input: nothing sent, nothing saved.
    app.connection_form_mut().port = "99999".into();
    assert!(app.connect_from_form().is_err());
    app.connection_form_mut().port = "7497".into();
    app.connection_form_mut().host = "bad host".into();
    assert!(app.connect_from_form().is_err());
    assert!(commands(&mut ctx).is_empty());
    assert_eq!(app.store().setting(connection::SETTINGS_KEY).unwrap(), None);
    // Valid: saved and connected.
    let form = app.connection_form_mut();
    form.host = " localhost ".into();
    form.port = "4002".into();
    form.client_id = "5".into();
    let msg = app.connect_from_form().unwrap();
    assert!(msg.contains("localhost:4002"), "{msg}");
    let expected = ConnectionConfig {
        host: "localhost".into(),
        port: 4002,
        client_id: 5,
    };
    assert_eq!(
        connects(&commands(&mut ctx)),
        std::slice::from_ref(&expected)
    );
    assert_eq!(app.connection_config(), &expected);
    assert_eq!(connection::load_config(app.store()), (expected, None));
    app.disconnect();
    assert!(matches!(
        commands(&mut ctx).as_slice(),
        [Command::Disconnect]
    ));
    // The mock has no connection settings.
    let (mut mock, mut ctx) = app_mock();
    commands(&mut ctx);
    assert!(mock.connect_from_form().is_err());
    assert!(commands(&mut ctx).is_empty());
}

fn app_mock() -> (TradingApp, BackendContext) {
    app(ConnectionSetup::mock())
}

#[test]
fn trading_mode_and_link_state_reach_the_ui() {
    let (mut app, mut ctx) = app(ConnectionSetup::tws(ConnectionConfig::default()));
    commands(&mut ctx);
    let up = ConnectionState::Connected {
        server_version: 213,
        backend: BackendKind::Tws,
    };
    for ev in [
        Event::Connection(ConnectionState::Connecting),
        Event::Connection(up.clone()),
        Event::TradingMode(TradingMode::Live),
    ] {
        emit(&ctx, ev);
    }
    app.drain_events();
    assert_eq!(app.state().trading_mode(), TradingMode::Live);
    let renewed = commands(&mut ctx);
    assert!(
        renewed
            .iter()
            .any(|c| matches!(c, Command::SearchContracts { .. })),
        "charts look up their symbols once connected: {renewed:?}"
    );
    // TWS losing IB keeps the mode; a reconnect forgets it.
    emit(
        &ctx,
        Event::Connection(ConnectionState::LinkLost {
            server_version: 213,
        }),
    );
    app.drain_events();
    assert_eq!(app.state().trading_mode(), TradingMode::Live);
    assert!(!app.state().is_connected());
    emit(&ctx, Event::Connection(up));
    app.drain_events();
    assert!(app.state().is_connected());
    let renewed = commands(&mut ctx);
    assert!(
        renewed
            .iter()
            .any(|c| matches!(c, Command::SubscribeQuotes { .. })),
        "watchlist quotes are renewed after the link is restored: {renewed:?}"
    );
    emit(
        &ctx,
        Event::Connection(ConnectionState::Reconnecting { attempt: 1 }),
    );
    app.drain_events();
    assert_eq!(app.state().trading_mode(), TradingMode::Unknown);

    // Reconnecting with other settings (e.g. from a paper TWS to port 7496) forgets the paper
    // mode too, so the badge cannot show PAPER for the new session before it reports accounts.
    let up = ConnectionState::Connected {
        server_version: 213,
        backend: BackendKind::Tws,
    };
    for ev in [
        Event::Connection(up),
        Event::TradingMode(TradingMode::Paper),
        Event::Connection(ConnectionState::Connecting),
    ] {
        emit(&ctx, ev);
    }
    app.drain_events();
    assert_eq!(app.state().trading_mode(), TradingMode::Unknown);
}
