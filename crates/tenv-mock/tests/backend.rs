//! End-to-end tests of the mock backend through the public protocol, on Tokio's paused clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration as StdDuration;

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    BackendError, BackendHandle, Bar, Command, ConnectionState, ContractRef, Event,
    HistoryDuration, HistoryRange, HistoryRequest, LineUsage, MarketDataBackend, MarketDataType,
    RequestId, Timeframe,
};
use tenv_mock::{MockBackend, MockConfig};

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    jiff::civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
}

/// Tuesday 2026-06-16 10:00 EDT (US equities in regular hours, futures trading).
fn tuesday_10am() -> Timestamp {
    utc(2026, 6, 16, 14, 0, 0)
}

/// Saturday 2026-06-20 12:00 EDT.
fn saturday() -> Timestamp {
    utc(2026, 6, 20, 16, 0, 0)
}

fn config(start: Timestamp) -> MockConfig {
    MockConfig {
        start_time: Some(start),
        response_latency: StdDuration::ZERO,
        ..MockConfig::default()
    }
}

fn start(cfg: MockConfig) -> (BackendHandle, tokio::task::JoinHandle<()>) {
    let (h, ctx) = BackendHandle::in_process(1 << 16, Arc::new(|| {}));
    let backend = MockBackend::new(cfg).unwrap();
    let task = tokio::spawn(backend.run(ctx));
    (h, task)
}

async fn expect(h: &mut BackendHandle, mut f: impl FnMut(&Event) -> bool) -> Event {
    tokio::time::timeout(StdDuration::from_secs(900), async {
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

/// Asserts no event matching `f` arrives within `secs` simulated seconds.
async fn expect_none(h: &mut BackendHandle, secs: u64, mut f: impl FnMut(&Event) -> bool) {
    let res = tokio::time::timeout(StdDuration::from_secs(secs), async {
        loop {
            match h.recv().await {
                Some(ev) if f(&ev) => return ev,
                Some(_) => {}
                None => std::future::pending::<()>().await,
            }
        }
    })
    .await;
    assert!(res.is_err(), "unexpected event: {res:?}");
}

async fn connect(h: &mut BackendHandle) {
    h.send(Command::Connect(Default::default())).unwrap();
    expect(h, |e| {
        matches!(e, Event::Connection(ConnectionState::Connected { .. }))
    })
    .await;
    // The connect sequence ends with the current line usage.
    expect(h, |e| matches!(e, Event::LineUsage(_))).await;
}

fn aapl() -> ContractRef {
    ContractRef::stock("AAPL", "NASDAQ")
}

async fn history(h: &mut BackendHandle, request: HistoryRequest) -> Result<Vec<Bar>, BackendError> {
    let req_id = h.next_request_id();
    h.send(Command::RequestHistory { req_id, request }).unwrap();
    match expect(h, |e| e.req_id() == Some(req_id)).await {
        Event::HistoricalBars { bars, .. } => Ok(bars),
        Event::Error { error, .. } => Err(error),
        other => panic!("unexpected {other:?}"),
    }
}

fn hist(contract: ContractRef, tf: Timeframe, range: HistoryRange) -> HistoryRequest {
    HistoryRequest {
        contract,
        timeframe: tf,
        range,
        regular_hours_only: false,
    }
}

#[tokio::test(start_paused = true)]
async fn requires_connection_and_searches() {
    let (mut h, _task) = start(config(tuesday_10am()));
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: aapl(),
    })
    .unwrap();
    let ev = expect(&mut h, |e| e.req_id() == Some(id)).await;
    assert_eq!(
        ev,
        Event::Error {
            req_id: Some(id),
            error: BackendError::NotConnected
        }
    );
    h.send(Command::Connect(Default::default())).unwrap();
    assert_eq!(
        h.recv().await,
        Some(Event::Connection(ConnectionState::Connecting))
    );
    assert!(matches!(
        h.recv().await,
        Some(Event::Connection(ConnectionState::Connected {
            server_version: 0,
            backend: tenv_core::BackendKind::Mock
        }))
    ));
    assert_eq!(
        h.recv().await,
        Some(Event::LineUsage(LineUsage {
            used: 0,
            limit: 100
        }))
    );
    let id = h.next_request_id();
    h.send(Command::SearchContracts {
        req_id: id,
        pattern: "aap".into(),
    })
    .unwrap();
    match expect(&mut h, |e| e.req_id() == Some(id)).await {
        Event::ContractSearchResults { results, .. } => {
            assert_eq!(results[0].contract.symbol, "AAPL");
            assert!(results[0].contract.con_id.is_some());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn quotes_share_lines_and_report_usage() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let a = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: a,
        contract: aapl(),
    })
    .unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::LineUsage(_))).await,
        Event::LineUsage(LineUsage {
            used: 1,
            limit: 100
        })
    );
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::MarketDataType { .. })).await,
        Event::MarketDataType {
            req_id: a,
            market_data_type: MarketDataType::RealTime
        }
    );
    let first = match expect(&mut h, |e| matches!(e, Event::Quote { .. })).await {
        Event::Quote { quote, .. } => quote,
        _ => unreachable!(),
    };
    assert!(first.last.is_some() && first.prev_close.is_some() && first.volume.unwrap() > 0.0);
    assert!(first.bid.unwrap() < first.ask.unwrap());
    // Live quotes keep coming with advancing timestamps and growing volume.
    let mut last_time = first.last_time.unwrap();
    let mut last_vol = first.volume.unwrap();
    for _ in 0..10 {
        if let Event::Quote { quote, req_id } =
            expect(&mut h, |e| matches!(e, Event::Quote { .. })).await
        {
            assert_eq!(req_id, a);
            assert!(quote.last_time.unwrap() >= last_time);
            assert!(quote.volume.unwrap() >= last_vol);
            last_time = quote.last_time.unwrap();
            last_vol = quote.volume.unwrap();
        }
    }
    // Second subscriber on the same contract (different ref form) shares the line.
    let b = h.next_request_id();
    let mut by_id = aapl();
    by_id.symbol = "aapl".into();
    h.send(Command::SubscribeQuotes {
        req_id: b,
        contract: by_id,
    })
    .unwrap();
    expect(&mut h, |e| {
        e.req_id() == Some(b) && matches!(e, Event::MarketDataType { .. })
    })
    .await;
    // Both receive quotes.
    expect(
        &mut h,
        |e| matches!(e, Event::Quote { req_id, .. } if *req_id == b),
    )
    .await;
    expect(
        &mut h,
        |e| matches!(e, Event::Quote { req_id, .. } if *req_id == a),
    )
    .await;
    h.send(Command::UnsubscribeQuotes { req_id: a }).unwrap();
    h.send(Command::UnsubscribeQuotes { req_id: b }).unwrap();
    // Only the last unsubscribe closes the line.
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::LineUsage(_))).await,
        Event::LineUsage(LineUsage {
            used: 0,
            limit: 100
        })
    );
    h.send(Command::UnsubscribeQuotes { req_id: b }).unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::Error { .. })).await,
        Event::Error {
            req_id: Some(b),
            error: BackendError::UnknownRequest
        }
    );
    // Duplicate request ids are refused.
    let c = h.next_request_id();
    for _ in 0..2 {
        h.send(Command::SubscribeQuotes {
            req_id: c,
            contract: aapl(),
        })
        .unwrap();
    }
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::Error { .. })).await,
        Event::Error {
            req_id: Some(c),
            error: BackendError::DuplicateRequestId
        }
    );
}

#[tokio::test(start_paused = true)]
async fn line_limit_is_enforced() {
    let (mut h, _task) = start(MockConfig {
        line_limit: 2,
        ..config(tuesday_10am())
    });
    connect(&mut h).await;
    let mut ids = Vec::new();
    for sym in ["AAPL", "MSFT", "NVDA"] {
        let id = h.next_request_id();
        ids.push(id);
        h.send(Command::SubscribeQuotes {
            req_id: id,
            contract: ContractRef::stock(sym, "NASDAQ"),
        })
        .unwrap();
    }
    let ev = expect(&mut h, |e| matches!(e, Event::Error { .. })).await;
    assert_eq!(
        ev,
        Event::Error {
            req_id: Some(ids[2]),
            error: BackendError::LineLimit { limit: 2 }
        }
    );
    // Unknown contracts are reported.
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: ContractRef::stock("NOPE", "NASDAQ"),
    })
    .unwrap();
    assert!(matches!(
        expect(&mut h, |e| e.req_id() == Some(id)).await,
        Event::Error {
            error: BackendError::UnknownContract(_),
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn not_entitled_symbols_fall_back_to_delayed() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: ContractRef::index("NDX", "NASDAQ"),
    })
    .unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::MarketDataType { .. })).await,
        Event::MarketDataType {
            req_id: id,
            market_data_type: MarketDataType::Delayed
        }
    );
    // Delayed quotes lag by 15 minutes; indices have no volume or book.
    let q = match expect(&mut h, |e| matches!(e, Event::Quote { .. })).await {
        Event::Quote { quote, .. } => quote,
        _ => unreachable!(),
    };
    let lag = tuesday_10am() - q.last_time.unwrap();
    assert!(
        lag >= SignedDuration::from_mins(15) && lag < SignedDuration::from_mins(17),
        "{lag}"
    );
    assert_eq!(q.volume, None);
    assert_eq!(q.bid, None);
}

#[tokio::test(start_paused = true)]
async fn frozen_preference_on_closed_market_and_session_respect() {
    let (mut h, _task) = start(config(saturday()));
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: aapl(),
    })
    .unwrap();
    let q = match expect(&mut h, |e| matches!(e, Event::Quote { .. })).await {
        Event::Quote { quote, .. } => quote,
        _ => unreachable!(),
    };
    // Last trade is Friday 20:00 EDT (end of post-market).
    assert_eq!(q.last_time, Some(utc(2026, 6, 20, 0, 0, 0)));
    // No live quotes on a Saturday.
    expect_none(&mut h, 120, |e| matches!(e, Event::Quote { .. })).await;
    h.send(Command::SetMarketDataType(MarketDataType::Frozen))
        .unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::MarketDataType { .. })).await,
        Event::MarketDataType {
            req_id: id,
            market_data_type: MarketDataType::Frozen
        }
    );
}

#[tokio::test(start_paused = true)]
async fn always_open_streams_on_weekends() {
    let (mut h, _task) = start(MockConfig {
        always_open: true,
        ..config(saturday())
    });
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| matches!(e, Event::Quote { .. })).await; // snapshot
    let q = match expect(&mut h, |e| matches!(e, Event::Quote { .. })).await {
        Event::Quote { quote, .. } => quote,
        _ => unreachable!(),
    };
    assert!(q.last_time.unwrap() >= saturday());
}

#[tokio::test(start_paused = true)]
async fn history_is_deterministic_and_supports_scroll_back() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let initial = hist(
        aapl(),
        Timeframe::Min5,
        HistoryRange::EndDuration {
            end: None,
            duration: HistoryDuration::Days(3),
        },
    );
    let a = history(&mut h, initial.clone()).await.unwrap();
    let b = history(&mut h, initial.clone()).await.unwrap();
    assert_eq!(a, b);
    assert!(!a.is_empty());
    assert!(a.windows(2).all(|w| w[0].time < w[1].time));
    assert!(a.iter().all(|b| b.is_valid() && b.time < tuesday_10am()));
    // Scroll back: 100 bars before the oldest loaded bar.
    let oldest = a[0].time;
    let older = history(
        &mut h,
        hist(
            aapl(),
            Timeframe::Min5,
            HistoryRange::Before {
                before: oldest,
                count: 100,
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(older.len(), 100);
    assert!(older.iter().all(|b| b.time < oldest));
    // The two pages join seamlessly: they equal one bigger request.
    let big = history(
        &mut h,
        hist(
            aapl(),
            Timeframe::Min5,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(10),
            },
        ),
    )
    .await
    .unwrap();
    let joined: Vec<Bar> = older.iter().chain(a.iter()).copied().collect();
    let pos = big.iter().position(|b| b.time == joined[0].time).unwrap();
    assert_eq!(&big[pos..], &joined[..]);
    // A second backend with the same seed returns the same data.
    let (mut h2, _t2) = start(config(tuesday_10am()));
    connect(&mut h2).await;
    assert_eq!(history(&mut h2, initial).await.unwrap(), a);
}

#[tokio::test(start_paused = true)]
async fn history_daily_weekly_monthly_and_rth() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let range = |d| HistoryRange::EndDuration {
        end: None,
        duration: d,
    };
    let daily = history(
        &mut h,
        hist(aapl(), Timeframe::Day1, range(HistoryDuration::Months(3))),
    )
    .await
    .unwrap();
    assert!((60..=67).contains(&daily.len()), "{}", daily.len());
    let sched = tenv_core::SessionSchedule::us_equities();
    for b in &daily {
        assert_eq!(b.time, sched.day_start_utc(sched.trading_date(b.time)));
    }
    // The last daily bar is today's partial bar.
    assert_eq!(
        daily.last().unwrap().time,
        sched.day_start_utc(TimeZone::UTC.to_datetime(tuesday_10am()).date())
    );
    let weekly = history(
        &mut h,
        hist(aapl(), Timeframe::Week1, range(HistoryDuration::Years(1))),
    )
    .await
    .unwrap();
    assert!((52..=54).contains(&weekly.len()), "{}", weekly.len());
    let monthly = history(
        &mut h,
        hist(aapl(), Timeframe::Month1, range(HistoryDuration::Years(2))),
    )
    .await
    .unwrap();
    assert!((24..=25).contains(&monthly.len()), "{}", monthly.len());
    // Weekly and monthly bars are stamped at the start of the session containing their first
    // data (the mock only has data in sessions, so a trading day's start), never on a weekend:
    // e.g. February 2026 starts on Monday the 2nd.
    for b in weekly.iter().chain(&monthly) {
        let d = sched.trading_date(b.time);
        assert!(sched.has_session(d), "{}", b.time);
        assert_eq!(b.time, sched.day_start_utc(d));
    }
    assert!(monthly
        .iter()
        .any(|b| b.time == sched.day_start_utc(Date::constant(2026, 2, 2))));
    // Weekly bars aggregate daily bars.
    let last_week = weekly.last().unwrap();
    let week_days: Vec<&Bar> = daily.iter().filter(|b| b.time >= last_week.time).collect();
    assert_eq!(
        last_week.volume,
        week_days.iter().map(|b| b.volume).sum::<f64>()
    );
    // RTH-only intraday bars stay inside regular hours.
    let mut req = hist(aapl(), Timeframe::Min15, range(HistoryDuration::Days(5)));
    req.regular_hours_only = true;
    let rth = history(&mut h, req).await.unwrap();
    assert!(rth.iter().all(|b| sched.is_regular_hours(b.time)
        || sched.is_regular_hours(b.time + SignedDuration::from_mins(14))));
    // Futures CONTFUT history works too.
    let es = history(
        &mut h,
        hist(
            ContractRef::continuous_future("ES", "CME"),
            Timeframe::Hour1,
            range(HistoryDuration::Days(2)),
        ),
    )
    .await
    .unwrap();
    assert!(es.len() > 20);
}

#[tokio::test(start_paused = true)]
async fn history_errors() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let err = history(
        &mut h,
        hist(
            ContractRef::stock("NOPE", "NASDAQ"),
            Timeframe::Min1,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Days(1),
            },
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BackendError::UnknownContract(_)));
    for range in [
        HistoryRange::EndDuration {
            end: None,
            duration: HistoryDuration::Days(0),
        },
        HistoryRange::EndDuration {
            end: None,
            duration: HistoryDuration::Days(30),
        },
        HistoryRange::Before {
            before: tuesday_10am(),
            count: 0,
        },
    ] {
        let err = history(&mut h, hist(aapl(), Timeframe::Sec5, range))
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::InvalidRequest(_)), "{err:?}");
    }
    // Before the first mock date: empty, not an error.
    let old = history(
        &mut h,
        hist(
            aapl(),
            Timeframe::Day1,
            HistoryRange::Before {
                before: utc(1999, 1, 1, 0, 0, 0),
                count: 10,
            },
        ),
    )
    .await
    .unwrap();
    assert!(old.is_empty());
}

#[tokio::test(start_paused = true)]
async fn history_with_extreme_times_does_not_kill_backend() {
    let (mut h, task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    for tf in Timeframe::ALL {
        for range in [
            HistoryRange::Before {
                before: Timestamp::MIN,
                count: u32::MAX,
            },
            HistoryRange::EndDuration {
                end: Some(Timestamp::MIN),
                duration: HistoryDuration::Years(u32::MAX),
            },
        ] {
            let bars = history(&mut h, hist(aapl(), tf, range)).await.unwrap();
            assert!(bars.is_empty(), "{tf} {range:?}");
        }
    }
    assert!(!task.is_finished(), "backend task died");
}

#[tokio::test(start_paused = true)]
async fn live_bars_match_history() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: id,
        contract: aapl(),
        timeframe: Timeframe::Min1,
        regular_hours_only: false,
    })
    .unwrap();
    let mut closed: Vec<Bar> = Vec::new();
    let mut forming_updates = 0;
    while closed.len() < 3 {
        if let Event::Bars { update, .. } =
            expect(&mut h, |e| matches!(e, Event::Bars { .. })).await
        {
            if update.closed.is_empty() {
                forming_updates += 1;
            }
            closed.extend(update.closed);
        }
    }
    assert!(
        forming_updates > 100,
        "ticks update the forming bar between 5s bars"
    );
    let hist_bars = history(
        &mut h,
        hist(
            aapl(),
            Timeframe::Min1,
            HistoryRange::EndDuration {
                end: None,
                duration: HistoryDuration::Seconds(3600),
            },
        ),
    )
    .await
    .unwrap();
    for c in &closed {
        let hb = hist_bars
            .iter()
            .find(|b| b.time == c.time)
            .expect("bar in history");
        assert_eq!(c, hb, "live bar equals historical bar");
    }
    assert_eq!(closed[0].time, tuesday_10am());
}

#[tokio::test(start_paused = true)]
async fn bar_subscription_is_seeded_with_forming_bar() {
    let (mut h, _task) = start(config(tuesday_10am() + SignedDuration::from_mins(37)));
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeBars {
        req_id: id,
        contract: aapl(),
        timeframe: Timeframe::Day1,
        regular_hours_only: false,
    })
    .unwrap();
    let first = match expect(&mut h, |e| matches!(e, Event::Bars { .. })).await {
        Event::Bars { update, .. } => update,
        _ => unreachable!(),
    };
    let forming = first.forming.expect("forming daily bar");
    // Compare with the partial daily bar from history at the same moment.
    let daily = history(
        &mut h,
        hist(
            aapl(),
            Timeframe::Day1,
            HistoryRange::EndDuration {
                end: Some(tuesday_10am() + SignedDuration::from_mins(37)),
                duration: HistoryDuration::Days(1),
            },
        ),
    )
    .await
    .unwrap();
    let today = daily.last().unwrap();
    assert_eq!(forming.time, today.time);
    assert_eq!(forming.open, today.open);
    assert!(forming.volume > 0.0);
    // Unsubscribing with the wrong kind is refused.
    h.send(Command::UnsubscribeQuotes { req_id: id }).unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::Error { .. })).await,
        Event::Error {
            req_id: Some(id),
            error: BackendError::UnknownRequest
        }
    );
    h.send(Command::UnsubscribeBars { req_id: id }).unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::LineUsage(_))).await,
        Event::LineUsage(LineUsage {
            used: 0,
            limit: 100
        })
    );
}

#[tokio::test(start_paused = true)]
async fn long_bar_subscriptions_are_stamped_at_first_data_session() {
    // Tuesday 2026-06-16 10:00 EDT. Weekly/monthly forming bars are stamped at the session of
    // their first data: AAPL Monday 04:00 EDT (RTH 09:30), June 1 likewise; the ES week opens
    // with CME's Sunday 17:00 CDT (= 18:00 EDT) session.
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let es = ContractRef::continuous_future("ES", "CME");
    let cases = [
        (aapl(), Timeframe::Week1, false, utc(2026, 6, 15, 8, 0, 0)),
        (aapl(), Timeframe::Week1, true, utc(2026, 6, 15, 13, 30, 0)),
        (aapl(), Timeframe::Month1, false, utc(2026, 6, 1, 8, 0, 0)),
        (aapl(), Timeframe::Month1, true, utc(2026, 6, 1, 13, 30, 0)),
        (
            es.clone(),
            Timeframe::Week1,
            false,
            utc(2026, 6, 14, 22, 0, 0),
        ),
        (
            es.clone(),
            Timeframe::Week1,
            true,
            utc(2026, 6, 15, 13, 30, 0),
        ),
        (es, Timeframe::Day1, false, utc(2026, 6, 15, 22, 0, 0)),
    ];
    for (contract, timeframe, regular_hours_only, stamp) in cases {
        let ctx = format!("{} {timeframe} rth={regular_hours_only}", contract.symbol);
        let id = h.next_request_id();
        h.send(Command::SubscribeBars {
            req_id: id,
            contract: contract.clone(),
            timeframe,
            regular_hours_only,
        })
        .unwrap();
        let forming = match expect(
            &mut h,
            |e| matches!(e, Event::Bars { req_id, .. } if *req_id == id),
        )
        .await
        {
            Event::Bars { update, .. } => update.forming.expect("forming bar"),
            _ => unreachable!(),
        };
        assert_eq!(forming.time, stamp, "{ctx}");
        // History at the same moment ends with the same partial bar.
        let mut req = hist(
            contract,
            timeframe,
            HistoryRange::EndDuration {
                end: Some(tuesday_10am()),
                duration: HistoryDuration::Months(2),
            },
        );
        req.regular_hours_only = regular_hours_only;
        let bars = history(&mut h, req).await.unwrap();
        let last = bars.last().unwrap();
        assert_eq!(
            (last.time, last.open, last.volume),
            (forming.time, forming.open, forming.volume),
            "{ctx}"
        );
        h.send(Command::UnsubscribeBars { req_id: id }).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn cancel_history_and_latency() {
    let (mut h, _task) = start(MockConfig {
        response_latency: StdDuration::from_secs(2),
        ..config(tuesday_10am())
    });
    connect(&mut h).await;
    let req = hist(
        aapl(),
        Timeframe::Min1,
        HistoryRange::EndDuration {
            end: None,
            duration: HistoryDuration::Days(1),
        },
    );
    let id = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: id,
        request: req.clone(),
    })
    .unwrap();
    h.send(Command::CancelHistory { req_id: id }).unwrap();
    expect_none(&mut h, 10, |e| e.req_id() == Some(id)).await;
    // Without cancel, the response arrives after the latency.
    let t0 = tokio::time::Instant::now();
    let id2 = h.next_request_id();
    h.send(Command::RequestHistory {
        req_id: id2,
        request: req,
    })
    .unwrap();
    expect(
        &mut h,
        |e| matches!(e, Event::HistoricalBars { req_id, .. } if *req_id == id2),
    )
    .await;
    assert!(t0.elapsed() >= StdDuration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn disconnect_clears_state_and_shutdown_stops() {
    let (mut h, task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let id = h.next_request_id();
    h.send(Command::SubscribeQuotes {
        req_id: id,
        contract: aapl(),
    })
    .unwrap();
    expect(&mut h, |e| matches!(e, Event::Quote { .. })).await;
    h.send(Command::Disconnect).unwrap();
    expect(&mut h, |e| {
        matches!(e, Event::Connection(ConnectionState::Disconnected))
    })
    .await;
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::LineUsage(_))).await,
        Event::LineUsage(LineUsage {
            used: 0,
            limit: 100
        })
    );
    let id2 = RequestId(999);
    h.send(Command::UnsubscribeQuotes { req_id: id2 }).unwrap();
    assert_eq!(
        expect(&mut h, |e| matches!(e, Event::Error { .. })).await,
        Event::Error {
            req_id: Some(id2),
            error: BackendError::NotConnected
        }
    );
    h.send(Command::Shutdown).unwrap();
    tokio::time::timeout(StdDuration::from_secs(5), task)
        .await
        .expect("backend stops")
        .unwrap();
}

#[test]
fn config_validation() {
    assert!(MockBackend::new(MockConfig {
        speed: 0.0,
        ..MockConfig::default()
    })
    .is_err());
    assert!(MockBackend::new(MockConfig {
        speed: f64::NAN,
        ..MockConfig::default()
    })
    .is_err());
    assert!(MockBackend::new(MockConfig {
        max_history_bars: 0,
        ..MockConfig::default()
    })
    .is_err());
    assert!(MockBackend::new(MockConfig::default()).is_ok());
}

#[test]
fn runs_on_spawned_backend_thread() {
    let mut h = tenv_core::spawn_backend(
        MockBackend::new(MockConfig {
            response_latency: StdDuration::ZERO,
            ..MockConfig::default()
        })
        .unwrap(),
        Arc::new(|| {}),
        1024,
    )
    .unwrap();
    h.send(Command::Connect(Default::default())).unwrap();
    let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
    loop {
        if let Some(Event::Connection(ConnectionState::Connected { .. })) = h.try_recv() {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(StdDuration::from_millis(2));
    }
    h.shutdown(StdDuration::from_secs(5)).unwrap();
}

/// First bar stamp of each trading date (in New York) in `bars`.
fn first_per_day(bars: &[Bar]) -> Vec<Timestamp> {
    let ny = tenv_core::SessionSchedule::us_equities().timezone().clone();
    let mut out: Vec<Timestamp> = Vec::new();
    for b in bars {
        let day = ny.to_datetime(b.time).date();
        if out.last().map(|t| ny.to_datetime(*t).date()) != Some(day) {
            out.push(b.time);
        }
    }
    out
}

#[tokio::test(start_paused = true)]
async fn rth_history_is_aligned_to_regular_open() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let sched = tenv_core::SessionSchedule::us_equities();
    let ny = tenv_core::SessionSchedule::us_equities().timezone().clone();
    let range = |d| HistoryRange::EndDuration {
        end: None,
        duration: d,
    };
    let mut req = hist(aapl(), Timeframe::Hour1, range(HistoryDuration::Days(5)));
    req.regular_hours_only = true;
    let rth = history(&mut h, req.clone()).await.unwrap();
    let firsts = first_per_day(&rth);
    assert!(firsts.len() >= 3, "{firsts:?}");
    // The window starts Thursday 10:00, so skip the first (cut) day.
    for t in &firsts[1..] {
        let local = ny.to_datetime(*t).time();
        assert_eq!(local, Time::constant(9, 30, 0, 0));
    }
    assert!(rth.iter().all(|b| sched.is_regular_hours(b.time)));
    // Monday 2026-06-15 (a full day): 09:30, 10:00, 11:00, ..., 15:00 ET.
    let monday: Vec<Timestamp> = rth
        .iter()
        .map(|b| b.time)
        .filter(|t| {
            ny.to_datetime(*t).date()
                == TimeZone::UTC
                    .to_datetime(tuesday_10am())
                    .date()
                    .yesterday()
                    .unwrap()
        })
        .collect();
    let mut expected = vec![utc(2026, 6, 15, 13, 30, 0)];
    expected.extend((14..20).map(|hh| utc(2026, 6, 15, hh, 0, 0)));
    assert_eq!(monday, expected);
    // The 09:30 bar aggregates exactly the RTH minutes 09:30-09:59.
    let mut mreq = hist(
        aapl(),
        Timeframe::Min1,
        HistoryRange::EndDuration {
            end: Some(utc(2026, 6, 15, 14, 0, 0)),
            duration: HistoryDuration::Seconds(3600),
        },
    );
    mreq.regular_hours_only = true;
    let minutes = history(&mut h, mreq).await.unwrap();
    assert_eq!(minutes.len(), 30);
    let first = rth.iter().find(|b| b.time == expected[0]).unwrap();
    assert_eq!(first.open, minutes[0].open);
    assert_eq!(first.close, minutes[29].close);
    assert_eq!(first.volume, minutes.iter().map(|b| b.volume).sum::<f64>());

    // Extended hours keep the clock grid: the day starts 04:00 and 09:00 is a full-hour bar.
    req.regular_hours_only = false;
    let ext = history(&mut h, req).await.unwrap();
    for t in first_per_day(&ext).into_iter().skip(1) {
        assert_eq!(ny.to_datetime(t).time(), Time::constant(4, 0, 0, 0));
    }
    assert!(ext.iter().any(|b| b.time == utc(2026, 6, 15, 13, 0, 0)));

    // RTH daily (and weekly) bars are stamped at the 09:30 open.
    let mut dreq = hist(aapl(), Timeframe::Day1, range(HistoryDuration::Days(10)));
    dreq.regular_hours_only = true;
    let daily = history(&mut h, dreq.clone()).await.unwrap();
    assert!(!daily.is_empty());
    for b in &daily {
        let open = sched.regular_spans(sched.trading_date(b.time))[0].start;
        assert_eq!(b.time, open);
    }
    dreq.timeframe = Timeframe::Week1;
    dreq.range = range(HistoryDuration::Weeks(3));
    let weekly = history(&mut h, dreq).await.unwrap();
    assert_eq!(weekly.last().unwrap().time, utc(2026, 6, 15, 13, 30, 0));
}

#[tokio::test(start_paused = true)]
async fn rth_bar_subscription_is_aligned_to_regular_open() {
    // Tuesday 09:45 EDT: the RTH 1h bar started at 09:30, the extended one at 09:00.
    let now = tuesday_10am() - SignedDuration::from_mins(15);
    let (mut h, _task) = start(config(now));
    connect(&mut h).await;
    let mut forming = Vec::new();
    for regular_hours_only in [true, false] {
        let id = h.next_request_id();
        h.send(Command::SubscribeBars {
            req_id: id,
            contract: aapl(),
            timeframe: Timeframe::Hour1,
            regular_hours_only,
        })
        .unwrap();
        match expect(
            &mut h,
            |e| matches!(e, Event::Bars { req_id, .. } if *req_id == id),
        )
        .await
        {
            Event::Bars { update, .. } => forming.push(update.forming.expect("forming bar")),
            _ => unreachable!(),
        }
    }
    assert_eq!(forming[0].time, utc(2026, 6, 16, 13, 30, 0));
    assert_eq!(forming[1].time, utc(2026, 6, 16, 13, 0, 0));
    assert!(
        forming[1].volume > forming[0].volume,
        "extended bar includes pre-market"
    );
    // The RTH forming bar matches the partial RTH history bar at the same moment.
    let mut req = hist(
        aapl(),
        Timeframe::Hour1,
        HistoryRange::EndDuration {
            end: Some(now),
            duration: HistoryDuration::Seconds(3600),
        },
    );
    req.regular_hours_only = true;
    let bars = history(&mut h, req).await.unwrap();
    let last = bars.last().unwrap();
    assert_eq!(last.time, forming[0].time);
    assert_eq!(last.open, forming[0].open);
    assert_eq!(last.volume, forming[0].volume);
}

/// FNV-1a over the stamps and OHLCV of `bars`, stable across Rust versions.
fn bars_digest(bars: &[Bar]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut put = |v: u64| {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for b in bars {
        put(b.time.as_second() as u64);
        for v in [b.open, b.high, b.low, b.close, b.volume] {
            put(v.to_bits());
        }
    }
    h
}

#[tokio::test(start_paused = true)]
async fn long_bar_history_is_unchanged() {
    // Golden digests of mock daily, weekly and monthly history (default seed and config) for a
    // stock, a CME continuous future (Sunday-evening sessions) and an index, in both session
    // modes, ending Tuesday 2026-06-16 10:00 EDT with the forming bar. Produced by the approved
    // M1 2c revision (data-driven stamps); must only change on purpose.
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let contracts = [
        aapl(),
        ContractRef::continuous_future("ES", "CME"),
        ContractRef::index("SPX", "CBOE"),
    ];
    let frames = [
        (Timeframe::Day1, HistoryDuration::Months(6)),
        (Timeframe::Week1, HistoryDuration::Years(2)),
        (Timeframe::Month1, HistoryDuration::Years(5)),
    ];
    let mut got = Vec::new();
    for contract in &contracts {
        for (tf, duration) in frames {
            for rth in [false, true] {
                let mut req = hist(
                    contract.clone(),
                    tf,
                    HistoryRange::EndDuration {
                        end: None,
                        duration,
                    },
                );
                req.regular_hours_only = rth;
                let bars = history(&mut h, req).await.unwrap();
                got.push(format!(
                    "{} {tf} rth={rth} n={} {:#018x}",
                    contract.symbol,
                    bars.len(),
                    bars_digest(&bars)
                ));
            }
        }
    }
    let expected = [
        "AAPL 1D rth=false n=131 0xd87bf2ada66a8b5b",
        "AAPL 1D rth=true n=131 0xf85268d1d1259003",
        "AAPL 1W rth=false n=105 0x7c1a492731e9f56e",
        "AAPL 1W rth=true n=105 0x3d0dae8648577f90",
        "AAPL 1M rth=false n=61 0xb69c95ba886f6fd3",
        "AAPL 1M rth=true n=61 0x6e16f7f55db75cdb",
        "ES 1D rth=false n=131 0x8aae0dab2695c584",
        "ES 1D rth=true n=131 0xac5df0445b7450a2",
        "ES 1W rth=false n=105 0x49b8aa7257df23e6",
        "ES 1W rth=true n=105 0x727b9205daeb2bf5",
        "ES 1M rth=false n=61 0x67db4bde7cdeea77",
        "ES 1M rth=true n=61 0x873bc3fe7bf50cdd",
        "SPX 1D rth=false n=132 0x06340f7bbb13c649",
        "SPX 1D rth=true n=132 0x06340f7bbb13c649",
        "SPX 1W rth=false n=105 0x42b9cd54b8a964c7",
        "SPX 1W rth=true n=105 0x42b9cd54b8a964c7",
        "SPX 1M rth=false n=61 0xf4c57d066c1dcf7e",
        "SPX 1M rth=true n=61 0xf4c57d066c1dcf7e",
    ];
    assert_eq!(got, expected, "{got:#?}");
}

#[tokio::test(start_paused = true)]
async fn history_is_preceded_by_contract_details() {
    let (mut h, _task) = start(config(tuesday_10am()));
    connect(&mut h).await;
    let req_id = h.next_request_id();
    let request = hist(
        ContractRef::continuous_future("ES", "CME"),
        Timeframe::Hour1,
        HistoryRange::EndDuration {
            end: None,
            duration: HistoryDuration::Days(2),
        },
    );
    h.send(Command::RequestHistory { req_id, request }).unwrap();
    let mut details = None;
    let ev = expect(&mut h, |e| {
        if let Event::ContractDetails(d) = e {
            details = Some(d.clone());
        }
        e.req_id() == Some(req_id)
    })
    .await;
    assert!(matches!(ev, Event::HistoricalBars { .. }), "{ev:?}");
    let d = details.expect("contract details sent before the bars");
    assert_eq!(d.key(), ContractRef::continuous_future("ES", "CME").key());
    assert_eq!(d.time_zone, "America/Chicago");
    assert_eq!(d.min_tick, Some(0.25));
    assert_eq!(d.price_decimals(), Some(2));
    assert_eq!(
        d.schedule.name(),
        tenv_core::SessionSchedule::cme_equity_futures().name()
    );
}
