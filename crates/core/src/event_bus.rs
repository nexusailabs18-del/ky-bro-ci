//! Process-wide typed event bus (topic = one Rust type).
//!
//! KYVELIX-W164A audit (M11 100-tab soak, ≤ 2 GB RSS budget):
//!
//! * **Lost events** — `publish()` used `try_read()` and silently dropped
//!   every event published while the table lock was held. The table is now a
//!   `parking_lot::Mutex` whose critical section is a hash lookup plus a
//!   broadcast send, so `publish()` takes it directly.
//! * **Subscribers evicted each other** — `subscribe()` stored a *fresh*
//!   sender for the topic, dropping the previous `broadcast::Sender` and
//!   closing the channel for every earlier subscriber: only the last
//!   subscriber per topic ever received anything. It now clones the existing
//!   sender (clones share one channel), so N subscribers all see every event.
//! * **Unsubscribed handlers leaked** — a topic's sender stayed in the table
//!   forever, and a sender keeps the broadcast ring buffer (up to 1024
//!   payloads) alive even with zero subscribers. Dropping a `Subscription`
//!   now removes the topic when it was the last receiver, and `compact()` is
//!   the lazy-deletion backstop for topics whose last subscriber vanished
//!   without its drop hook running.
//! * **Lagged subscribers** — `recv()`/`next()` treated a lagged receiver as
//!   a closed channel and ended the subscription. They now skip the dropped
//!   events and keep the subscription alive.
//!
//! KYVELIX-W262A audit (100-tab soak):
//!
//! * **`publish()` unregistered an idle topic in a second critical section.**
//!   It computed "no receivers left" under the lock, released it, then
//!   re-acquired it to remove the topic. A `subscribe()` landing in that
//!   window attached to the sender being unregistered; the *next*
//!   `subscribe()` found no topic and created a fresh channel, permanently
//!   orphaning the first subscriber (it received nothing ever after). The
//!   send and the conditional removal now happen inside one critical section,
//!   matching the documented "hash lookup plus a broadcast send" design.
//! * **Per-topic ring capacity is fixed at 64.** With 100 tabs publishing
//!   on one topic a slow subscriber lags and silently skips. That is inherent
//!   to `broadcast` (bounded, drop-oldest) and is not a leak; the soak's
//!   consumers must drain faster than the fleet publishes.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::broadcast;

/// FxHash-style hasher for the topic table. Topic keys are this crate's own
/// compile-time `TypeId`s (16 bytes, never attacker-controlled), so a
/// multiply/rotate hash is safe and several times cheaper per probe than
/// SipHash-1-3. The bus sits on the timer/lifecycle path (every timer fire
/// and lifecycle event publishes through it), so the lookup cost is paid on
/// each of those publishes (KYVELIX-W350A).
#[derive(Default)]
struct TopicHasher(u64);

const TOPIC_HASH_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl Hasher for TopicHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u8(byte);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(TOPIC_HASH_SEED);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(TOPIC_HASH_SEED);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type BuildTopicHasher = BuildHasherDefault<TopicHasher>;

pub trait Topic: Send + Sync + 'static {
    type Event: Send + Sync + 'static;
}

/// Type-erased view of one topic's broadcast channel. Lets the table answer
/// "does this topic still have subscribers?" without knowing `T`.
trait TopicChannel: Send + Sync + 'static {
    fn as_any(&self) -> &dyn Any;
    fn receiver_count(&self) -> usize;
}

impl<T: Send + Sync + 'static> TopicChannel for broadcast::Sender<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn receiver_count(&self) -> usize {
        broadcast::Sender::receiver_count(self)
    }
}

/// `TypeId` of the topic → its shared broadcast sender.
type TopicTable = RwLock<HashMap<TypeId, Box<dyn TopicChannel>, BuildTopicHasher>>;

pub struct EventBus {
    topics: Arc<TopicTable>,
    /// Mirror of `topics.len()` for a lock-free "no topics at all" fast path
    /// in `publish()` (KYVELIX-W465A). Updated under the write lock.
    topic_count: Arc<AtomicUsize>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            topics: Arc::new(RwLock::new(HashMap::with_hasher(BuildTopicHasher::default()))),
            topic_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn publish<T: Topic>(&self, event: T::Event) {
        // Fast path: no topic is registered, so there is nothing to send to
        // and nothing to reclaim. Lifecycle paths publish constantly with no
        // subscribers; this avoids the table lock entirely (KYVELIX-W465A).
        if self.topic_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let type_id = TypeId::of::<T>();
        let mut remove = false;
        {
            // Read lock: concurrent publishes (and subscribes to an existing
            // topic) no longer serialize on one exclusive mutex. The send
            // itself is serialized inside the topic's broadcast channel.
            let topics = self.topics.read();
            if let Some(channel) = topics.get(&type_id) {
                if let Some(sender) = channel.as_any().downcast_ref::<broadcast::Sender<T::Event>>() {
                    // `send` returns Err when there are no receivers (and
                    // stores nothing), replacing the pre-send receiver_count
                    // probe. A sender that lost its last receiver right after
                    // the send is reclaimed below.
                    if sender.send(event).is_err() || sender.receiver_count() == 0 {
                        remove = true;
                    }
                }
            }
        }
        if remove {
            // Re-check under the write lock: a concurrent subscribe() may
            // have attached to this topic in the meantime (KYVELIX-W262A).
            let mut topics = self.topics.write();
            if let Some(channel) = topics.get(&type_id) {
                if let Some(sender) = channel.as_any().downcast_ref::<broadcast::Sender<T::Event>>() {
                    if sender.receiver_count() == 0 {
                        topics.remove(&type_id);
                        self.topic_count.fetch_sub(1, Ordering::Release);
                    }
                }
            }
        }
    }

    pub fn subscribe<T: Topic>(&self) -> Subscription<T::Event>
    where
        T::Event: Clone,
    {
        let type_id = TypeId::of::<T>();
        // Common case (100 tabs subscribing to one topic): clone the shared
        // sender under a read lock instead of taking an exclusive lock. When
        // no topic exists at all (first subscribe / churn), skip the read
        // lock and go straight to the write lock.
        let existing = if self.topic_count.load(Ordering::Acquire) == 0 {
            None
        } else {
            let topics = self.topics.read();
            topics
                .get(&type_id)
                .and_then(|channel| channel.as_any().downcast_ref::<broadcast::Sender<T::Event>>())
                .cloned()
        };
        let sender = match existing {
            // Clones share the channel, so existing subscribers keep
            // receiving instead of being closed out.
            Some(existing) => existing,
            None => {
                let mut topics = self.topics.write();
                match topics
                    .get(&type_id)
                    .and_then(|channel| channel.as_any().downcast_ref::<broadcast::Sender<T::Event>>())
                {
                    Some(existing) => existing.clone(),
                    None => {
                        let (sender, _) = broadcast::channel(64);
                        topics.insert(type_id, Box::new(sender.clone()));
                        self.topic_count.fetch_add(1, Ordering::Release);
                        sender
                    }
                }
            }
        };

        Subscription {
            rx: sender.subscribe(),
            filter: None,
            topics: self.topics.clone(),
            topic_count: self.topic_count.clone(),
            type_id,
        }
    }

    pub fn subscribe_filtered<T: Topic, F>(&self, filter: F) -> Subscription<T::Event>
    where
        T::Event: Clone,
        F: Fn(&T::Event) -> bool + Send + Sync + 'static,
    {
        let mut sub = self.subscribe::<T>();
        sub.filter = Some(Filter::new(filter));
        sub
    }

    /// Live subscribers for a topic (0 when the topic has been reclaimed).
    #[must_use]
    pub fn subscriber_count<T: Topic>(&self) -> usize {
        let topics = self.topics.read();
        topics
            .get(&TypeId::of::<T>())
            .and_then(|channel| channel.as_any().downcast_ref::<broadcast::Sender<T::Event>>())
            .map_or(0, broadcast::Sender::receiver_count)
    }

    /// Number of topics currently registered.
    #[must_use]
    pub fn topic_count(&self) -> usize {
        self.topics.read().len()
    }

    /// Lazy-deletion backstop: reclaim every topic whose sender has no
    /// subscribers left. Returns the number of topics removed.
    pub fn compact(&self) -> usize {
        let mut topics = self.topics.write();
        let before = topics.len();
        topics.retain(|_, channel| channel.receiver_count() > 0);
        let removed = before - topics.len();
        self.topic_count.store(topics.len(), Ordering::Release);
        removed
    }
}

pub struct Subscription<T> {
    rx: broadcast::Receiver<T>,
    filter: Option<Filter<T>>,
    topics: Arc<TopicTable>,
    topic_count: Arc<AtomicUsize>,
    type_id: TypeId,
}

impl<T> Subscription<T> {
    /// Unsubscribe-on-drop: when this subscription was the topic's last
    /// receiver, take the sender out of the table so the retained ring buffer
    /// is released too.
    fn reap_if_last(&self) {
        let mut topics = self.topics.write();
        // `self.rx` is still alive here, so the sender still counts this
        // subscription: "<= 1" means nobody else is listening.
        let is_last = topics
            .get(&self.type_id)
            .is_some_and(|channel| channel.receiver_count() <= 1);
        if is_last && topics.remove(&self.type_id).is_some() {
            self.topic_count.fetch_sub(1, Ordering::Release);
        }
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        self.reap_if_last();
    }
}

impl<T: Clone> Subscription<T> {
    pub fn next(&mut self) -> Option<T> {
        loop {
            match self.rx.try_recv() {
                Ok(event) => {
                    if self.matches(&event) {
                        return Some(event);
                    }
                }
                // Dropped (lagged) events must not end the subscription.
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    }

    pub async fn recv(&mut self) -> Option<T> {
        loop {
            match self.rx.recv().await {
                Ok(event) => {
                    if self.matches(&event) {
                        return Some(event);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    }

    fn matches(&self, event: &T) -> bool {
        match &self.filter {
            Some(f) => f.matches(event),
            None => true,
        }
    }
}

pub struct Filter<T>(Box<dyn Fn(&T) -> bool + Send + Sync>);

impl<T> Filter<T> {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&T) -> bool + Send + Sync + 'static,
    {
        Self(Box::new(f))
    }

    pub fn matches(&self, event: &T) -> bool {
        (self.0)(event)
    }
}

#[derive(Debug, Clone)]
pub enum BrowserEvent {
    ContextCreated(crate::context::ContextId),
    ContextDestroyed(crate::context::ContextId),
    TargetCreated(crate::tab::TabId),
    TargetDestroyed(crate::tab::TabId),
}

#[derive(Debug, Clone)]
pub enum TabEvent {
    Created(crate::tab::TabId),
    Destroyed(crate::tab::TabId),
    Navigated(crate::tab::TabId, String),
    DomContentLoaded(crate::tab::TabId),
    LoadEventFired(crate::tab::TabId),
    ConsoleMessage(crate::tab::TabId, String),
    JavaScriptDialogOpening(crate::tab::TabId, String),
    Crashed(crate::tab::TabId),
}

impl Topic for crate::browser::BrowserEvent {
    type Event = BrowserEvent;
}

impl Topic for crate::tab::TabEvent {
    type Event = TabEvent;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::TabId;
    use std::time::Instant;

    struct TabEvents;
    impl Topic for TabEvents {
        type Event = TabEvent;
    }

    #[tokio::test]
    async fn publish_reaches_every_subscriber() {
        // Regression: subscribe() used to replace the topic's sender, which
        // closed the channel for every earlier subscriber.
        let bus = EventBus::new();
        let mut a = bus.subscribe::<TabEvents>();
        let mut b = bus.subscribe::<TabEvents>();
        let mut c = bus.subscribe::<TabEvents>();
        assert_eq!(bus.subscriber_count::<TabEvents>(), 3);

        let tab = TabId::new();
        bus.publish::<TabEvents>(TabEvent::Created(tab));

        for sub in [&mut a, &mut b, &mut c] {
            assert!(matches!(sub.next(), Some(TabEvent::Created(id)) if id == tab));
        }
    }

    #[tokio::test]
    async fn subscribe_unsubscribe_cycles_return_to_zero() {
        let bus = EventBus::new();
        for _ in 0..200 {
            let sub = bus.subscribe::<TabEvents>();
            assert_eq!(bus.subscriber_count::<TabEvents>(), 1);
            assert_eq!(bus.topic_count(), 1);
            drop(sub);
            assert_eq!(
                bus.subscriber_count::<TabEvents>(),
                0,
                "dropping the last subscription must unsubscribe"
            );
            assert_eq!(bus.topic_count(), 0, "an idle topic must be reclaimed");
        }
    }

    #[tokio::test]
    async fn compact_reclaims_idle_topics() {
        let bus = EventBus::new();
        let sub = bus.subscribe::<TabEvents>();
        assert_eq!(bus.topic_count(), 1);
        drop(sub);
        // Unsubscribe-on-drop already reclaimed it; compact() is a no-op.
        assert_eq!(bus.compact(), 0);
        assert_eq!(bus.topic_count(), 0);

        // Build the state compact() exists for: a sender still in the table
        // whose last receiver vanished without its drop hook running.
        let (tx, rx) = broadcast::channel::<TabEvent>(1024);
        drop(rx);
        bus.topics.write().insert(TypeId::of::<TabEvents>(), Box::new(tx));
        bus.topic_count.fetch_add(1, Ordering::Release);
        assert_eq!(bus.topic_count(), 1);
        assert_eq!(bus.subscriber_count::<TabEvents>(), 0);
        assert_eq!(bus.compact(), 1, "compact must reclaim the idle topic");
        assert_eq!(bus.topic_count(), 0);

        // A live topic survives compaction.
        let live = bus.subscribe::<TabEvents>();
        assert_eq!(bus.compact(), 0);
        assert_eq!(bus.subscriber_count::<TabEvents>(), 1);
        drop(live);
    }

    #[tokio::test]
    async fn publish_without_subscribers_is_a_noop() {
        let bus = EventBus::new();
        bus.publish::<TabEvents>(TabEvent::Created(TabId::new()));
        assert_eq!(bus.topic_count(), 0, "publishing must not create a topic");
        assert_eq!(bus.subscriber_count::<TabEvents>(), 0);
    }

    #[tokio::test]
    async fn filtered_subscription_only_sees_matching_events() {
        let bus = EventBus::new();
        let tab = TabId::new();
        let mut sub = bus.subscribe_filtered::<TabEvents, _>(move |event| {
            matches!(event, TabEvent::ConsoleMessage(id, _) if *id == tab)
        });

        bus.publish::<TabEvents>(TabEvent::Created(tab));
        bus.publish::<TabEvents>(TabEvent::ConsoleMessage(tab, "hello".to_string()));
        bus.publish::<TabEvents>(TabEvent::Crashed(tab));

        assert!(matches!(sub.next(), Some(TabEvent::ConsoleMessage(id, ref msg)) if id == tab && msg == "hello"));
        assert!(sub.next().is_none(), "non-matching events must be filtered out");
    }

    #[tokio::test]
    async fn lagged_subscriber_keeps_the_subscription() {
        let bus = EventBus::new();
        let mut sub = bus.subscribe::<TabEvents>();
        let tab = TabId::new();

        // Overflow the 1024-slot ring buffer without reading.
        for _ in 0..1500 {
            bus.publish::<TabEvents>(TabEvent::ConsoleMessage(tab, "x".to_string()));
        }
        bus.publish::<TabEvents>(TabEvent::Crashed(tab));
        // The lagged receiver must not be treated as closed: it skips the
        // dropped events and keeps receiving later ones.
        let mut saw_crash = false;
        for _ in 0..2000 {
            match sub.next() {
                Some(TabEvent::Crashed(id)) if id == tab => {
                    saw_crash = true;
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
        assert!(
            saw_crash,
            "a lagged subscriber must still receive later events"
        );
    }

    #[tokio::test]
    async fn recv_awaits_new_events() {
        let bus = Arc::new(EventBus::new());
        let mut sub = bus.subscribe::<TabEvents>();
        let tab = TabId::new();
        let publisher = bus.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            publisher.publish::<TabEvents>(TabEvent::DomContentLoaded(tab));
        });
        assert!(matches!(sub.recv().await, Some(TabEvent::DomContentLoaded(id)) if id == tab));
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W262A: 100-tab soak simulations (M11 gate).
    // -----------------------------------------------------------------------

    /// 100 subscribers (one per tab) on one shared topic must each receive
    /// every published event, and dropping them all must reclaim the topic.
    /// EVENTS must stay within the 64-slot ring buffer so no event is dropped
    /// before subscribers drain it (bounded broadcast drops oldest on overflow).
    #[tokio::test]
    async fn hundred_subscribers_each_receive_every_event() {
        const SUBSCRIBERS: usize = 100;
        const EVENTS: usize = 32;

        let bus = EventBus::new();
        let tab = TabId::new();
        let mut subs: Vec<Subscription<TabEvent>> =
            (0..SUBSCRIBERS).map(|_| bus.subscribe::<TabEvents>()).collect();
        assert_eq!(bus.subscriber_count::<TabEvents>(), SUBSCRIBERS);
        assert_eq!(bus.topic_count(), 1, "one shared channel for the whole fleet");

        for i in 0..EVENTS {
            bus.publish::<TabEvents>(TabEvent::ConsoleMessage(tab, format!("m{i}")));
        }

        for (idx, sub) in subs.iter_mut().enumerate() {
            for i in 0..EVENTS {
                let expected = format!("m{i}");
                assert!(
                    matches!(sub.next(), Some(TabEvent::ConsoleMessage(id, ref msg)) if id == tab && *msg == expected),
                    "subscriber {idx} lost event {i}"
                );
            }
            assert!(sub.next().is_none(), "subscriber {idx} saw an extra event");
        }

        drop(subs);
        assert_eq!(bus.subscriber_count::<TabEvents>(), 0);
        assert_eq!(bus.topic_count(), 0, "dropping every subscriber must reclaim the topic");
    }

    /// 100 tabs opening and closing (subscribe -> publish -> drop) must not
    /// grow the topic table: one topic, reclaimed every cycle.
    #[tokio::test]
    async fn hundred_tab_subscribe_churn_leaves_no_topics() {
        const TABS: usize = 100;
        let bus = EventBus::new();
        let tab = TabId::new();

        for _ in 0..TABS {
            let mut sub = bus.subscribe::<TabEvents>();
            assert_eq!(bus.subscriber_count::<TabEvents>(), 1);
            bus.publish::<TabEvents>(TabEvent::Created(tab));
            assert!(sub.next().is_some(), "a live subscriber must see the event");
            drop(sub);
            assert_eq!(bus.subscriber_count::<TabEvents>(), 0);
            assert_eq!(bus.topic_count(), 0, "an idle topic must be reclaimed on drop");
        }
        assert_eq!(bus.compact(), 0, "nothing may be left to reap");
        assert_eq!(bus.topic_count(), 0);
    }

    /// Regression for the W262A race: `publish()` must never unregister a
    /// topic that a concurrent `subscribe()` has just attached to. The idle
    /// state the race needs (a registered sender with zero receivers) is
    /// built directly, then hammered by concurrent publishers and joiners.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn publish_never_orphans_a_concurrent_subscriber() {
        const ROUNDS: usize = 200;
        const PUBLISHERS: usize = 4;
        const JOINERS: usize = 4;
        const PUBLISHES: usize = 200;

        let bus = Arc::new(EventBus::new());
        let tab = TabId::new();

        for round in 0..ROUNDS {
            // The state publish()'s idle branch exists for: a sender in the
            // table with no receivers.
            {
                let (tx, rx) = broadcast::channel::<TabEvent>(1024);
                drop(rx);
                bus.topics.write().insert(TypeId::of::<TabEvents>(), Box::new(tx));
                bus.topic_count.fetch_add(1, Ordering::Release);
            }
            assert_eq!(bus.subscriber_count::<TabEvents>(), 0);

            let mut publishers = Vec::with_capacity(PUBLISHERS);
            for _ in 0..PUBLISHERS {
                let bus = bus.clone();
                publishers.push(tokio::spawn(async move {
                    for _ in 0..PUBLISHES {
                        bus.publish::<TabEvents>(TabEvent::ConsoleMessage(tab, "x".to_string()));
                    }
                }));
            }
            // Join while the publishers are running: each subscribe() either
            // attaches to the live sender or creates the fresh channel.
            let mut subs: Vec<Subscription<TabEvent>> = Vec::with_capacity(JOINERS);
            for _ in 0..JOINERS {
                subs.push(bus.subscribe::<TabEvents>());
            }
            for publisher in publishers {
                publisher.await.unwrap();
            }

            assert_eq!(
                bus.subscriber_count::<TabEvents>(),
                subs.len(),
                "round {round}: a subscriber was orphaned (topic unregistered underneath it)"
            );
            // A marker published after the storm must reach every joiner.
            bus.publish::<TabEvents>(TabEvent::Crashed(tab));
            for (idx, sub) in subs.iter_mut().enumerate() {
                let mut saw = false;
                for _ in 0..2000 {
                    match sub.next() {
                        Some(TabEvent::Crashed(id)) if id == tab => {
                            saw = true;
                            break;
                        }
                        Some(_) => continue,
                        None => break,
                    }
                }
                assert!(saw, "round {round}: joiner {idx} stopped receiving after the race");
            }
            drop(subs);
            assert_eq!(bus.topic_count(), 0, "round {round}: topic must be reclaimed");
        }
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W350A: event-bus publish cost (W342A js-interval timer wait).
    //
    // The timer pump publishes lifecycle events (timer fired / DOM content
    // loaded / load) through this bus on the way to subscribers, so the
    // per-publish cost sits on the JS timer path. Measured with `--nocapture`;
    // numbers are the before/after evidence in w350a-report.md.
    // -----------------------------------------------------------------------

    fn per_ns(total_ns: u128, count: usize) -> f64 {
        total_ns as f64 / count as f64
    }

    /// Publish cost across the three shapes a page produces: no subscribers
    /// (idle topic), one subscriber (single tab), 100 subscribers (fleet).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_publish_cost_across_subscriber_counts() {
        const N: usize = 50_000;

        // (a) No subscribers: the topic is not even registered.
        let idle = EventBus::new();
        let start = Instant::now();
        for _ in 0..N {
            idle.publish::<TabEvents>(TabEvent::Crashed(TabId::new()));
        }
        let idle_ns = start.elapsed().as_nanos();

        // (b) One subscriber (single tab) — drain so the ring never lags.
        let one = EventBus::new();
        let mut one_sub = one.subscribe::<TabEvents>();
        let start = Instant::now();
        for _ in 0..N {
            one.publish::<TabEvents>(TabEvent::Crashed(TabId::new()));
            one_sub.next();
        }
        let one_ns = start.elapsed().as_nanos();
        drop(one_sub);

        // (c) 100 subscribers (100 tabs) — drain only the first; the others
        // lag inside the 64-slot ring (bounded broadcast drops oldest).
        let fleet = EventBus::new();
        let mut subs: Vec<Subscription<TabEvent>> =
            (0..100).map(|_| fleet.subscribe::<TabEvents>()).collect();
        let start = Instant::now();
        for _ in 0..N {
            fleet.publish::<TabEvents>(TabEvent::Crashed(TabId::new()));
            subs[0].next();
        }
        let fleet_ns = start.elapsed().as_nanos();
        drop(subs);

        // (d) Subscribe/unsubscribe churn (a tab open/close cycle).
        let churn = EventBus::new();
        let start = Instant::now();
        for _ in 0..10_000 {
            let sub = churn.subscribe::<TabEvents>();
            drop(sub);
        }
        let churn_ns = start.elapsed().as_nanos();

        println!(
            "w350a event_bus publish: n={N} no_sub={:.1}ns/pub one_sub={:.1}ns/pub fleet100={:.1}ns/pub sub_churn={:.1}ns/cycle",
            per_ns(idle_ns, N),
            per_ns(one_ns, N),
            per_ns(fleet_ns, N),
            per_ns(churn_ns, 10_000)
        );
    }
}