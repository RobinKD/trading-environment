//! Golden end-to-end run of the app on the mock backend (`--mock`), headless and in-process:
//! the default start-up layout, the commands the app sends from start-up until its charts and
//! watchlist are loaded, and what the charts end up showing (bars, sessions, RTH flags) and the
//! watchlist rows (market-data type, quotes).
//!
//! Pinned at increment 4a: adding the TWS backend and the contract-details path must leave the
//! mock session exactly as it was approved before (same commands, same bars, same sessions).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use tenv_app::TradingApp;
use tenv_core::{BackendHandle, Command, HistoryRange, MarketDataBackend, SessionSchedule};
use tenv_mock::{MockBackend, MockConfig};
use tenv_store::Store;

/// FNV-1a, stable across platforms and releases.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn f64(&mut self, v: f64) {
        self.bytes(&v.to_bits().to_le_bytes());
    }
}

fn range(r: &HistoryRange) -> String {
    match r {
        HistoryRange::EndDuration { end, duration } => format!("end={end:?} dur={duration:?}"),
        HistoryRange::Before { before, count } => format!("before={before} count={count}"),
    }
}

fn short(c: &Command) -> String {
    match c {
        Command::Connect(c) => format!("connect {}:{} id={}", c.host, c.port, c.client_id),
        Command::SearchContracts { req_id, pattern } => format!("search#{} {pattern}", req_id.0),
        Command::RequestHistory { req_id, request } => format!(
            "hist#{} {} {} {} rth={}",
            req_id.0,
            request.contract.display_name(),
            request.timeframe.label(),
            range(&request.range),
            request.regular_hours_only
        ),
        Command::SubscribeBars {
            req_id,
            contract,
            timeframe,
            regular_hours_only,
        } => format!(
            "bars#{} {} {} rth={regular_hours_only}",
            req_id.0,
            contract.display_name(),
            timeframe.label()
        ),
        Command::SubscribeQuotes { req_id, contract } => {
            format!("quotes#{} {}", req_id.0, contract.display_name())
        }
        other => format!("{other:?}"),
    }
}

/// Wednesday 2026-03-04 15:00 UTC: US stocks and CME futures are open.
fn start() -> Timestamp {
    "2026-03-04T15:00:00Z".parse().unwrap()
}

/// Runs the app on the mock for a simulated minute and describes what it sent and shows.
async fn session(always_open: bool) -> String {
    let mock = MockBackend::new(MockConfig {
        start_time: Some(start()),
        always_open,
        ..MockConfig::default()
    })
    .unwrap();
    // The app talks to `app_handle`; a forwarder records every command on its way to the mock
    // and passes the mock's events back.
    let (app_handle, mut app_ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let (mut mock_handle, mock_ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let _mock = tokio::spawn(mock.run(mock_ctx));
    let log = Arc::new(Mutex::new(Vec::<Command>::new()));
    let fwd_log = log.clone();
    let _fwd = tokio::spawn(async move {
        loop {
            tokio::select! {
                cmd = app_ctx.commands.recv() => match cmd {
                    Some(cmd) => {
                        fwd_log.lock().unwrap().push(cmd.clone());
                        if mock_handle.send(cmd).is_err() {
                            return;
                        }
                    }
                    None => return,
                },
                ev = mock_handle.recv() => match ev {
                    Some(ev) => {
                        if app_ctx.events.send(ev).await.is_err() {
                            return;
                        }
                    }
                    None => return,
                },
            }
        }
    });

    let store = Store::open_in_memory().unwrap();
    let mut app = TradingApp::new(app_handle, store, None, &[], always_open);
    // Let a simulated minute pass in small steps, draining events like the UI does each frame.
    for _ in 0..600 {
        app.drain_events();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    app.drain_events();

    let mut out = String::new();
    writeln!(out, "connected={}", app.state().is_connected()).unwrap();
    writeln!(out, "layout={:?}", app.layout_name()).unwrap();
    for c in log.lock().unwrap().iter() {
        writeln!(out, "cmd {}", short(c)).unwrap();
    }
    for p in app.state().panels() {
        let contract = p.contract().unwrap();
        let s = p.chart().series();
        let mut h = Fnv::new();
        for b in s.bars() {
            h.bytes(&b.time.as_second().to_le_bytes());
            h.f64(b.open);
            h.f64(b.high);
            h.f64(b.low);
            h.f64(b.close);
            h.f64(b.volume);
        }
        let mut rth = Fnv::new();
        for m in s.meta() {
            rth.bytes(&[u8::from(m.rth)]);
        }
        let default_sched = **s.schedule() == SessionSchedule::default_for(contract);
        writeln!(
            out,
            "chart {} {} link={:?} mdt={:?} bars={} hash={:016x} rth={}/{} rthhash={:016x} \
             schedule={} default_schedule={default_sched}",
            contract.display_name(),
            p.timeframe().label(),
            p.link(),
            p.market_data_type(),
            s.len(),
            h.0,
            s.meta().iter().filter(|m| m.rth).count(),
            s.meta().len(),
            rth.0,
            s.schedule().name(),
        )
        .unwrap();
    }
    for w in app.state().watchlists() {
        let mut q = Fnv::new();
        let mut symbols = 0;
        let mut with_quote = 0;
        let mut delayed = Vec::new();
        for r in w.rows() {
            if let Some(s) = r.symbol() {
                symbols += 1;
                if s.quote.last.is_some() {
                    with_quote += 1;
                }
                if s.market_data_type == Some(tenv_core::MarketDataType::Delayed) {
                    delayed.push(s.contract.symbol.clone());
                }
                q.bytes(s.contract.symbol.as_bytes());
                for v in [s.quote.last, s.quote.prev_close, s.quote.volume] {
                    q.f64(v.unwrap_or(f64::NAN));
                }
            }
        }
        writeln!(
            out,
            "watchlist {} link={:?} rows={} symbols={symbols} quoted={with_quote} \
             quotehash={:016x} delayed={}",
            w.name(),
            w.link(),
            w.rows().len(),
            q.0,
            delayed.join(",")
        )
        .unwrap();
    }
    out
}

#[tokio::test(start_paused = true)]
async fn mock_session_matches_reference() {
    let got = session(false).await;
    print!("{got}");
    assert_eq!(got, EXPECTED, "\n--- got ---\n{got}");
}

/// `--always-open`: the same commands, every chart on the 24x7 schedule.
#[tokio::test(start_paused = true)]
async fn always_open_mock_session_matches_reference() {
    let got = session(true).await;
    print!("{got}");
    assert_eq!(got, EXPECTED_ALWAYS_OPEN, "\n--- got ---\n{got}");
}

const EXPECTED: &str = r#"connected=true
layout=Some("Default")
cmd connect 127.0.0.1:7497 id=1
cmd search#1 AAPL
cmd search#2 SPY
cmd quotes#3 SPY
cmd quotes#4 QQQ
cmd quotes#5 IWM
cmd quotes#6 DIA
cmd quotes#7 VIX
cmd quotes#8 AAPL
cmd quotes#9 MSFT
cmd quotes#10 NVDA
cmd quotes#11 GOOGL
cmd quotes#12 AMZN
cmd quotes#13 META
cmd quotes#14 AMD
cmd quotes#15 XOM
cmd quotes#16 CVX
cmd quotes#17 XLE
cmd quotes#18 UNH
cmd quotes#19 LLY
cmd quotes#20 JNJ
cmd quotes#21 XLV
cmd quotes#22 JPM
cmd quotes#23 GS
cmd quotes#24 XLF
cmd quotes#25 PG
cmd quotes#26 KO
cmd quotes#27 WMT
cmd quotes#28 COST
cmd quotes#29 XLP
cmd quotes#30 IBIT
cmd quotes#31 COIN
cmd quotes#32 MSTR
cmd quotes#33 ES (cont.)
cmd quotes#34 NQ (cont.)
cmd quotes#35 CL (cont.)
cmd quotes#36 GC (cont.)
cmd hist#37 AAPL 5m end=None dur=Days(20) rth=false
cmd bars#38 AAPL 5m rth=false
cmd hist#39 SPY 1D end=None dur=Years(2) rth=false
cmd bars#40 SPY 1D rth=false
chart AAPL 5m link=Red mdt=Some(RealTime) bars=2689 hash=e4d79f563e799ba2 rth=1093/2689 rthhash=ca64c99df0ccd888 schedule=US equities default_schedule=true
chart SPY 1D link=None mdt=Some(RealTime) bars=523 hash=cac76c6179476ea9 rth=523/523 rthhash=c312df45234cf73a schedule=US equities default_schedule=true
watchlist Default link=Red rows=42 symbols=34 quoted=34 quotehash=1b66f90dea365f50 delayed=NQ
"#;

const EXPECTED_ALWAYS_OPEN: &str = r#"connected=true
layout=Some("Default")
cmd connect 127.0.0.1:7497 id=1
cmd search#1 AAPL
cmd search#2 SPY
cmd quotes#3 SPY
cmd quotes#4 QQQ
cmd quotes#5 IWM
cmd quotes#6 DIA
cmd quotes#7 VIX
cmd quotes#8 AAPL
cmd quotes#9 MSFT
cmd quotes#10 NVDA
cmd quotes#11 GOOGL
cmd quotes#12 AMZN
cmd quotes#13 META
cmd quotes#14 AMD
cmd quotes#15 XOM
cmd quotes#16 CVX
cmd quotes#17 XLE
cmd quotes#18 UNH
cmd quotes#19 LLY
cmd quotes#20 JNJ
cmd quotes#21 XLV
cmd quotes#22 JPM
cmd quotes#23 GS
cmd quotes#24 XLF
cmd quotes#25 PG
cmd quotes#26 KO
cmd quotes#27 WMT
cmd quotes#28 COST
cmd quotes#29 XLP
cmd quotes#30 IBIT
cmd quotes#31 COIN
cmd quotes#32 MSTR
cmd quotes#33 ES (cont.)
cmd quotes#34 NQ (cont.)
cmd quotes#35 CL (cont.)
cmd quotes#36 GC (cont.)
cmd hist#37 AAPL 5m end=None dur=Days(20) rth=false
cmd bars#38 AAPL 5m rth=false
cmd hist#39 SPY 1D end=None dur=Years(2) rth=false
cmd bars#40 SPY 1D rth=false
chart AAPL 5m link=Red mdt=Some(RealTime) bars=5761 hash=9f16995062abcaa5 rth=5761/5761 rthhash=19b53e9dfcec07ac schedule=24x7 default_schedule=false
chart SPY 1D link=None mdt=Some(RealTime) bars=731 hash=5b0da5fde0382cd8 rth=731/731 rthhash=a76556f5d4fe3eea schedule=24x7 default_schedule=false
watchlist Default link=Red rows=42 symbols=34 quoted=34 quotehash=133e888d37ed159d delayed=NQ
"#;
