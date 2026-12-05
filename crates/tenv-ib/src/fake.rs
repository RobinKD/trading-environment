//! A scripted fake TWS behind the [`Connector`] / [`TwsApi`] boundary, for engine tests.
//!
//! Tests configure answers in [`FakeState`], push stream items through the recorded feeds and
//! inspect the [`Call`]s the engine made.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use tenv_core::{ConnectionConfig, ContractRef, MarketDataType};
use tokio::sync::mpsc;

use crate::api::{
    ApiFuture, ApiStream, Connector, GlobalNotice, HistoryQuery, Notice, QuoteTick, RawBar,
    RawDetails, RawHistory, StreamEvent, SymbolMatch, TwsApi, TwsError,
};

/// A call the engine made.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Connect(ConnectionConfig),
    Search(String),
    Details(ContractRef),
    History(HistoryQuery),
    RtBars(ContractRef),
    MarketData(ContractRef, MarketDataType),
    Disconnect,
}

pub type Feed<T> = mpsc::UnboundedSender<Result<StreamEvent<T>, TwsError>>;
type HistoryFn = Box<dyn Fn(&HistoryQuery) -> Result<RawHistory, TwsError> + Send>;

pub struct FakeState {
    /// Results of the next connection attempts (`Ok` when empty).
    pub connect_results: VecDeque<Result<(), TwsError>>,
    pub server_version: i32,
    pub accounts: Vec<String>,
    /// Matches per upper-case pattern.
    pub search: HashMap<String, Vec<SymbolMatch>>,
    /// Details rows per symbol (missing: error 200).
    pub details: HashMap<String, Vec<RawDetails>>,
    pub history: HistoryFn,
    pub history_delay: Duration,
    /// Symbols whose real-time bars TWS refuses (error 420).
    pub rt_refused: HashSet<String>,
    /// Symbols whose market data TWS refuses, with the error code.
    pub md_refused: HashMap<String, i32>,
    /// The latest stream of each kind per symbol.
    pub rt_feeds: HashMap<String, Feed<RawBar>>,
    pub md_feeds: HashMap<String, Feed<QuoteTick>>,
    pub calls: Vec<Call>,
    /// The current session's socket is up.
    pub connected: bool,
    /// Id of the current session (each connect starts a new one).
    pub session: u64,
    pub notice_tx: Option<mpsc::UnboundedSender<GlobalNotice>>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            connect_results: VecDeque::new(),
            server_version: 213,
            accounts: vec!["DU1234567".into()],
            search: HashMap::new(),
            details: HashMap::new(),
            history: Box::new(|_| {
                Ok(RawHistory {
                    start: None,
                    end: None,
                    bars: Vec::new(),
                })
            }),
            history_delay: Duration::ZERO,
            rt_refused: HashSet::new(),
            md_refused: HashMap::new(),
            rt_feeds: HashMap::new(),
            md_feeds: HashMap::new(),
            calls: Vec::new(),
            connected: false,
            session: 0,
            notice_tx: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct FakeTws(pub Arc<Mutex<FakeState>>);

impl FakeTws {
    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.0.lock().unwrap()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    /// Sends a global notice to the current session.
    pub fn notice(&self, code: i32, message: &str) {
        if let Some(tx) = &self.state().notice_tx {
            let _ = tx.send(GlobalNotice::Notice(Notice::new(code, message)));
        }
    }

    /// Drops the current session's socket.
    pub fn drop_connection(&self) {
        let mut s = self.state();
        s.connected = false;
        s.notice_tx = None;
    }

    pub fn rt_feed(&self, symbol: &str) -> Feed<RawBar> {
        self.state()
            .rt_feeds
            .get(symbol)
            .cloned()
            .expect("no rt feed")
    }

    pub fn md_feed(&self, symbol: &str) -> Feed<QuoteTick> {
        self.state()
            .md_feeds
            .get(symbol)
            .cloned()
            .expect("no md feed")
    }
}

fn channel_stream<T: Send + 'static>(rx: mpsc::UnboundedReceiver<T>) -> BoxStream<'static, T> {
    futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) }).boxed()
}

impl Connector for FakeTws {
    fn connect(&self, config: &ConnectionConfig) -> ApiFuture<Arc<dyn TwsApi>> {
        let mut s = self.state();
        s.calls.push(Call::Connect(config.clone()));
        let result = s.connect_results.pop_front().unwrap_or(Ok(()));
        let out = result.map(|()| {
            s.connected = true;
            s.session += 1;
            let (tx, rx) = mpsc::unbounded_channel();
            s.notice_tx = Some(tx);
            let api: Arc<dyn TwsApi> = Arc::new(FakeApi {
                tws: self.clone(),
                session: s.session,
                notices: Mutex::new(Some(rx)),
                server_version: s.server_version,
                accounts: s.accounts.clone(),
            });
            api
        });
        async move { out }.boxed()
    }
}

struct FakeApi {
    tws: FakeTws,
    session: u64,
    notices: Mutex<Option<mpsc::UnboundedReceiver<GlobalNotice>>>,
    server_version: i32,
    accounts: Vec<String>,
}

impl TwsApi for FakeApi {
    fn server_version(&self) -> i32 {
        self.server_version
    }

    fn managed_accounts(&self) -> Vec<String> {
        self.accounts.clone()
    }

    fn is_connected(&self) -> bool {
        let s = self.tws.state();
        s.connected && s.session == self.session
    }

    fn notices(&self) -> BoxStream<'static, GlobalNotice> {
        match self.notices.lock().unwrap().take() {
            Some(rx) => channel_stream(rx),
            None => futures::stream::empty().boxed(),
        }
    }

    fn matching_symbols(&self, pattern: &str) -> ApiFuture<Vec<SymbolMatch>> {
        let mut s = self.tws.state();
        s.calls.push(Call::Search(pattern.to_owned()));
        let r = s
            .search
            .get(&pattern.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default();
        async move { Ok(r) }.boxed()
    }

    fn contract_details(&self, contract: &ContractRef) -> ApiFuture<Vec<RawDetails>> {
        let mut s = self.tws.state();
        s.calls.push(Call::Details(contract.clone()));
        let r = s.details.get(&contract.symbol).cloned().ok_or_else(|| {
            TwsError::Notice(Notice::new(
                200,
                "No security definition has been found for the request",
            ))
        });
        async move { r }.boxed()
    }

    fn historical_bars(&self, query: &HistoryQuery) -> ApiFuture<RawHistory> {
        let mut s = self.tws.state();
        s.calls.push(Call::History(query.clone()));
        let r = (s.history)(query);
        let delay = s.history_delay;
        async move {
            tokio::time::sleep(delay).await;
            r
        }
        .boxed()
    }

    fn realtime_bars(&self, contract: &ContractRef) -> ApiFuture<ApiStream<RawBar>> {
        let mut s = self.tws.state();
        s.calls.push(Call::RtBars(contract.clone()));
        let (tx, rx) = mpsc::unbounded_channel();
        if s.rt_refused.contains(&contract.symbol) {
            let _ = tx.send(Err(TwsError::Notice(Notice::new(
                420,
                "Invalid Real-time Query:No market data permissions",
            ))));
        }
        s.rt_feeds.insert(contract.symbol.clone(), tx);
        let stream = channel_stream(rx);
        async move { Ok(stream) }.boxed()
    }

    fn market_data(
        &self,
        contract: &ContractRef,
        mdt: MarketDataType,
    ) -> ApiFuture<ApiStream<QuoteTick>> {
        let mut s = self.tws.state();
        s.calls.push(Call::MarketData(contract.clone(), mdt));
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(code) = s.md_refused.get(&contract.symbol) {
            let _ = tx.send(Err(TwsError::Notice(Notice::new(*code, "not subscribed"))));
        }
        s.md_feeds.insert(contract.symbol.clone(), tx);
        let stream = channel_stream(rx);
        async move { Ok(stream) }.boxed()
    }

    fn disconnect(&self) -> BoxFuture<'static, ()> {
        let mut s = self.tws.state();
        s.calls.push(Call::Disconnect);
        if s.session == self.session {
            s.connected = false;
            s.notice_tx = None;
        }
        async {}.boxed()
    }
}
