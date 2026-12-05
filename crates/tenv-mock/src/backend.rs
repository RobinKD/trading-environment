//! The mock backend task.

use std::collections::HashMap;
use std::sync::Arc;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use tenv_core::time::{floor_second, floor_to};
use tenv_core::{
    bucket_for, resample, Acquire, BackendContext, BackendError, BackendKind, Bar, BarAggregator,
    BarUpdate, Command, ConnectionState, ContractDetails, ContractRef, DataKind, Event, EventSink,
    HistoryRange, HistoryRequest, LineKey, MarketDataBackend, MarketDataType, Quote, Release,
    RequestId, SessionMode, SessionSchedule, SubscriptionError, SubscriptionRegistry, Timeframe,
    DEFAULT_LINE_LIMIT,
};

use crate::path::{epoch, PathGen};
use crate::universe::{Instrument, Universe};

/// Mock configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct MockConfig {
    /// Seed of all generated data. Same seed => same history and live data.
    pub seed: u64,
    /// Simulated time at start-up; `None` = the current wall-clock time.
    pub start_time: Option<Timestamp>,
    /// Simulated seconds per real second (1.0 = real time). Must be in `(0, 10000]`.
    pub speed: f64,
    /// Symbols without a real-time entitlement: they get delayed data
    /// ([`MarketDataType::Delayed`]), lagging by [`delay`](Self::delay).
    pub not_entitled: Vec<String>,
    /// Concurrent market-data line limit.
    pub line_limit: usize,
    /// Simulated latency of search and history responses (real time).
    pub response_latency: std::time::Duration,
    /// Trade every instrument 24×7 (useful for UI work outside market hours).
    pub always_open: bool,
    /// Lag of delayed data.
    pub delay: SignedDuration,
    /// Maximum bars per history response (newest kept).
    pub max_history_bars: usize,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            seed: 42,
            start_time: None,
            speed: 1.0,
            not_entitled: vec!["NQ".into(), "NDX".into()],
            line_limit: DEFAULT_LINE_LIMIT,
            response_latency: std::time::Duration::from_millis(50),
            always_open: false,
            delay: SignedDuration::from_mins(15),
            max_history_bars: 100_000,
        }
    }
}

/// Configuration errors.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum MockError {
    #[error("speed must be in (0, 10000], got {0}")]
    InvalidSpeed(f64),
    #[error("max_history_bars must be > 0")]
    InvalidMaxBars,
    #[error("delay must not be negative")]
    InvalidDelay,
}

/// Deterministic fake market-data backend.
#[derive(Debug, Clone)]
pub struct MockBackend {
    config: MockConfig,
}

impl MockBackend {
    pub fn new(config: MockConfig) -> Result<Self, MockError> {
        if !(config.speed.is_finite() && config.speed > 0.0 && config.speed <= 10_000.0) {
            return Err(MockError::InvalidSpeed(config.speed));
        }
        if config.max_history_bars == 0 {
            return Err(MockError::InvalidMaxBars);
        }
        if config.delay < SignedDuration::ZERO {
            return Err(MockError::InvalidDelay);
        }
        Ok(Self { config })
    }
}

impl MarketDataBackend for MockBackend {
    async fn run(self, ctx: BackendContext) {
        Engine::new(self.config).run(ctx).await;
    }
}

/// Simulated clock driven by Tokio time (so tests can use a paused clock).
#[derive(Debug, Clone, Copy)]
struct SimClock {
    origin: Timestamp,
    started: tokio::time::Instant,
    speed: f64,
}

impl SimClock {
    fn now(&self) -> Timestamp {
        let ms = self.started.elapsed().as_secs_f64() * self.speed * 1000.0;
        self.origin
            .checked_add(SignedDuration::from_millis(ms as i64))
            .unwrap_or(Timestamp::MAX)
    }
}

/// Maximum simulated seconds processed in one timer tick (bounds bursts at high speeds).
const MAX_CATCH_UP_SECONDS: i64 = 3_600;

#[derive(Debug)]
struct Line {
    inst: usize,
    entitled: bool,
    mdt: MarketDataType,
    quote: Quote,
    quote_date: Option<Date>,
    /// Cached 5s split of the last minute used.
    split: Option<(Timestamp, [Bar; 12])>,
}

#[derive(Debug)]
enum Sub {
    Quotes,
    Bars {
        agg: Box<BarAggregator>,
        regular_only: bool,
    },
}

/// Bars plus the covered `[start, end)` range.
type HistoryResponse = (Vec<Bar>, Timestamp, Timestamp);

#[derive(Debug)]
struct Pending {
    due: tokio::time::Instant,
    req_id: RequestId,
    event: Event,
}

struct Engine {
    cfg: MockConfig,
    clock: SimClock,
    universe: Universe,
    gen: PathGen,
    connected: bool,
    preferred: MarketDataType,
    registry: SubscriptionRegistry<(RequestId, DataKind)>,
    lines: HashMap<LineKey, Line>,
    subs: HashMap<RequestId, Sub>,
    pending: Vec<Pending>,
    last_second: Option<i64>,
}

/// Effective market-data type given the preference, entitlement and whether the market is open.
fn effective_mdt(pref: MarketDataType, entitled: bool, trading: bool) -> MarketDataType {
    use MarketDataType::*;
    let wants_frozen = matches!(pref, Frozen | DelayedFrozen);
    match (entitled, trading || !wants_frozen) {
        (true, true) => RealTime,
        (true, false) => Frozen,
        (false, true) => Delayed,
        (false, false) => DelayedFrozen,
    }
}

fn slot_floor(t: Timestamp) -> Timestamp {
    floor_to(t, 5)
}

fn max_span(tf: Timeframe) -> SignedDuration {
    match tf {
        Timeframe::Sec5 => SignedDuration::from_hours(24 * 2),
        Timeframe::Min1 | Timeframe::Min2 | Timeframe::Min3 | Timeframe::Min5 => {
            SignedDuration::from_hours(24 * 400)
        }
        tf if tf.is_intraday() => SignedDuration::from_hours(24 * 800),
        _ => SignedDuration::from_hours(24 * 366 * 100),
    }
}

fn invalid(msg: impl Into<String>) -> BackendError {
    BackendError::InvalidRequest(msg.into())
}

impl Engine {
    fn new(cfg: MockConfig) -> Self {
        let origin = cfg.start_time.unwrap_or_else(Timestamp::now);
        let universe =
            Universe::standard(TimeZone::UTC.to_datetime(origin).date(), cfg.always_open);
        Self {
            clock: SimClock {
                origin,
                started: tokio::time::Instant::now(),
                speed: cfg.speed,
            },
            universe,
            gen: PathGen::new(cfg.seed),
            connected: false,
            preferred: MarketDataType::RealTime,
            registry: SubscriptionRegistry::new(cfg.line_limit),
            lines: HashMap::new(),
            subs: HashMap::new(),
            pending: Vec::new(),
            last_second: None,
            cfg,
        }
    }

    async fn run(mut self, mut ctx: BackendContext) {
        let period = std::time::Duration::from_secs_f64(1.0 / self.cfg.speed)
            .max(std::time::Duration::from_millis(1));
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let next_due = self.pending.iter().map(|p| p.due).min();
            let result = tokio::select! {
                cmd = ctx.commands.recv() => match cmd {
                    None | Some(Command::Shutdown) => break,
                    Some(cmd) => {
                        let events = self.handle(cmd);
                        send_all(&ctx.events, events).await
                    }
                },
                _ = ticker.tick() => {
                    let events = self.on_tick();
                    send_all(&ctx.events, events).await
                },
                _ = sleep_until_opt(next_due), if next_due.is_some() => {
                    let events = self.take_due();
                    send_all(&ctx.events, events).await
                },
            };
            if result.is_err() {
                break; // UI is gone.
            }
        }
    }

    fn take_due(&mut self) -> Vec<Event> {
        let now = tokio::time::Instant::now();
        let (due, rest): (Vec<_>, Vec<_>) = self.pending.drain(..).partition(|p| p.due <= now);
        self.pending = rest;
        due.into_iter().map(|p| p.event).collect()
    }

    fn respond_later(&mut self, req_id: RequestId, event: Event) -> Vec<Event> {
        if self.cfg.response_latency.is_zero() {
            return vec![event];
        }
        self.pending.push(Pending {
            due: tokio::time::Instant::now() + self.cfg.response_latency,
            req_id,
            event,
        });
        Vec::new()
    }

    fn error(req_id: Option<RequestId>, error: BackendError) -> Vec<Event> {
        vec![Event::Error { req_id, error }]
    }

    fn handle(&mut self, cmd: Command) -> Vec<Event> {
        match cmd {
            Command::Connect(_) => {
                let mut out = Vec::new();
                if !self.connected {
                    out.push(Event::Connection(ConnectionState::Connecting));
                    self.connected = true;
                    self.last_second = None;
                }
                out.push(Event::Connection(ConnectionState::Connected {
                    server_version: 0,
                    backend: BackendKind::Mock,
                }));
                out.push(Event::LineUsage(self.registry.usage()));
                out
            }
            Command::Disconnect => {
                self.connected = false;
                self.registry.clear();
                self.lines.clear();
                self.subs.clear();
                self.pending.clear();
                vec![
                    Event::Connection(ConnectionState::Disconnected),
                    Event::LineUsage(self.registry.usage()),
                ]
            }
            Command::Shutdown => Vec::new(),
            Command::SetMarketDataType(t) => {
                self.preferred = t;
                let now = self.clock.now();
                self.refresh_mdt(now)
            }
            cmd if !self.connected => {
                let req_id = match &cmd {
                    Command::SearchContracts { req_id, .. }
                    | Command::RequestHistory { req_id, .. }
                    | Command::CancelHistory { req_id }
                    | Command::SubscribeQuotes { req_id, .. }
                    | Command::UnsubscribeQuotes { req_id }
                    | Command::SubscribeBars { req_id, .. }
                    | Command::UnsubscribeBars { req_id } => Some(*req_id),
                    _ => None,
                };
                Self::error(req_id, BackendError::NotConnected)
            }
            Command::SearchContracts { req_id, pattern } => {
                let results = self.universe.search(&pattern);
                self.respond_later(req_id, Event::ContractSearchResults { req_id, results })
            }
            Command::RequestHistory { req_id, request } => {
                if self.pending.iter().any(|p| p.req_id == req_id) {
                    return Self::error(Some(req_id), BackendError::DuplicateRequestId);
                }
                let now = self.clock.now();
                match self.history(&request, now) {
                    Ok((bars, start, end)) => {
                        // Like TWS: the contract's details (sessions, min tick) come first.
                        let mut out: Vec<Event> =
                            self.details(&request.contract).into_iter().collect();
                        out.extend(self.respond_later(
                            req_id,
                            Event::HistoricalBars {
                                req_id,
                                timeframe: request.timeframe,
                                bars,
                                start,
                                end,
                            },
                        ));
                        out
                    }
                    Err(e) => Self::error(Some(req_id), e),
                }
            }
            Command::CancelHistory { req_id } => {
                self.pending.retain(|p| p.req_id != req_id);
                Vec::new()
            }
            Command::SubscribeQuotes { req_id, contract } => {
                self.subscribe(req_id, &contract, None)
            }
            Command::SubscribeBars {
                req_id,
                contract,
                timeframe,
                regular_hours_only,
            } => self.subscribe(req_id, &contract, Some((timeframe, regular_hours_only))),
            Command::UnsubscribeQuotes { req_id } => self.unsubscribe(req_id, DataKind::Quotes),
            Command::UnsubscribeBars { req_id } => self.unsubscribe(req_id, DataKind::RealTimeBars),
        }
    }

    /// [`Event::ContractDetails`] for `contract`, as the TWS backend sends them with history.
    fn details(&self, contract: &ContractRef) -> Option<Event> {
        let inst = self.instrument(self.universe.resolve(contract)?)?;
        Some(Event::ContractDetails(Arc::new(ContractDetails {
            contract: contract.clone(),
            con_id: inst.contract.con_id,
            long_name: inst.description.clone(),
            min_tick: Some(inst.tick_size),
            time_zone: inst
                .schedule
                .timezone()
                .iana_name()
                .unwrap_or("UTC")
                .to_owned(),
            schedule: inst.schedule.clone(),
        })))
    }

    fn instrument(&self, idx: usize) -> Option<&Instrument> {
        self.universe.get(idx)
    }

    /// Data time of a line at simulated time `now` (delayed lines lag).
    fn data_time(&self, entitled: bool, now: Timestamp) -> Timestamp {
        if entitled {
            now
        } else {
            now - self.cfg.delay
        }
    }

    fn entitled(&self, inst: &Instrument) -> bool {
        !self
            .cfg
            .not_entitled
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&inst.contract.symbol))
    }

    fn subscribe(
        &mut self,
        req_id: RequestId,
        contract: &ContractRef,
        bars: Option<(Timeframe, bool)>,
    ) -> Vec<Event> {
        if self.subs.contains_key(&req_id) {
            return Self::error(Some(req_id), BackendError::DuplicateRequestId);
        }
        let Some(idx) = self.universe.resolve(contract) else {
            return Self::error(
                Some(req_id),
                BackendError::UnknownContract(contract.display_name()),
            );
        };
        let Some(inst) = self.instrument(idx).cloned() else {
            return Self::error(
                Some(req_id),
                BackendError::UnknownContract(contract.display_name()),
            );
        };
        let kind = if bars.is_some() {
            DataKind::RealTimeBars
        } else {
            DataKind::Quotes
        };
        let key = LineKey {
            contract: inst.contract.key(),
            kind,
        };
        let acquired = match self.registry.subscribe((req_id, kind), key.clone()) {
            Ok(a) => a,
            Err(SubscriptionError::LineLimit { limit }) => {
                return Self::error(Some(req_id), BackendError::LineLimit { limit })
            }
            Err(_) => return Self::error(Some(req_id), BackendError::DuplicateRequestId),
        };
        let now = self.clock.now();
        let entitled = self.entitled(&inst);
        let te = self.data_time(entitled, now);
        let mut out = Vec::new();
        if acquired == Acquire::NewLine {
            let mdt = effective_mdt(self.preferred, entitled, inst.schedule.is_trading(te));
            let mut line = Line {
                inst: idx,
                entitled,
                mdt,
                quote: Quote::default(),
                quote_date: None,
                split: None,
            };
            if kind == DataKind::Quotes {
                self.init_quote(&mut line, &inst, te);
            }
            self.lines.insert(key.clone(), line);
            out.push(Event::LineUsage(self.registry.usage()));
        }
        let (mdt, quote) = match self.lines.get(&key) {
            Some(l) => (l.mdt, l.quote),
            None => (MarketDataType::RealTime, Quote::default()),
        };
        out.push(Event::MarketDataType {
            req_id,
            market_data_type: mdt,
        });
        match bars {
            None => {
                out.push(Event::Quote { req_id, quote });
                self.subs.insert(req_id, Sub::Quotes);
            }
            Some((tf, regular_only)) => {
                let agg = self.seed_aggregator(idx, &inst, tf, te, regular_only);
                out.push(Event::Bars {
                    req_id,
                    update: BarUpdate {
                        closed: Vec::new(),
                        forming: agg.forming().copied(),
                        changed: true,
                    },
                });
                self.subs.insert(
                    req_id,
                    Sub::Bars {
                        agg: Box::new(agg),
                        regular_only,
                    },
                );
            }
        }
        out
    }

    fn unsubscribe(&mut self, req_id: RequestId, kind: DataKind) -> Vec<Event> {
        let matches_kind = match self.subs.get(&req_id) {
            Some(Sub::Quotes) => kind == DataKind::Quotes,
            Some(Sub::Bars { .. }) => kind == DataKind::RealTimeBars,
            None => false,
        };
        if !matches_kind {
            return Self::error(Some(req_id), BackendError::UnknownRequest);
        }
        self.subs.remove(&req_id);
        match self.registry.unsubscribe(&(req_id, kind)) {
            Ok(Release::LineClosed { key, .. }) => {
                self.lines.remove(&key);
                vec![Event::LineUsage(self.registry.usage())]
            }
            Ok(Release::Shared { .. }) => Vec::new(),
            Err(_) => Self::error(Some(req_id), BackendError::UnknownRequest),
        }
    }

    /// Builds the initial quote (last trade, day stats) at data time `te`.
    fn init_quote(&mut self, line: &mut Line, inst: &Instrument, te: Timestamp) {
        let idx = line.inst;
        let mut q = Quote::default();
        if let Some((t, price)) = self.gen.last_price_before(idx, inst, te) {
            let date = inst.schedule.trading_date(t - SignedDuration::from_secs(1));
            q.last = Some(price);
            q.last_time = Some(t);
            q.prev_close = self.gen.prev_close(idx, inst, date);
            if let Some(day) = self.gen.day_bars(idx, inst, date) {
                let done: Vec<&Bar> = day
                    .bars
                    .iter()
                    .filter(|b| b.time + SignedDuration::from_mins(1) <= te)
                    .collect();
                q.open = done.first().map(|b| b.open);
                q.high = done.iter().map(|b| b.high).reduce(f64::max);
                q.low = done.iter().map(|b| b.low).reduce(f64::min);
                if inst.has_volume() {
                    q.volume = Some(done.iter().map(|b| b.volume).sum());
                }
            }
            set_book(&mut q, inst, price, 0);
            line.quote_date = Some(date);
        }
        line.quote = q;
    }

    fn seed_aggregator(
        &mut self,
        idx: usize,
        inst: &Instrument,
        tf: Timeframe,
        te: Timestamp,
        regular_only: bool,
    ) -> BarAggregator {
        let mode = SessionMode::from_regular_hours_only(regular_only);
        let mut agg = BarAggregator::new(inst.schedule.clone(), tf, mode);
        let bucket = bucket_for(&inst.schedule, tf, mode, te);
        let seed = self.gen.intraday(
            idx,
            inst,
            bucket.start,
            slot_floor(te),
            Timeframe::Min1,
            regular_only,
        );
        for b in &seed {
            agg.push_bar(b);
        }
        agg.on_time(te);
        agg
    }

    /// The 5-second bar of `inst` starting at `slot` (which must be inside a session).
    fn five_sec_bar(&mut self, key: &LineKey, slot: Timestamp) -> Option<Bar> {
        let line = self.lines.get(key)?;
        let idx = line.inst;
        let minute_secs = floor_second(slot).div_euclid(60) * 60;
        let minute = Timestamp::from_second(minute_secs).ok()?;
        let k = ((floor_second(slot) - minute_secs) / 5) as usize;
        if let Some((m, split)) = &line.split {
            if *m == minute {
                return split.get(k).copied();
            }
        }
        let inst = self.universe.get(idx)?.clone();
        let day = self
            .gen
            .day_bars(idx, &inst, inst.schedule.trading_date(minute))?;
        let pos = day.bars.binary_search_by_key(&minute, |b| b.time).ok()?;
        let split = self.gen.split_minute(&inst, &day.bars[pos]);
        let bar = split.get(k).copied();
        if let Some(line) = self.lines.get_mut(key) {
            line.split = Some((minute, split));
        }
        bar
    }

    fn refresh_mdt(&mut self, now: Timestamp) -> Vec<Event> {
        let mut out = Vec::new();
        let keys: Vec<LineKey> = self.lines.keys().cloned().collect();
        for key in keys {
            let Some(line) = self.lines.get(&key) else {
                continue;
            };
            let Some(inst) = self.universe.get(line.inst) else {
                continue;
            };
            let te = self.data_time(line.entitled, now);
            let mdt = effective_mdt(self.preferred, line.entitled, inst.schedule.is_trading(te));
            if mdt != line.mdt {
                if let Some(l) = self.lines.get_mut(&key) {
                    l.mdt = mdt;
                }
                for (req_id, _) in self.registry.subscribers(&key) {
                    out.push(Event::MarketDataType {
                        req_id: *req_id,
                        market_data_type: mdt,
                    });
                }
            }
        }
        out
    }

    fn on_tick(&mut self) -> Vec<Event> {
        let now = self.clock.now();
        let sec = floor_second(now);
        if !self.connected {
            self.last_second = Some(sec);
            return Vec::new();
        }
        let start = match self.last_second {
            Some(s) => (s + 1).max(sec - MAX_CATCH_UP_SECONDS),
            None => sec,
        };
        self.last_second = Some(sec);
        let mut out = Vec::new();
        for s in start..=sec {
            if let Ok(t) = Timestamp::from_second(s) {
                self.process_second(t, &mut out);
            }
        }
        out
    }

    /// Advances every open line to simulated second `t`.
    fn process_second(&mut self, t: Timestamp, out: &mut Vec<Event>) {
        out.extend(self.refresh_mdt(t));
        let keys: Vec<LineKey> = self.lines.keys().cloned().collect();
        for key in keys {
            let Some(line) = self.lines.get(&key) else {
                continue;
            };
            let Some(inst) = self.universe.get(line.inst).cloned() else {
                continue;
            };
            let te = self.data_time(line.entitled, t);
            let slot = slot_floor(te);
            let k = (te - slot).as_secs();
            let subscribers: Vec<RequestId> = self
                .registry
                .subscribers(&key)
                .iter()
                .map(|(r, _)| *r)
                .collect();
            // Completed 5s bar of the previous slot (delivered after it ends, like IB).
            if key.kind == DataKind::RealTimeBars && k == 0 {
                let prev = slot - SignedDuration::from_secs(5);
                if inst.schedule.is_trading(prev) {
                    if let Some(bar) = self.five_sec_bar(&key, prev) {
                        let rth = inst.schedule.is_regular_hours(prev);
                        self.feed_bars(&subscribers, rth, out, |agg| agg.push_bar(&bar));
                    }
                }
            }
            if inst.schedule.is_trading(te) {
                if let Some(bar) = self.five_sec_bar(&key, slot) {
                    let (price, size) = self.gen.ticks(&inst, &bar)[k.clamp(0, 4) as usize];
                    match key.kind {
                        DataKind::Quotes => {
                            if let Some(q) = self.apply_trade(&key, &inst, te, price, size, k) {
                                for r in &subscribers {
                                    out.push(Event::Quote {
                                        req_id: *r,
                                        quote: q,
                                    });
                                }
                            }
                        }
                        DataKind::RealTimeBars => {
                            let rth = inst.schedule.is_regular_hours(te);
                            self.feed_bars(&subscribers, rth, out, |agg| {
                                agg.push_tick(te, price, size)
                            });
                        }
                    }
                }
            }
            if key.kind == DataKind::RealTimeBars {
                self.feed_bars(&subscribers, true, out, |agg| agg.on_time(te));
            }
        }
    }

    /// Applies `f` to the aggregators of the given bar subscriptions and emits changes.
    fn feed_bars(
        &mut self,
        subscribers: &[RequestId],
        in_regular_hours: bool,
        out: &mut Vec<Event>,
        mut f: impl FnMut(&mut BarAggregator) -> BarUpdate,
    ) {
        for r in subscribers {
            if let Some(Sub::Bars {
                agg, regular_only, ..
            }) = self.subs.get_mut(r)
            {
                if *regular_only && !in_regular_hours {
                    continue;
                }
                let update = f(agg);
                if update.changed {
                    out.push(Event::Bars { req_id: *r, update });
                }
            }
        }
    }

    fn apply_trade(
        &mut self,
        key: &LineKey,
        inst: &Instrument,
        te: Timestamp,
        price: f64,
        size: f64,
        k: i64,
    ) -> Option<Quote> {
        let date = inst.schedule.trading_date(te);
        let new_day = self.lines.get(key)?.quote_date != Some(date);
        let prev_close = if new_day {
            self.gen.prev_close(self.lines.get(key)?.inst, inst, date)
        } else {
            None
        };
        let line = self.lines.get_mut(key)?;
        let q = &mut line.quote;
        if new_day {
            *q = Quote {
                prev_close,
                volume: inst.has_volume().then_some(0.0),
                ..Quote::default()
            };
            line.quote_date = Some(date);
        }
        q.last = Some(price);
        q.last_time = Some(te);
        q.open.get_or_insert(price);
        q.high = Some(q.high.map_or(price, |h| h.max(price)));
        q.low = Some(q.low.map_or(price, |l| l.min(price)));
        if inst.has_volume() {
            q.last_size = Some(size);
            q.volume = Some(q.volume.unwrap_or(0.0) + size);
        }
        set_book(q, inst, price, k);
        Some(*q)
    }

    fn history(
        &mut self,
        req: &HistoryRequest,
        now: Timestamp,
    ) -> Result<HistoryResponse, BackendError> {
        let idx = self
            .universe
            .resolve(&req.contract)
            .ok_or_else(|| BackendError::UnknownContract(req.contract.display_name()))?;
        let inst = self
            .universe
            .get(idx)
            .cloned()
            .ok_or_else(|| BackendError::UnknownContract(req.contract.display_name()))?;
        let tf = req.timeframe;
        let rth = req.regular_hours_only;
        let floor = inst.schedule.day_start_utc(epoch());
        let span_limit = max_span(tf);
        match req.range {
            HistoryRange::EndDuration { end, duration } => {
                if duration.is_zero() {
                    return Err(invalid("duration must be > 0"));
                }
                let end = end.map_or(now, |e| e.min(now));
                let start = duration.before(end).max(floor);
                if end - start > span_limit {
                    return Err(invalid(format!(
                        "range too long for {tf} bars (max {} days)",
                        span_limit.as_hours() / 24
                    )));
                }
                let mut bars = self.generate(idx, &inst, tf, start, end, rth)?;
                let max = self.cfg.max_history_bars;
                if bars.len() > max {
                    bars.drain(..bars.len() - max);
                }
                Ok((bars, start, end))
            }
            HistoryRange::Before { before, count } => {
                if count == 0 {
                    return Err(invalid("count must be > 0"));
                }
                let count = (count as usize).min(self.cfg.max_history_bars);
                let end = before.min(now);
                let per_bar =
                    tf.nominal_seconds() as f64 * if tf.is_intraday() { 4.0 } else { 1.6 };
                let guess = (per_bar * count as f64).min(span_limit.as_secs() as f64) as i64;
                let mut span = SignedDuration::from_secs(guess.max(60));
                loop {
                    let span_capped = span.min(span_limit);
                    // `before` comes from the UI and may be near the minimum representable time.
                    let start = end
                        .checked_sub(span_capped)
                        .ok()
                        .map_or(floor, |s| s.max(floor));
                    let mut bars = self.generate(idx, &inst, tf, start, end, rth)?;
                    if bars.len() >= count || start <= floor || span >= span_limit {
                        if bars.len() > count {
                            bars.drain(..bars.len() - count);
                        }
                        let first = bars.first().map_or(start, |b| b.time);
                        return Ok((bars, first.min(end), end));
                    }
                    span *= 2;
                }
            }
        }
    }

    /// History bars of `tf` whose bucket starts in `[start, end)`, using data before `end`.
    fn generate(
        &mut self,
        idx: usize,
        inst: &Instrument,
        tf: Timeframe,
        start: Timestamp,
        end: Timestamp,
        regular_only: bool,
    ) -> Result<Vec<Bar>, BackendError> {
        if start >= end {
            return Ok(Vec::new());
        }
        let sched: &Arc<SessionSchedule> = &inst.schedule;
        let mode = SessionMode::from_regular_hours_only(regular_only);
        let aligned = bucket_for(sched, tf, mode, start).start;
        let to_invalid = |e: tenv_core::AggregateError| invalid(e.to_string());
        let mut bars = if tf.is_intraday() {
            let base = if tf == Timeframe::Sec5 {
                Timeframe::Sec5
            } else {
                Timeframe::Min1
            };
            let raw = self
                .gen
                .intraday(idx, inst, aligned, end, base, regular_only);
            if tf == Timeframe::Sec5 {
                raw
            } else {
                resample(&raw, Timeframe::Sec5, tf, sched, mode).map_err(to_invalid)?
            }
        } else {
            let first = sched.trading_date(aligned);
            let last = sched.trading_date(end - SignedDuration::from_nanos(1));
            let daily = self
                .gen
                .daily_bars(idx, inst, first, last, end, regular_only);
            if tf == Timeframe::Day1 {
                daily
            } else {
                resample(&daily, Timeframe::Day1, tf, sched, mode).map_err(to_invalid)?
            }
        };
        bars.retain(|b| b.time >= aligned && b.time < end);
        Ok(bars)
    }
}

/// Sets a one-tick-wide synthetic book around `price` (none for indices).
fn set_book(q: &mut Quote, inst: &Instrument, price: f64, k: i64) {
    if !inst.has_volume() {
        return;
    }
    let tick = inst.tick_size;
    let bid = if k % 2 == 0 { price - tick } else { price };
    let bid = (bid / tick).round() * tick;
    q.bid = Some(bid);
    q.ask = Some(bid + tick);
    q.bid_size = Some((1 + (k as u64 * 7 + 3) % 20) as f64 * 100.0);
    q.ask_size = Some((1 + (k as u64 * 11 + 5) % 20) as f64 * 100.0);
}

async fn sleep_until_opt(due: Option<tokio::time::Instant>) {
    match due {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn send_all(sink: &EventSink, events: Vec<Event>) -> Result<(), BackendError> {
    for ev in events {
        sink.send(ev).await?;
    }
    Ok(())
}
