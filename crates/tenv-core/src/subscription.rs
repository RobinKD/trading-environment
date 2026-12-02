//! Ref-counted market-data line registry.
//!
//! Several panels subscribing to the same (contract, data kind) share one upstream line. The
//! registry tells the backend when to open the upstream line (first subscriber) and when to close
//! it (last subscriber), and enforces the market-data line limit (IB default: 100).
//!
//! It is backend-agnostic and synchronous; backends own one and consult it from their task.

use std::collections::HashMap;
use std::hash::Hash;

use crate::contract::ContractKey;
use crate::protocol::LineUsage;

/// IB's default number of concurrent market-data lines.
pub const DEFAULT_LINE_LIMIT: usize = 100;

/// Kind of upstream stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DataKind {
    /// Streaming top-of-book quotes/ticks (IB `reqMktData`).
    Quotes,
    /// 5-second real-time bars (IB `reqRealTimeBars`).
    RealTimeBars,
}

/// Identity of an upstream line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LineKey {
    pub contract: ContractKey,
    pub kind: DataKind,
}

/// Errors from the registry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionError {
    #[error("subscriber is already registered")]
    AlreadySubscribed,
    #[error("market-data line limit reached ({limit} lines)")]
    LineLimit { limit: usize },
    #[error("unknown subscriber")]
    UnknownSubscriber,
}

/// Outcome of [`SubscriptionRegistry::subscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquire {
    /// First subscriber: the backend must open the upstream line.
    NewLine,
    /// Joined an existing line; `subscribers` is the new count.
    Shared { subscribers: usize },
}

/// Outcome of [`SubscriptionRegistry::unsubscribe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Release<K, U> {
    /// Last subscriber left: the backend must close the upstream line.
    LineClosed { key: K, upstream: Option<U> },
    /// Other subscribers remain.
    Shared { key: K, remaining: usize },
}

#[derive(Debug, Clone)]
struct Line<S, U> {
    subscribers: Vec<S>,
    upstream: Option<U>,
}

/// Ref-counted registry mapping subscribers `S` to shared lines `K`, with optional per-line
/// upstream state `U` (e.g. an IB request id).
#[derive(Debug, Clone)]
pub struct SubscriptionRegistry<S, K = LineKey, U = ()> {
    limit: usize,
    lines: HashMap<K, Line<S, U>>,
    by_subscriber: HashMap<S, K>,
}

impl<S, K, U> Default for SubscriptionRegistry<S, K, U>
where
    S: Clone + Eq + Hash,
    K: Clone + Eq + Hash,
{
    fn default() -> Self {
        Self::new(DEFAULT_LINE_LIMIT)
    }
}

impl<S, K, U> SubscriptionRegistry<S, K, U>
where
    S: Clone + Eq + Hash,
    K: Clone + Eq + Hash,
{
    /// A registry allowing at most `limit` concurrent lines.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            lines: HashMap::new(),
            by_subscriber: HashMap::new(),
        }
    }

    /// Registers `sub` on line `key`. Opening a new line beyond the limit fails; joining an
    /// existing line always succeeds.
    pub fn subscribe(&mut self, sub: S, key: K) -> Result<Acquire, SubscriptionError> {
        if self.by_subscriber.contains_key(&sub) {
            return Err(SubscriptionError::AlreadySubscribed);
        }
        if let Some(line) = self.lines.get_mut(&key) {
            line.subscribers.push(sub.clone());
            let n = line.subscribers.len();
            self.by_subscriber.insert(sub, key);
            return Ok(Acquire::Shared { subscribers: n });
        }
        if self.lines.len() >= self.limit {
            return Err(SubscriptionError::LineLimit { limit: self.limit });
        }
        self.lines.insert(
            key.clone(),
            Line {
                subscribers: vec![sub.clone()],
                upstream: None,
            },
        );
        self.by_subscriber.insert(sub, key);
        Ok(Acquire::NewLine)
    }

    /// Removes `sub`. Returns whether its line was closed.
    pub fn unsubscribe(&mut self, sub: &S) -> Result<Release<K, U>, SubscriptionError> {
        let key = self
            .by_subscriber
            .remove(sub)
            .ok_or(SubscriptionError::UnknownSubscriber)?;
        let remaining = match self.lines.get_mut(&key) {
            Some(line) => {
                line.subscribers.retain(|s| s != sub);
                line.subscribers.len()
            }
            None => 0,
        };
        if remaining == 0 {
            let upstream = self.lines.remove(&key).and_then(|l| l.upstream);
            Ok(Release::LineClosed { key, upstream })
        } else {
            Ok(Release::Shared { key, remaining })
        }
    }

    /// Attaches upstream state to an open line. Returns `false` if the line does not exist.
    pub fn set_upstream(&mut self, key: &K, upstream: U) -> bool {
        match self.lines.get_mut(key) {
            Some(line) => {
                line.upstream = Some(upstream);
                true
            }
            None => false,
        }
    }

    /// Upstream state of a line.
    pub fn upstream(&self, key: &K) -> Option<&U> {
        self.lines.get(key).and_then(|l| l.upstream.as_ref())
    }

    /// Subscribers of a line (empty if the line is not open).
    pub fn subscribers(&self, key: &K) -> &[S] {
        self.lines
            .get(key)
            .map_or(&[][..], |l| l.subscribers.as_slice())
    }

    /// The line a subscriber is on.
    pub fn key_of(&self, sub: &S) -> Option<&K> {
        self.by_subscriber.get(sub)
    }

    /// Whether a line is open.
    pub fn is_open(&self, key: &K) -> bool {
        self.lines.contains_key(key)
    }

    /// Open lines.
    pub fn lines(&self) -> impl Iterator<Item = &K> {
        self.lines.keys()
    }

    /// Number of open lines.
    pub fn lines_in_use(&self) -> usize {
        self.lines.len()
    }

    /// Number of registered subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.by_subscriber.len()
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Changes the limit. Existing lines are kept even if above the new limit; new lines are
    /// refused until usage drops below it.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    /// Current usage for the status bar.
    pub fn usage(&self) -> LineUsage {
        LineUsage {
            used: self.lines.len(),
            limit: self.limit,
        }
    }

    /// Force-closes a line (e.g. the upstream reported an error) and returns its subscribers.
    pub fn remove_line(&mut self, key: &K) -> Vec<S> {
        match self.lines.remove(key) {
            Some(line) => {
                for s in &line.subscribers {
                    self.by_subscriber.remove(s);
                }
                line.subscribers
            }
            None => Vec::new(),
        }
    }

    /// Removes everything (e.g. on disconnect) and returns the closed lines with their upstream
    /// state.
    pub fn clear(&mut self) -> Vec<(K, Option<U>)> {
        self.by_subscriber.clear();
        self.lines.drain().map(|(k, l)| (k, l.upstream)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Reg = SubscriptionRegistry<u32, &'static str, i32>;

    #[test]
    fn first_subscriber_opens_last_closes() {
        let mut r = Reg::new(10);
        assert_eq!(r.subscribe(1, "AAPL"), Ok(Acquire::NewLine));
        assert_eq!(
            r.subscribe(2, "AAPL"),
            Ok(Acquire::Shared { subscribers: 2 })
        );
        assert_eq!(
            r.subscribe(3, "AAPL"),
            Ok(Acquire::Shared { subscribers: 3 })
        );
        assert_eq!(r.lines_in_use(), 1);
        assert_eq!(r.subscriber_count(), 3);
        assert!(r.set_upstream(&"AAPL", 42));
        assert_eq!(
            r.unsubscribe(&2),
            Ok(Release::Shared {
                key: "AAPL",
                remaining: 2
            })
        );
        assert_eq!(
            r.unsubscribe(&1),
            Ok(Release::Shared {
                key: "AAPL",
                remaining: 1
            })
        );
        assert_eq!(r.subscribers(&"AAPL"), &[3]);
        assert_eq!(
            r.unsubscribe(&3),
            Ok(Release::LineClosed {
                key: "AAPL",
                upstream: Some(42)
            })
        );
        assert_eq!(r.lines_in_use(), 0);
        assert!(!r.is_open(&"AAPL"));
    }

    #[test]
    fn limit_counts_lines_not_subscribers() {
        let mut r = Reg::new(2);
        r.subscribe(1, "A").unwrap();
        r.subscribe(2, "B").unwrap();
        assert_eq!(
            r.subscribe(3, "C"),
            Err(SubscriptionError::LineLimit { limit: 2 })
        );
        // Joining an existing line is still allowed at the limit.
        assert_eq!(r.subscribe(3, "A"), Ok(Acquire::Shared { subscribers: 2 }));
        // A refused subscriber is not registered.
        assert_eq!(r.key_of(&3), Some(&"A"));
        assert_eq!(r.usage(), LineUsage { used: 2, limit: 2 });
        r.unsubscribe(&2).unwrap();
        assert_eq!(r.subscribe(4, "C"), Ok(Acquire::NewLine));
    }

    #[test]
    fn refused_subscription_leaves_no_trace() {
        let mut r = Reg::new(1);
        r.subscribe(1, "A").unwrap();
        assert!(r.subscribe(2, "B").is_err());
        assert_eq!(r.key_of(&2), None);
        assert_eq!(r.subscriber_count(), 1);
        assert_eq!(r.unsubscribe(&2), Err(SubscriptionError::UnknownSubscriber));
    }

    #[test]
    fn duplicate_and_unknown_subscribers() {
        let mut r = Reg::new(10);
        r.subscribe(1, "A").unwrap();
        assert_eq!(
            r.subscribe(1, "B"),
            Err(SubscriptionError::AlreadySubscribed)
        );
        assert_eq!(
            r.subscribe(1, "A"),
            Err(SubscriptionError::AlreadySubscribed)
        );
        assert_eq!(r.unsubscribe(&9), Err(SubscriptionError::UnknownSubscriber));
        r.unsubscribe(&1).unwrap();
        assert_eq!(r.unsubscribe(&1), Err(SubscriptionError::UnknownSubscriber));
        // Subscriber ids can be reused after unsubscribing.
        assert_eq!(r.subscribe(1, "B"), Ok(Acquire::NewLine));
    }

    #[test]
    fn lowering_limit_keeps_existing_lines() {
        let mut r = Reg::new(3);
        for (s, k) in [(1, "A"), (2, "B"), (3, "C")] {
            r.subscribe(s, k).unwrap();
        }
        r.set_limit(1);
        assert_eq!(r.lines_in_use(), 3);
        assert!(r.subscribe(4, "D").is_err());
        r.unsubscribe(&1).unwrap();
        r.unsubscribe(&2).unwrap();
        assert!(r.subscribe(4, "D").is_err()); // still 1 line == limit
        r.unsubscribe(&3).unwrap();
        assert!(r.subscribe(4, "D").is_ok());
    }

    #[test]
    fn zero_limit_refuses_everything() {
        let mut r = Reg::new(0);
        assert_eq!(
            r.subscribe(1, "A"),
            Err(SubscriptionError::LineLimit { limit: 0 })
        );
    }

    #[test]
    fn remove_line_and_clear() {
        let mut r = Reg::new(10);
        r.subscribe(1, "A").unwrap();
        r.subscribe(2, "A").unwrap();
        r.subscribe(3, "B").unwrap();
        r.set_upstream(&"B", 7);
        let mut removed = r.remove_line(&"A");
        removed.sort_unstable();
        assert_eq!(removed, vec![1, 2]);
        assert_eq!(r.key_of(&1), None);
        assert!(r.remove_line(&"A").is_empty());
        assert_eq!(r.clear(), vec![("B", Some(7))]);
        assert_eq!(r.lines_in_use(), 0);
        assert_eq!(r.subscriber_count(), 0);
        assert!(!r.set_upstream(&"B", 1));
    }

    #[test]
    fn line_keys_from_contracts_share_lines() {
        use crate::contract::ContractRef;
        let mut r: SubscriptionRegistry<u32> = SubscriptionRegistry::default();
        assert_eq!(r.limit(), DEFAULT_LINE_LIMIT);
        let k = |sym: &str, kind| LineKey {
            contract: ContractRef::stock(sym, "NASDAQ").key(),
            kind,
        };
        assert_eq!(
            r.subscribe(1, k("AAPL", DataKind::Quotes)),
            Ok(Acquire::NewLine)
        );
        assert_eq!(
            r.subscribe(2, k("aapl", DataKind::Quotes)),
            Ok(Acquire::Shared { subscribers: 2 })
        );
        assert_eq!(
            r.subscribe(3, k("AAPL", DataKind::RealTimeBars)),
            Ok(Acquire::NewLine)
        );
        assert_eq!(r.lines_in_use(), 2);
    }

    #[test]
    fn randomized_invariants() {
        // Deterministic pseudo-random sequence of operations; checks that lines_in_use always
        // equals the number of distinct keys among subscribers.
        let mut r = SubscriptionRegistry::<u32, u32, ()>::new(5);
        let mut model: HashMap<u32, u32> = HashMap::new();
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..5000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let sub = (x % 20) as u32;
            let key = ((x >> 8) % 8) as u32;
            if (x >> 16).is_multiple_of(2) {
                let res = r.subscribe(sub, key);
                let distinct: std::collections::HashSet<_> = model.values().copied().collect();
                match res {
                    Ok(_) => {
                        assert!(!model.contains_key(&sub));
                        assert!(distinct.contains(&key) || distinct.len() < 5);
                        model.insert(sub, key);
                    }
                    Err(SubscriptionError::AlreadySubscribed) => assert!(model.contains_key(&sub)),
                    Err(SubscriptionError::LineLimit { .. }) => {
                        assert!(!distinct.contains(&key) && distinct.len() >= 5)
                    }
                    Err(e) => panic!("unexpected {e:?}"),
                }
            } else {
                let res = r.unsubscribe(&sub);
                match model.remove(&sub) {
                    Some(key) => {
                        let still = model.values().any(|k| *k == key);
                        match res.unwrap() {
                            Release::LineClosed { key: k, .. } => {
                                assert_eq!(k, key);
                                assert!(!still);
                            }
                            Release::Shared { key: k, remaining } => {
                                assert_eq!(k, key);
                                assert!(still);
                                assert_eq!(
                                    remaining,
                                    model.values().filter(|v| **v == key).count()
                                );
                            }
                        }
                    }
                    None => assert_eq!(res, Err(SubscriptionError::UnknownSubscriber)),
                }
            }
            let distinct: std::collections::HashSet<_> = model.values().copied().collect();
            assert_eq!(r.lines_in_use(), distinct.len());
            assert_eq!(r.subscriber_count(), model.len());
        }
    }
}
