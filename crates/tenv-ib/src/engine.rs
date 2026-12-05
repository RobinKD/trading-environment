//! The TWS backend task: connection management, request routing and live-data aggregation.
//!
//! One task owns all state. It `select!`s over UI commands, messages from the worker tasks it
//! spawns (connect attempts, contract lookups, history requests, one task per market-data line)
//! and a short flush timer, and is generic over [`Connector`] so tests run it against a fake TWS.
//!
//! - **Connection**: `Connect` starts attempts; failures are retried forever with a capped
//!   Fibonacci backoff ([`crate::backoff`]), reported as `Reconnecting { attempt }` plus a
//!   readable `Error`. A TWS older than [`MIN_SERVER_VERSION`] is a final error. A dropped socket
//!   (detected by polling [`TwsApi::is_connected`] and by stream errors) clears all lines and
//!   reconnects. Notices 1100/2110 (TWS lost IB) switch to `LinkLost` and drop all lines; 1101 /
//!   1102 report `Connected` again so the UI resubscribes.
//! - **Lines**: quote and live-bar subscriptions are ref-counted per contract (ignoring contract
//!   ids) and kind in a [`SubscriptionRegistry`]; both kinds count against the line limit.
//! - **Live bars** come from 5-second real-time bars; where TWS refuses them (no real-time
//!   permission: futures and indices on the owner's account) the line falls back to (delayed)
//!   ticks, placed at the time they happened using the last-trade timestamps. Each subscriber has
//!   its own [`BarAggregator`], seeded with the bar forming at subscription time from a short
//!   history request.
//! - **History** requests run one at a time (a simple serial limiter; increment 4b adds IB's
//!   pacing rules and the bar cache), each preceded by the contract's details.
//!
//! The engine never places, modifies or cancels orders: [`TwsApi`] has no such calls.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::StreamExt;
use jiff::{SignedDuration, Timestamp};
use tenv_core::{
    bucket_for, Acquire, BackendContext, BackendError, BackendKind, Bar, BarAggregator, BarUpdate,
    Command, ConnectionConfig, ConnectionState, ContractDescription, ContractDetails, ContractKey,
    ContractRef, DataKind, Event, EventSink, HistoryRange, HistoryRequest, LineKey, MarketDataType,
    Release, RequestId, SecType, SessionMode, SessionSchedule, SubscriptionError,
    SubscriptionRegistry, Timeframe, TradingMode, DEFAULT_LINE_LIMIT,
};
use tokio::sync::{mpsc, OnceCell, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::api::{
    ApiStream, Connector, GlobalNotice, Notice, QuoteTick, RawBar, RawBarTime, StreamEvent, TwsApi,
    TwsError,
};
use crate::backoff::backoff;
use crate::errors::{
    connect_message, connectivity, entitlement, global_action, is_retryable, request_error,
    server_version_message, Connectivity, GlobalAction, MIN_SERVER_VERSION,
};
use crate::history::{self, is_far_future};
use crate::mapping::{
    contract_details, for_tws, line_contract_key, live_contract, pick_details, sanitize_pattern,
    search_results,
};
use crate::mdtype::{request_type, Fallback, MdtTracker};
use crate::quotes::{trade, QuoteState, TradeClock};

/// The wall clock (injectable for tests).
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Tunables of the engine.
#[derive(Clone)]
pub struct EngineOptions {
    /// Market-data line limit (IB default 100).
    pub line_limit: usize,
    /// Longest wait for a connection attempt (TCP connect and API handshake).
    pub connect_timeout: Duration,
    /// Longest wait for a historical-data answer.
    pub history_timeout: Duration,
    /// Longest wait for a contract search or contract details.
    pub lookup_timeout: Duration,
    /// How often quote and forming-bar updates are sent to the UI (they are coalesced).
    pub flush_interval: Duration,
    /// Least time between two contract searches.
    pub search_spacing: Duration,
    /// How often the connection is checked.
    pub health_interval: Duration,
    pub clock: Clock,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            line_limit: DEFAULT_LINE_LIMIT,
            connect_timeout: Duration::from_secs(20),
            history_timeout: Duration::from_secs(120),
            lookup_timeout: Duration::from_secs(20),
            flush_interval: Duration::from_millis(250),
            search_spacing: Duration::from_secs(1),
            health_interval: Duration::from_secs(1),
            clock: Arc::new(Timestamp::now),
        }
    }
}

impl std::fmt::Debug for EngineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineOptions")
            .field("line_limit", &self.line_limit)
            .field("connect_timeout", &self.connect_timeout)
            .field("history_timeout", &self.history_timeout)
            .finish_non_exhaustive()
    }
}

/// Identical history requests within this window draw TWS pacing violations (162): seed
/// requests for the same contract, timeframe and hours are shared within it.
const SEED_REUSE: Duration = Duration::from_secs(15);
/// Live inputs buffered per subscriber while its seed history loads.
const MAX_SEED_BUFFER: usize = 10_000;
/// Capacity of the worker -> engine channel (backpressure on busy lines).
const INTERNAL_CAPACITY: usize = 4_096;
/// 5-second bars arrive after their slot ends: buckets are closed this long after their end.
const RT_BAR_GRACE: SignedDuration = SignedDuration::from_secs(10);
/// Ticks arrive in order; a short grace covers network jitter.
const TICK_GRACE: SignedDuration = SignedDuration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock only means another worker panicked mid-update of a cache; the data is
    // still usable.
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where a line's data comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// 5-second real-time bars (real-time only).
    RtBars,
    /// Market-data ticks (real-time or delayed).
    Ticks,
}

/// A contract resolved through TWS's contract details.
#[derive(Debug, Clone)]
struct Resolved {
    details: Arc<ContractDetails>,
    /// The contract to stream live data for (front month for a continuous future).
    live: ContractRef,
}

/// State shared by the workers of one TWS session.
struct Session {
    api: Arc<dyn TwsApi>,
    /// Data generation: bumped when all lines are dropped (link lost), so late messages from
    /// aborted workers are ignored.
    epoch: u64,
    options: EngineOptions,
    /// Contract ids TWS reported in this session.
    trusted: Mutex<HashSet<i32>>,
    details: Mutex<HashMap<ContractKey, Arc<OnceCell<Resolved>>>>,
    /// Serial history limiter.
    history_gate: Semaphore,
    /// Contracts without real-time bar permission (by line key).
    no_rt_bars: Mutex<HashSet<ContractKey>>,
    /// Recent seed history for live bars, so several charts opening at once share one request.
    seeds: Mutex<HashMap<SeedKey, (Instant, Vec<Bar>)>>,
}

/// Seed-history cache key: line contract, timeframe, regular hours only.
type SeedKey = (ContractKey, Timeframe, bool);

impl Session {
    fn new(api: Arc<dyn TwsApi>, epoch: u64, options: EngineOptions) -> Self {
        Self {
            api,
            epoch,
            options,
            trusted: Mutex::new(HashSet::new()),
            details: Mutex::new(HashMap::new()),
            history_gate: Semaphore::new(1),
            no_rt_bars: Mutex::new(HashSet::new()),
            seeds: Mutex::new(HashMap::new()),
        }
    }

    fn now(&self) -> Timestamp {
        (self.options.clock)()
    }

    fn trust(&self, ids: impl IntoIterator<Item = i32>) {
        lock(&self.trusted).extend(ids.into_iter().filter(|id| *id > 0));
    }

    fn tws_contract(&self, c: &ContractRef) -> ContractRef {
        for_tws(c, &lock(&self.trusted))
    }

    async fn lookup<T>(
        &self,
        timeout: Duration,
        f: impl std::future::Future<Output = Result<T, TwsError>>,
    ) -> Result<T, TwsError> {
        tokio::time::timeout(timeout, f)
            .await
            .unwrap_or(Err(TwsError::Timeout))
    }

    /// Contract details for `request` (cached per contract for the session).
    async fn resolve(&self, request: &ContractRef) -> Result<Resolved, BackendError> {
        let cell = lock(&self.details)
            .entry(request.key())
            .or_default()
            .clone();
        cell.get_or_try_init(|| async {
            let tws = self.tws_contract(request);
            let rows = self
                .lookup(self.options.lookup_timeout, self.api.contract_details(&tws))
                .await
                .map_err(|e| request_error(&e))?;
            let raw = pick_details(&tws, &rows)
                .ok_or_else(|| BackendError::UnknownContract(request.display_name()))?;
            self.trust([raw.con_id]);
            Ok::<_, BackendError>(Resolved {
                details: Arc::new(contract_details(request, raw)),
                live: live_contract(&tws, raw),
            })
        })
        .await
        .cloned()
    }

    /// The contract to request history for: a continuous future as it is (TWS builds the
    /// series), anything else as resolved (with TWS's contract id).
    fn history_contract(&self, request: &ContractRef, resolved: &Resolved) -> ContractRef {
        if request.sec_type == SecType::ContinuousFuture {
            self.tws_contract(request)
        } else {
            resolved.live.clone()
        }
    }

    /// Runs a history request (serialized with all others of the session).
    async fn history(
        &self,
        request: &HistoryRequest,
        resolved: &Resolved,
    ) -> Result<(Vec<Bar>, Timestamp, Timestamp), BackendError> {
        let schedule = resolved.details.schedule.clone();
        let contract = self.history_contract(&request.contract, resolved);
        let _permit = self
            .history_gate
            .acquire()
            .await
            .map_err(|_| BackendError::NotConnected)?;
        let plan = history::plan(request, contract, &schedule, self.now())?;
        tracing::debug!(
            "history {} {} {} end={:?} rth={}",
            plan.query.contract.display_name(),
            plan.query.bar_size.ib_string(),
            plan.query.duration.ib_string(),
            plan.query.end,
            plan.query.regular_hours_only
        );
        let raw = self
            .lookup(
                self.options.history_timeout,
                self.api.historical_bars(&plan.query),
            )
            .await
            .map_err(|e| request_error(&e))?;
        let bars = history::convert(&raw, &plan, &schedule)?;
        let (start, end) = history::answer_range(&raw, &plan);
        Ok((bars, start, end))
    }

    /// Bars to seed a live subscription with (shared for [`SEED_REUSE`]).
    async fn seed(
        &self,
        contract: &ContractRef,
        resolved: &Resolved,
        timeframe: Timeframe,
        regular_hours_only: bool,
    ) -> Result<Vec<Bar>, BackendError> {
        let key = (contract.key(), timeframe, regular_hours_only);
        let cached = |s: &Self| {
            lock(&s.seeds)
                .get(&key)
                .filter(|(at, _)| at.elapsed() < SEED_REUSE)
                .map(|(_, bars)| bars.clone())
        };
        if let Some(bars) = cached(self) {
            return Ok(bars);
        }
        let request = HistoryRequest {
            contract: contract.clone(),
            timeframe,
            range: HistoryRange::EndDuration {
                end: None,
                duration: history::seed_duration(timeframe),
            },
            regular_hours_only,
        };
        let (bars, _, _) = self.history(&request, resolved).await?;
        let mut seeds = lock(&self.seeds);
        seeds.retain(|_, (at, _)| at.elapsed() < SEED_REUSE);
        seeds.insert(key, (Instant::now(), bars.clone()));
        Ok(bars)
    }

    fn rt_bars_refused(&self, key: &ContractKey) -> bool {
        lock(&self.no_rt_bars).contains(key)
    }
}

/// Messages from workers to the engine.
enum Internal {
    Connected {
        conn: u64,
        result: Result<Arc<dyn TwsApi>, TwsError>,
    },
    Notice {
        conn: u64,
        notice: GlobalNotice,
    },
    NoticesEnded {
        conn: u64,
    },
    Search {
        epoch: u64,
        req_id: RequestId,
        result: Result<Vec<ContractDescription>, BackendError>,
    },
    History {
        epoch: u64,
        req_id: RequestId,
        result: Result<HistoryDone, BackendError>,
    },
    Seed {
        epoch: u64,
        req_id: RequestId,
        result: Result<(Arc<SessionSchedule>, Vec<Bar>), BackendError>,
    },
    Line {
        epoch: u64,
        line: u64,
        msg: LineMsg,
    },
}

struct HistoryDone {
    details: Arc<ContractDetails>,
    timeframe: Timeframe,
    bars: Vec<Bar>,
    start: Timestamp,
    end: Timestamp,
}

/// What a line worker reports.
#[derive(Debug)]
enum LineMsg {
    /// The line (re)opened: data now comes from `source`, requested with `requested`.
    Opened {
        source: Source,
        requested: MarketDataType,
    },
    Bar(Bar),
    Tick(QuoteTick),
    Notice(Notice),
    Gap,
    /// The line ended with an error.
    Failed(BackendError),
    /// The connection to TWS dropped.
    Lost,
}

/// Connection state of the engine.
enum Conn {
    Idle,
    Connecting {
        config: ConnectionConfig,
        attempt: u32,
        task: JoinHandle<()>,
    },
    Waiting {
        config: ConnectionConfig,
        attempt: u32,
        until: Instant,
    },
    Up {
        config: ConnectionConfig,
        session: Arc<Session>,
        server_version: i32,
        link_lost: bool,
        watcher: JoinHandle<()>,
    },
}

/// One upstream market-data line.
struct Line {
    id: u64,
    contract: ContractRef,
    task: JoinHandle<()>,
    source: Option<Source>,
    mdt: MdtTracker,
    clock: TradeClock,
    quote: QuoteState,
    /// Quote changed since the last flush.
    dirty: bool,
    /// Trade sizes are real (not for indices).
    with_size: bool,
    warned_future: bool,
    /// For a quote line: the key of the bar line on the same contract, which real-time trades
    /// also update (kept so the per-tick lookup needs no key copy).
    bars_twin: Option<Arc<LineKey>>,
}

impl Line {
    /// Data time of the line now, once known (delayed tick lines need a last-trade timestamp).
    fn data_now(&self, now: Timestamp) -> Option<Timestamp> {
        match self.source? {
            Source::RtBars => Some(now),
            Source::Ticks => match (self.clock.lag(), self.mdt.effective()) {
                (Some(_), _) => Some(self.clock.data_time(now)),
                (None, Some(t)) if !t.is_delayed() => Some(now),
                _ => None,
            },
        }
    }

    fn grace(&self) -> SignedDuration {
        match self.source {
            Some(Source::RtBars) => RT_BAR_GRACE,
            _ => TICK_GRACE,
        }
    }
}

/// A live input for bar aggregation.
#[derive(Debug, Clone, Copy)]
enum LiveInput {
    Bar(Bar),
    Tick(Timestamp, f64, f64),
}

impl LiveInput {
    fn time(&self) -> Timestamp {
        match self {
            LiveInput::Bar(b) => b.time,
            LiveInput::Tick(t, ..) => *t,
        }
    }
}

enum BarsState {
    Seeding {
        buffer: Vec<LiveInput>,
        task: JoinHandle<()>,
    },
    Live {
        agg: Box<BarAggregator>,
        /// History bar of the bucket forming at subscription time, merged before the first
        /// live data of that bucket.
        seed: Option<Bar>,
    },
}

struct BarsSub {
    key: LineKey,
    timeframe: Timeframe,
    regular_only: bool,
    state: BarsState,
    pending: BarUpdate,
}

impl BarsSub {
    fn mode(&self) -> SessionMode {
        SessionMode::from_regular_hours_only(self.regular_only)
    }

    fn merge(&mut self, u: BarUpdate) {
        if u.changed || u.closed_any() {
            self.pending.closed.extend(u.closed);
            self.pending.forming = u.forming;
            self.pending.changed = true;
        }
    }

    /// Merges the seed bar if `t` falls into its bucket (drops it once data is past it).
    fn apply_seed(&mut self, t: Timestamp) {
        let BarsState::Live { agg, seed } = &mut self.state else {
            return;
        };
        let Some(s) = *seed else { return };
        let bucket = bucket_for(agg.schedule(), self.timeframe, agg.mode(), s.time);
        if t < bucket.start {
            return;
        }
        *seed = None;
        if bucket.contains(t) {
            let u = agg.push_bar(&s);
            self.merge(u);
        }
    }

    fn feed(&mut self, input: LiveInput) {
        match &mut self.state {
            BarsState::Seeding { buffer, .. } => {
                if buffer.len() < MAX_SEED_BUFFER {
                    buffer.push(input);
                }
            }
            BarsState::Live { agg, .. } => {
                let t = input.time();
                if self.regular_only && !agg.schedule().is_regular_hours(t) {
                    return;
                }
                self.apply_seed(t);
                let BarsState::Live { agg, .. } = &mut self.state else {
                    return;
                };
                let u = match input {
                    LiveInput::Bar(b) => agg.push_bar(&b),
                    LiveInput::Tick(t, p, s) => agg.push_tick(t, p, s),
                };
                self.merge(u);
            }
        }
    }

    fn on_time(&mut self, t: Timestamp) {
        if let BarsState::Live { agg, .. } = &mut self.state {
            let u = agg.on_time(t);
            if u.closed_any() {
                self.merge(u);
            }
        }
    }

    fn abort(&self) {
        if let BarsState::Seeding { task, .. } = &self.state {
            task.abort();
        }
    }
}

enum Sub {
    /// A quote subscription.
    Quotes,
    Bars(Box<BarsSub>),
}

/// Account kind from the account ids TWS reports: paper accounts start with `D`.
pub fn trading_mode(accounts: &[String]) -> TradingMode {
    let ids: Vec<&str> = accounts
        .iter()
        .map(|a| a.trim())
        .filter(|a| !a.is_empty())
        .collect();
    if ids.is_empty() {
        TradingMode::Unknown
    } else if ids.iter().all(|a| a.starts_with(['D', 'd'])) {
        TradingMode::Paper
    } else {
        TradingMode::Live
    }
}

/// The engine.
pub struct Engine {
    connector: Arc<dyn Connector>,
    options: EngineOptions,
    conn: Conn,
    /// Connection generation (connect attempts and sessions).
    conn_epoch: u64,
    /// Data generation (see [`Session::epoch`]).
    data_epoch: u64,
    preference: MarketDataType,
    registry: SubscriptionRegistry<(RequestId, DataKind), LineKey, ()>,
    lines: HashMap<LineKey, Line>,
    /// Line keys by line id (shared, so per-message lookups copy no key).
    line_ids: HashMap<u64, Arc<LineKey>>,
    next_line: u64,
    subs: HashMap<RequestId, Sub>,
    histories: HashMap<RequestId, JoinHandle<()>>,
    searches: VecDeque<(RequestId, String)>,
    search_task: Option<(RequestId, JoinHandle<()>)>,
    search_after: Option<Instant>,
    last_connect_error: Option<String>,
    tx: mpsc::Sender<Internal>,
    rx: mpsc::Receiver<Internal>,
    out: Vec<Event>,
}

impl Engine {
    pub fn new(connector: Arc<dyn Connector>, options: EngineOptions) -> Self {
        let (tx, rx) = mpsc::channel(INTERNAL_CAPACITY);
        Self {
            connector,
            registry: SubscriptionRegistry::new(options.line_limit),
            options,
            conn: Conn::Idle,
            conn_epoch: 0,
            data_epoch: 0,
            preference: MarketDataType::RealTime,
            lines: HashMap::new(),
            line_ids: HashMap::new(),
            next_line: 1,
            subs: HashMap::new(),
            histories: HashMap::new(),
            searches: VecDeque::new(),
            search_task: None,
            search_after: None,
            last_connect_error: None,
            tx,
            rx,
            out: Vec::new(),
        }
    }

    fn now(&self) -> Timestamp {
        (self.options.clock)()
    }

    /// Runs until `Shutdown`, the command channel closes or the UI is gone.
    pub async fn run(mut self, mut ctx: BackendContext) {
        let mut flush = tokio::time::interval(self.options.flush_interval);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut health = tokio::time::interval(self.options.health_interval);
        health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let deadline = self.next_deadline();
            tokio::select! {
                cmd = ctx.commands.recv() => match cmd {
                    None | Some(Command::Shutdown) => break,
                    Some(cmd) => self.handle_command(cmd),
                },
                Some(msg) = self.rx.recv() => self.handle_internal(msg),
                _ = flush.tick() => self.flush(),
                _ = health.tick() => self.check_health(),
                () = sleep_until(deadline) => self.on_deadline(),
            }
            if send_all(&ctx.events, &mut self.out).await.is_err() {
                break;
            }
        }
        self.drop_data();
        match std::mem::replace(&mut self.conn, Conn::Idle) {
            Conn::Up {
                session, watcher, ..
            } => {
                watcher.abort();
                session.api.disconnect().await;
            }
            Conn::Connecting { task, .. } => task.abort(),
            Conn::Idle | Conn::Waiting { .. } => {}
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let wait = match &self.conn {
            Conn::Waiting { until, .. } => Some(*until),
            _ => None,
        };
        let search = if self.search_task.is_none() && !self.searches.is_empty() {
            self.search_after
        } else {
            None
        };
        match (wait, search) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn on_deadline(&mut self) {
        let now = Instant::now();
        if let Conn::Waiting { until, .. } = &self.conn {
            if *until <= now {
                if let Conn::Waiting {
                    config, attempt, ..
                } = std::mem::replace(&mut self.conn, Conn::Idle)
                {
                    self.start_attempt(config, attempt);
                }
            }
        }
        self.start_search();
    }

    // ----- connection ----------------------------------------------------------------------

    fn state(&self) -> ConnectionState {
        match &self.conn {
            Conn::Idle => ConnectionState::Disconnected,
            Conn::Connecting { attempt: 0, .. } => ConnectionState::Connecting,
            Conn::Connecting { attempt, .. } | Conn::Waiting { attempt, .. } => {
                ConnectionState::Reconnecting { attempt: *attempt }
            }
            Conn::Up {
                server_version,
                link_lost: true,
                ..
            } => ConnectionState::LinkLost {
                server_version: *server_version,
            },
            Conn::Up { server_version, .. } => ConnectionState::Connected {
                server_version: *server_version,
                backend: BackendKind::Tws,
            },
        }
    }

    fn config(&self) -> Option<&ConnectionConfig> {
        match &self.conn {
            Conn::Idle => None,
            Conn::Connecting { config, .. }
            | Conn::Waiting { config, .. }
            | Conn::Up { config, .. } => Some(config),
        }
    }

    /// The session, if data can be requested.
    fn session(&self) -> Option<Arc<Session>> {
        match &self.conn {
            Conn::Up {
                session,
                link_lost: false,
                ..
            } => Some(session.clone()),
            _ => None,
        }
    }

    fn emit(&mut self, e: Event) {
        self.out.push(e);
    }

    fn emit_state(&mut self) {
        let s = self.state();
        self.emit(Event::Connection(s));
    }

    fn emit_usage(&mut self) {
        let u = self.registry.usage();
        self.emit(Event::LineUsage(u));
    }

    fn connect(&mut self, config: ConnectionConfig) {
        if let Err(e) = config.validate() {
            self.emit(Event::Error {
                req_id: None,
                error: BackendError::Connection(format!("invalid connection settings: {e}")),
            });
            if matches!(self.conn, Conn::Idle) {
                self.emit_state();
            }
            return;
        }
        if self.config() == Some(&config) {
            match &self.conn {
                Conn::Waiting { attempt, .. } => {
                    // "Connect" while waiting for the next attempt: try now.
                    let attempt = *attempt;
                    self.conn = Conn::Idle;
                    self.start_attempt(config, attempt);
                }
                Conn::Up { session, .. } => {
                    let mode = trading_mode(&session.api.managed_accounts());
                    self.emit_state();
                    self.emit(Event::TradingMode(mode));
                    self.emit_usage();
                }
                _ => self.emit_state(),
            }
            return;
        }
        // New or changed settings: start over.
        self.drop_data();
        self.close_connection();
        self.last_connect_error = None;
        self.start_attempt(config, 0);
        self.emit_usage();
    }

    fn start_attempt(&mut self, config: ConnectionConfig, attempt: u32) {
        self.conn_epoch += 1;
        let conn = self.conn_epoch;
        let connector = self.connector.clone();
        let tx = self.tx.clone();
        let timeout = self.options.connect_timeout;
        tracing::info!(
            "connecting to TWS at {} (attempt {attempt})",
            config.address()
        );
        let cfg = config.clone();
        let task = tokio::spawn(async move {
            let result = tokio::time::timeout(timeout, connector.connect(&cfg))
                .await
                .unwrap_or(Err(TwsError::Timeout));
            let _ = tx.send(Internal::Connected { conn, result }).await;
        });
        self.conn = Conn::Connecting {
            config,
            attempt,
            task,
        };
        self.emit_state();
    }

    /// Ends the connection (or attempt) without reporting; the caller sets the new state.
    fn close_connection(&mut self) {
        self.conn_epoch += 1;
        match std::mem::replace(&mut self.conn, Conn::Idle) {
            Conn::Connecting { task, .. } => task.abort(),
            Conn::Up {
                session, watcher, ..
            } => {
                watcher.abort();
                let api = session.api.clone();
                tokio::spawn(async move { api.disconnect().await });
            }
            Conn::Idle | Conn::Waiting { .. } => {}
        }
    }

    fn disconnect(&mut self) {
        self.drop_data();
        self.close_connection();
        self.last_connect_error = None;
        self.emit_state();
        self.emit_usage();
    }

    /// Schedules the next attempt after a failure (or a lost connection).
    fn retry_later(&mut self, config: ConnectionConfig, attempt: u32, error: String) {
        let attempt = attempt.max(1);
        let until = Instant::now() + backoff(attempt);
        self.conn = Conn::Waiting {
            config,
            attempt,
            until,
        };
        self.emit_state();
        if self.last_connect_error.as_deref() != Some(error.as_str()) {
            tracing::warn!("{error}");
            self.emit(Event::Error {
                req_id: None,
                error: BackendError::Connection(error.clone()),
            });
            self.last_connect_error = Some(error);
        }
    }

    fn on_connected(&mut self, conn: u64, result: Result<Arc<dyn TwsApi>, TwsError>) {
        if conn != self.conn_epoch {
            if let Ok(api) = result {
                tokio::spawn(async move { api.disconnect().await });
            }
            return;
        }
        let Conn::Connecting {
            config, attempt, ..
        } = std::mem::replace(&mut self.conn, Conn::Idle)
        else {
            return;
        };
        let api = match result {
            Ok(api) => api,
            Err(e) => {
                let message = connect_message(&e, &config);
                if is_retryable(&e) {
                    self.retry_later(config, attempt.saturating_add(1), message);
                } else {
                    tracing::error!("{message}");
                    self.emit_state();
                    self.emit(Event::Error {
                        req_id: None,
                        error: BackendError::Connection(message),
                    });
                }
                return;
            }
        };
        let server_version = api.server_version();
        if server_version < MIN_SERVER_VERSION {
            tokio::spawn(async move { api.disconnect().await });
            let message = server_version_message(server_version);
            tracing::error!("{message}");
            self.emit_state();
            self.emit(Event::Error {
                req_id: None,
                error: BackendError::Connection(message),
            });
            return;
        }
        let accounts = api.managed_accounts();
        let mode = trading_mode(&accounts);
        tracing::info!(
            "connected to TWS at {}: server version {server_version}, {} account(s), {mode:?}",
            config.address(),
            accounts.len()
        );
        self.data_epoch += 1;
        let session = Arc::new(Session::new(
            api.clone(),
            self.data_epoch,
            self.options.clone(),
        ));
        let watcher = {
            let tx = self.tx.clone();
            let mut notices = api.notices();
            tokio::spawn(async move {
                while let Some(notice) = notices.next().await {
                    if tx.send(Internal::Notice { conn, notice }).await.is_err() {
                        return;
                    }
                }
                let _ = tx.send(Internal::NoticesEnded { conn }).await;
            })
        };
        self.conn = Conn::Up {
            config,
            session,
            server_version,
            link_lost: false,
            watcher,
        };
        self.last_connect_error = None;
        self.emit_state();
        self.emit(Event::TradingMode(mode));
        self.emit_usage();
    }

    /// The socket to TWS is gone: drop everything and reconnect.
    fn connection_lost(&mut self) {
        let Some(config) = self.config().cloned() else {
            return;
        };
        if !matches!(self.conn, Conn::Up { .. }) {
            return;
        }
        tracing::warn!("connection to TWS lost");
        self.drop_data();
        self.close_connection();
        self.last_connect_error = None;
        self.retry_later(
            config,
            1,
            "The connection to TWS was lost; reconnecting.".to_owned(),
        );
        self.emit_usage();
    }

    fn check_health(&mut self) {
        if let Conn::Up { session, .. } = &self.conn {
            if !session.api.is_connected() {
                self.connection_lost();
            }
        }
    }

    fn set_link_lost(&mut self, lost: bool) {
        let Conn::Up { link_lost, .. } = &mut self.conn else {
            return;
        };
        if *link_lost == lost {
            return;
        }
        *link_lost = lost;
        if lost {
            tracing::warn!("TWS lost its connection to IB");
            self.drop_data();
            self.emit_state();
            self.emit_usage();
            self.emit(Event::Error {
                req_id: None,
                error: BackendError::Connection(
                    "TWS lost its connection to IB's servers; waiting for it to reconnect.".into(),
                ),
            });
        } else {
            tracing::info!("TWS reconnected to IB");
            // A fresh session for the data workers (caches may hold pre-outage state).
            if let Conn::Up { session, .. } = &mut self.conn {
                self.data_epoch += 1;
                *session = Arc::new(Session::new(
                    session.api.clone(),
                    self.data_epoch,
                    self.options.clone(),
                ));
            }
            self.emit_state();
        }
    }

    fn on_notice(&mut self, conn: u64, notice: GlobalNotice) {
        if conn != self.conn_epoch {
            return;
        }
        let notice = match notice {
            GlobalNotice::Notice(n) => n,
            GlobalNotice::Gap => {
                tracing::debug!("TWS notices were dropped");
                return;
            }
        };
        tracing::debug!("TWS notice {}: {}", notice.code, notice.message);
        match connectivity(notice.code) {
            Some(Connectivity::LinkLost) => self.set_link_lost(true),
            Some(Connectivity::LinkRestored) => self.set_link_lost(false),
            None => match global_action(&notice) {
                GlobalAction::Log => {}
                GlobalAction::Report(error) => self.emit(Event::Error {
                    req_id: None,
                    error,
                }),
            },
        }
    }

    // ----- commands -------------------------------------------------------------------------

    fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::Connect(config) => self.connect(config),
            Command::Disconnect => self.disconnect(),
            Command::Shutdown => {}
            Command::SetMarketDataType(t) => {
                // Applies to lines opened from now on (TWS's type is per request).
                self.preference = t;
            }
            Command::SearchContracts { req_id, pattern } => self.search(req_id, pattern),
            Command::RequestHistory { req_id, request } => self.request_history(req_id, request),
            Command::CancelHistory { req_id } => {
                if let Some(task) = self.histories.remove(&req_id) {
                    task.abort();
                }
            }
            Command::SubscribeQuotes { req_id, contract } => {
                self.subscribe(req_id, contract, None);
            }
            Command::SubscribeBars {
                req_id,
                contract,
                timeframe,
                regular_hours_only,
            } => self.subscribe(req_id, contract, Some((timeframe, regular_hours_only))),
            Command::UnsubscribeQuotes { req_id } => self.unsubscribe(req_id, DataKind::Quotes),
            Command::UnsubscribeBars { req_id } => {
                self.unsubscribe(req_id, DataKind::RealTimeBars);
            }
        }
    }

    fn error(&mut self, req_id: RequestId, error: BackendError) {
        self.emit(Event::Error {
            req_id: Some(req_id),
            error,
        });
    }

    fn search(&mut self, req_id: RequestId, pattern: String) {
        if self.session().is_none() {
            return self.error(req_id, BackendError::NotConnected);
        }
        let Some(pattern) = sanitize_pattern(&pattern) else {
            self.emit(Event::ContractSearchResults {
                req_id,
                results: Vec::new(),
            });
            return;
        };
        // A newer search supersedes queued ones the user typed on the way ("A", "AA", "AAP").
        let upper = pattern.to_ascii_uppercase();
        let mut superseded = Vec::new();
        self.searches.retain(|(id, p)| {
            let p = p.to_ascii_uppercase();
            let older = upper.starts_with(&p) || p.starts_with(&upper);
            if older {
                superseded.push(*id);
            }
            !older
        });
        for id in superseded {
            self.emit(Event::ContractSearchResults {
                req_id: id,
                results: Vec::new(),
            });
        }
        self.searches.push_back((req_id, pattern));
        self.start_search();
    }

    fn start_search(&mut self) {
        if self.search_task.is_some() || self.search_after.is_some_and(|t| t > Instant::now()) {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        let Some((req_id, pattern)) = self.searches.pop_front() else {
            return;
        };
        let tx = self.tx.clone();
        let epoch = session.epoch;
        let task = tokio::spawn(async move {
            let result = session
                .lookup(
                    session.options.lookup_timeout,
                    session.api.matching_symbols(&pattern),
                )
                .await
                .map(|matches| {
                    let (results, trusted) = search_results(&matches);
                    session.trust(trusted);
                    results
                })
                .map_err(|e| request_error(&e));
            let _ = tx
                .send(Internal::Search {
                    epoch,
                    req_id,
                    result,
                })
                .await;
        });
        self.search_task = Some((req_id, task));
    }

    fn validate(&mut self, req_id: RequestId, contract: &ContractRef) -> bool {
        match contract.validate() {
            Ok(()) => true,
            Err(e) => {
                self.error(req_id, BackendError::InvalidRequest(e.to_string()));
                false
            }
        }
    }

    fn request_history(&mut self, req_id: RequestId, request: HistoryRequest) {
        let Some(session) = self.session() else {
            return self.error(req_id, BackendError::NotConnected);
        };
        if self.histories.contains_key(&req_id) {
            return self.error(req_id, BackendError::DuplicateRequestId);
        }
        if !self.validate(req_id, &request.contract) {
            return;
        }
        let tx = self.tx.clone();
        let epoch = session.epoch;
        let task = tokio::spawn(async move {
            let result = async {
                let resolved = session.resolve(&request.contract).await?;
                let (bars, start, end) = session.history(&request, &resolved).await?;
                Ok(HistoryDone {
                    details: resolved.details,
                    timeframe: request.timeframe,
                    bars,
                    start,
                    end,
                })
            }
            .await;
            let _ = tx
                .send(Internal::History {
                    epoch,
                    req_id,
                    result,
                })
                .await;
        });
        self.histories.insert(req_id, task);
    }

    fn subscribe(
        &mut self,
        req_id: RequestId,
        contract: ContractRef,
        bars: Option<(Timeframe, bool)>,
    ) {
        let Some(session) = self.session() else {
            return self.error(req_id, BackendError::NotConnected);
        };
        if self.subs.contains_key(&req_id) {
            return self.error(req_id, BackendError::DuplicateRequestId);
        }
        if !self.validate(req_id, &contract) {
            return;
        }
        let kind = if bars.is_some() {
            DataKind::RealTimeBars
        } else {
            DataKind::Quotes
        };
        let key = LineKey {
            contract: line_contract_key(&contract),
            kind,
        };
        match self.registry.subscribe((req_id, kind), key.clone()) {
            Ok(Acquire::NewLine) => {
                self.open_line(&session, key.clone(), contract.clone());
                self.emit_usage();
            }
            Ok(Acquire::Shared { .. }) => {}
            Err(SubscriptionError::LineLimit { limit }) => {
                return self.error(req_id, BackendError::LineLimit { limit });
            }
            Err(_) => return self.error(req_id, BackendError::DuplicateRequestId),
        }
        // Tell the new subscriber what the line already knows.
        if let Some(line) = self.lines.get(&key) {
            let mdt = line.mdt.effective();
            let quote = (kind == DataKind::Quotes && *line.quote.quote() != Default::default())
                .then(|| *line.quote.quote());
            if let Some(t) = mdt {
                self.emit(Event::MarketDataType {
                    req_id,
                    market_data_type: t,
                });
            }
            if let Some(quote) = quote {
                self.emit(Event::Quote { req_id, quote });
            }
        }
        let sub = match bars {
            None => Sub::Quotes,
            Some((timeframe, regular_only)) => {
                let tx = self.tx.clone();
                let epoch = session.epoch;
                let task = tokio::spawn(async move {
                    let result = async {
                        let resolved = session.resolve(&contract).await?;
                        let schedule = resolved.details.schedule.clone();
                        let bars = match session
                            .seed(&contract, &resolved, timeframe, regular_only)
                            .await
                        {
                            Ok(b) => b,
                            Err(e) => {
                                tracing::warn!(
                                    "no history to seed live {timeframe} bars of {}: {e}",
                                    contract.display_name()
                                );
                                Vec::new()
                            }
                        };
                        Ok((schedule, bars))
                    }
                    .await;
                    let _ = tx
                        .send(Internal::Seed {
                            epoch,
                            req_id,
                            result,
                        })
                        .await;
                });
                Sub::Bars(Box::new(BarsSub {
                    key,
                    timeframe,
                    regular_only,
                    state: BarsState::Seeding {
                        buffer: Vec::new(),
                        task,
                    },
                    pending: BarUpdate::default(),
                }))
            }
        };
        self.subs.insert(req_id, sub);
    }

    fn open_line(&mut self, session: &Arc<Session>, key: LineKey, contract: ContractRef) {
        let id = self.next_line;
        self.next_line += 1;
        let worker = LineWorker {
            session: session.clone(),
            tx: self.tx.clone(),
            line: id,
            preference: self.preference,
        };
        let c = contract.clone();
        let task = match key.kind {
            DataKind::Quotes => tokio::spawn(worker.run_quotes(c)),
            DataKind::RealTimeBars => tokio::spawn(worker.run_bars(c, key.contract.clone())),
        };
        let with_size = contract.sec_type != SecType::Index;
        let bars_twin = (key.kind == DataKind::Quotes).then(|| {
            Arc::new(LineKey {
                contract: key.contract.clone(),
                kind: DataKind::RealTimeBars,
            })
        });
        self.lines.insert(
            key.clone(),
            Line {
                id,
                contract,
                task,
                source: None,
                mdt: MdtTracker::new(request_type(self.preference)),
                clock: TradeClock::default(),
                quote: QuoteState::default(),
                dirty: false,
                with_size,
                warned_future: false,
                bars_twin,
            },
        );
        self.line_ids.insert(id, Arc::new(key));
    }

    fn close_line(&mut self, key: &LineKey) {
        if let Some(line) = self.lines.remove(key) {
            line.task.abort();
            self.line_ids.remove(&line.id);
            tracing::debug!("closed {:?} line for {}", key.kind, line.contract);
        }
    }

    fn unsubscribe(&mut self, req_id: RequestId, kind: DataKind) {
        let matches = match self.subs.get(&req_id) {
            Some(Sub::Quotes) => kind == DataKind::Quotes,
            Some(Sub::Bars(_)) => kind == DataKind::RealTimeBars,
            None => false,
        };
        if !matches {
            return self.error(req_id, BackendError::UnknownRequest);
        }
        if let Some(Sub::Bars(b)) = self.subs.remove(&req_id) {
            b.abort();
        }
        match self.registry.unsubscribe(&(req_id, kind)) {
            Ok(Release::LineClosed { key, .. }) => {
                self.close_line(&key);
                self.emit_usage();
            }
            Ok(Release::Shared { .. }) => {}
            Err(_) => self.error(req_id, BackendError::UnknownRequest),
        }
    }

    /// Drops all requests and lines (disconnect, lost connection, TWS lost IB). The UI renews
    /// its requests when the connection is back.
    fn drop_data(&mut self) {
        for (_, task) in self.histories.drain() {
            task.abort();
        }
        if let Some((_, task)) = self.search_task.take() {
            task.abort();
        }
        self.searches.clear();
        self.search_after = None;
        for (_, sub) in self.subs.drain() {
            if let Sub::Bars(b) = sub {
                b.abort();
            }
        }
        for (_, line) in self.lines.drain() {
            line.task.abort();
        }
        self.line_ids.clear();
        self.registry.clear();
        self.data_epoch += 1;
    }

    // ----- worker results -------------------------------------------------------------------

    fn handle_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Connected { conn, result } => self.on_connected(conn, result),
            Internal::Notice { conn, notice } => self.on_notice(conn, notice),
            Internal::NoticesEnded { conn } => {
                if conn == self.conn_epoch {
                    self.check_health();
                }
            }
            Internal::Search {
                epoch,
                req_id,
                result,
            } => {
                if epoch != self.data_epoch_of_session() {
                    return;
                }
                self.search_task = None;
                self.search_after = Some(Instant::now() + self.options.search_spacing);
                match result {
                    Ok(results) => self.emit(Event::ContractSearchResults { req_id, results }),
                    Err(e) => self.error(req_id, e),
                }
            }
            Internal::History {
                epoch,
                req_id,
                result,
            } => {
                if epoch != self.data_epoch_of_session() || self.histories.remove(&req_id).is_none()
                {
                    return;
                }
                match result {
                    Ok(done) => {
                        self.emit(Event::ContractDetails(done.details));
                        self.emit(Event::HistoricalBars {
                            req_id,
                            timeframe: done.timeframe,
                            bars: done.bars,
                            start: done.start,
                            end: done.end,
                        });
                    }
                    Err(e) => self.error(req_id, e),
                }
            }
            Internal::Seed {
                epoch,
                req_id,
                result,
            } => {
                if epoch == self.data_epoch_of_session() {
                    self.on_seed(req_id, result);
                }
            }
            Internal::Line { epoch, line, msg } => {
                if epoch == self.data_epoch_of_session() {
                    self.on_line(line, msg);
                }
            }
        }
    }

    /// The data epoch of the current session (`u64::MAX` without one: nothing matches).
    fn data_epoch_of_session(&self) -> u64 {
        match &self.conn {
            Conn::Up { session, .. } if session.epoch == self.data_epoch => session.epoch,
            _ => u64::MAX,
        }
    }

    fn on_seed(
        &mut self,
        req_id: RequestId,
        result: Result<(Arc<SessionSchedule>, Vec<Bar>), BackendError>,
    ) {
        let (schedule, seed_bars) = match result {
            Ok(r) => r,
            Err(e) => {
                if matches!(self.subs.get(&req_id), Some(Sub::Bars(_))) {
                    self.unsubscribe(req_id, DataKind::RealTimeBars);
                    self.error(req_id, e);
                }
                return;
            }
        };
        let now = self.now();
        let Some(Sub::Bars(sub)) = self.subs.get_mut(&req_id) else {
            return;
        };
        let BarsState::Seeding { buffer, .. } = &mut sub.state else {
            return;
        };
        let buffer = std::mem::take(buffer);
        let agg = BarAggregator::new(schedule, sub.timeframe, sub.mode());
        sub.state = BarsState::Live {
            agg: Box::new(agg),
            seed: seed_bars.last().copied(),
        };
        let data_now = self.lines.get(&sub.key).and_then(|l| l.data_now(now));
        if buffer.is_empty() {
            if let Some(t) = data_now {
                sub.apply_seed(t);
            }
        }
        for input in buffer {
            sub.feed(input);
        }
    }

    fn subscribers(&self, key: &LineKey) -> Vec<RequestId> {
        self.registry
            .subscribers(key)
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    fn feed_bars(&mut self, key: &LineKey, input: LiveInput) {
        for id in self.subscribers(key) {
            if let Some(Sub::Bars(b)) = self.subs.get_mut(&id) {
                b.feed(input);
            }
        }
    }

    fn emit_mdt(&mut self, key: &LineKey, t: MarketDataType) {
        for req_id in self.subscribers(key) {
            self.emit(Event::MarketDataType {
                req_id,
                market_data_type: t,
            });
        }
    }

    fn on_line(&mut self, id: u64, msg: LineMsg) {
        let Some(key) = self.line_ids.get(&id).cloned() else {
            return;
        };
        let now = self.now();
        match msg {
            LineMsg::Opened { source, requested } => {
                let Some(line) = self.lines.get_mut(&key) else {
                    return;
                };
                line.source = Some(source);
                line.mdt = MdtTracker::new(requested);
                line.clock = TradeClock::default();
                let changed = match source {
                    Source::RtBars => line.mdt.on_type(MarketDataType::RealTime),
                    Source::Ticks => None,
                };
                tracing::debug!(
                    "{:?} line for {} opened from {source:?}",
                    key.kind,
                    line.contract
                );
                if let Some(t) = changed {
                    self.emit_mdt(&key, t);
                }
            }
            LineMsg::Bar(bar) => {
                let Some(line) = self.lines.get_mut(&key) else {
                    return;
                };
                if is_far_future(bar.time, now) {
                    if !line.warned_future {
                        line.warned_future = true;
                        tracing::warn!(
                            "ignoring live bars from the future for {} ({})",
                            line.contract,
                            bar.time
                        );
                    }
                    return;
                }
                self.feed_bars(&key, LiveInput::Bar(bar));
            }
            LineMsg::Tick(tick) => self.on_tick(&key, tick, now),
            LineMsg::Notice(n) => {
                let Some(line) = self.lines.get_mut(&key) else {
                    return;
                };
                tracing::debug!("{} notice {}: {}", line.contract, n.code, n.message);
                if let Some(t) = line.mdt.on_notice(n.code) {
                    self.emit_mdt(&key, t);
                }
            }
            LineMsg::Gap => {
                tracing::debug!("{:?} line {} fell behind", key.kind, id);
            }
            LineMsg::Failed(error) => self.fail_line(&key, error),
            LineMsg::Lost => {
                let connected = match &self.conn {
                    Conn::Up { session, .. } => session.api.is_connected(),
                    _ => false,
                };
                if connected {
                    self.fail_line(&key, BackendError::Connection("stream reset by TWS".into()));
                } else {
                    self.connection_lost();
                }
            }
        }
    }

    fn on_tick(&mut self, key: &LineKey, tick: QuoteTick, now: Timestamp) {
        let Some(line) = self.lines.get_mut(key) else {
            return;
        };
        let mdt_change = match tick {
            QuoteTick::MarketDataType(t) => line.mdt.on_type(t),
            QuoteTick::LastTimestamp { time, delayed } => {
                if !is_far_future(time, now) {
                    line.clock.observe(time, now);
                }
                line.mdt.on_data(delayed)
            }
            QuoteTick::Price { delayed, .. } | QuoteTick::Size { delayed, .. } => {
                line.mdt.on_data(delayed)
            }
        };
        if key.kind == DataKind::Quotes && line.quote.apply(&tick) {
            line.dirty = true;
        }
        let traded = trade(&tick, line.with_size);
        let data_now = line.data_now(now);
        let effective = line.mdt.effective();
        let source = line.source;
        let bars_twin = line.bars_twin.clone();
        if let Some(t) = mdt_change {
            self.emit_mdt(key, t);
        }
        let Some((price, size)) = traded else {
            return;
        };
        match key.kind {
            DataKind::RealTimeBars if source == Some(Source::Ticks) => {
                if let Some(t) = data_now {
                    self.feed_bars(key, LiveInput::Tick(t, price, size));
                }
            }
            DataKind::Quotes if effective == Some(MarketDataType::RealTime) => {
                // Real-time trades update charts on the same contract between 5-second bars
                // (provisionally, without volume: the 5-second bar replaces them).
                let Some(bars_key) = bars_twin else {
                    return;
                };
                if self
                    .lines
                    .get(&*bars_key)
                    .is_some_and(|l| l.source == Some(Source::RtBars))
                {
                    self.feed_bars(&bars_key, LiveInput::Tick(now, price, 0.0));
                }
            }
            _ => {}
        }
    }

    fn fail_line(&mut self, key: &LineKey, error: BackendError) {
        let Some(line) = self.lines.get(key) else {
            return;
        };
        tracing::warn!("{:?} line for {} failed: {error}", key.kind, line.contract);
        let subs = self.registry.remove_line(key);
        self.close_line(key);
        for (req_id, _) in subs {
            if let Some(Sub::Bars(b)) = self.subs.remove(&req_id) {
                b.abort();
            } else {
                self.subs.remove(&req_id);
            }
            self.error(req_id, error.clone());
        }
        self.emit_usage();
    }

    // ----- periodic -------------------------------------------------------------------------

    /// Sends coalesced quote and bar updates; closes bars whose bucket has ended.
    fn flush(&mut self) {
        let now = self.now();
        let keys: Vec<LineKey> = self.lines.keys().cloned().collect();
        for key in keys {
            let Some(line) = self.lines.get_mut(&key) else {
                continue;
            };
            match key.kind {
                DataKind::Quotes => {
                    if !std::mem::take(&mut line.dirty) {
                        continue;
                    }
                    let quote = *line.quote.quote();
                    for req_id in self.subscribers(&key) {
                        self.emit(Event::Quote { req_id, quote });
                    }
                }
                DataKind::RealTimeBars => {
                    let close_at = line
                        .data_now(now)
                        .and_then(|t| t.checked_sub(line.grace()).ok());
                    for req_id in self.subscribers(&key) {
                        let Some(Sub::Bars(b)) = self.subs.get_mut(&req_id) else {
                            continue;
                        };
                        if let Some(t) = close_at {
                            b.on_time(t);
                        }
                        if b.pending.changed || b.pending.closed_any() {
                            let update = std::mem::take(&mut b.pending);
                            self.out.push(Event::Bars { req_id, update });
                        }
                    }
                }
            }
        }
    }
}

/// A market-data line's worker task: resolves the contract, opens the TWS stream(s) and pumps
/// their items to the engine.
struct LineWorker {
    session: Arc<Session>,
    tx: mpsc::Sender<Internal>,
    line: u64,
    preference: MarketDataType,
}

/// How a stream ended.
enum StreamEnd {
    /// The engine is gone.
    Closed,
    /// TWS ended it without error.
    Done,
    Error(TwsError),
}

impl LineWorker {
    async fn send(&self, msg: LineMsg) -> bool {
        self.tx
            .send(Internal::Line {
                epoch: self.session.epoch,
                line: self.line,
                msg,
            })
            .await
            .is_ok()
    }

    async fn pump<T>(
        &self,
        mut stream: ApiStream<T>,
        map: impl Fn(T) -> Option<LineMsg>,
    ) -> StreamEnd {
        while let Some(item) = stream.next().await {
            let msg = match item {
                Ok(StreamEvent::Data(d)) => match map(d) {
                    Some(m) => m,
                    None => continue,
                },
                Ok(StreamEvent::Notice(n)) => LineMsg::Notice(n),
                Ok(StreamEvent::Gap) => LineMsg::Gap,
                Err(e) => return StreamEnd::Error(e),
            };
            if !self.send(msg).await {
                return StreamEnd::Closed;
            }
        }
        StreamEnd::Done
    }

    async fn fail(&self, e: &TwsError) {
        let msg = if e.is_connection_lost() {
            LineMsg::Lost
        } else {
            LineMsg::Failed(request_error(e))
        };
        self.send(msg).await;
    }

    async fn run_quotes(self, contract: ContractRef) {
        let live = if contract.sec_type == SecType::ContinuousFuture {
            match self.session.resolve(&contract).await {
                Ok(r) => r.live,
                Err(e) => {
                    self.send(LineMsg::Failed(e)).await;
                    return;
                }
            }
        } else {
            self.session.tws_contract(&contract)
        };
        self.run_ticks(live).await;
    }

    async fn run_bars(self, contract: ContractRef, key: ContractKey) {
        let resolved = match self.session.resolve(&contract).await {
            Ok(r) => r,
            Err(e) => {
                self.send(LineMsg::Failed(e)).await;
                return;
            }
        };
        let live = resolved.live;
        // Indices have no trades to build 5-second TRADES bars from; their value comes as ticks.
        if contract.sec_type != SecType::Index && !self.session.rt_bars_refused(&key) {
            let opened = self.session.api.realtime_bars(&live).await;
            let end = match opened {
                Ok(stream) => {
                    if !self
                        .send(LineMsg::Opened {
                            source: Source::RtBars,
                            requested: MarketDataType::RealTime,
                        })
                        .await
                    {
                        return;
                    }
                    self.pump(stream, rt_bar).await
                }
                Err(e) => StreamEnd::Error(e),
            };
            match end {
                StreamEnd::Closed => return,
                StreamEnd::Done => {
                    self.send(LineMsg::Failed(BackendError::Upstream {
                        code: 0,
                        message: "TWS ended the real-time bars".into(),
                    }))
                    .await;
                    return;
                }
                StreamEnd::Error(e) if e.code().and_then(entitlement).is_some() => {
                    tracing::info!(
                        "no real-time bars for {} ({e}); building bars from market-data ticks",
                        contract.display_name()
                    );
                    lock(&self.session.no_rt_bars).insert(key);
                }
                StreamEnd::Error(e) => {
                    self.fail(&e).await;
                    return;
                }
            }
        }
        self.run_ticks(live).await;
    }

    /// Streams ticks, retrying with delayed data where TWS refuses real-time data.
    async fn run_ticks(self, live: ContractRef) {
        let mut tracker = MdtTracker::new(request_type(self.preference));
        loop {
            let requested = tracker.requested();
            let end = match self.session.api.market_data(&live, requested).await {
                Ok(stream) => {
                    if !self
                        .send(LineMsg::Opened {
                            source: Source::Ticks,
                            requested,
                        })
                        .await
                    {
                        return;
                    }
                    self.pump(stream, |t| Some(LineMsg::Tick(t))).await
                }
                Err(e) => StreamEnd::Error(e),
            };
            match end {
                StreamEnd::Closed => return,
                StreamEnd::Done => {
                    self.send(LineMsg::Failed(BackendError::Upstream {
                        code: 0,
                        message: "TWS ended the market data".into(),
                    }))
                    .await;
                    return;
                }
                StreamEnd::Error(e) => {
                    if let Some(code) = e.code() {
                        if let Fallback::Retry(t) = tracker.on_error(code) {
                            tracing::info!("{} not entitled ({e}); retrying with {t:?}", live);
                            continue;
                        }
                    }
                    self.fail(&e).await;
                    return;
                }
            }
        }
    }
}

/// A 5-second real-time bar as a live input.
fn rt_bar(raw: RawBar) -> Option<LineMsg> {
    let RawBarTime::Time(t) = raw.time else {
        return None;
    };
    let volume = raw
        .volume
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let bar = Bar::new(t, raw.open, raw.high, raw.low, raw.close, volume);
    bar.is_valid().then_some(LineMsg::Bar(bar))
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn send_all(sink: &EventSink, events: &mut Vec<Event>) -> Result<(), BackendError> {
    for e in events.drain(..) {
        sink.send(e).await?;
    }
    Ok(())
}
