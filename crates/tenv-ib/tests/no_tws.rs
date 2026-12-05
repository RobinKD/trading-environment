//! The real `ibapi` connector against a port where no TWS listens: a readable error, then
//! retries, and a clean stop.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use tenv_core::{
    BackendError, BackendHandle, Command, ConnectionConfig, ConnectionState, Event,
    MarketDataBackend,
};
use tenv_ib::TwsBackend;

async fn next(h: &mut BackendHandle, mut f: impl FnMut(&Event) -> bool) -> Event {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match h.try_recv() {
                Some(ev) if f(&ev) => return ev,
                Some(_) => {}
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("event within 20 s")
}

#[tokio::test]
async fn closed_port_is_reported_and_retried() {
    // A port that was free a moment ago: nothing listens there.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let (mut h, ctx) = BackendHandle::in_process(1024, Arc::new(|| {}));
    let task = tokio::spawn(TwsBackend::new().run(ctx));
    h.send(Command::Connect(ConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        client_id: 1,
    }))
    .unwrap();
    let e = next(&mut h, |e| matches!(e, Event::Error { req_id: None, .. })).await;
    let Event::Error {
        error: BackendError::Connection(msg),
        ..
    } = e
    else {
        panic!("{e:?}")
    };
    assert!(msg.contains(&format!("127.0.0.1:{port}")), "{msg}");
    next(&mut h, |e| {
        matches!(e, Event::Connection(ConnectionState::Reconnecting { .. }))
    })
    .await;
    h.send(Command::Disconnect).unwrap();
    next(&mut h, |e| {
        *e == Event::Connection(ConnectionState::Disconnected)
    })
    .await;
    h.send(Command::Shutdown).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("stops")
        .unwrap();
}
