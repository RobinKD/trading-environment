//! Mapping between IB contracts / contract details and tenv-core's [`ContractRef`],
//! [`ContractDetails`] and [`SessionSchedule`].

use std::collections::HashSet;
use std::sync::Arc;

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use tenv_core::session::resolve_local;
use tenv_core::{
    time_zone, ContractDescription, ContractDetails, ContractKey, ContractRef, SecType,
    SessionSchedule,
};

use crate::api::{RawDetails, SymbolMatch};

/// Most search results passed to the UI.
pub const MAX_SEARCH_RESULTS: usize = 25;
/// Longest accepted search pattern.
pub const MAX_PATTERN_LEN: usize = 32;
/// Most characters kept of a contract name or description from TWS.
pub const MAX_NAME_CHARS: usize = 120;

/// Exchanges whose IB index entries stand for a futures product (ES on CME, CL on NYMEX, ...):
/// the search offers their continuous future instead of the index.
const FUTURES_EXCHANGES: &[&str] = &[
    "CME", "GLOBEX", "CBOT", "ECBOT", "NYMEX", "COMEX", "CFE", "NYBOT", "ICEUS",
];

/// A search pattern as typed, if it is acceptable to send to TWS: trimmed, at most
/// [`MAX_PATTERN_LEN`] characters of letters, digits, spaces and `.-&/`.
pub fn sanitize_pattern(pattern: &str) -> Option<String> {
    let p = pattern.trim();
    if p.is_empty() || p.chars().count() > MAX_PATTERN_LEN {
        return None;
    }
    p.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '&' | '/'))
        .then(|| p.to_owned())
}

/// The registry key of a contract's market-data line: the contract's fields without its IB
/// contract id, so a contract restored from a layout (with or without an id) and the same one
/// from a search share one line.
pub fn line_contract_key(c: &ContractRef) -> ContractKey {
    let mut spec = c.clone();
    spec.con_id = None;
    spec.key()
}

/// `c` as it may be sent to TWS: a contract id is only kept if TWS itself reported it in this
/// session (`trusted`); otherwise TWS resolves the contract by its fields. Contract ids from
/// stored layouts may come from the mock or an old session.
pub fn for_tws(c: &ContractRef, trusted: &HashSet<i32>) -> ContractRef {
    let mut out = c.clone();
    if out.con_id.is_some_and(|id| !trusted.contains(&id)) {
        out.con_id = None;
    }
    out
}

/// Whether `exchange` is a futures exchange (see [`FUTURES_EXCHANGES`]).
fn is_futures_exchange(exchange: &str) -> bool {
    FUTURES_EXCHANGES
        .iter()
        .any(|e| e.eq_ignore_ascii_case(exchange))
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// Maps IB symbol matches to M1 instruments (US stocks/ETFs, US indices, continuous futures),
/// dropping everything else (other currencies, options, bonds, ...). Returns the results and the
/// contract ids TWS reported for them (to be trusted in this session).
pub fn search_results(matches: &[SymbolMatch]) -> (Vec<ContractDescription>, Vec<i32>) {
    let mut out: Vec<ContractDescription> = Vec::new();
    let mut trusted = Vec::new();
    let mut seen: HashSet<ContractKey> = HashSet::new();
    for m in matches {
        if !m.currency.eq_ignore_ascii_case("USD") || m.symbol.trim().is_empty() {
            continue;
        }
        let exchange = non_empty(&m.exchange).or_else(|| non_empty(&m.primary_exchange));
        let con_id = (m.con_id > 0).then_some(m.con_id);
        let contract = match m.sec_type.trim().to_ascii_uppercase().as_str() {
            "STK" => {
                let mut c = ContractRef::stock(m.symbol.trim(), "");
                c.primary_exchange = non_empty(&m.primary_exchange).or(exchange);
                c.con_id = con_id;
                c
            }
            "IND" => {
                let Some(exchange) = exchange else { continue };
                let has_futures = m
                    .derivative_sec_types
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case("FUT"));
                if has_futures && is_futures_exchange(&exchange) {
                    // The index entry of a futures product: chart its continuous future. The
                    // index's contract id is not the future's, so none is kept.
                    ContractRef::continuous_future(m.symbol.trim(), exchange)
                } else {
                    let mut c = ContractRef::index(m.symbol.trim(), exchange);
                    c.con_id = con_id;
                    c
                }
            }
            _ => continue,
        };
        if contract.validate().is_err() || !seen.insert(line_contract_key(&contract)) {
            continue;
        }
        if let Some(id) = contract.con_id {
            trusted.push(id);
        }
        // Bounded like `long_name`: the description is kept with the chart and stored in layouts
        // and watchlists.
        let description: String = non_empty(&m.description)
            .unwrap_or_else(|| m.symbol.trim().to_owned())
            .chars()
            .take(MAX_NAME_CHARS)
            .collect();
        out.push(ContractDescription {
            contract,
            description,
        });
        if out.len() >= MAX_SEARCH_RESULTS {
            break;
        }
    }
    (out, trusted)
}

/// IANA name for IB's time-zone id (IB often sends legacy names such as `US/Eastern`).
pub fn iana_time_zone(ib: &str) -> Option<&'static str> {
    let name = match ib.trim() {
        "US/Eastern" | "EST" | "EST5EDT" | "America/New_York" => "America/New_York",
        "US/Central" | "CST" | "CST6CDT" | "America/Chicago" => "America/Chicago",
        "US/Mountain" | "MST7MDT" | "America/Denver" => "America/Denver",
        "US/Pacific" | "PST8PDT" | "America/Los_Angeles" => "America/Los_Angeles",
        "GB-Eire" | "GB" | "Europe/London" => "Europe/London",
        "MET" | "CET" | "Europe/Berlin" => "Europe/Berlin",
        "Japan" | "Asia/Tokyo" => "Asia/Tokyo",
        "Hongkong" | "Asia/Hong_Kong" => "Asia/Hong_Kong",
        "Australia/NSW" | "Australia/Sydney" => "Australia/Sydney",
        _ => return None,
    };
    Some(name)
}

/// Resolves IB's time-zone id: the mapped IANA zone, else the id itself if it is an IANA name.
fn ib_time_zone(ib: &str) -> Option<(String, TimeZone)> {
    if let Some(name) = iana_time_zone(ib) {
        return time_zone(name).ok().map(|tz| (name.to_owned(), tz));
    }
    let tz = time_zone(ib.trim()).ok()?;
    let name = tz.iana_name()?.to_owned();
    Some((name, tz))
}

/// One parsed `tradingHours` / `liquidHours` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoursEntry {
    Closed(Date),
    Span(DateTime, DateTime),
}

fn parse_point(s: &str) -> Option<DateTime> {
    let (d, t) = s.trim().split_once(':')?;
    let date = tenv_core::time::parse_yyyymmdd(d)?;
    if t.len() != 4 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: i8 = t.get(0..2)?.parse().ok()?;
    let minute: i8 = t.get(2..4)?.parse().ok()?;
    if hour == 24 && minute == 0 {
        return Some(tenv_core::time::add_days(date, 1).to_datetime(Time::midnight()));
    }
    Some(date.to_datetime(Time::new(hour, minute, 0, 0).ok()?))
}

fn parse_hours(text: &str) -> Option<Vec<HoursEntry>> {
    let mut out = Vec::new();
    for entry in text.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        if let Some(d) = entry.strip_suffix(":CLOSED") {
            out.push(HoursEntry::Closed(tenv_core::time::parse_yyyymmdd(d)?));
        } else {
            let (a, b) = entry.split_once('-')?;
            out.push(HoursEntry::Span(parse_point(a)?, parse_point(b)?));
        }
    }
    Some(out)
}

fn format_point(dt: DateTime) -> String {
    format!(
        "{:04}{:02}{:02}:{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

/// Re-expresses IB hours given in zone `from` as wall-clock times in zone `to` (for loading IB
/// hours into a schedule whose template uses another zone). `None` if the text is malformed.
pub fn rezone_hours(text: &str, from: &TimeZone, to: &TimeZone) -> Option<String> {
    let convert = |dt: DateTime| -> DateTime { to.to_datetime(resolve_local(from, dt)) };
    let parts: Vec<String> = parse_hours(text)?
        .into_iter()
        .map(|e| match e {
            HoursEntry::Closed(d) => {
                format!("{:04}{:02}{:02}:CLOSED", d.year(), d.month(), d.day())
            }
            HoursEntry::Span(a, b) => {
                format!("{}-{}", format_point(convert(a)), format_point(convert(b)))
            }
        })
        .collect();
    Some(parts.join(";"))
}

/// The session schedule for `contract` from its IB details: the built-in template for the
/// instrument with IB's trading / liquid hours (holidays, early closes) loaded as overrides.
/// Falls back to the plain template if IB's hours or time zone cannot be used.
pub fn schedule_from_details(contract: &ContractRef, raw: &RawDetails) -> SessionSchedule {
    let template = SessionSchedule::default_for(contract);
    let Some((ib_name, ib_tz)) = ib_time_zone(&raw.time_zone_id) else {
        tracing::warn!(
            "unknown IB time zone {:?} for {}; using the default sessions",
            raw.time_zone_id.chars().take(40).collect::<String>(),
            contract.display_name()
        );
        return template;
    };
    let trading = raw.trading_hours.join(";");
    let liquid = raw.liquid_hours.join(";");
    let (trading, liquid) = if template.timezone().iana_name() == Some(ib_name.as_str()) {
        (Some(trading), Some(liquid))
    } else {
        let to = template.timezone().clone();
        (
            rezone_hours(&trading, &ib_tz, &to),
            rezone_hours(&liquid, &ib_tz, &to),
        )
    };
    let (Some(trading), Some(liquid)) = (trading, liquid) else {
        tracing::warn!(
            "unreadable IB trading hours for {}",
            contract.display_name()
        );
        return template;
    };
    let mut schedule = template.clone();
    match schedule
        .apply_ib_hours(&trading, &liquid)
        .and_then(|_| schedule.validate())
    {
        Ok(()) => schedule,
        Err(e) => {
            tracing::warn!(
                "IB trading hours for {} not used: {e}",
                contract.display_name()
            );
            template
        }
    }
}

/// [`ContractDetails`] for the UI: `request` is the contract as the UI asked for it (the event is
/// routed by its key), `raw` what TWS returned.
pub fn contract_details(request: &ContractRef, raw: &RawDetails) -> ContractDetails {
    let schedule = schedule_from_details(request, raw);
    let min_tick = (raw.min_tick.is_finite() && raw.min_tick > 0.0).then_some(raw.min_tick);
    let time_zone = schedule
        .timezone()
        .iana_name()
        .map(str::to_owned)
        .unwrap_or_default();
    let long_name: String = raw.long_name.trim().chars().take(MAX_NAME_CHARS).collect();
    ContractDetails {
        contract: request.clone(),
        con_id: (raw.con_id > 0).then_some(raw.con_id),
        long_name,
        min_tick,
        time_zone,
        schedule: Arc::new(schedule),
    }
}

/// The contract live data is requested for. A continuous future streams its current front
/// month (TWS has no live data for `CONTFUT`): the details row TWS returns for a `CONTFUT` is
/// that month. Other contracts stream as they are, with the contract id TWS reported.
pub fn live_contract(request: &ContractRef, raw: &RawDetails) -> ContractRef {
    let con_id = (raw.con_id > 0).then_some(raw.con_id);
    if request.sec_type == SecType::ContinuousFuture {
        let mut c = request.clone();
        c.sec_type = SecType::Future;
        c.expiry = raw.expiry.clone().filter(|e| !e.trim().is_empty());
        c.local_symbol = non_empty(&raw.local_symbol);
        c.multiplier = raw.multiplier.clone().filter(|m| !m.trim().is_empty());
        c.con_id = con_id;
        if c.validate().is_ok() {
            return c;
        }
        let mut c = request.clone();
        c.con_id = con_id;
        return c;
    }
    let mut c = request.clone();
    c.con_id = con_id.or(c.con_id);
    c
}

/// The details row for `request` among those TWS returned (several rows can come back for an
/// ambiguous request; the one matching the security type and symbol wins).
pub fn pick_details<'a>(request: &ContractRef, rows: &'a [RawDetails]) -> Option<&'a RawDetails> {
    let want = request.sec_type.ib_code();
    rows.iter()
        .find(|r| {
            r.symbol.eq_ignore_ascii_case(&request.symbol) && r.sec_type.eq_ignore_ascii_case(want)
        })
        .or_else(|| rows.first())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use tenv_core::{DayOverride, SessionMode};

    fn m(sec: &str, sym: &str, exch: &str, prim: &str, derivs: &[&str]) -> SymbolMatch {
        SymbolMatch {
            con_id: 100,
            symbol: sym.into(),
            sec_type: sec.into(),
            exchange: exch.into(),
            primary_exchange: prim.into(),
            currency: "USD".into(),
            description: format!("{sym} desc"),
            derivative_sec_types: derivs.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn patterns() {
        assert_eq!(sanitize_pattern("  aapl "), Some("aapl".into()));
        assert_eq!(sanitize_pattern("BRK B"), Some("BRK B".into()));
        assert_eq!(sanitize_pattern("BRK.B"), Some("BRK.B".into()));
        assert_eq!(sanitize_pattern(""), None);
        assert_eq!(sanitize_pattern("   "), None);
        assert_eq!(sanitize_pattern("a;b"), None);
        assert_eq!(sanitize_pattern("ä"), None);
        assert_eq!(sanitize_pattern(&"A".repeat(33)), None);
    }

    #[test]
    fn search_descriptions_are_bounded() {
        let long = SymbolMatch {
            description: "Ä".repeat(1_000_000),
            ..m("STK", "AAPL", "", "NASDAQ", &[])
        };
        let (out, _) = search_results(&[long]);
        assert_eq!(out[0].description.chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn search_maps_m1_instruments_only() {
        let matches = vec![
            m("STK", "AAPL", "", "NASDAQ", &["OPT", "WAR"]),
            m("IND", "ES", "CME", "CME", &["FUT", "FOP"]),
            m("IND", "SPX", "CBOE", "CBOE", &["OPT", "FUT"]),
            m("IND", "VIX", "CBOE", "", &["OPT", "FUT"]),
            m("OPT", "AAPL", "SMART", "", &[]),
            SymbolMatch {
                currency: "EUR".into(),
                ..m("STK", "AAPL", "", "IBIS", &[])
            },
            m("STK", "AAPL", "", "NASDAQ", &[]),
            m("IND", "XYZ", "", "", &[]),
        ];
        let (results, trusted) = search_results(&matches);
        let contracts: Vec<String> = results
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {:?} {:?}",
                    r.contract.sec_type.ib_code(),
                    r.contract.symbol,
                    r.contract.exchange,
                    r.contract.primary_exchange,
                    r.contract.con_id
                )
            })
            .collect();
        assert_eq!(
            contracts,
            [
                "STK AAPL SMART Some(\"NASDAQ\") Some(100)",
                "CONTFUT ES CME None None",
                "IND SPX CBOE None Some(100)",
                "IND VIX CBOE None Some(100)",
            ]
        );
        assert_eq!(results[0].description, "AAPL desc");
        assert_eq!(trusted, [100, 100, 100]);
        // Untrusted contract ids are stripped before contracting TWS.
        let restored = ContractRef {
            con_id: Some(900_001),
            ..ContractRef::stock("AAPL", "NASDAQ")
        };
        assert_eq!(for_tws(&restored, &HashSet::new()).con_id, None);
        assert_eq!(
            for_tws(&restored, &HashSet::from([900_001])).con_id,
            Some(900_001)
        );
        assert_eq!(
            line_contract_key(&restored),
            ContractRef::stock("AAPL", "NASDAQ").key()
        );
    }

    #[test]
    fn ib_time_zones() {
        assert_eq!(iana_time_zone("US/Eastern"), Some("America/New_York"));
        assert_eq!(iana_time_zone("US/Central"), Some("America/Chicago"));
        assert_eq!(iana_time_zone("GB-Eire"), Some("Europe/London"));
        assert_eq!(iana_time_zone("Japan"), Some("Asia/Tokyo"));
        assert_eq!(iana_time_zone("Mars"), None);
        assert_eq!(
            ib_time_zone("America/Chicago").map(|t| t.0),
            Some("America/Chicago".into())
        );
        assert!(ib_time_zone("Mars/Base").is_none());
    }

    fn es_details() -> RawDetails {
        RawDetails {
            con_id: 495512563,
            symbol: "ES".into(),
            sec_type: "CONTFUT".into(),
            exchange: "CME".into(),
            local_symbol: "ESZ6".into(),
            expiry: Some("20261218".into()),
            multiplier: Some("50".into()),
            long_name: "E-mini S&P 500".into(),
            min_tick: 0.25,
            time_zone_id: "US/Central".into(),
            // Thanksgiving week 2026: Thursday closed for RTH, early close Friday.
            trading_hours: vec![
                "20261124:1700-20261125:1600".into(),
                "20261125:1700-20261126:1200".into(),
                "20261126:1700-20261127:1215".into(),
                "20261128:CLOSED".into(),
            ],
            liquid_hours: vec![
                "20261125:0830-20261125:1600".into(),
                "20261126:CLOSED".into(),
                "20261127:0830-20261127:1215".into(),
            ],
            ..RawDetails::default()
        }
    }

    #[test]
    fn details_load_holiday_hours() {
        let request = ContractRef::continuous_future("ES", "CME");
        let d = contract_details(&request, &es_details());
        assert_eq!(d.key(), request.key());
        assert_eq!(d.con_id, Some(495512563));
        assert_eq!(d.min_tick, Some(0.25));
        assert_eq!(d.price_decimals(), Some(2));
        assert_eq!(d.time_zone, "America/Chicago");
        let s = &d.schedule;
        // Friday after Thanksgiving: early close at 12:15 CT.
        let fri = date(2026, 11, 27);
        let spans = s.trading_spans(fri);
        let tz = s.timezone();
        assert_eq!(spans.len(), 1);
        assert_eq!(
            tz.to_datetime(spans[0].end),
            date(2026, 11, 27).at(12, 15, 0, 0)
        );
        // Thanksgiving: no regular session.
        assert!(s.regular_spans(date(2026, 11, 26)).is_empty());
        assert!(matches!(
            s.overrides().get(&date(2026, 11, 26)),
            Some(DayOverride::Hours { .. })
        ));
        let _ = SessionMode::Regular;
        // Live data uses the front month.
        let live = live_contract(&request, &es_details());
        assert_eq!(live.sec_type, SecType::Future);
        assert_eq!(live.con_id, Some(495512563));
        assert_eq!(live.expiry.as_deref(), Some("20261218"));
        assert_eq!(live.local_symbol.as_deref(), Some("ESZ6"));
    }

    #[test]
    fn hours_in_another_zone_are_converted() {
        // VIX on CBOE: the built-in index template is in New York time; IB sends Chicago time.
        let request = ContractRef::index("VIX", "CBOE");
        let raw = RawDetails {
            symbol: "VIX".into(),
            sec_type: "IND".into(),
            time_zone_id: "US/Central".into(),
            trading_hours: vec!["20261127:0830-20261127:1215".into()],
            liquid_hours: vec!["20261127:0830-20261127:1215".into()],
            min_tick: 0.01,
            ..RawDetails::default()
        };
        let d = contract_details(&request, &raw);
        assert_eq!(d.time_zone, "America/New_York");
        let spans = d.schedule.regular_spans(date(2026, 11, 27));
        assert_eq!(spans.len(), 1);
        assert_eq!(
            d.schedule.timezone().to_datetime(spans[0].start),
            date(2026, 11, 27).at(9, 30, 0, 0)
        );
        let (chicago, new_york) = (
            time_zone("America/Chicago").unwrap(),
            time_zone("America/New_York").unwrap(),
        );
        assert_eq!(
            rezone_hours(
                "20260310:0100-20260310:0400;20260311:CLOSED",
                &chicago,
                &new_york
            )
            .as_deref(),
            Some("20260310:0200-20260310:0500;20260311:CLOSED")
        );
        // DST starts on 2026-03-08 at 02:00 local in both zones, an hour apart in real time.
        assert_eq!(
            rezone_hours("20260308:0100-20260308:0400", &chicago, &new_york).as_deref(),
            Some("20260308:0300-20260308:0500")
        );
        assert_eq!(
            rezone_hours("garbage", &TimeZone::UTC, &TimeZone::UTC),
            None
        );
    }

    #[test]
    fn bad_hours_or_zone_keep_the_template() {
        let request = ContractRef::stock("AAPL", "NASDAQ");
        let template = SessionSchedule::default_for(&request);
        for raw in [
            RawDetails {
                time_zone_id: "Nowhere/Land".into(),
                ..RawDetails::default()
            },
            RawDetails {
                time_zone_id: "US/Eastern".into(),
                trading_hours: vec!["2026x".into()],
                ..RawDetails::default()
            },
        ] {
            let d = contract_details(&request, &raw);
            assert_eq!(*d.schedule, template);
            assert_eq!(d.min_tick, None);
            assert_eq!(d.con_id, None);
        }
    }

    #[test]
    fn picks_matching_details_row() {
        let request = ContractRef::stock("AAPL", "NASDAQ");
        let rows = vec![
            RawDetails {
                symbol: "AAPL".into(),
                sec_type: "OPT".into(),
                con_id: 1,
                ..RawDetails::default()
            },
            RawDetails {
                symbol: "AAPL".into(),
                sec_type: "STK".into(),
                con_id: 2,
                ..RawDetails::default()
            },
        ];
        assert_eq!(pick_details(&request, &rows).map(|r| r.con_id), Some(2));
        assert_eq!(pick_details(&request, &[]).map(|r| r.con_id), None);
        let live = live_contract(&request, &rows[1]);
        assert_eq!(live.con_id, Some(2));
        assert_eq!(live.sec_type, SecType::Stock);
    }
}
