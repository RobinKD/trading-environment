//! Backend abstraction and the UI-facing handle.
//!
//! A backend (TWS via `tenv-ib`, or `tenv-mock`) implements [`MarketDataBackend`]: an async task
//! that consumes [`Command`]s and emits [`Event`]s until it receives [`Command::Shutdown`] or the
//! UI side goes away. [`spawn_backend`] runs it on a dedicated thread with its own Tokio runtime
//! and returns a [`BackendHandle`] for the (synchronous) UI thread.
//!
//! After every event sent, the backend calls a wake-up callback ([`WakeFn`]); the app passes
//! `egui::Context::request_repaint` so the UI drains events promptly. This crate does not depend
//! on egui.
//!
//! # Back-pressure
//! Events go through a bounded channel. Coalescable events (quotes, forming-bar updates, see
//! [`Event::is_coalescable`]) are dropped when the channel is full, because a newer one follows;
//! all other events wait for space. The drop count is available via
//! [`BackendHandle::dropped_events`].

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::protocol::{BackendError, Command, Event, RequestId};

/// Wake-up callback invoked after events are sent (e.g. `ctx.request_repaint()`).
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// Default capacity of the event channel.
pub const DEFAULT_EVENT_CAPACITY: usize = 16 * 1024;

/// Sending half of the event channel, owned by the backend task.
#[derive(Clone)]
pub struct EventSink {
    tx: mpsc::Sender<Event>,
    wake: WakeFn,
    dropped: Arc<AtomicU64>,
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSink")
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl EventSink {
    /// Sends an event and wakes the UI. Coalescable events are dropped (and counted) when the
    /// channel is full. Fails with [`BackendError::Closed`] once the UI side is gone; backends
    /// should then stop.
    pub async fn send(&self, event: Event) -> Result<(), BackendError> {
        if event.is_coalescable() {
            match self.tx.try_send(event) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(BackendError::Closed),
            }
        } else {
            self.tx
                .send(event)
                .await
                .map_err(|_| BackendError::Closed)?;
        }
        (self.wake)();
        Ok(())
    }

    /// `true` once the receiving side has been dropped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Number of coalescable events dropped so far.
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// What a backend task receives when started.
#[derive(Debug)]
pub struct BackendContext {
    pub commands: mpsc::UnboundedReceiver<Command>,
    pub events: EventSink,
}

/// A market-data backend: TWS (`tenv-ib`) or the mock (`tenv-mock`).
///
/// `run` is the whole lifetime of the backend. It must return after [`Command::Shutdown`], when
/// the command channel closes, or when [`EventSink::send`] reports [`BackendError::Closed`].
pub trait MarketDataBackend: Send + 'static {
    fn run(self, ctx: BackendContext) -> impl Future<Output = ()> + Send;
}

/// Errors from [`spawn_backend`] and [`BackendHandle::shutdown`].
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("failed to build the Tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
    #[error("failed to spawn the backend thread: {0}")]
    Thread(#[source] std::io::Error),
    #[error("backend thread did not stop within the timeout")]
    ShutdownTimeout,
    #[error("backend thread panicked")]
    Panicked,
}

/// UI-side handle: send commands, drain events without blocking.
pub struct BackendHandle {
    commands: mpsc::UnboundedSender<Command>,
    events: mpsc::Receiver<Event>,
    next_id: AtomicU64,
    dropped: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for BackendHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendHandle")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .field("threaded", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl BackendHandle {
    /// Creates a connected handle/context pair without spawning anything. Used by
    /// [`spawn_backend`] and by tests that run a backend inside their own runtime.
    pub fn in_process(event_capacity: usize, wake: WakeFn) -> (BackendHandle, BackendContext) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::channel(event_capacity.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let handle = BackendHandle {
            commands: cmd_tx,
            events: ev_rx,
            next_id: AtomicU64::new(1),
            dropped: dropped.clone(),
            thread: None,
        };
        let ctx = BackendContext {
            commands: cmd_rx,
            events: EventSink {
                tx: ev_tx,
                wake,
                dropped,
            },
        };
        (handle, ctx)
    }

    /// A fresh request/subscription id.
    pub fn next_request_id(&self) -> RequestId {
        RequestId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends a command. Fails only if the backend has stopped.
    pub fn send(&self, command: Command) -> Result<(), BackendError> {
        self.commands
            .send(command)
            .map_err(|_| BackendError::Closed)
    }

    /// Next pending event, without blocking.
    pub fn try_recv(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Drains up to `max` pending events without blocking (bounding per-frame work).
    pub fn drain(&mut self, max: usize) -> impl Iterator<Item = Event> + '_ {
        std::iter::from_fn(move || self.events.try_recv().ok()).take(max)
    }

    /// Waits for the next event (for async callers and tests). `None` once the backend stopped
    /// and all events were consumed.
    pub async fn recv(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Number of coalescable events the backend dropped because the UI was not draining.
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Sends [`Command::Shutdown`] and waits up to `timeout` for the backend thread to finish.
    /// For in-process handles this only sends the command.
    pub fn shutdown(mut self, timeout: Duration) -> Result<(), SpawnError> {
        let _ = self.commands.send(Command::Shutdown);
        // Pending events are no longer wanted. Closing the channel wakes a backend blocked on a
        // full channel with `BackendError::Closed`, so it can stop instead of waiting forever.
        self.events.close();
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + timeout;
        while !thread.is_finished() {
            if Instant::now() >= deadline {
                return Err(SpawnError::ShutdownTimeout);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        thread.join().map_err(|_| SpawnError::Panicked)
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        // Ask the backend to stop; never block the UI thread here.
        let _ = self.commands.send(Command::Shutdown);
    }
}

/// Spawns `backend` on a dedicated thread (`tenv-backend`) hosting a multi-threaded Tokio
/// runtime, and returns the UI handle.
pub fn spawn_backend<B: MarketDataBackend>(
    backend: B,
    wake: WakeFn,
    event_capacity: usize,
) -> Result<BackendHandle, SpawnError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tenv-backend-rt")
        .enable_all()
        .build()
        .map_err(SpawnError::Runtime)?;
    let (mut handle, ctx) = BackendHandle::in_process(event_capacity, wake);
    let thread = std::thread::Builder::new()
        .name("tenv-backend".into())
        .spawn(move || {
            runtime.block_on(backend.run(ctx));
            // Do not wait for stray tasks a backend may have spawned.
            runtime.shutdown_background();
        })
        .map_err(SpawnError::Thread)?;
    handle.thread = Some(thread);
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ConnectionState, LineUsage};
    use crate::quote::Quote;
    use std::sync::atomic::AtomicUsize;

    /// Echo backend: answers Connect with a Connected event, stops on Shutdown.
    struct Echo;

    impl MarketDataBackend for Echo {
        async fn run(self, mut ctx: BackendContext) {
            while let Some(cmd) = ctx.commands.recv().await {
                let ev = match cmd {
                    Command::Shutdown => break,
                    Command::Connect(_) => Event::Connection(ConnectionState::Connected {
                        server_version: 0,
                        backend: crate::BackendKind::Mock,
                    }),
                    _ => Event::LineUsage(LineUsage { used: 0, limit: 0 }),
                };
                if ctx.events.send(ev).await.is_err() {
                    break;
                }
            }
        }
    }

    fn counter() -> (WakeFn, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        (
            Arc::new(move || {
                m.fetch_add(1, Ordering::Relaxed);
            }),
            n,
        )
    }

    #[test]
    fn spawned_backend_round_trip_and_shutdown() {
        let (wake, wakes) = counter();
        let mut h = spawn_backend(Echo, wake, 16).unwrap();
        h.send(Command::Connect(Default::default())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let ev = loop {
            if let Some(ev) = h.try_recv() {
                break ev;
            }
            assert!(Instant::now() < deadline, "no event");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(matches!(
            ev,
            Event::Connection(ConnectionState::Connected { .. })
        ));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        h.shutdown(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn request_ids_are_unique() {
        let (wake, _) = counter();
        let (h, _ctx) = BackendHandle::in_process(4, wake);
        let a = h.next_request_id();
        let b = h.next_request_id();
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn coalescable_events_are_dropped_when_full() {
        let (wake, wakes) = counter();
        let (mut h, ctx) = BackendHandle::in_process(2, wake);
        let quote = || Event::Quote {
            req_id: RequestId(1),
            quote: Quote::default(),
        };
        for _ in 0..5 {
            ctx.events.send(quote()).await.unwrap();
        }
        assert_eq!(h.dropped_events(), 3);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(h.drain(10).count(), 2);
        // Non-coalescable events wait for space instead of being dropped.
        let sink = ctx.events.clone();
        let task = tokio::spawn(async move {
            for i in 0..4 {
                sink.send(Event::LineUsage(LineUsage { used: i, limit: 9 }))
                    .await
                    .unwrap();
            }
        });
        let mut got = Vec::new();
        while got.len() < 4 {
            if let Some(Event::LineUsage(u)) = h.recv().await {
                got.push(u.used);
            }
        }
        task.await.unwrap();
        assert_eq!(got, vec![0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn send_fails_after_handle_dropped() {
        let (wake, _) = counter();
        let (h, ctx) = BackendHandle::in_process(2, wake);
        drop(h);
        assert!(ctx.events.is_closed());
        assert_eq!(
            ctx.events
                .send(Event::LineUsage(LineUsage { used: 0, limit: 0 }))
                .await,
            Err(BackendError::Closed)
        );
    }

    #[test]
    fn drain_respects_max() {
        let (wake, _) = counter();
        let (mut h, ctx) = BackendHandle::in_process(8, wake);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            for i in 0..5 {
                ctx.events
                    .send(Event::LineUsage(LineUsage { used: i, limit: 0 }))
                    .await
                    .unwrap();
            }
        });
        assert_eq!(h.drain(3).count(), 3);
        assert_eq!(h.drain(10).count(), 2);
        assert!(h.try_recv().is_none());
    }

    /// Answers every command with a burst of non-coalescable events, awaiting each send (the
    /// pattern the mock uses), so it is stuck in `send` while the event channel is full.
    struct Bursty;

    impl MarketDataBackend for Bursty {
        async fn run(self, mut ctx: BackendContext) {
            while let Some(cmd) = ctx.commands.recv().await {
                if cmd == Command::Shutdown {
                    break;
                }
                for i in 0..64 {
                    let ev = Event::LineUsage(LineUsage { used: i, limit: 0 });
                    if ctx.events.send(ev).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    #[test]
    fn shutdown_does_not_wait_for_undrained_events() {
        let (wake, _) = counter();
        let h = spawn_backend(Bursty, wake, 4).unwrap();
        h.send(Command::Connect(Default::default())).unwrap();
        // Let the backend fill the channel and block; the UI never drains it.
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        h.shutdown(Duration::from_secs(2)).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}
