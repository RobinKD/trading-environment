//! Benchmarks for the TWS backend's pure paths: history conversion of large answers, session
//! schedules from IB trading hours, account-id masking of the `--log-tws` file, quote folding.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::io::Write;

use criterion::{criterion_group, criterion_main, Criterion};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    ContractRef, HistoryDuration, HistoryRange, HistoryRequest, SessionSchedule, Timeframe,
};
use tenv_ib::api::{PriceField, QuoteTick, RawBar, RawBarTime, RawDetails, RawHistory, SizeField};
use tenv_ib::history::{convert, plan};
use tenv_ib::mapping::schedule_from_details;
use tenv_ib::quotes::QuoteState;
use tenv_ib::{mask_account_ids, MaskingWriter};

fn now() -> Timestamp {
    jiff::civil::date(2026, 6, 16)
        .at(14, 0, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .unwrap()
        .timestamp()
}

fn raw_bar(time: RawBarTime, i: usize) -> RawBar {
    let p = 100.0 + (i % 50) as f64 * 0.1;
    RawBar {
        time,
        open: p,
        high: p + 0.5,
        low: p - 0.5,
        close: p + 0.2,
        volume: Some(1000.0),
    }
}

/// Intraday bars every `step` seconds during the schedule's trading hours, ending at `now`.
fn intraday(schedule: &SessionSchedule, step: i64, days: i64) -> RawHistory {
    let end = now();
    let mut t = end - SignedDuration::from_hours(24 * days);
    let mut bars = Vec::new();
    while t < end {
        if schedule.is_trading(t) {
            bars.push(raw_bar(RawBarTime::Time(t), bars.len()));
        }
        t += SignedDuration::from_secs(step);
    }
    RawHistory {
        start: None,
        end: None,
        bars,
    }
}

/// Daily bars (weekdays) for `years` years up to `now`.
fn daily(years: i64) -> RawHistory {
    let end: Date = jiff::tz::TimeZone::UTC.to_datetime(now()).date();
    let mut d = end
        .checked_sub(jiff::Span::new().days(365 * years))
        .unwrap();
    let mut bars = Vec::new();
    while d <= end {
        if d.weekday().to_monday_zero_offset() < 5 {
            bars.push(raw_bar(RawBarTime::Date(d), bars.len()));
        }
        d = d.tomorrow().unwrap();
    }
    RawHistory {
        start: None,
        end: None,
        bars,
    }
}

fn request(tf: Timeframe, duration: HistoryDuration, rth: bool) -> HistoryRequest {
    HistoryRequest {
        contract: ContractRef::stock("AAPL", "NASDAQ"),
        timeframe: tf,
        range: HistoryRange::EndDuration {
            end: None,
            duration,
        },
        regular_hours_only: rth,
    }
}

fn bench_convert(c: &mut Criterion) {
    let s = SessionSchedule::us_equities();
    let cases = [
        (
            "convert 1m 5D (ext)",
            request(Timeframe::Min1, HistoryDuration::Days(5), false),
            intraday(&s, 60, 7),
        ),
        (
            "convert 5m 20D (ext)",
            request(Timeframe::Min5, HistoryDuration::Days(20), false),
            intraday(&s, 300, 28),
        ),
        (
            "convert 1D 2Y",
            request(Timeframe::Day1, HistoryDuration::Years(2), false),
            daily(2),
        ),
        (
            "convert 1D 2Y (rth)",
            request(Timeframe::Day1, HistoryDuration::Years(2), true),
            daily(2),
        ),
        (
            "convert 1W 10Y",
            request(Timeframe::Week1, HistoryDuration::Years(10), false),
            daily(10),
        ),
        (
            "convert 1M 30Y",
            request(Timeframe::Month1, HistoryDuration::Years(30), false),
            daily(30),
        ),
    ];
    for (name, req, raw) in cases {
        let p = plan(&req, req.contract.clone(), &s, now()).unwrap();
        c.bench_function(name, |b| {
            b.iter(|| convert(black_box(&raw), &p, &s).unwrap())
        });
    }
}

/// IB-style hours: `days` days of entries from 2026-06-01, weekends closed.
fn hours(days: i64, from: &str, to: &str) -> Vec<String> {
    let start = jiff::civil::date(2026, 6, 1);
    (0..days)
        .map(|i| {
            let d = start.checked_add(jiff::Span::new().days(i)).unwrap();
            let ymd = d.strftime("%Y%m%d").to_string();
            if d.weekday().to_monday_zero_offset() >= 5 {
                format!("{ymd}:CLOSED")
            } else {
                format!("{ymd}:{from}-{ymd}:{to}")
            }
        })
        .collect()
}

fn bench_schedule(c: &mut Criterion) {
    let stock = ContractRef::stock("AAPL", "NASDAQ");
    let raw = |tz: &str| RawDetails {
        con_id: 265598,
        symbol: "AAPL".into(),
        sec_type: "STK".into(),
        time_zone_id: tz.into(),
        trading_hours: hours(30, "0400", "2000"),
        liquid_hours: hours(30, "0930", "1600"),
        ..RawDetails::default()
    };
    let same_zone = raw("US/Eastern");
    c.bench_function("schedule_from_details 30d", |b| {
        b.iter(|| schedule_from_details(&stock, black_box(&same_zone)))
    });
    let other_zone = raw("US/Central");
    c.bench_function("schedule_from_details 30d rezoned", |b| {
        b.iter(|| schedule_from_details(&stock, black_box(&other_zone)))
    });
}

const LOG_LINE: &str = "2026-06-16T14:00:00.123456Z DEBUG tenv_ib::engine: RealTimeBars line for \
     AAPL (SMART/NASDAQ USD) opened from Ticks, requested Delayed after notice 10167: Requested \
     market data is not subscribed. Displaying delayed market data.\n";

fn bench_masking(c: &mut Criterion) {
    c.bench_function("mask_account_ids typical line", |b| {
        b.iter(|| mask_account_ids(black_box(LOG_LINE)).len())
    });
    let with_id = format!("{LOG_LINE} managed accounts: DU1234567,DU7654321\n");
    c.bench_function("mask_account_ids line with ids", |b| {
        b.iter(|| mask_account_ids(black_box(&with_id)).len())
    });
    c.bench_function("MaskingWriter write", |b| {
        let mut w = MaskingWriter::new(std::io::sink());
        b.iter(|| w.write_all(black_box(LOG_LINE.as_bytes())).unwrap())
    });
}

fn bench_quotes(c: &mut Criterion) {
    let ticks: Vec<QuoteTick> = (0..1000)
        .map(|i| match i % 4 {
            0 => QuoteTick::Price {
                field: PriceField::Bid,
                price: 100.0 + (i % 7) as f64 * 0.01,
                size: Some(100.0),
                delayed: false,
            },
            1 => QuoteTick::Price {
                field: PriceField::Ask,
                price: 100.1 + (i % 5) as f64 * 0.01,
                size: Some(200.0),
                delayed: false,
            },
            2 => QuoteTick::Price {
                field: PriceField::Last,
                price: 100.05,
                size: Some(1.0),
                delayed: false,
            },
            _ => QuoteTick::Size {
                field: SizeField::Volume,
                size: i as f64,
                delayed: false,
            },
        })
        .collect();
    c.bench_function("QuoteState apply x1000", |b| {
        b.iter(|| {
            let mut s = QuoteState::default();
            let mut n = 0;
            for t in &ticks {
                n += usize::from(s.apply(t));
            }
            n
        })
    });
}

criterion_group!(
    benches,
    bench_convert,
    bench_schedule,
    bench_masking,
    bench_quotes
);
criterion_main!(benches);
