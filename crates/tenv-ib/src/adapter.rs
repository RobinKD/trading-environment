//! [`TwsApi`] / [`Connector`] on top of the `ibapi` crate (async client).
//!
//! Only market-data and contract calls of `ibapi` are used here. The conversions between
//! `ibapi` and the engine's types are plain functions, unit-tested on constructed `ibapi` values.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::{ready, BoxFuture};
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use ibapi::contracts::tick_types::TickType;
use ibapi::contracts::{
    Contract, ContractDescription as IbDescription, ContractDetails as IbDetails, Currency,
    Exchange, Expiry, SecurityType, Symbol,
};
use ibapi::market_data::historical::{
    Bar as IbHistBar, BarSize, BarTimestamp, Duration as IbDuration, HistoricalData,
    WhatToShow as IbHistWhat,
};
use ibapi::market_data::realtime::{Bar as IbRtBar, TickTypes, WhatToShow as IbRtWhat};
use ibapi::market_data::{MarketDataType as IbMdt, TradingHours};
use ibapi::notices::{NoticeEvent, NoticeStream};
use ibapi::subscriptions::SubscriptionItem;
use ibapi::{Client, Error as IbError, RateLimiter};
use jiff::Timestamp;
use tenv_core::{ConnectionConfig, ContractRef, HistoryDuration, MarketDataType, SecType};
use time::OffsetDateTime;

use crate::api::{
    ApiFuture, ApiStream, Connector, GlobalNotice, HistoryQuery, IbBarSize, Notice, PriceField,
    QuoteTick, RawBar, RawBarTime, RawDetails, RawHistory, SizeField, StreamEvent, SymbolMatch,
    TwsApi, TwsError,
};

/// Opens `ibapi` sessions. Reconnection is the engine's job (`ibapi`'s own is disabled), so a
/// dropped connection always yields a fresh client and subscriptions are renewed by the UI.
#[derive(Debug, Default, Clone)]
pub struct IbConnector;

impl Connector for IbConnector {
    fn connect(&self, config: &ConnectionConfig) -> ApiFuture<Arc<dyn TwsApi>> {
        let address = config.address();
        let client_id = config.client_id;
        async move {
            let (client, notices) = Client::builder()
                .address(address)
                .client_id(client_id)
                .max_reconnect_attempts(0)
                // TWS allows 50 messages per second per client.
                .rate_limiter(RateLimiter::default())
                .one_shot_timeout(Duration::from_secs(120))
                .connect_with_notice_stream()
                .await
                .map_err(|e| tws_error(&e))?;
            let api: Arc<dyn TwsApi> = Arc::new(IbApi {
                client: Arc::new(client),
                notices: Mutex::new(Some(notices)),
                market_data_type: Arc::new(tokio::sync::Mutex::new(None)),
            });
            Ok(api)
        }
        .boxed()
    }
}

/// A connected `ibapi` client.
struct IbApi {
    client: Arc<Client>,
    /// The stream bound before the handshake (it holds the handshake's notices), handed out once.
    notices: Mutex<Option<NoticeStream>>,
    /// The market data type last sent to TWS (a global setting): held while a market-data
    /// request is sent, so each request goes out with the type it asked for.
    market_data_type: Arc<tokio::sync::Mutex<Option<MarketDataType>>>,
}

impl TwsApi for IbApi {
    fn server_version(&self) -> i32 {
        self.client.server_version()
    }

    fn managed_accounts(&self) -> Vec<String> {
        self.client.handshake_managed_accounts().to_vec()
    }

    fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    fn notices(&self) -> BoxStream<'static, GlobalNotice> {
        let stream = self
            .notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| self.client.notice_stream());
        futures::stream::unfold(stream, |mut s| async move {
            let event = s.next().await?;
            Some((global_notice(event), s))
        })
        .boxed()
    }

    fn matching_symbols(&self, pattern: &str) -> ApiFuture<Vec<SymbolMatch>> {
        let client = self.client.clone();
        let pattern = pattern.to_owned();
        async move {
            let found = client
                .matching_symbols(&pattern)
                .await
                .map_err(|e| tws_error(&e))?;
            Ok(found.iter().map(symbol_match).collect())
        }
        .boxed()
    }

    fn contract_details(&self, contract: &ContractRef) -> ApiFuture<Vec<RawDetails>> {
        let client = self.client.clone();
        let contract = to_ib_contract(contract);
        async move {
            let rows = client
                .contract_details(&contract)
                .fetch()
                .await
                .map_err(|e| tws_error(&e))?;
            Ok(rows.iter().map(raw_details).collect())
        }
        .boxed()
    }

    fn historical_bars(&self, query: &HistoryQuery) -> ApiFuture<RawHistory> {
        let client = self.client.clone();
        let contract = to_ib_contract(&query.contract);
        let bar_size = bar_size(query.bar_size);
        let duration = ib_duration(query.duration);
        let end = query.end.map(offset_date_time);
        let hours = trading_hours(query.regular_hours_only);
        async move {
            let duration = duration?;
            let builder = client.historical_data(&contract, bar_size);
            let data = match end {
                Some(end) => {
                    let end = end?;
                    builder
                        .ending(end)
                        .duration(duration)
                        .what_to_show(IbHistWhat::Trades)
                        .trading_hours(hours)
                        .fetch()
                        .await
                }
                None => {
                    builder
                        .duration(duration)
                        .what_to_show(IbHistWhat::Trades)
                        .trading_hours(hours)
                        .fetch()
                        .await
                }
            }
            .map_err(|e| tws_error(&e))?;
            Ok(raw_history(&data))
        }
        .boxed()
    }

    fn realtime_bars(&self, contract: &ContractRef) -> ApiFuture<ApiStream<RawBar>> {
        let client = self.client.clone();
        let contract = to_ib_contract(contract);
        async move {
            let sub = client
                .realtime_bars(&contract)
                .what_to_show(IbRtWhat::Trades)
                .trading_hours(TradingHours::Extended)
                .subscribe()
                .await
                .map_err(|e| tws_error(&e))?;
            Ok(sub
                .filter_map(|item| ready(stream_item(item, |b: IbRtBar| Some(rt_bar(&b)))))
                .boxed())
        }
        .boxed()
    }

    fn market_data(
        &self,
        contract: &ContractRef,
        mdt: MarketDataType,
    ) -> ApiFuture<ApiStream<QuoteTick>> {
        let client = self.client.clone();
        let contract = to_ib_contract(contract);
        let api_mdt = self.market_data_type.clone();
        async move {
            let mut sent = api_mdt.lock().await;
            if *sent != Some(mdt) {
                client
                    .switch_market_data_type(ib_market_data_type(mdt))
                    .await
                    .map_err(|e| tws_error(&e))?;
                *sent = Some(mdt);
            }
            let sub = client
                .market_data(&contract)
                .subscribe()
                .await
                .map_err(|e| tws_error(&e))?;
            drop(sent);
            Ok(sub
                .filter_map(|item| ready(stream_item(item, |t: TickTypes| quote_tick(&t))))
                .boxed())
        }
        .boxed()
    }

    fn disconnect(&self) -> BoxFuture<'static, ()> {
        let client = self.client.clone();
        async move { client.disconnect().await }.boxed()
    }
}

// ----- conversions -------------------------------------------------------------------------

/// A [`ContractRef`] as an `ibapi` contract. A contract id is passed along when known (the
/// engine only keeps ids TWS reported in this session).
pub fn to_ib_contract(c: &ContractRef) -> Contract {
    let security_type = match c.sec_type {
        SecType::Stock => SecurityType::Stock,
        SecType::Future => SecurityType::Future,
        SecType::ContinuousFuture => SecurityType::ContinuousFuture,
        SecType::Index => SecurityType::Index,
        other => SecurityType::Unknown(other.ib_code().to_owned()),
    };
    Contract {
        contract_id: c.con_id.unwrap_or(0),
        symbol: Symbol::new(c.symbol.trim()),
        security_type: Some(security_type),
        last_trade_date_or_contract_month: c
            .expiry
            .as_deref()
            .and_then(|e| e.trim().parse::<Expiry>().ok()),
        multiplier: c.multiplier_value(),
        exchange: Exchange::new(c.exchange.trim()),
        currency: Currency::new(c.currency.trim()),
        local_symbol: c.local_symbol.clone().unwrap_or_default(),
        primary_exchange: Exchange::new(c.primary_exchange.as_deref().unwrap_or("").trim()),
        ..Contract::default()
    }
}

fn sec_type_code(t: &Option<SecurityType>) -> String {
    t.as_ref()
        .map(|t| t.as_str().to_owned())
        .unwrap_or_default()
}

/// An `ibapi` search result as a [`SymbolMatch`].
pub fn symbol_match(d: &IbDescription) -> SymbolMatch {
    let c = &d.contract;
    SymbolMatch {
        con_id: c.contract_id,
        symbol: c.symbol.as_str().to_owned(),
        sec_type: sec_type_code(&c.security_type),
        exchange: c.exchange.as_str().to_owned(),
        primary_exchange: c.primary_exchange.as_str().to_owned(),
        currency: c.currency.as_str().to_owned(),
        description: c.description.clone(),
        derivative_sec_types: d
            .derivative_security_types
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect(),
    }
}

fn format_multiplier(m: f64) -> String {
    format!("{m}")
}

/// `ibapi` contract details as [`RawDetails`].
pub fn raw_details(d: &IbDetails) -> RawDetails {
    let c = &d.contract;
    RawDetails {
        con_id: c.contract_id,
        symbol: c.symbol.as_str().to_owned(),
        sec_type: sec_type_code(&c.security_type),
        exchange: c.exchange.as_str().to_owned(),
        primary_exchange: c.primary_exchange.as_str().to_owned(),
        currency: c.currency.as_str().to_owned(),
        local_symbol: c.local_symbol.clone(),
        expiry: c
            .last_trade_date_or_contract_month
            .as_ref()
            .map(ToString::to_string),
        multiplier: c
            .multiplier
            .filter(|m| m.is_finite() && *m > 0.0)
            .map(format_multiplier),
        long_name: d.long_name.clone(),
        min_tick: d.min_tick,
        time_zone_id: d.time_zone_id.clone(),
        trading_hours: d.trading_hours.clone(),
        liquid_hours: d.liquid_hours.clone(),
    }
}

/// The `ibapi` bar size.
pub fn bar_size(b: IbBarSize) -> BarSize {
    match b {
        IbBarSize::Sec5 => BarSize::Sec5,
        IbBarSize::Min1 => BarSize::Min,
        IbBarSize::Min2 => BarSize::Min2,
        IbBarSize::Min3 => BarSize::Min3,
        IbBarSize::Min5 => BarSize::Min5,
        IbBarSize::Min10 => BarSize::Min10,
        IbBarSize::Min15 => BarSize::Min15,
        IbBarSize::Min30 => BarSize::Min30,
        IbBarSize::Hour1 => BarSize::Hour,
        IbBarSize::Day1 => BarSize::Day,
    }
}

/// The `ibapi` duration (values beyond `i32` are refused).
pub fn ib_duration(d: HistoryDuration) -> Result<IbDuration, TwsError> {
    let n =
        |v: u32| i32::try_from(v).map_err(|_| TwsError::Invalid(format!("duration {v} too long")));
    Ok(match d {
        HistoryDuration::Seconds(v) => IbDuration::seconds(n(v)?),
        HistoryDuration::Days(v) => IbDuration::days(n(v)?),
        HistoryDuration::Weeks(v) => IbDuration::weeks(n(v)?),
        HistoryDuration::Months(v) => IbDuration::months(n(v)?),
        HistoryDuration::Years(v) => IbDuration::years(n(v)?),
    })
}

fn trading_hours(regular_only: bool) -> TradingHours {
    if regular_only {
        TradingHours::Regular
    } else {
        TradingHours::Extended
    }
}

/// A jiff timestamp as `time`'s `OffsetDateTime` (UTC).
pub fn offset_date_time(t: Timestamp) -> Result<OffsetDateTime, TwsError> {
    OffsetDateTime::from_unix_timestamp_nanos(t.as_nanosecond())
        .map_err(|_| TwsError::Invalid(format!("time {t} out of range")))
}

/// `time`'s `OffsetDateTime` as a jiff timestamp.
pub fn timestamp(t: OffsetDateTime) -> Option<Timestamp> {
    Timestamp::from_nanosecond(t.unix_timestamp_nanos()).ok()
}

fn civil_date(d: time::Date) -> Option<jiff::civil::Date> {
    let month = i8::try_from(u8::from(d.month())).ok()?;
    let day = i8::try_from(d.day()).ok()?;
    let year = i16::try_from(d.year()).ok()?;
    jiff::civil::Date::new(year, month, day).ok()
}

fn hist_bar(b: &IbHistBar) -> Option<RawBar> {
    let time = match b.date {
        BarTimestamp::Date(d) => RawBarTime::Date(civil_date(d)?),
        BarTimestamp::DateTime(t) => RawBarTime::Time(timestamp(t)?),
    };
    Some(RawBar {
        time,
        open: b.open,
        high: b.high,
        low: b.low,
        close: b.close,
        volume: b.volume,
    })
}

/// An `ibapi` history answer as [`RawHistory`] (bars with unusable dates are dropped).
pub fn raw_history(d: &HistoricalData) -> RawHistory {
    RawHistory {
        start: timestamp(d.start),
        end: timestamp(d.end),
        bars: d.bars.iter().filter_map(hist_bar).collect(),
    }
}

/// A 5-second real-time bar.
pub fn rt_bar(b: &IbRtBar) -> RawBar {
    RawBar {
        time: timestamp(b.date).map_or(RawBarTime::Time(Timestamp::MIN), RawBarTime::Time),
        open: b.open,
        high: b.high,
        low: b.low,
        close: b.close,
        volume: b.volume,
    }
}

pub fn ib_market_data_type(t: MarketDataType) -> IbMdt {
    match t {
        MarketDataType::RealTime => IbMdt::Realtime,
        MarketDataType::Frozen => IbMdt::Frozen,
        MarketDataType::Delayed => IbMdt::Delayed,
        MarketDataType::DelayedFrozen => IbMdt::DelayedFrozen,
    }
}

pub fn market_data_type(t: &IbMdt) -> Option<MarketDataType> {
    match t {
        IbMdt::Realtime => Some(MarketDataType::RealTime),
        IbMdt::Frozen => Some(MarketDataType::Frozen),
        IbMdt::Delayed => Some(MarketDataType::Delayed),
        IbMdt::DelayedFrozen => Some(MarketDataType::DelayedFrozen),
        IbMdt::Unknown(code) => MarketDataType::from_ib_code(*code),
    }
}

fn price_field(t: &TickType) -> Option<(PriceField, bool)> {
    Some(match t {
        TickType::Bid => (PriceField::Bid, false),
        TickType::Ask => (PriceField::Ask, false),
        TickType::Last => (PriceField::Last, false),
        TickType::High => (PriceField::High, false),
        TickType::Low => (PriceField::Low, false),
        TickType::Close => (PriceField::Close, false),
        TickType::Open => (PriceField::Open, false),
        TickType::DelayedBid => (PriceField::Bid, true),
        TickType::DelayedAsk => (PriceField::Ask, true),
        TickType::DelayedLast => (PriceField::Last, true),
        TickType::DelayedHigh => (PriceField::High, true),
        TickType::DelayedLow => (PriceField::Low, true),
        TickType::DelayedClose => (PriceField::Close, true),
        TickType::DelayedOpen => (PriceField::Open, true),
        _ => return None,
    })
}

fn size_field(t: &TickType) -> Option<(SizeField, bool)> {
    Some(match t {
        TickType::BidSize => (SizeField::Bid, false),
        TickType::AskSize => (SizeField::Ask, false),
        TickType::LastSize => (SizeField::Last, false),
        TickType::Volume => (SizeField::Volume, false),
        TickType::DelayedBidSize => (SizeField::Bid, true),
        TickType::DelayedAskSize => (SizeField::Ask, true),
        TickType::DelayedLastSize => (SizeField::Last, true),
        TickType::DelayedVolume => (SizeField::Volume, true),
        _ => return None,
    })
}

/// An `ibapi` market-data tick as a [`QuoteTick`] (`None` for ticks the app does not use).
pub fn quote_tick(t: &TickTypes) -> Option<QuoteTick> {
    match t {
        TickTypes::Price(p) => {
            let (field, delayed) = price_field(&p.tick_type)?;
            Some(QuoteTick::Price {
                field,
                price: p.price,
                size: None,
                delayed,
            })
        }
        TickTypes::PriceSize(p) => {
            let (field, delayed) = price_field(&p.price_tick_type)?;
            Some(QuoteTick::Price {
                field,
                price: p.price,
                size: Some(p.size),
                delayed,
            })
        }
        TickTypes::Size(s) => {
            let (field, delayed) = size_field(&s.tick_type)?;
            Some(QuoteTick::Size {
                field,
                size: s.size,
                delayed,
            })
        }
        TickTypes::String(s) => {
            let delayed = match s.tick_type {
                TickType::LastTimestamp => false,
                TickType::DelayedLastTimestamp => true,
                _ => return None,
            };
            let secs: i64 = s.value.trim().parse().ok()?;
            let time = Timestamp::from_second(secs).ok()?;
            Some(QuoteTick::LastTimestamp { time, delayed })
        }
        TickTypes::MarketDataType(m) => market_data_type(m).map(QuoteTick::MarketDataType),
        _ => None,
    }
}

fn notice(n: &ibapi::notices::Notice) -> Notice {
    Notice::new(n.code, n.message.clone())
}

fn global_notice(e: NoticeEvent) -> GlobalNotice {
    match e {
        NoticeEvent::Notice(n) => GlobalNotice::Notice(notice(&n)),
        _ => GlobalNotice::Gap,
    }
}

/// A subscription item as a stream item: data mapped by `map` (`None` for unused data).
fn stream_item<T, U>(
    item: Result<SubscriptionItem<T>, IbError>,
    map: impl FnOnce(T) -> Option<U>,
) -> Option<Result<StreamEvent<U>, TwsError>> {
    match item {
        Ok(SubscriptionItem::Data(d)) => map(d).map(|u| Ok(StreamEvent::Data(u))),
        Ok(SubscriptionItem::Notice(n)) => Some(Ok(StreamEvent::Notice(notice(&n)))),
        Ok(SubscriptionItem::Gap(_)) => Some(Ok(StreamEvent::Gap)),
        Err(e) => Some(Err(tws_error(&e))),
    }
}

/// An `ibapi` error as a [`TwsError`].
pub fn tws_error(e: &IbError) -> TwsError {
    match e {
        IbError::Notice(n) => TwsError::Notice(notice(n)),
        IbError::ServerVersion {
            required,
            actual,
            feature,
        } => TwsError::ServerVersion {
            required: *required,
            actual: *actual,
            feature: feature.clone(),
        },
        IbError::PaperDisclaimerNotAccepted => TwsError::PaperDisclaimer,
        IbError::ClientIdInUse { client_id } => TwsError::ClientIdInUse(*client_id),
        IbError::ConnectionRejected(m) => TwsError::Rejected(m.clone()),
        IbError::ConnectionFailed => {
            TwsError::ConnectFailed("TWS did not accept the connection".into())
        }
        IbError::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            TwsError::ConnectFailed("connection refused".into())
        }
        IbError::Timeout => TwsError::Timeout,
        IbError::InvalidArgument(m) => TwsError::Invalid(m.clone()),
        IbError::Validation(v) => TwsError::Invalid(v.to_string()),
        IbError::Shutdown | IbError::Cancelled => TwsError::ConnectionLost,
        other if other.is_connection_lost() => TwsError::ConnectionLost,
        IbError::Io(io) => TwsError::ConnectFailed(io.to_string()),
        other => TwsError::Other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibapi::market_data::realtime::{TickPrice, TickPriceSize, TickSize, TickString};

    #[test]
    fn contracts_round_trip_to_ibapi() {
        let mut aapl = ContractRef::stock("AAPL", "NASDAQ");
        aapl.con_id = Some(265598);
        let c = to_ib_contract(&aapl);
        assert_eq!(c.contract_id, 265598);
        assert_eq!(c.symbol.as_str(), "AAPL");
        assert_eq!(c.security_type, Some(SecurityType::Stock));
        assert_eq!(c.exchange.as_str(), "SMART");
        assert_eq!(c.primary_exchange.as_str(), "NASDAQ");
        assert_eq!(c.currency.as_str(), "USD");
        let es = to_ib_contract(&ContractRef::continuous_future("ES", "CME"));
        assert_eq!(es.security_type, Some(SecurityType::ContinuousFuture));
        assert_eq!(es.contract_id, 0);
        assert_eq!(es.last_trade_date_or_contract_month, None);
        let fut = ContractRef::future("ES", "CME", "202612", "50").unwrap();
        let f = to_ib_contract(&fut);
        assert_eq!(f.security_type, Some(SecurityType::Future));
        assert_eq!(
            f.last_trade_date_or_contract_month.map(|e| e.to_string()),
            Some("202612".into())
        );
        assert_eq!(f.multiplier, Some(50.0));
        let spx = to_ib_contract(&ContractRef::index("SPX", "CBOE"));
        assert_eq!(spx.security_type, Some(SecurityType::Index));
        assert_eq!(spx.primary_exchange.as_str(), "");
    }

    #[test]
    fn search_results_and_details_from_ibapi() {
        let d = IbDescription {
            contract: Contract {
                contract_id: 11004968,
                symbol: Symbol::new("ES"),
                security_type: Some(SecurityType::Index),
                primary_exchange: Exchange::new("CME"),
                currency: Currency::new("USD"),
                description: "E-mini S&P 500".into(),
                ..Contract::default()
            },
            derivative_security_types: vec![SecurityType::Future, SecurityType::FuturesOption],
        };
        let m = symbol_match(&d);
        assert_eq!(m.con_id, 11004968);
        assert_eq!(m.sec_type, "IND");
        assert_eq!(m.primary_exchange, "CME");
        assert_eq!(m.derivative_sec_types, ["FUT", "FOP"]);
        assert_eq!(m.description, "E-mini S&P 500");

        let details = IbDetails {
            contract: Contract {
                contract_id: 495512563,
                symbol: Symbol::new("ES"),
                security_type: Some(SecurityType::ContinuousFuture),
                exchange: Exchange::new("CME"),
                currency: Currency::new("USD"),
                local_symbol: "ESZ6".into(),
                last_trade_date_or_contract_month: "20261218".parse().ok(),
                multiplier: Some(50.0),
                ..Contract::default()
            },
            long_name: "E-mini S&P 500".into(),
            min_tick: 0.25,
            time_zone_id: "US/Central".into(),
            trading_hours: vec!["20261124:1700-20261125:1600".into()],
            liquid_hours: vec!["20261125:0830-20261125:1600".into()],
            ..IbDetails::default()
        };
        let raw = raw_details(&details);
        assert_eq!(raw.con_id, 495512563);
        assert_eq!(raw.sec_type, "CONTFUT");
        assert_eq!(raw.expiry.as_deref(), Some("20261218"));
        assert_eq!(raw.multiplier.as_deref(), Some("50"));
        assert_eq!(raw.local_symbol, "ESZ6");
        assert_eq!(raw.time_zone_id, "US/Central");
        assert_eq!(raw.trading_hours.len(), 1);
        assert_eq!(format_multiplier(0.1), "0.1");
    }

    #[test]
    fn history_conversions() {
        assert_eq!(bar_size(IbBarSize::Min1), BarSize::Min);
        assert_eq!(bar_size(IbBarSize::Hour1), BarSize::Hour);
        assert_eq!(bar_size(IbBarSize::Day1), BarSize::Day);
        assert_eq!(
            ib_duration(HistoryDuration::Days(20)).unwrap(),
            IbDuration::days(20)
        );
        assert_eq!(
            ib_duration(HistoryDuration::Years(2)).unwrap(),
            IbDuration::years(2)
        );
        assert!(ib_duration(HistoryDuration::Days(u32::MAX)).is_err());
        let t = Timestamp::from_second(1_781_000_000).unwrap();
        let odt = offset_date_time(t).unwrap();
        assert_eq!(odt.unix_timestamp(), 1_781_000_000);
        assert_eq!(timestamp(odt), Some(t));
        let data = HistoricalData {
            start: odt,
            end: odt,
            bars: vec![
                IbHistBar {
                    date: BarTimestamp::Date(
                        time::Date::from_calendar_date(2026, time::Month::June, 16).unwrap(),
                    ),
                    open: 1.0,
                    high: 2.0,
                    low: 0.5,
                    close: 1.5,
                    volume: Some(10.0),
                    wap: None,
                    count: None,
                },
                IbHistBar {
                    date: BarTimestamp::DateTime(odt),
                    open: 1.0,
                    high: 2.0,
                    low: 0.5,
                    close: 1.5,
                    volume: None,
                    wap: None,
                    count: None,
                },
            ],
        };
        let raw = raw_history(&data);
        assert_eq!(raw.start, Some(t));
        assert_eq!(
            raw.bars[0].time,
            RawBarTime::Date(jiff::civil::date(2026, 6, 16))
        );
        assert_eq!(raw.bars[1].time, RawBarTime::Time(t));
        assert_eq!(raw.bars[1].volume, None);
    }

    #[test]
    fn ticks_from_ibapi() {
        let p = TickTypes::Price(TickPrice {
            tick_type: TickType::DelayedLast,
            price: 5000.25,
            ..TickPrice::default()
        });
        assert_eq!(
            quote_tick(&p),
            Some(QuoteTick::Price {
                field: PriceField::Last,
                price: 5000.25,
                size: None,
                delayed: true
            })
        );
        let ps = TickTypes::PriceSize(TickPriceSize {
            price_tick_type: TickType::Bid,
            price: 99.0,
            size_tick_type: TickType::BidSize,
            size: 300.0,
            ..TickPriceSize::default()
        });
        assert_eq!(
            quote_tick(&ps),
            Some(QuoteTick::Price {
                field: PriceField::Bid,
                price: 99.0,
                size: Some(300.0),
                delayed: false
            })
        );
        let s = TickTypes::Size(TickSize {
            tick_type: TickType::DelayedVolume,
            size: 12.0,
        });
        assert_eq!(
            quote_tick(&s),
            Some(QuoteTick::Size {
                field: SizeField::Volume,
                size: 12.0,
                delayed: true
            })
        );
        let ts = TickTypes::String(TickString {
            tick_type: TickType::DelayedLastTimestamp,
            value: "1781000000".into(),
        });
        assert_eq!(
            quote_tick(&ts),
            Some(QuoteTick::LastTimestamp {
                time: Timestamp::from_second(1_781_000_000).unwrap(),
                delayed: true
            })
        );
        let bad = TickTypes::String(TickString {
            tick_type: TickType::LastTimestamp,
            value: "not a time".into(),
        });
        assert_eq!(quote_tick(&bad), None);
        assert_eq!(
            quote_tick(&TickTypes::MarketDataType(IbMdt::Delayed)),
            Some(QuoteTick::MarketDataType(MarketDataType::Delayed))
        );
        assert_eq!(
            quote_tick(&TickTypes::MarketDataType(IbMdt::Unknown(9))),
            None
        );
        assert_eq!(quote_tick(&TickTypes::SnapshotEnd), None);
        for t in [
            MarketDataType::RealTime,
            MarketDataType::Frozen,
            MarketDataType::Delayed,
            MarketDataType::DelayedFrozen,
        ] {
            assert_eq!(market_data_type(&ib_market_data_type(t)), Some(t));
        }
    }

    #[test]
    fn errors_from_ibapi() {
        let n = IbError::Notice(ibapi::notices::Notice {
            request_id: Some(5),
            code: 200,
            message: "No security definition".into(),
            error_time: None,
            advanced_order_reject_json: None,
        });
        assert_eq!(
            tws_error(&n),
            TwsError::Notice(Notice::new(200, "No security definition"))
        );
        assert_eq!(
            tws_error(&IbError::PaperDisclaimerNotAccepted),
            TwsError::PaperDisclaimer
        );
        assert_eq!(
            tws_error(&IbError::ClientIdInUse { client_id: 3 }),
            TwsError::ClientIdInUse(3)
        );
        assert_eq!(
            tws_error(&IbError::ConnectionReset),
            TwsError::ConnectionLost
        );
        assert_eq!(tws_error(&IbError::Shutdown), TwsError::ConnectionLost);
        assert!(matches!(
            tws_error(&IbError::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            ))),
            TwsError::ConnectFailed(_)
        ));
        assert_eq!(
            tws_error(&IbError::ServerVersion {
                required: 213,
                actual: 200,
                feature: "x".into()
            }),
            TwsError::ServerVersion {
                required: 213,
                actual: 200,
                feature: "x".into()
            }
        );
        assert_eq!(tws_error(&IbError::Timeout), TwsError::Timeout);
    }
}
