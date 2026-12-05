//! Engine tests against the fake TWS, on Tokio's paused clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration as StdDuration;

use jiff::civil::date;
use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    BackendError, BackendHandle, BackendKind, Command, ConnectionConfig, ConnectionState,
    ContractRef, Event, HistoryDuration, HistoryRange, HistoryRequest, LineUsage,
    MarketDataBackend, MarketDataType, RequestId, Timeframe, TradingMode,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::api::{
    IbBarSize, Notice, PriceField, QuoteTick, RawBar, RawBarTime, RawDetails, RawHistory,
    StreamEvent, SymbolMatch, TwsError,
};
use crate::engine::EngineOptions;
use crate::fake::{Call, FakeTws};
use crate::TwsBackend;

/// Tuesday 2026-06-16 10:00 EDT.
fn base() -> Timestamp {
    et(2026, 6, 16, 10, 0, 0)
}

fn et(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(tenv_core::time_zone("America/New_York").unwrap())
        .unwrap()
        .timestamp()
}

fn options() -> EngineOptions {
    let start = Instant::now();
    EngineOptions {
        clock: Arc::new(move || {
            let elapsed = Instant::now() - start;
            base() + SignedDuration::try_from(elapsed).unwrap()
        }),
        ..EngineOptions::default()
    }
}

fn aapl() -> ContractRef {
    ContractRef::stock("AAPL", "NASDAQ")
}

fn es() -> ContractRef {
    ContractRef::continuous_future("ES", "CME")
}

fn aapl_details() -> RawDetails {
    RawDetails {
        con_id: 265598,
        symbol: "AAPL".into(),
        sec_type: "STK".into(),
        exchange: "SMART".into(),
        primary_exchange: "NASDAQ".into(),
        currency: "USD".into(),
        long_name: "APPLE INC".into(),
        min_tick: 0.01,
        time_zone_id: "US/Eastern".into(),
        trading_hours: vec!["20260616:0400-20260616:2000".into()],
        liquid_hours: vec!["20260616:0930-20260616:1600".into()],
        ..RawDetails::default()
    }
}

fn es_details() -> RawDetails {
    RawDetails {
        con_id: 495512563,
        symbol: "ES".into(),
        sec_type: "CONTFUT".into(),
        exchange: "CME".into(),
        currency: "USD".into(),
        local_symbol: "ESU6".into(),
        expiry: Some("20260918".into()),
        multiplier: Some("50".into()),
        long_name: "E-mini S&P 500".into(),
        min_tick: 0.25,
        time_zone_id: "US/Central".into(),
        ..RawDetails::default()
    }
}

fn fake() -> FakeTws {
    let f = FakeTws::default();
    {
        let mut s = f.state();
        s.details.insert("AAPL".into(), vec![aapl_details()]);
        s.details.insert("ES".into(), vec![es_details()]);
    }
    f
}

fn start(fake: &FakeTws, options: EngineOptions) -> (BackendHandle, JoinHandle<()>) {
    let (h, ctx) = BackendHandle::in_process(1 << 16, Arc::new(|| {}));
    let backend = TwsBackend::with_connector(Arc::new(fake.clone()), options);
    (h, tokio::spawn(backend.run(ctx)))
}

async fn expect(h: &mut BackendHandle, mut f: impl FnMut(&Event) -> bool) -> Event {
    tokio::time::timeout(StdDuration::from_secs(600), async {
        loop {
            let ev = h.recv().await.expect("backend stopped");
            if f(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for event")
}

/// All events within `secs` simulated seconds.
async fn collect(h: &mut BackendHandle, secs: u64) -> Vec<Event> {
    let mut out = Vec::new();
    let _ = tokio::time::timeout(StdDuration::from_secs(secs), async {
        while let Some(ev) = h.recv().await {
            out.push(ev);
        }
    })
    .await;
    out
}

async fn connect(h: &mut BackendHandle) {
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    expect(h, |e| {
        matches!(e, Event::Connection(ConnectionState::Connected { .. }))
    })
    .await;
    expect(h, |e| matches!(e, Event::LineUsage(_))).await;
}

fn usage(used: usize) -> Event {
    Event::LineUsage(LineUsage { used, limit: 100 })
}

fn is_error(e: &Event, req: RequestId) -> bool {
    matches!(e, Event::Error { req_id: Some(r), .. } if *r == req)
}

fn bar(t: Timestamp, price: f64, volume: f64) -> RawBar {
    RawBar {
        time: RawBarTime::Time(t),
        open: price,
        high: price,
        low: price,
        close: price,
        volume: Some(volume),
    }
}

#[tokio::test(start_paused = true)]
async fn connect_reports_state_mode_and_usage() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let connected = Event::Connection(ConnectionState::Connected {
        server_version: 213,
        backend: BackendKind::Tws,
    });
    assert_eq!(
        collect(&mut h, 1).await,
        [
            Event::Connection(ConnectionState::Connecting),
            usage(0),
            connected.clone(),
            Event::TradingMode(TradingMode::Paper),
            usage(0),
        ]
    );
    // Connect again with the same settings: the state is repeated, nothing reconnects.
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let again = collect(&mut h, 1).await;
    assert!(again.contains(&connected), "{again:?}");
    assert!(
        again.contains(&Event::TradingMode(TradingMode::Paper)),
        "{again:?}"
    );
    assert_eq!(f.calls(), [Call::Connect(ConnectionConfig::default())]);
    // New settings reconnect; a live account is reported as such.
    f.state().accounts = vec!["U7654321".into()];
    let live = ConnectionConfig {
        port: 7496,
        ..ConnectionConfig::default()
    };
    h.send(Command::Connect(live.clone())).unwrap();
    expect(&mut h, |e| *e == Event::TradingMode(TradingMode::Live)).await;
    let calls = f.calls();
    assert!(calls.contains(&Call::Disconnect), "{calls:?}");
    assert_eq!(calls.last(), Some(&Call::Connect(live)));
}

#[test]
fn trading_modes_from_accounts() {
    use crate::engine::trading_mode;
    let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(trading_mode(&v(&["DU123456"])), TradingMode::Paper);
    assert_eq!(trading_mode(&v(&["DU1", "DF2"])), TradingMode::Paper);
    assert_eq!(trading_mode(&v(&["U123456"])), TradingMode::Live);
    assert_eq!(trading_mode(&v(&["DU1", "U2"])), TradingMode::Live);
    assert_eq!(trading_mode(&v(&[])), TradingMode::Unknown);
}

#[tokio::test(start_paused = true)]
async fn old_tws_is_refused_without_retrying() {
    let f = fake();
    f.state().server_version = 187;
    let (mut h, _t) = start(&f, options());
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let events = collect(&mut h, 120).await;
    assert!(
        events.contains(&Event::Connection(ConnectionState::Disconnected)),
        "{events:?}"
    );
    let msg = events
        .iter()
        .find_map(|e| match e {
            Event::Error {
                req_id: None,
                error: BackendError::Connection(m),
            } => Some(m.clone()),
            _ => None,
        })
        .expect("an error");
    assert!(msg.contains("187"), "{msg}");
    let connects = f
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::Connect(_)))
        .count();
    assert_eq!(connects, 1, "{:?}", f.calls());
    assert!(!events
        .iter()
        .any(|e| matches!(e, Event::Connection(ConnectionState::Connected { .. }))));
}

#[tokio::test(start_paused = true)]
async fn retries_with_backoff_until_tws_is_up() {
    let f = fake();
    {
        let mut s = f.state();
        for _ in 0..3 {
            s.connect_results
                .push_back(Err(TwsError::ConnectFailed("connection refused".into())));
        }
    }
    let (mut h, _t) = start(&f, options());
    let t0 = Instant::now();
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let mut states = Vec::new();
    let mut errors = Vec::new();
    loop {
        match expect(&mut h, |_| true).await {
            Event::Connection(s) => {
                let done = matches!(s, ConnectionState::Connected { .. });
                states.push(s);
                if done {
                    break;
                }
            }
            Event::Error {
                req_id: None,
                error,
            } => errors.push(error),
            _ => {}
        }
    }
    let waited = Instant::now() - t0;
    // Waits of 1, 2 and 3 seconds between the attempts.
    assert!(
        waited >= StdDuration::from_secs(6) && waited < StdDuration::from_secs(7),
        "{waited:?}"
    );
    assert_eq!(states.first(), Some(&ConnectionState::Connecting));
    assert!(
        states.contains(&ConnectionState::Reconnecting { attempt: 3 }),
        "{states:?}"
    );
    assert!(matches!(
        states.last(),
        Some(ConnectionState::Connected { .. })
    ));
    // The same reason is reported once, readably.
    assert_eq!(errors.len(), 1, "{errors:?}");
    let BackendError::Connection(m) = &errors[0] else {
        panic!("{errors:?}")
    };
    assert!(m.contains("127.0.0.1:7497"), "{m}");
}

#[tokio::test(start_paused = true)]
async fn connect_while_waiting_retries_at_once_and_disconnect_stops() {
    let f = fake();
    f.state().connect_results.extend([
        Err(TwsError::PaperDisclaimer),
        Err(TwsError::ClientIdInUse(1)),
        Err(TwsError::ConnectFailed("refused".into())),
    ]);
    let (mut h, _t) = start(&f, options());
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let e = expect(&mut h, |e| matches!(e, Event::Error { .. })).await;
    assert!(
        format!("{e:?}").to_lowercase().contains("disclaimer"),
        "{e:?}"
    );
    // Pressing Connect again tries right away (and reports the new reason).
    let t0 = Instant::now();
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let e = expect(&mut h, |e| matches!(e, Event::Error { .. })).await;
    assert!(Instant::now() - t0 < StdDuration::from_millis(500));
    assert!(
        format!("{e:?}").to_lowercase().contains("client id"),
        "{e:?}"
    );
    h.send(Command::Disconnect).unwrap();
    expect(&mut h, |e| {
        *e == Event::Connection(ConnectionState::Disconnected)
    })
    .await;
    let n = f.calls().len();
    let later = collect(&mut h, 120).await;
    assert_eq!(f.calls().len(), n, "no more attempts after Disconnect");
    assert!(
        !later.iter().any(|e| matches!(e, Event::Connection(_))),
        "{later:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn search_maps_results_and_trusts_their_contract_ids() {
    let f = fake();
    f.state().search.insert(
        "AAPL".into(),
        vec![
            SymbolMatch {
                con_id: 265598,
                symbol: "AAPL".into(),
                sec_type: "STK".into(),
                primary_exchange: "NASDAQ".into(),
                currency: "USD".into(),
                description: "APPLE INC".into(),
                ..SymbolMatch::default()
            },
            SymbolMatch {
                con_id: 1,
                symbol: "AAPL".into(),
                sec_type: "STK".into(),
                primary_exchange: "MEXI".into(),
                currency: "MXN".into(),
                ..SymbolMatch::default()
            },
        ],
    );
    let (mut h, _t) = start(&f, options());
    // Not connected.
    let req = h.next_request_id();
    h.send(Command::SearchContracts {
        req_id: req,
        pattern: "AAPL".into(),
    })
    .unwrap();
    assert_eq!(
        expect(&mut h, |e| e.req_id() == Some(req)).await,
        Event::Error {
            req_id: Some(req),
            error: BackendError::NotConnected
        }
    );
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SearchContracts {
        req_id: req,
        pattern: " aapl ".into(),
    })
    .unwrap();
    let Event::ContractSearchResults { results, .. } =
        expect(&mut h, |e| e.req_id() == Some(req)).await
    else {
        panic!()
    };
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].contract.con_id, Some(265598));
    assert_eq!(results[0].description, "APPLE INC");
    // Unusable patterns are answered without asking TWS.
    let req = h.next_request_id();
    h.send(Command::SearchContracts {
        req_id: req,
        pattern: "a;b".into(),
    })
    .unwrap();
    assert_eq!(
        expect(&mut h, |e| e.req_id() == Some(req)).await,
        Event::ContractSearchResults {
            req_id: req,
            results: Vec::new()
        }
    );
    // The searched contract id is trusted; ids from elsewhere (mock layouts) are not.
    for con_id in [Some(265598), Some(900_001)] {
        let req = h.next_request_id();
        let contract = ContractRef { con_id, ..aapl() };
        h.send(Command::SubscribeQuotes {
            req_id: req,
            contract,
        })
        .unwrap();
        expect(&mut h, |e| *e == usage(1)).await;
        tokio::time::sleep(StdDuration::from_millis(10)).await;
        h.send(Command::UnsubscribeQuotes { req_id: req }).unwrap();
        expect(&mut h, |e| *e == usage(0)).await;
    }
    let sent: Vec<Option<i32>> = f
        .calls()
        .iter()
        .filter_map(|c| match c {
            Call::MarketData(c, _) => Some(c.con_id),
            _ => None,
        })
        .collect();
    assert_eq!(sent, [Some(265598), None]);
    let searches = f
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::Search(_)))
        .count();
    assert_eq!(searches, 1);
}

#[tokio::test(start_paused = true)]
async fn typing_supersedes_queued_searches() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let mut ids = Vec::new();
    for p in ["A", "AA", "AAP", "AAPL"] {
        let req = h.next_request_id();
        h.send(Command::SearchContracts {
            req_id: req,
            pattern: p.into(),
        })
        .unwrap();
        ids.push(req);
    }
    let events = collect(&mut h, 5).await;
    let answered: Vec<RequestId> = events.iter().filter_map(Event::req_id).collect();
    assert_eq!(answered.len(), 4, "{events:?}");
    for id in &ids {
        assert!(answered.contains(id));
    }
    let searched: Vec<String> = f
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::Search(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(searched, ["A", "AAPL"]);
}

fn history_request(
    contract: ContractRef,
    timeframe: Timeframe,
    duration: HistoryDuration,
) -> HistoryRequest {
    HistoryRequest {
        contract,
        timeframe,
        range: HistoryRange::EndDuration {
            end: None,
            duration,
        },
        regular_hours_only: false,
    }
}

fn history_calls(f: &FakeTws) -> Vec<crate::api::HistoryQuery> {
    f.calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::History(q) => Some(q),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn history_sends_details_then_bars() {
    let f = fake();
    f.state().history = Box::new(|q| {
        assert_eq!(q.bar_size, IbBarSize::Day1);
        Ok(RawHistory {
            start: None,
            end: None,
            bars: vec![RawBar {
                time: RawBarTime::Date(date(2026, 6, 15)),
                open: 1.0,
                high: 2.0,
                low: 0.5,
                close: 1.5,
                volume: Some(100.0),
            }],
        })
    });
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: history_request(aapl(), Timeframe::Day1, HistoryDuration::Years(2)),
    })
    .unwrap();
    let mut details = None;
    let ev = expect(&mut h, |e| {
        if let Event::ContractDetails(d) = e {
            details = Some(d.clone());
        }
        e.req_id() == Some(req)
    })
    .await;
    let d = details.expect("details first");
    assert_eq!(d.contract.key(), aapl().key());
    assert_eq!(d.min_tick, Some(0.01));
    assert_eq!(d.con_id, Some(265598));
    assert_eq!(d.time_zone, "America/New_York");
    let Event::HistoricalBars {
        bars, timeframe, ..
    } = ev
    else {
        panic!("{ev:?}")
    };
    assert_eq!(timeframe, Timeframe::Day1);
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].time, et(2026, 6, 15, 4, 0, 0));
    // The history request used TWS's contract id.
    let q = &history_calls(&f)[0];
    assert_eq!(q.contract.con_id, Some(265598));
    assert_eq!(q.duration, HistoryDuration::Years(2));
    assert_eq!(q.end, None);
}

#[tokio::test(start_paused = true)]
async fn continuous_future_history_has_no_end_date() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: HistoryRequest {
            contract: es(),
            timeframe: Timeframe::Hour1,
            range: HistoryRange::Before {
                before: et(2026, 6, 10, 12, 0, 0),
                count: 50,
            },
            regular_hours_only: false,
        },
    })
    .unwrap();
    expect(&mut h, |e| e.req_id() == Some(req)).await;
    let q = &history_calls(&f)[0];
    assert_eq!(q.end, None);
    assert_eq!(q.contract.sec_type, tenv_core::SecType::ContinuousFuture);
}

#[tokio::test(start_paused = true)]
async fn history_errors_and_cancel() {
    let f = fake();
    f.state().history = Box::new(|_| {
        Err(TwsError::Notice(Notice::new(
            162,
            "Historical Market Data Service error message:No market data permissions",
        )))
    });
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let request = |c| history_request(c, Timeframe::Min5, HistoryDuration::Days(1));
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: request(aapl()),
    })
    .unwrap();
    let e = expect(&mut h, |e| e.req_id() == Some(req)).await;
    assert!(
        matches!(&e, Event::Error { error: BackendError::Upstream { code: 162, message }, .. } if message.contains("permissions")),
        "{e:?}"
    );
    // Unknown contract.
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: request(ContractRef::stock("NOPE", "NYSE")),
    })
    .unwrap();
    let e = expect(&mut h, |e| e.req_id() == Some(req)).await;
    assert!(
        matches!(
            &e,
            Event::Error {
                error: BackendError::Upstream { code: 200, .. },
                ..
            }
        ),
        "{e:?}"
    );
    // Cancelled: no answer.
    {
        let mut s = f.state();
        s.history_delay = StdDuration::from_secs(5);
        s.history = Box::new(|_| {
            Ok(RawHistory {
                start: None,
                end: None,
                bars: Vec::new(),
            })
        });
    }
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: request(aapl()),
    })
    .unwrap();
    tokio::time::sleep(StdDuration::from_secs(1)).await;
    h.send(Command::CancelHistory { req_id: req }).unwrap();
    let events = collect(&mut h, 10).await;
    assert!(
        !events.iter().any(|e| e.req_id() == Some(req)),
        "{events:?}"
    );
    // Invalid contracts are refused before TWS is asked.
    let n = history_calls(&f).len();
    let req = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: req,
        request: request(ContractRef::stock("", "NYSE")),
    })
    .unwrap();
    let e = expect(&mut h, |e| e.req_id() == Some(req)).await;
    assert!(is_error(&e, req), "{e:?}");
    assert_eq!(history_calls(&f).len(), n);
}

#[tokio::test(start_paused = true)]
async fn quotes_share_one_line_and_report_type_and_usage() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let a = h.next_request_id();
    let b = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: a,
        contract: aapl(),
    })
    .unwrap();
    h.send(Command::SubscribeQuotes {
        req_id: b,
        contract: ContractRef {
            con_id: Some(900_001),
            ..aapl()
        },
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(10)).await;
    let md: Vec<Call> = f
        .calls()
        .into_iter()
        .filter(|c| matches!(c, Call::MarketData(..)))
        .collect();
    assert_eq!(md, [Call::MarketData(aapl(), MarketDataType::Delayed)]);
    let feed = f.md_feed("AAPL");
    for t in [
        QuoteTick::MarketDataType(MarketDataType::RealTime),
        QuoteTick::Price {
            field: PriceField::Close,
            price: 98.0,
            size: None,
            delayed: false,
        },
        QuoteTick::Price {
            field: PriceField::Last,
            price: 100.0,
            size: Some(5.0),
            delayed: false,
        },
    ] {
        feed.send(Ok(StreamEvent::Data(t))).unwrap();
    }
    let events = collect(&mut h, 1).await;
    for req in [a, b] {
        assert!(
            events.contains(&Event::MarketDataType {
                req_id: req,
                market_data_type: MarketDataType::RealTime
            }),
            "{events:?}"
        );
        let q = events
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Quote { req_id, quote } if *req_id == req => Some(*quote),
                _ => None,
            })
            .expect("quote");
        assert_eq!(q.last, Some(100.0));
        assert_eq!(q.prev_close, Some(98.0));
    }
    // Quotes are coalesced: one per subscriber per flush.
    let quotes = events
        .iter()
        .filter(|e| matches!(e, Event::Quote { .. }))
        .count();
    assert_eq!(quotes, 2, "{events:?}");
    // The line closes with its last subscriber.
    h.send(Command::UnsubscribeQuotes { req_id: a }).unwrap();
    let _ = collect(&mut h, 1).await;
    assert!(!feed.is_closed());
    h.send(Command::UnsubscribeQuotes { req_id: b }).unwrap();
    expect(&mut h, |e| *e == usage(0)).await;
    tokio::time::sleep(StdDuration::from_millis(10)).await;
    assert!(feed.is_closed(), "the TWS request is cancelled");
}

#[tokio::test(start_paused = true)]
async fn frozen_preference_requests_delayed_frozen() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    h.send(Command::SetMarketDataType(MarketDataType::Frozen))
        .unwrap();
    let req = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: req,
        contract: ContractRef::index("SPX", "CBOE"),
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(10)).await;
    assert!(f.calls().contains(&Call::MarketData(
        ContractRef::index("SPX", "CBOE"),
        MarketDataType::DelayedFrozen
    )));
}

#[tokio::test(start_paused = true)]
async fn line_limit_is_enforced() {
    let f = fake();
    let (mut h, _t) = start(
        &f,
        EngineOptions {
            line_limit: 1,
            ..options()
        },
    );
    connect(&mut h).await;
    let a = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: a,
        contract: aapl(),
    })
    .unwrap();
    let b = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: b,
        contract: ContractRef::stock("MSFT", "NASDAQ"),
    })
    .unwrap();
    let e = expect(&mut h, |e| e.req_id() == Some(b)).await;
    assert!(
        matches!(
            e,
            Event::Error {
                error: BackendError::LineLimit { .. },
                ..
            }
        ),
        "{e:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn market_data_without_permission_fails_the_line() {
    let f = fake();
    f.state().md_refused.insert("SPX".into(), 10186);
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: req,
        contract: ContractRef::index("SPX", "CBOE"),
    })
    .unwrap();
    let e = expect(&mut h, |e| e.req_id() == Some(req)).await;
    assert!(
        matches!(
            &e,
            Event::Error {
                error: BackendError::Upstream { code: 10186, .. },
                ..
            }
        ),
        "{e:?}"
    );
    expect(&mut h, |e| *e == usage(0)).await;
}

#[tokio::test(start_paused = true)]
async fn live_bars_from_real_time_bars_with_seed() {
    let f = fake();
    // History: the forming 10:00 minute already holds 10 shares at 100.
    f.state().history = Box::new(|_| {
        Ok(RawHistory {
            start: None,
            end: None,
            bars: vec![
                bar(et(2026, 6, 16, 9, 59, 0), 99.0, 50.0),
                bar(et(2026, 6, 16, 10, 0, 0), 100.0, 10.0),
            ],
        })
    });
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: req,
        contract: aapl(),
        timeframe: Timeframe::Min1,
        regular_hours_only: false,
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let feed = f.rt_feed("AAPL");
    // Five-second bars for the rest of the minute, plus one from the future (ignored).
    feed.send(Ok(StreamEvent::Data(bar(
        et(2026, 6, 16, 10, 30, 0),
        1.0,
        1.0,
    ))))
    .unwrap();
    for s in (5..60).step_by(5) {
        feed.send(Ok(StreamEvent::Data(bar(
            et(2026, 6, 16, 10, 0, s),
            101.0,
            1.0,
        ))))
        .unwrap();
    }
    feed.send(Ok(StreamEvent::Data(bar(
        et(2026, 6, 16, 10, 1, 0),
        102.0,
        1.0,
    ))))
    .unwrap();
    let events = collect(&mut h, 2).await;
    let closed: Vec<tenv_core::Bar> = events
        .iter()
        .filter_map(|e| match e {
            Event::Bars { update, .. } => Some(update.closed.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(closed.len(), 1, "{events:?}");
    assert_eq!(closed[0].time, et(2026, 6, 16, 10, 0, 0));
    assert_eq!(closed[0].open, 100.0);
    assert_eq!(closed[0].high, 101.0);
    assert_eq!(closed[0].low, 100.0);
    assert_eq!(closed[0].volume, 10.0 + 11.0);
    assert!(events.iter().all(|e| match e {
        Event::Bars { update, .. } => update
            .forming
            .is_none_or(|b| b.high < 1000.0 && b.low > 1.0),
        _ => true,
    }));
    let rt = f
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::RtBars(_)))
        .count();
    assert_eq!(rt, 1);
}

#[tokio::test(start_paused = true)]
async fn real_time_trades_on_a_quote_line_update_the_chart() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    // The quote line opens before the bar line on the same contract.
    let quotes = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: quotes,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    let bars = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: bars,
        contract: aapl(),
        timeframe: Timeframe::Min1,
        regular_hours_only: false,
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(2)).await;
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let md = f.md_feed("AAPL");
    for t in [
        QuoteTick::MarketDataType(MarketDataType::RealTime),
        QuoteTick::Price {
            field: PriceField::Last,
            price: 103.5,
            size: Some(5.0),
            delayed: false,
        },
    ] {
        md.send(Ok(StreamEvent::Data(t))).unwrap();
    }
    let events = collect(&mut h, 1).await;
    let forming = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Bars { req_id, update } if *req_id == bars => update.forming,
            _ => None,
        })
        .expect("a bar update from the quote line's trade");
    assert_eq!(forming.close, 103.5);
    // Provisional: without volume (the 5-second bar brings it).
    assert_eq!(forming.volume, 0.0);
    // Once the bar line is gone, trades on the quote line update nothing.
    h.send(Command::UnsubscribeBars { req_id: bars }).unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    md.send(Ok(StreamEvent::Data(QuoteTick::Price {
        field: PriceField::Last,
        price: 104.0,
        size: Some(1.0),
        delayed: false,
    })))
    .unwrap();
    let events = collect(&mut h, 1).await;
    assert!(
        !events.iter().any(|e| matches!(e, Event::Bars { .. })),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn futures_without_real_time_bars_use_delayed_ticks() {
    let f = fake();
    f.state().rt_refused.insert("ES".into());
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: req,
        contract: es(),
        timeframe: Timeframe::Min1,
        regular_hours_only: false,
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    // Ticks are requested for the front month, by its contract id, with delayed data allowed.
    let md: Vec<(ContractRef, MarketDataType)> = f
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::MarketData(c, t) => Some((c, t)),
            _ => None,
        })
        .collect();
    assert_eq!(md.len(), 1, "{:?}", f.calls());
    assert_eq!(md[0].0.sec_type, tenv_core::SecType::Future);
    assert_eq!(md[0].0.con_id, Some(495512563));
    assert_eq!(md[0].1, MarketDataType::Delayed);
    let feed = f.md_feed("ES");
    let traded = base() - SignedDuration::from_mins(15);
    for t in [
        QuoteTick::MarketDataType(MarketDataType::Delayed),
        QuoteTick::LastTimestamp {
            time: traded,
            delayed: true,
        },
        QuoteTick::Price {
            field: PriceField::Last,
            price: 5000.25,
            size: Some(2.0),
            delayed: true,
        },
    ] {
        feed.send(Ok(StreamEvent::Data(t))).unwrap();
    }
    let events = collect(&mut h, 1).await;
    assert!(
        events.contains(&Event::MarketDataType {
            req_id: req,
            market_data_type: MarketDataType::Delayed
        }),
        "{events:?}"
    );
    let forming = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Bars { update, .. } => update.forming,
            _ => None,
        })
        .expect("forming bar");
    assert_eq!(forming.time, et(2026, 6, 16, 9, 45, 0));
    assert_eq!(forming.close, 5000.25);
    // Re-subscribing does not ask for real-time bars again in this session.
    h.send(Command::UnsubscribeBars { req_id: req }).unwrap();
    expect(&mut h, |e| *e == usage(0)).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: req,
        contract: es(),
        timeframe: Timeframe::Min5,
        regular_hours_only: false,
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let rt = f
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::RtBars(_)))
        .count();
    assert_eq!(rt, 1);
}

#[tokio::test(start_paused = true)]
async fn lost_connection_drops_lines_and_reconnects() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: req,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    tokio::time::sleep(StdDuration::from_millis(10)).await;
    f.drop_connection();
    let events = collect(&mut h, 5).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Connection(ConnectionState::Reconnecting { .. }))),
        "{events:?}"
    );
    assert!(events.contains(&usage(0)), "{events:?}");
    assert!(matches!(
        events
            .iter()
            .rev()
            .find(|e| matches!(e, Event::Connection(_))),
        Some(Event::Connection(ConnectionState::Connected { .. }))
    ));
    let connects = f
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::Connect(_)))
        .count();
    assert_eq!(connects, 2);
    // The old subscription is gone (the UI renews its requests on Connected).
    h.send(Command::UnsubscribeQuotes { req_id: req }).unwrap();
    assert!(is_error(
        &expect(&mut h, |e| e.req_id() == Some(req)).await,
        req
    ));
}

#[tokio::test(start_paused = true)]
async fn tws_losing_ib_pauses_data_until_restored() {
    let f = fake();
    let (mut h, _t) = start(&f, options());
    connect(&mut h).await;
    let req = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: req,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    f.notice(2104, "Market data farm connection is OK:usfarm");
    f.notice(
        1100,
        "Connectivity between IB and Trader Workstation has been lost.",
    );
    let events = collect(&mut h, 1).await;
    assert!(
        events.contains(&Event::Connection(ConnectionState::LinkLost {
            server_version: 213
        })),
        "{events:?}"
    );
    assert!(events.contains(&usage(0)));
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error {
                error: BackendError::Upstream { .. },
                ..
            }
        )),
        "{events:?}"
    );
    f.notice(
        1102,
        "Connectivity between IB and Trader Workstation has been restored - data maintained.",
    );
    expect(&mut h, |e| {
        matches!(e, Event::Connection(ConnectionState::Connected { .. }))
    })
    .await;
    let req3 = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: req3,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| *e == usage(1)).await;
    // Other global errors are shown.
    f.notice(10197, "No market data during competing live session");
    let e = expect(&mut h, |e| matches!(e, Event::Error { req_id: None, .. })).await;
    assert!(format!("{e:?}").contains("10197"), "{e:?}");
}

#[tokio::test(start_paused = true)]
async fn requests_need_a_connection_and_shutdown_stops() {
    let f = fake();
    let (mut h, task) = start(&f, options());
    let req = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: req,
        contract: aapl(),
        timeframe: Timeframe::Min5,
        regular_hours_only: false,
    })
    .unwrap();
    assert_eq!(
        expect(&mut h, |e| e.req_id() == Some(req)).await,
        Event::Error {
            req_id: Some(req),
            error: BackendError::NotConnected
        }
    );
    // Invalid settings are refused without an attempt.
    h.send(Command::Connect(ConnectionConfig {
        host: "bad host;rm".into(),
        ..ConnectionConfig::default()
    }))
    .unwrap();
    expect(&mut h, |e| matches!(e, Event::Error { .. })).await;
    assert!(f.calls().is_empty());
    connect(&mut h).await;
    h.send(Command::Shutdown).unwrap();
    tokio::time::timeout(StdDuration::from_secs(5), task)
        .await
        .expect("stops")
        .unwrap();
    assert_eq!(f.calls().last(), Some(&Call::Disconnect));
}
