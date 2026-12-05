//! Golden contract details of the mock universe (`--mock`): the sessions the mock sends with
//! history are exactly the built-in sessions the charts used before contract details existed
//! (so mock charts keep their sessions and extended-hours shading), and the price decimals the
//! charts now take from the min tick.
//!
//! Decimals before increment 4a came from the price level (`default_price_decimals`: 2 for
//! prices of 1 or more); the min tick only changes them where the two differ, which is pinned
//! here (gold, tick 0.10: 1 decimal).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use jiff::civil::Date;
use jiff::Timestamp;
use tenv_app::panel::schedule_for;
use tenv_charts::ticks::default_price_decimals;
use tenv_core::{
    BackendHandle, Command, ConnectionConfig, Event, HistoryDuration, HistoryRange, HistoryRequest,
    MarketDataBackend, Timeframe,
};
use tenv_mock::{MockBackend, MockConfig, Universe};

/// Wednesday 2026-03-04 15:00 UTC.
fn start() -> Timestamp {
    "2026-03-04T15:00:00Z".parse().unwrap()
}

async fn details_listing(always_open: bool) -> String {
    let mock = MockBackend::new(MockConfig {
        start_time: Some(start()),
        always_open,
        ..MockConfig::default()
    })
    .unwrap();
    let (mut h, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let _task = tokio::spawn(mock.run(ctx));
    h.send(Command::Connect(ConnectionConfig::default()))
        .unwrap();
    let universe = Universe::standard(Date::constant(2026, 3, 4), always_open);
    let mut out = String::new();
    for inst in universe.instruments() {
        let req_id = h.next_request_id();
        h.send(Command::RequestHistory {
            req_id,
            request: HistoryRequest {
                contract: inst.contract.clone(),
                timeframe: Timeframe::Day1,
                range: HistoryRange::EndDuration {
                    end: None,
                    duration: HistoryDuration::Days(5),
                },
                regular_hours_only: false,
            },
        })
        .unwrap();
        let mut details = None;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(60), h.recv())
                .await
                .expect("history answered")
                .expect("backend running");
            match ev {
                Event::ContractDetails(d) => details = Some(d),
                Event::HistoricalBars { req_id: r, .. } if r == req_id => break,
                Event::Error {
                    req_id: Some(r),
                    error,
                } if r == req_id => {
                    panic!("{}: {error}", inst.contract.display_name())
                }
                _ => {}
            }
        }
        let d = details.expect("details before the bars");
        assert_eq!(d.key(), inst.contract.key());
        // The sessions are the charts' built-in ones: applying them changes nothing.
        assert_eq!(
            *d.schedule,
            *schedule_for(&inst.contract, always_open),
            "{}",
            inst.contract.display_name()
        );
        writeln!(
            out,
            "{} {:?} con_id={:?} tz={} tick={:?} decimals={:?} before={} name={:?}",
            inst.contract.display_name(),
            inst.contract.sec_type,
            d.con_id,
            d.time_zone,
            d.min_tick,
            d.price_decimals(),
            default_price_decimals(inst.anchor_price),
            d.long_name,
        )
        .unwrap();
    }
    out
}

#[tokio::test(start_paused = true)]
async fn mock_contract_details_match_reference() {
    let got = details_listing(false).await;
    print!("{got}");
    assert_eq!(got, EXPECTED, "\n--- got ---\n{got}");
    // Only the decimals listed here differ from the pre-4a price-level default.
    let changed: Vec<&str> = got
        .lines()
        .filter(|l| {
            let dec = l.split(" decimals=Some(").nth(1).unwrap();
            let (d, rest) = dec.split_once(')').unwrap();
            let before = rest.split(" before=").nth(1).unwrap();
            let before = before.split_whitespace().next().unwrap();
            d != before
        })
        .collect();
    assert_eq!(changed.len(), 2, "{changed:#?}");
    assert!(changed.iter().all(|l| l.starts_with("GC")), "{changed:#?}");
}

#[tokio::test(start_paused = true)]
async fn always_open_mock_sends_always_open_sessions() {
    // Same contracts, ids, ticks and names; the sessions (checked inside against the charts'
    // always-open schedule) and so the time zone (UTC) differ.
    let without_tz = |s: &str| -> String {
        s.lines()
            .map(|l| {
                let (head, rest) = l.split_once(" tz=").unwrap();
                let (_, tail) = rest.split_once(' ').unwrap();
                format!("{head} {tail}\n")
            })
            .collect()
    };
    let open = details_listing(true).await;
    assert!(open.lines().all(|l| l.contains(" tz=UTC ")), "{open}");
    assert_eq!(without_tz(&open), without_tz(&details_listing(false).await));
}

const EXPECTED: &str = r#"AAPL Stock con_id=Some(900001) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="APPLE INC"
MSFT Stock con_id=Some(900002) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="MICROSOFT CORP"
NVDA Stock con_id=Some(900003) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="NVIDIA CORP"
AMZN Stock con_id=Some(900004) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="AMAZON.COM INC"
GOOGL Stock con_id=Some(900005) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ALPHABET INC-CL A"
META Stock con_id=Some(900006) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="META PLATFORMS INC-CLASS A"
TSLA Stock con_id=Some(900007) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="TESLA INC"
AMD Stock con_id=Some(900008) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ADVANCED MICRO DEVICES"
JPM Stock con_id=Some(900009) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="JPMORGAN CHASE & CO"
SPY Stock con_id=Some(900010) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="SPDR S&P 500 ETF TRUST"
QQQ Stock con_id=Some(900011) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="INVESCO QQQ TRUST SERIES 1"
IWM Stock con_id=Some(900012) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ISHARES RUSSELL 2000 ETF"
DIA Stock con_id=Some(900013) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="SPDR DOW JONES INDUSTRIAL AVERAGE"
ESH6 Future con_id=Some(900014) tz=America/Chicago tick=Some(0.25) decimals=Some(2) before=2 name="E-mini S&P 500"
ES (cont.) ContinuousFuture con_id=Some(900015) tz=America/Chicago tick=Some(0.25) decimals=Some(2) before=2 name="E-mini S&P 500"
NQH6 Future con_id=Some(900016) tz=America/Chicago tick=Some(0.25) decimals=Some(2) before=2 name="E-mini Nasdaq-100"
NQ (cont.) ContinuousFuture con_id=Some(900017) tz=America/Chicago tick=Some(0.25) decimals=Some(2) before=2 name="E-mini Nasdaq-100"
CLJ6 Future con_id=Some(900018) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="Crude Oil (Light Sweet)"
CL (cont.) ContinuousFuture con_id=Some(900019) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="Crude Oil (Light Sweet)"
GCJ6 Future con_id=Some(900020) tz=America/New_York tick=Some(0.1) decimals=Some(1) before=2 name="Gold"
GC (cont.) ContinuousFuture con_id=Some(900021) tz=America/New_York tick=Some(0.1) decimals=Some(1) before=2 name="Gold"
SPX Index con_id=Some(900022) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="S&P 500 Stock Index"
NDX Index con_id=Some(900023) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="NASDAQ 100 Stock Index"
VIX Index con_id=Some(900024) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="CBOE Volatility Index"
XOM Stock con_id=Some(900025) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="EXXON MOBIL CORP"
CVX Stock con_id=Some(900026) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="CHEVRON CORP"
XLE Stock con_id=Some(900027) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ENERGY SELECT SECTOR SPDR"
UNH Stock con_id=Some(900028) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="UNITEDHEALTH GROUP INC"
LLY Stock con_id=Some(900029) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ELI LILLY & CO"
JNJ Stock con_id=Some(900030) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="JOHNSON & JOHNSON"
XLV Stock con_id=Some(900031) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="HEALTH CARE SELECT SECTOR SPDR"
GS Stock con_id=Some(900032) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="GOLDMAN SACHS GROUP INC"
XLF Stock con_id=Some(900033) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="FINANCIAL SELECT SECTOR SPDR"
PG Stock con_id=Some(900034) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="PROCTER & GAMBLE CO"
KO Stock con_id=Some(900035) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="COCA-COLA CO"
WMT Stock con_id=Some(900036) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="WALMART INC"
COST Stock con_id=Some(900037) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="COSTCO WHOLESALE CORP"
XLP Stock con_id=Some(900038) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="CONSUMER STAPLES SELECT SECTOR SPDR"
IBIT Stock con_id=Some(900039) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="ISHARES BITCOIN TRUST ETF"
COIN Stock con_id=Some(900040) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="COINBASE GLOBAL INC-CLASS A"
MSTR Stock con_id=Some(900041) tz=America/New_York tick=Some(0.01) decimals=Some(2) before=2 name="MICROSTRATEGY INC-CL A"
"#;
