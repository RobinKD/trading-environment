//! Golden serialization formats of persisted domain types.
//!
//! Sessions, bars and quotes will be stored (bar cache, layouts) and exchanged as JSON. The
//! formats below are the ones of the last approved revision (also identical to the earlier
//! chrono-based format) and must only change on purpose, with a migration.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jiff::Timestamp;
use tenv_core::{Bar, Quote, SessionSchedule};

const US_EQUITIES: &str = concat!(
    r#"{"name":"US equities","timezone":"America/New_York","template":{"#,
    r#""trading_weekdays":[true,true,true,true,true,false,false],"#,
    r#""day_start":{"day_offset":0,"time":"04:00:00"},"#,
    r#""trading":[{"start":{"day_offset":0,"time":"04:00:00"},"end":{"day_offset":0,"time":"20:00:00"}}],"#,
    r#""regular":[{"start":{"day_offset":0,"time":"09:30:00"},"end":{"day_offset":0,"time":"16:00:00"}}]},"#,
    r#""overrides":{"2026-11-26":"Closed","2026-11-27":{"Hours":{"#,
    r#""trading":[{"start":"2026-11-27T09:00:00Z","end":"2026-11-27T22:00:00Z"}],"#,
    r#""regular":[{"start":"2026-11-27T14:30:00Z","end":"2026-11-27T18:00:00Z"}]}}}}"#
);

const CME: &str = concat!(
    r#"{"name":"CME Globex","timezone":"America/Chicago","template":{"#,
    r#""trading_weekdays":[true,true,true,true,true,false,false],"#,
    r#""day_start":{"day_offset":-1,"time":"17:00:00"},"#,
    r#""trading":[{"start":{"day_offset":-1,"time":"17:00:00"},"end":{"day_offset":0,"time":"16:00:00"}}],"#,
    r#""regular":[{"start":{"day_offset":0,"time":"08:30:00"},"end":{"day_offset":0,"time":"15:00:00"}}]},"#,
    r#""overrides":{}}"#
);

fn thanksgiving_stocks() -> SessionSchedule {
    let mut s = SessionSchedule::us_equities();
    s.apply_ib_hours(
        "20261126:CLOSED;20261127:0400-20261127:1700",
        "20261126:CLOSED;20261127:0930-20261127:1300",
    )
    .unwrap();
    s
}

#[test]
fn session_schedule_json_is_stable() {
    let s = thanksgiving_stocks();
    assert_eq!(serde_json::to_string(&s).unwrap(), US_EQUITIES);
    let back: SessionSchedule = serde_json::from_str(US_EQUITIES).unwrap();
    assert_eq!(back, s);
    let cme = SessionSchedule::cme_equity_futures();
    assert_eq!(serde_json::to_string(&cme).unwrap(), CME);
    assert_eq!(serde_json::from_str::<SessionSchedule>(CME).unwrap(), cme);
}

#[test]
fn bar_and_quote_json_are_stable() {
    let t: Timestamp = "2026-06-16T14:00:00Z".parse().unwrap();
    let bar = Bar::new(t, 1.0, 2.0, 0.5, 1.5, 10.0);
    let json = r#"{"time":"2026-06-16T14:00:00Z","open":1.0,"high":2.0,"low":0.5,"close":1.5,"volume":10.0,"wap":null,"count":null}"#;
    assert_eq!(serde_json::to_string(&bar).unwrap(), json);
    assert_eq!(serde_json::from_str::<Bar>(json).unwrap(), bar);

    let q = Quote {
        last: Some(1.5),
        last_time: Some(t),
        ..Quote::default()
    };
    let json = concat!(
        r#"{"bid":null,"ask":null,"last":1.5,"bid_size":null,"ask_size":null,"last_size":null,"#,
        r#""volume":null,"prev_close":null,"open":null,"high":null,"low":null,"#,
        r#""last_time":"2026-06-16T14:00:00Z"}"#
    );
    assert_eq!(serde_json::to_string(&q).unwrap(), json);
    assert_eq!(serde_json::from_str::<Quote>(json).unwrap(), q);
}
