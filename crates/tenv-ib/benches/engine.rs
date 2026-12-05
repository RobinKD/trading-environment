//! End-to-end throughput of the backend engine on streaming market data: ticks pushed through a
//! minimal in-process TWS stand-in, until the coalesced updates reach the UI side.
//!
//! - `100 quote lines`: a full watchlist (stocks without contract id, as the UI sends them),
//!   real-time bid/ask/last/volume ticks.
//! - `10 tick-built bar lines x3`: 10 contracts without real-time bars (ticks build the bars),
//!   each charted three times (1m, 5m, 1h).
//!
//! Reported times are CPU time of the (single) runtime thread, read from
//! `/proc/thread-self/schedstat` (Linux only).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, Criterion};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use tenv_core::{
    BackendHandle, Command, ConnectionConfig, ConnectionState, ContractRef, Event,
    MarketDataBackend, MarketDataType, RequestId, Timeframe,
};
use tenv_ib::api::{
    ApiFuture, ApiStream, Connector, GlobalNotice, HistoryQuery, Notice, PriceField, QuoteTick,
    RawBar, RawDetails, RawHistory, SizeField, StreamEvent, SymbolMatch, TwsApi, TwsError,
};
use tenv_ib::{EngineOptions, TwsBackend};
use tokio::sync::mpsc;

type Feed = mpsc::UnboundedSender<Result<StreamEvent<QuoteTick>, TwsError>>;

#[derive(Clone, Default)]
struct Tws(Arc<Mutex<HashMap<String, Feed>>>);

impl Connector for Tws {
    fn connect(&self, _: &ConnectionConfig) -> ApiFuture<Arc<dyn TwsApi>> {
        let api: Arc<dyn TwsApi> = Arc::new(self.clone());
        async move { Ok(api) }.boxed()
    }
}

impl TwsApi for Tws {
    fn server_version(&self) -> i32 {
        213
    }
    fn managed_accounts(&self) -> Vec<String> {
        vec!["DU1234567".into()]
    }
    fn is_connected(&self) -> bool {
        true
    }
    fn notices(&self) -> BoxStream<'static, GlobalNotice> {
        futures::stream::pending().boxed()
    }
    fn matching_symbols(&self, _: &str) -> ApiFuture<Vec<SymbolMatch>> {
        async { Ok(Vec::new()) }.boxed()
    }
    fn contract_details(&self, c: &ContractRef) -> ApiFuture<Vec<RawDetails>> {
        let row = RawDetails {
            con_id: 1000 + i32::from(c.symbol.as_bytes()[1]),
            symbol: c.symbol.clone(),
            sec_type: "STK".into(),
            exchange: "SMART".into(),
            currency: "USD".into(),
            min_tick: 0.01,
            time_zone_id: "US/Eastern".into(),
            ..RawDetails::default()
        };
        async move { Ok(vec![row]) }.boxed()
    }
    fn historical_bars(&self, _: &HistoryQuery) -> ApiFuture<RawHistory> {
        async {
            Ok(RawHistory {
                start: None,
                end: None,
                bars: Vec::new(),
            })
        }
        .boxed()
    }
    fn realtime_bars(&self, _: &ContractRef) -> ApiFuture<ApiStream<RawBar>> {
        // No real-time bar permission: bars are built from ticks.
        let refused: ApiStream<RawBar> = futures::stream::once(async {
            Err(TwsError::Notice(Notice::new(420, "no permissions")))
        })
        .boxed();
        async move { Ok(refused) }.boxed()
    }
    fn market_data(&self, c: &ContractRef, _: MarketDataType) -> ApiFuture<ApiStream<QuoteTick>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.0.lock().unwrap().insert(c.symbol.clone(), tx);
        let s =
            futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) })
                .boxed();
        async move { Ok(s) }.boxed()
    }
    fn disconnect(&self) -> BoxFuture<'static, ()> {
        async {}.boxed()
    }
}

fn symbol(prefix: char, i: usize) -> String {
    format!(
        "{prefix}{}{}",
        char::from(b'A' + (i / 26) as u8),
        char::from(b'A' + (i % 26) as u8)
    )
}

fn price(field: PriceField, p: f64) -> Result<StreamEvent<QuoteTick>, TwsError> {
    Ok(StreamEvent::Data(QuoteTick::Price {
        field,
        price: p,
        size: Some(100.0),
        delayed: false,
    }))
}

struct Setup {
    rt: tokio::runtime::Runtime,
    handle: BackendHandle,
    tws: Tws,
    /// Symbol per watched request id.
    quotes: HashMap<RequestId, String>,
    bars: HashMap<RequestId, String>,
}

fn setup(quote_lines: usize, bar_lines: usize) -> Setup {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tws = Tws::default();
    let (mut handle, ctx) = BackendHandle::in_process(1 << 16, Arc::new(|| {}));
    let options = EngineOptions {
        flush_interval: Duration::from_millis(5),
        ..EngineOptions::default()
    };
    let backend = TwsBackend::with_connector(Arc::new(tws.clone()), options);
    let mut quotes = HashMap::new();
    let mut bars = HashMap::new();
    rt.block_on(async {
        tokio::spawn(backend.run(ctx));
        handle
            .send(Command::Connect(ConnectionConfig::default()))
            .unwrap();
        while !matches!(
            handle.recv().await,
            Some(Event::Connection(ConnectionState::Connected { .. }))
        ) {}
        let mut id = 0;
        for i in 0..quote_lines {
            id += 1;
            let s = symbol('Q', i);
            handle
                .send(Command::SubscribeQuotes {
                    req_id: RequestId(id),
                    contract: ContractRef::stock(s.clone(), "NASDAQ"),
                })
                .unwrap();
            quotes.insert(RequestId(id), s);
        }
        for i in 0..bar_lines {
            let s = symbol('B', i);
            for tf in [Timeframe::Min1, Timeframe::Min5, Timeframe::Hour1] {
                id += 1;
                handle
                    .send(Command::SubscribeBars {
                        req_id: RequestId(id),
                        contract: ContractRef::stock(s.clone(), "NASDAQ"),
                        timeframe: tf,
                        regular_hours_only: false,
                    })
                    .unwrap();
                bars.insert(RequestId(id), s.clone());
            }
        }
        // Let every line open (and the bar lines seed and fall back to ticks).
        let want: HashSet<String> = quotes.values().chain(bars.values()).cloned().collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        while tws.0.lock().unwrap().len() < want.len() {
            assert!(Instant::now() < deadline, "lines did not open");
            let _ = tokio::time::timeout(Duration::from_millis(5), handle.recv()).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        while handle.try_recv().is_some() {}
    });
    Setup {
        rt,
        handle,
        tws,
        quotes,
        bars,
    }
}

/// CPU time of the calling thread (Linux): the runtime is single-threaded, so this is the
/// work of the engine and its line workers, without the idle waits for the flush timer.
fn thread_cpu() -> Duration {
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap();
    let ns: u64 = stat.split_whitespace().next().unwrap().parse().unwrap();
    Duration::from_nanos(ns)
}

/// Pushes `rounds` rounds of ticks to every line, then a sentinel last price, and waits until
/// every subscription has seen the sentinel. Returns the CPU time spent processing.
fn run(s: &mut Setup, rounds: usize, sentinel: f64) -> Duration {
    let feeds: Vec<Feed> = s.tws.0.lock().unwrap().values().cloned().collect();
    for r in 0..rounds {
        let p = 100.0 + (r % 20) as f64 * 0.01;
        for f in &feeds {
            f.send(price(PriceField::Bid, p - 0.01)).unwrap();
            f.send(price(PriceField::Ask, p + 0.01)).unwrap();
            f.send(price(PriceField::Last, p)).unwrap();
            f.send(Ok(StreamEvent::Data(QuoteTick::Size {
                field: SizeField::Volume,
                size: 1000.0 + r as f64,
                delayed: false,
            })))
            .unwrap();
        }
    }
    for f in &feeds {
        f.send(price(PriceField::Last, sentinel)).unwrap();
    }
    let mut waiting: HashSet<RequestId> = s.quotes.keys().chain(s.bars.keys()).copied().collect();
    let handle = &mut s.handle;
    let start = thread_cpu();
    s.rt.block_on(async {
        while !waiting.is_empty() {
            let ev = tokio::time::timeout(Duration::from_secs(10), handle.recv())
                .await
                .expect("timed out")
                .expect("backend stopped");
            match ev {
                Event::Quote { req_id, quote } if quote.last == Some(sentinel) => {
                    waiting.remove(&req_id);
                }
                Event::Bars { req_id, update }
                    if update.forming.is_some_and(|b| b.close == sentinel) =>
                {
                    waiting.remove(&req_id);
                }
                _ => {}
            }
        }
    });
    thread_cpu() - start
}

fn bench_engine(c: &mut Criterion) {
    let mut g = c.benchmark_group("engine");
    g.sample_size(20);
    for (name, quotes, bars) in [
        ("100 quote lines, 100 rounds", 100, 0),
        ("10 tick-built bar lines x3, 1000 rounds", 0, 10),
    ] {
        let mut s = setup(quotes, bars);
        let rounds = if bars > 0 { 1000 } else { 100 };
        let mut n = 0u32;
        g.bench_function(name, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    n += 1;
                    total += run(&mut s, rounds, 500.0 + f64::from(n % 1000) * 0.01);
                }
                total
            })
        });
    }
    g.finish();
}

criterion_group!(benches, bench_engine);
criterion_main!(benches);
