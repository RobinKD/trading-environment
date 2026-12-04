//! Golden command sequences of a chart panel: what it asks the market-data backend for when it
//! loads a symbol, scrolls back (twice, so the first request is cancelled), switches to regular
//! hours only, changes timeframe and is closed, for every timeframe.
//!
//! These requests decide historical-data pacing and market-data line usage against TWS, so the
//! approved sequence is pinned here and must only change on purpose.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::{Cell, RefCell};

use jiff::Timestamp;
use tenv_app::panel::ChartPanel;
use tenv_app::sink::CommandSink;
use tenv_core::{Command, ContractRef, HistoryRange, RequestId, Timeframe};

#[derive(Default)]
struct Recorder {
    next: Cell<u64>,
    commands: RefCell<Vec<Command>>,
}

impl CommandSink for Recorder {
    fn next_id(&self) -> RequestId {
        let n = self.next.get() + 1;
        self.next.set(n);
        RequestId(n)
    }

    fn send(&self, command: Command) {
        self.commands.borrow_mut().push(command);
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
            "sub#{} {} {} rth={regular_hours_only}",
            req_id.0,
            contract.display_name(),
            timeframe.label()
        ),
        Command::CancelHistory { req_id } => format!("cancel#{}", req_id.0),
        Command::UnsubscribeBars { req_id } => format!("unsub#{}", req_id.0),
        other => format!("{other:?}"),
    }
}

fn script(tf: Timeframe, next: Timeframe) -> String {
    let rec = Recorder::default();
    let mut p = ChartPanel::new(1, tf, false);
    let t1: Timestamp = "2026-03-02T15:00:00Z".parse().unwrap();
    let t2: Timestamp = "2026-02-02T15:00:00Z".parse().unwrap();
    p.load(ContractRef::stock("AAPL", "NASDAQ"), "APPLE INC", &rec);
    p.request_older(t1, &rec);
    p.request_older(t2, &rec);
    p.set_rth_only(true, &rec);
    p.set_timeframe(next, &rec);
    p.close(&rec);
    let cmds = rec.commands.borrow();
    cmds.iter().map(short).collect::<Vec<_>>().join(" | ")
}

const EXPECTED: [&str; 14] = [
    "hist#1 AAPL 5s end=None dur=Seconds(3600) rth=false | sub#2 AAPL 5s rth=false | hist#3 AAPL 5s before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 5s before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 5s end=None dur=Seconds(3600) rth=true | sub#6 AAPL 5s rth=true | cancel#5 | unsub#6 | hist#7 AAPL 1m end=None dur=Days(5) rth=true | sub#8 AAPL 1m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 1m end=None dur=Days(5) rth=false | sub#2 AAPL 1m rth=false | hist#3 AAPL 1m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 1m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 1m end=None dur=Days(5) rth=true | sub#6 AAPL 1m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 2m end=None dur=Days(5) rth=true | sub#8 AAPL 2m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 2m end=None dur=Days(5) rth=false | sub#2 AAPL 2m rth=false | hist#3 AAPL 2m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 2m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 2m end=None dur=Days(5) rth=true | sub#6 AAPL 2m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 3m end=None dur=Days(5) rth=true | sub#8 AAPL 3m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 3m end=None dur=Days(5) rth=false | sub#2 AAPL 3m rth=false | hist#3 AAPL 3m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 3m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 3m end=None dur=Days(5) rth=true | sub#6 AAPL 3m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 5m end=None dur=Days(20) rth=true | sub#8 AAPL 5m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 5m end=None dur=Days(20) rth=false | sub#2 AAPL 5m rth=false | hist#3 AAPL 5m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 5m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 5m end=None dur=Days(20) rth=true | sub#6 AAPL 5m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 10m end=None dur=Days(20) rth=true | sub#8 AAPL 10m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 10m end=None dur=Days(20) rth=false | sub#2 AAPL 10m rth=false | hist#3 AAPL 10m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 10m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 10m end=None dur=Days(20) rth=true | sub#6 AAPL 10m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 15m end=None dur=Months(2) rth=true | sub#8 AAPL 15m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 15m end=None dur=Months(2) rth=false | sub#2 AAPL 15m rth=false | hist#3 AAPL 15m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 15m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 15m end=None dur=Months(2) rth=true | sub#6 AAPL 15m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 30m end=None dur=Months(2) rth=true | sub#8 AAPL 30m rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 30m end=None dur=Months(2) rth=false | sub#2 AAPL 30m rth=false | hist#3 AAPL 30m before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 30m before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 30m end=None dur=Months(2) rth=true | sub#6 AAPL 30m rth=true | cancel#5 | unsub#6 | hist#7 AAPL 1h end=None dur=Months(6) rth=true | sub#8 AAPL 1h rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 1h end=None dur=Months(6) rth=false | sub#2 AAPL 1h rth=false | hist#3 AAPL 1h before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 1h before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 1h end=None dur=Months(6) rth=true | sub#6 AAPL 1h rth=true | cancel#5 | unsub#6 | hist#7 AAPL 2h end=None dur=Months(6) rth=true | sub#8 AAPL 2h rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 2h end=None dur=Months(6) rth=false | sub#2 AAPL 2h rth=false | hist#3 AAPL 2h before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 2h before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 2h end=None dur=Months(6) rth=true | sub#6 AAPL 2h rth=true | cancel#5 | unsub#6 | hist#7 AAPL 4h end=None dur=Months(6) rth=true | sub#8 AAPL 4h rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 4h end=None dur=Months(6) rth=false | sub#2 AAPL 4h rth=false | hist#3 AAPL 4h before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 4h before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 4h end=None dur=Months(6) rth=true | sub#6 AAPL 4h rth=true | cancel#5 | unsub#6 | hist#7 AAPL 1D end=None dur=Years(2) rth=true | sub#8 AAPL 1D rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 1D end=None dur=Years(2) rth=false | sub#2 AAPL 1D rth=false | hist#3 AAPL 1D before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 1D before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 1D end=None dur=Years(2) rth=true | sub#6 AAPL 1D rth=true | cancel#5 | unsub#6 | hist#7 AAPL 1W end=None dur=Years(10) rth=true | sub#8 AAPL 1W rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 1W end=None dur=Years(10) rth=false | sub#2 AAPL 1W rth=false | hist#3 AAPL 1W before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 1W before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 1W end=None dur=Years(10) rth=true | sub#6 AAPL 1W rth=true | cancel#5 | unsub#6 | hist#7 AAPL 1M end=None dur=Years(30) rth=true | sub#8 AAPL 1M rth=true | cancel#7 | unsub#8",
    "hist#1 AAPL 1M end=None dur=Years(30) rth=false | sub#2 AAPL 1M rth=false | hist#3 AAPL 1M before=2026-03-02T15:00:00Z count=1000 rth=false | cancel#3 | hist#4 AAPL 1M before=2026-02-02T15:00:00Z count=1000 rth=false | cancel#1 | cancel#4 | unsub#2 | hist#5 AAPL 1M end=None dur=Years(30) rth=true | sub#6 AAPL 1M rth=true | cancel#5 | unsub#6 | hist#7 AAPL 5s end=None dur=Seconds(3600) rth=true | sub#8 AAPL 5s rth=true | cancel#7 | unsub#8",
];

#[test]
fn panel_command_sequences_match_reference() {
    let all = Timeframe::ALL;
    let mut failures = Vec::new();
    for (k, tf) in all.iter().enumerate() {
        let next = all[(k + 1) % all.len()];
        let got = script(*tf, next);
        if got != EXPECTED[k] {
            failures.push(got);
        }
    }
    assert!(
        failures.is_empty(),
        "panel commands changed; actual values:\n{}",
        failures.join("\n")
    );
}
