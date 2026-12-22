//! KYVELIX-W190A: FetchLater — the deferred-request model.
//!
//! `fetchLater()` (the FetchLater proposal, Chromium 139+) hands the network
//! stack a request that must **not** be sent yet: it sits in a queue until the
//! page's lifecycle reaches the activation point the caller asked for
//! (`pageshow` / `DOMContentLoaded` / `load`), or until the caller activates
//! it explicitly. The point is to keep beacons and other "send it after the
//! page is done" traffic off the critical path — and, just as importantly, to
//! make sure a page that never reaches its activation point never emits the
//! request at all.
//!
//! This module is the net-side half of that feature: the queue, the per-request
//! activation state, the lifecycle hooks, and the handle the caller holds. It
//! deliberately knows nothing about the wire — [`crate::client::Client`] owns
//! the queue and performs the actual send, so an activated request travels the
//! **exact same path** as an ordinary `fetch()` (keep-alive pooling, cookies,
//! the RFC 9111 cache, redirect following, CORB/ORB enforcement, TLS session
//! reuse, the `fp`-molded ClientHello). Nothing here can bypass them.
//!
//! # Shape
//!
//! ```text
//! Client::defer(req) ──► DeferredHandle { queue: Arc<Mutex<DeferredQueue>>, id }
//!                              │
//!                              ├─ handle.activate(client) ──► Client::fetch(req)
//!                              ├─ handle.cancel()           ──► dropped, never sent
//!                              └─ (dropped)                  ──► stays queued
//!
//! Client::on_lifecycle_event(Load)
//!     ├─ fire every registered LifecycleHook (read-only view of the queue)
//!     └─ auto-activate every pending entry whose trigger == Load, FIFO
//! ```
//!
//! The queue is **FIFO per client**: entries leave in the order they were
//! deferred, both for [`Client::activate_all`] and for lifecycle
//! auto-activation. A targeted [`Client::activate`] sends exactly the one
//! request the handle names (the proposal's `activate()` semantics) and leaves
//! the rest of the queue untouched.
//!
//! # Seam
//!
//! `crates/net` sits below the JS seam (readme.md §5.0): no engine types, no
//! `JsValue`, no DOM. The CDP `Fetch`/`Network` layer is what maps a page's
//! `fetchLater()` call onto [`Client::defer`] and a navigation lifecycle
//! notification onto [`Client::on_lifecycle_event`].

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use url::Url;

use crate::error::NetError;
use crate::h1::Request;

/// Default cap on *pending* entries in one client's queue. Chrome's FetchLater
/// quota is per-document and far smaller; this is the engine-side backstop so a
/// page that defers without bound cannot grow the queue without limit.
pub const DEFAULT_MAX_PENDING: usize = 1024;

/// Default cap on how many terminal (activated / cancelled / expired) entries
/// are retained for inspection after the fact. Older ones are trimmed by
/// [`DeferredQueue::sweep`].
pub const DEFAULT_MAX_RETAINED: usize = 1024;

/// A navigation lifecycle event, as observed by the page.
///
/// These are the three activation points the FetchLater proposal names. The
/// engine's navigation layer is what reports them (CDP `Page.lifecycleEvent`
/// today); this crate only models them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleEvent {
    /// `pageshow` — fired on every navigation commit, including a
    /// back/forward-cache restore.
    PageShow,
    /// `DOMContentLoaded`.
    DomContentLoaded,
    /// `load`.
    Load,
}

impl LifecycleEvent {
    /// The DOM event name, for logs and CDP plumbing.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PageShow => "pageshow",
            Self::DomContentLoaded => "DOMContentLoaded",
            Self::Load => "load",
        }
    }

    /// Every event, in firing order.
    pub const ALL: [LifecycleEvent; 3] = [Self::PageShow, Self::DomContentLoaded, Self::Load];
}

impl std::fmt::Display for LifecycleEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When a deferred request is allowed to leave the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivationTrigger {
    /// Only an explicit `activate()`. The request stays queued through every
    /// lifecycle event (this is `activateOn`'s absence).
    Manual,
    /// Released by [`LifecycleEvent::PageShow`].
    PageShow,
    /// Released by [`LifecycleEvent::DomContentLoaded`].
    DomContentLoaded,
    /// Released by [`LifecycleEvent::Load`].
    Load,
}

impl Default for ActivationTrigger {
    fn default() -> Self {
        Self::Manual
    }
}

impl ActivationTrigger {
    /// Does `event` release this trigger?
    ///
    /// [`ActivationTrigger::Manual`] is never released by a lifecycle event —
    /// only an explicit `activate()` sends it.
    pub fn released_by(self, event: LifecycleEvent) -> bool {
        match self {
            Self::Manual => false,
            Self::PageShow => event == LifecycleEvent::PageShow,
            Self::DomContentLoaded => event == LifecycleEvent::DomContentLoaded,
            Self::Load => event == LifecycleEvent::Load,
        }
    }

    /// The lifecycle event this trigger waits for, if any.
    pub fn lifecycle_event(self) -> Option<LifecycleEvent> {
        match self {
            Self::Manual => None,
            Self::PageShow => Some(LifecycleEvent::PageShow),
            Self::DomContentLoaded => Some(LifecycleEvent::DomContentLoaded),
            Self::Load => Some(LifecycleEvent::Load),
        }
    }
}

/// Where a deferred request currently sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeferredState {
    /// Still queued; nothing has been put on the wire.
    Pending,
    /// Handed to the normal fetch path (the response may still have failed —
    /// the state records that it was *sent*, not that it succeeded).
    Activated,
    /// Cancelled before activation; never sent.
    Cancelled,
    /// Its deadline passed before activation; never sent.
    Expired,
}

impl DeferredState {
    /// Is the request still waiting to be sent?
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Was the request put on the wire?
    pub fn was_sent(self) -> bool {
        matches!(self, Self::Activated)
    }
}

/// One queued request plus its activation state.
#[derive(Debug, Clone)]
pub struct DeferredRequest {
    id: u64,
    request: Request,
    trigger: ActivationTrigger,
    state: DeferredState,
    queued_at: Instant,
    timeout: Option<Duration>,
}

impl DeferredRequest {
    /// Queue `request` under `id`, released by `trigger`, expiring after
    /// `timeout` (measured from `queued_at`).
    pub fn new(
        id: u64,
        request: Request,
        trigger: ActivationTrigger,
        timeout: Option<Duration>,
        queued_at: Instant,
    ) -> Self {
        Self {
            id,
            request,
            trigger,
            state: DeferredState::Pending,
            queued_at,
            timeout,
        }
    }

    /// Monotonic id, unique within one client's queue. This is what a
    /// [`DeferredHandle`] carries.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The request that will be sent when this entry is activated.
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// The request's URL (the common thing a caller wants to look at).
    pub fn url(&self) -> &Url {
        &self.request.url
    }

    /// The request's method.
    pub fn method(&self) -> &str {
        &self.request.method
    }

    /// What releases this entry.
    pub fn trigger(&self) -> ActivationTrigger {
        self.trigger
    }

    /// Where the entry sits right now.
    pub fn state(&self) -> DeferredState {
        self.state
    }

    /// When the entry was queued.
    pub fn queued_at(&self) -> Instant {
        self.queued_at
    }

    /// The entry's deadline, if it has one.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// The entry's deadline as an absolute instant, if it has one.
    pub fn deadline(&self) -> Option<Instant> {
        self.timeout.map(|t| self.queued_at + t)
    }

    /// How long the entry has been queued at `now`.
    pub fn age_at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.queued_at)
    }

    /// Is the entry still waiting to be sent?
    pub fn is_pending(&self) -> bool {
        self.state.is_pending()
    }

    /// Has the entry's deadline passed at `now`?
    pub fn is_expired_at(&self, now: Instant) -> bool {
        match self.deadline() {
            Some(deadline) => now >= deadline,
            None => false,
        }
    }

    /// Take the request out of a *pending* entry, moving it to `next`.
    ///
    /// Returns `None` for an entry that already left the pending state, so a
    /// double activation (or activating a cancelled entry) can never send the
    /// same request twice.
    pub fn take_request(&mut self, next: DeferredState) -> Option<Request> {
        if !self.is_pending() {
            return None;
        }
        self.state = next;
        Some(std::mem::replace(
            &mut self.request,
            Request::get(Url::parse("about:blank").expect("about:blank parses")),
        ))
    }
}

/// A callback fired when a navigation lifecycle event reaches the client.
///
/// It runs **before** the queue auto-activates, so it observes the queue as it
/// stood when the event arrived. It gets a shared reference, never `&mut`, so
/// it cannot reorder or drain the queue behind the client's back.
pub type LifecycleHook = Box<dyn Fn(LifecycleEvent, &DeferredQueue) + Send + 'static>;

/// The per-client FIFO queue of deferred requests.
pub struct DeferredQueue {
    next_id: u64,
    /// Insertion-ordered. Pending entries always precede the terminal ones
    /// they were pushed before, which is what makes the FIFO drain trivial.
    entries: Vec<DeferredRequest>,
    hooks: Vec<LifecycleHook>,
    max_pending: usize,
    max_retained: usize,
    default_timeout: Option<Duration>,
}

impl std::fmt::Debug for DeferredQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredQueue")
            .field("pending", &self.pending_len())
            .field("retained", &self.entries.len())
            .field("hooks", &self.hooks.len())
            .finish()
    }
}

impl Default for DeferredQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl DeferredQueue {
    /// An empty queue with the default limits.
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_PENDING, DEFAULT_MAX_RETAINED, None)
    }

    /// An empty queue with explicit limits.
    ///
    /// `max_pending` caps how many entries may be waiting at once;
    /// `max_retained` caps how many terminal entries are kept for inspection;
    /// `default_timeout` is applied to every entry pushed without one
    /// (`None` = never expires).
    pub fn with_limits(
        max_pending: usize,
        max_retained: usize,
        default_timeout: Option<Duration>,
    ) -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
            hooks: Vec::new(),
            max_pending: max_pending.max(1),
            max_retained: max_retained.max(1),
            default_timeout,
        }
    }

    /// How many entries may be waiting at once.
    pub fn max_pending(&self) -> usize {
        self.max_pending
    }

    /// How many terminal entries are retained.
    pub fn max_retained(&self) -> usize {
        self.max_retained
    }

    /// The default timeout applied to entries pushed without one.
    pub fn default_timeout(&self) -> Option<Duration> {
        self.default_timeout
    }

    /// Total entries retained (pending + terminal).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Is the queue completely empty?
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries are still waiting to be sent.
    pub fn pending_len(&self) -> usize {
        self.entries.iter().filter(|e| e.is_pending()).count()
    }

    /// The pending entries, in FIFO (deferral) order.
    pub fn pending(&self) -> impl Iterator<Item = &DeferredRequest> {
        self.entries.iter().filter(|e| e.is_pending())
    }

    /// Every retained entry, in insertion order.
    pub fn entries(&self) -> &[DeferredRequest] {
        &self.entries
    }

    /// Look an entry up by id.
    pub fn get(&self, id: u64) -> Option<&DeferredRequest> {
        self.entries.iter().find(|e| e.id() == id)
    }

    /// How many lifecycle hooks are registered.
    pub fn hook_count(&self) -> usize {
        self.hooks.len()
    }

    /// Register a callback fired on every navigation lifecycle event.
    pub fn register_hook(&mut self, hook: LifecycleHook) {
        self.hooks.push(hook);
    }

    /// Queue a request with the queue's default timeout.
    ///
    /// Returns the new entry's id, or [`NetError::DeferredQueueFull`] when the
    /// pending quota is already used up.
    pub fn push(&mut self, request: Request, trigger: ActivationTrigger) -> Result<u64, NetError> {
        self.push_with(request, trigger, self.default_timeout)
    }

    /// Queue a request with an explicit timeout (`None` = never expires).
    pub fn push_with(
        &mut self,
        request: Request,
        trigger: ActivationTrigger,
        timeout: Option<Duration>,
    ) -> Result<u64, NetError> {
        if self.pending_len() >= self.max_pending {
            return Err(NetError::DeferredQueueFull(self.max_pending));
        }
        let id = self.next_id;
        self.next_id += 1;
        let entry = DeferredRequest::new(id, request, trigger, timeout, Instant::now());
        self.entries.push(entry);
        Ok(id)
    }

    /// Cancel an entry. Returns the request it was holding when the entry was
    /// still pending, `None` otherwise (already sent, already cancelled, or
    /// unknown id).
    pub fn cancel(&mut self, id: u64) -> Option<Request> {
        let entry = self.entries.iter_mut().find(|e| e.id() == id)?;
        entry.take_request(DeferredState::Cancelled)
    }

    /// Take an entry's request for sending, marking it `Activated`.
    ///
    /// `None` when the entry is not pending (already sent, cancelled, expired
    /// or unknown) — the guard that makes activation exactly-once.
    pub fn take(&mut self, id: u64) -> Option<Request> {
        let entry = self.entries.iter_mut().find(|e| e.id() == id)?;
        entry.take_request(DeferredState::Activated)
    }

    /// Take every pending entry released by `event`, in FIFO order.
    pub fn drain_released_by(&mut self, event: LifecycleEvent) -> Vec<(u64, Request)> {
        self.drain_where(|entry| entry.trigger().released_by(event))
    }

    /// Take every pending entry, in FIFO order.
    pub fn drain_all(&mut self) -> Vec<(u64, Request)> {
        self.drain_where(|_| true)
    }

    fn drain_where(
        &mut self,
        mut keep: impl FnMut(&DeferredRequest) -> bool,
    ) -> Vec<(u64, Request)> {
        let mut drained = Vec::new();
        for entry in self.entries.iter_mut() {
            if !entry.is_pending() || !keep(entry) {
                continue;
            }
            if let Some(req) = entry.take_request(DeferredState::Activated) {
                drained.push((entry.id(), req));
            }
        }
        drained
    }

    /// Expire every pending entry whose deadline has passed at `now`, and trim
    /// terminal entries past the retention cap. Returns how many entries were
    /// expired.
    pub fn sweep(&mut self, now: Instant) -> usize {
        let mut expired = 0usize;
        for entry in self.entries.iter_mut() {
            if entry.is_pending() && entry.is_expired_at(now) {
                entry.take_request(DeferredState::Expired);
                expired += 1;
            }
        }
        self.trim_terminal();
        expired
    }

    /// Drop the oldest terminal entries once more than `max_retained` are
    /// retained. Pending entries are never trimmed.
    pub fn trim_terminal(&mut self) {
        let terminal = self.entries.iter().filter(|e| !e.is_pending()).count();
        if terminal <= self.max_retained {
            return;
        }
        let mut to_drop = terminal - self.max_retained;
        self.entries.retain(|entry| {
            if to_drop > 0 && !entry.is_pending() {
                to_drop -= 1;
                return false;
            }
            true
        });
    }

    /// Fire every registered hook, then return the pending entries released by
    /// `event` in FIFO order.
    ///
    /// The hooks run first so a caller can observe (and log) the queue exactly
    /// as it stood when the lifecycle event arrived; auto-activation then
    /// drains it. Nothing is sent from here — the caller owns the transport.
    pub fn release_for(&mut self, event: LifecycleEvent) -> Vec<(u64, Request)> {
        for hook in self.hooks.iter() {
            hook(event, self);
        }
        self.drain_released_by(event)
    }

    /// Fire the hooks without releasing anything (an event that matches no
    /// trigger still notifies observers).
    pub fn notify(&mut self, event: LifecycleEvent) {
        for hook in self.hooks.iter() {
            hook(event, self);
        }
    }

    /// Forget every retained entry. Hooks survive.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// A caller-held token for one queued request.
///
/// Cheap to clone and to stash: it shares the owning client's queue, so
/// [`DeferredHandle::cancel`] works without the client and
/// [`DeferredHandle::activate`] only needs it for the transport.
#[derive(Clone, Debug)]
pub struct DeferredHandle {
    queue: Arc<Mutex<DeferredQueue>>,
    id: u64,
}

impl DeferredHandle {
    pub(crate) fn new(queue: Arc<Mutex<DeferredQueue>>, id: u64) -> Self {
        Self { queue, id }
    }

    /// The entry's id within its client's queue.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The shared queue this handle belongs to.
    pub fn queue(&self) -> &Arc<Mutex<DeferredQueue>> {
        &self.queue
    }

    fn lock(&self) -> MutexGuard<'_, DeferredQueue> {
        // A panicked hook must not make the whole deferred subsystem unusable.
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The entry's current state, or `None` once it has been trimmed away.
    pub fn state(&self) -> Option<DeferredState> {
        self.lock().get(self.id).map(|e| e.state())
    }

    /// Is the entry still waiting to be sent?
    pub fn is_pending(&self) -> bool {
        self.state().map(|s| s.is_pending()).unwrap_or(false)
    }

    /// The queued request, if the entry is still retained.
    pub fn request(&self) -> Option<Request> {
        self.lock().get(self.id).map(|e| e.request().clone())
    }

    /// The queued request's URL, if the entry is still retained.
    pub fn url(&self) -> Option<Url> {
        self.lock().get(self.id).map(|e| e.url().clone())
    }

    /// What releases this entry.
    pub fn trigger(&self) -> Option<ActivationTrigger> {
        self.lock().get(self.id).map(|e| e.trigger())
    }

    /// Remove the entry from the queue without sending it.
    ///
    /// Returns `true` when the entry was still pending (i.e. this call is the
    /// one that cancelled it); `false` when it had already been sent,
    /// cancelled, expired or trimmed.
    pub fn cancel(&self) -> bool {
        self.lock().cancel(self.id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(path: &str) -> Request {
        Request::get(Url::parse(&format!("http://example.com{path}")).unwrap())
    }

    fn queue() -> DeferredQueue {
        DeferredQueue::new()
    }

    #[test]
    fn trigger_released_only_by_its_own_event() {
        assert!(ActivationTrigger::PageShow.released_by(LifecycleEvent::PageShow));
        assert!(!ActivationTrigger::PageShow.released_by(LifecycleEvent::Load));
        assert!(ActivationTrigger::Load.released_by(LifecycleEvent::Load));
        assert!(!ActivationTrigger::Load.released_by(LifecycleEvent::DomContentLoaded));
        // Manual is never released by a lifecycle event.
        for event in LifecycleEvent::ALL {
            assert!(!ActivationTrigger::Manual.released_by(event));
        }
        assert_eq!(ActivationTrigger::Manual.lifecycle_event(), None);
        assert_eq!(
            ActivationTrigger::DomContentLoaded.lifecycle_event(),
            Some(LifecycleEvent::DomContentLoaded)
        );
    }

    #[test]
    fn push_assigns_monotonic_ids_and_keeps_fifo_order() {
        let mut q = queue();
        let a = q.push(req("/a"), ActivationTrigger::Manual).unwrap();
        let b = q.push(req("/b"), ActivationTrigger::Manual).unwrap();
        let c = q.push(req("/c"), ActivationTrigger::Manual).unwrap();
        assert_eq!((a, b, c), (1, 2, 3));
        let order: Vec<String> = q.pending().map(|e| e.url().path().to_string()).collect();
        assert_eq!(order, vec!["/a", "/b", "/c"]);
        assert_eq!(q.pending_len(), 3);
    }

    #[test]
    fn push_is_refused_at_the_pending_quota() {
        let mut q = DeferredQueue::with_limits(2, 8, None);
        assert!(q.push(req("/a"), ActivationTrigger::Manual).is_ok());
        assert!(q.push(req("/b"), ActivationTrigger::Manual).is_ok());
        let err = q.push(req("/c"), ActivationTrigger::Manual).unwrap_err();
        assert!(matches!(err, NetError::DeferredQueueFull(2)));
        assert_eq!(q.pending_len(), 2);
    }

    #[test]
    fn take_is_exactly_once() {
        let mut q = queue();
        let id = q.push(req("/a"), ActivationTrigger::Manual).unwrap();
        let first = q.take(id);
        assert!(first.is_some(), "the first activation sends the request");
        assert!(q.take(id).is_none(), "a second activation sends nothing");
        assert_eq!(q.get(id).map(|e| e.state()), Some(DeferredState::Activated));
        assert_eq!(q.pending_len(), 0);
    }

    #[test]
    fn cancel_removes_a_pending_entry_and_is_idempotent() {
        let mut q = queue();
        let id = q.push(req("/a"), ActivationTrigger::Manual).unwrap();
        assert!(q.cancel(id).is_some(), "the first cancel takes the request");
        assert!(q.cancel(id).is_none(), "the second cancel is a no-op");
        assert_eq!(q.get(id).map(|e| e.state()), Some(DeferredState::Cancelled));
        assert!(q.take(id).is_none(), "a cancelled entry is never sent");
    }

    #[test]
    fn drain_all_is_fifo_and_drain_released_by_filters() {
        let mut q = queue();
        q.push(req("/manual"), ActivationTrigger::Manual).unwrap();
        q.push(req("/dcl"), ActivationTrigger::DomContentLoaded)
            .unwrap();
        q.push(req("/load"), ActivationTrigger::Load).unwrap();
        q.push(req("/pageshow"), ActivationTrigger::PageShow)
            .unwrap();

        let dcl = q.drain_released_by(LifecycleEvent::DomContentLoaded);
        assert_eq!(dcl.len(), 1);
        assert_eq!(dcl[0].1.url.path(), "/dcl");

        let rest = q.drain_all();
        let paths: Vec<&str> = rest.iter().map(|(_, r)| r.url.path()).collect();
        assert_eq!(paths, vec!["/manual", "/load", "/pageshow"]);
        assert_eq!(q.pending_len(), 0);
    }

    #[test]
    fn sweep_expires_only_past_their_deadline() {
        let mut q = DeferredQueue::with_limits(8, 8, None);
        let start = Instant::now();
        q.entries.push(DeferredRequest::new(
            1,
            req("/short"),
            ActivationTrigger::Manual,
            Some(Duration::from_millis(1)),
            start,
        ));
        q.entries.push(DeferredRequest::new(
            2,
            req("/forever"),
            ActivationTrigger::Manual,
            None,
            start,
        ));

        let expired = q.sweep(start + Duration::from_millis(5));
        assert_eq!(expired, 1);
        assert_eq!(q.get(1).map(|e| e.state()), Some(DeferredState::Expired));
        assert_eq!(q.get(2).map(|e| e.state()), Some(DeferredState::Pending));
        assert_eq!(q.pending_len(), 1);
        assert!(q.take(1).is_none(), "an expired entry is never sent");
    }

    #[test]
    fn sweep_trims_terminal_entries_past_the_retention_cap() {
        let mut q = DeferredQueue::with_limits(64, 2, None);
        for i in 0..5 {
            let id = q
                .push(req(&format!("/{i}")), ActivationTrigger::Manual)
                .unwrap();
            q.take(id);
        }
        assert_eq!(q.len(), 5, "nothing trimmed below the cap yet");
        q.trim_terminal();
        assert_eq!(q.len(), 2, "only the retention cap survives");
        // The survivors are the NEWEST terminal entries.
        assert_eq!(q.entries()[0].id(), 4);
        assert_eq!(q.entries()[1].id(), 5);
    }

    #[test]
    fn hooks_fire_before_the_release_and_see_the_pre_activation_queue() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let seen = Arc::new(AtomicUsize::new(0));
        let mut q = queue();
        {
            let seen = Arc::clone(&seen);
            q.register_hook(Box::new(move |event, queue| {
                assert_eq!(event, LifecycleEvent::Load);
                // The hook observes the queue BEFORE auto-activation drains it.
                assert_eq!(queue.pending_len(), 1);
                seen.fetch_add(1, Ordering::SeqCst);
            }));
        }
        q.push(req("/a"), ActivationTrigger::Load).unwrap();
        let released = q.release_for(LifecycleEvent::Load);
        assert_eq!(released.len(), 1);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(q.pending_len(), 0, "the release drained the queue");
    }

    #[test]
    fn notify_fires_hooks_without_releasing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fired = Arc::new(AtomicUsize::new(0));
        let mut q = queue();
        {
            let fired = Arc::clone(&fired);
            q.register_hook(Box::new(move |_, _| {
                fired.fetch_add(1, Ordering::SeqCst);
            }));
        }
        q.push(req("/a"), ActivationTrigger::Manual).unwrap();
        q.notify(LifecycleEvent::PageShow);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(q.pending_len(), 1, "a Manual entry survives every event");
    }

    #[test]
    fn a_handle_cancels_through_the_shared_queue() {
        let shared = Arc::new(Mutex::new(queue()));
        let id = shared
            .lock()
            .unwrap()
            .push(req("/a"), ActivationTrigger::Manual)
            .unwrap();
        let handle = DeferredHandle::new(Arc::clone(&shared), id);
        assert!(handle.is_pending());
        assert_eq!(handle.url().unwrap().path(), "/a");
        assert!(handle.cancel());
        assert!(!handle.is_pending());
        assert!(!handle.cancel(), "the second cancel is a no-op");
        assert_eq!(shared.lock().unwrap().pending_len(), 0);
    }
}
