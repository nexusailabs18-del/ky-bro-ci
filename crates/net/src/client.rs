//! High-level client: redirects, cookies, cache, proxy, TLS, keep-alive pooling.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kyvelix_core::{ProxyServer, ProxyType};
use url::Url;

use crate::alt_svc::{origin_key as alt_origin, AltSvcCache};
use crate::cache::{CacheLookup, HttpCache};
use crate::content_encoding;
use crate::cookies::{self, CookieJar};
use crate::corb;
use crate::dictionary::{self, DictionaryStore};
use crate::dns::{self, DnsCache};
use crate::early_hints::{EarlyHint, MAX_EARLY_HINTS_PER_CONN};
use crate::error::NetError;
use crate::fetch_later::{
    ActivationTrigger, DeferredHandle, DeferredQueue, DeferredRequest, LifecycleEvent,
    LifecycleHook,
};
use crate::fetch_metadata;
use crate::h1::{H1Conn, Io, PoolKey, Request, Response};
use crate::h2::{BatchStreamTiming, H2Conn, H2Profile};
use crate::h3::client::{h3_request_for, H3Outcome};
use crate::h3::pool::{H3Pending, H3Pool};
use crate::h3::quic::QuicConfig;
use crate::headers::Headers;
use crate::lna::{self, AddressClass};
use crate::partition;
use crate::proxy;
use crate::referrer;
use crate::shared_pool::{SharedBatch, SharedH2};
use crate::tls::{TlsConfig, TlsConnector};
use crate::timing::{self, HopTiming, RequestTiming, TimingLog};
use crate::url as urlh;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// HTTP CONNECT / SOCKS5 endpoint, if any (from core's per-context proxy config).
    pub proxy: Option<ProxyServer>,
    /// KYVELIX-W155A: hosts that go DIRECT even when `proxy` is set — the
    /// `no_proxy` / `--proxy-bypass-list` side of proxy configuration.
    ///
    /// Entries follow the usual conventions (see [`proxy::bypass_matches`]):
    /// `example.com` covers its subdomains, `.example.com`/`*.example.com`
    /// spell that out, `<local>` covers loopback and dot-less hosts, `*`
    /// bypasses everything, and `https://example.com` is scheme-scoped.
    ///
    /// Empty by default: a configured proxy is used for every origin, which is
    /// what the pre-W155A behaviour was.
    pub proxy_bypass: Vec<String>,
    pub tls: TlsConfig,
    /// Redirect hops before giving up (Chrome uses 20 in navigation; 10 is safe default).
    pub max_redirects: u32,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    /// Optional DNS pinning: host -> IP address. When set, skips system resolution
    /// for the given hosts and connects directly to the pinned address.
    pub dns_pin: HashMap<String, IpAddr>,
    /// KYVELIX-W98A: honour `Alt-Svc: h3` advertisements and serve those
    /// origins over HTTP/3. Defaults ON when the `quinn-glue` feature is
    /// enabled (the BoringSSL-molded QUIC ClientHello) and OFF otherwise, so
    /// the plain rustls build keeps its previous behaviour byte-for-byte.
    ///
    /// The upgrade is advisory: any QUIC failure falls back to the unchanged
    /// TCP path (see [`Client::fetch_once`]).
    pub h3_enabled: bool,
    /// KYVELIX-W98A: QUIC transport knobs for the H3 path (Chrome 131
    /// transport parameters + the persona that molds the ClientHello). Only
    /// consulted when `h3_enabled` is on and an `Alt-Svc: h3` advertisement
    /// is live; the TCP paths never read it.
    pub quic: QuicConfig,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            proxy: None,
            proxy_bypass: Vec::new(),
            tls: TlsConfig::default(),
            max_redirects: 10,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            dns_pin: HashMap::new(),
            h3_enabled: cfg!(feature = "quinn-glue") && h3_env_on(),
            quic: QuicConfig::default(),
        }
    }
}

/// One hop in a redirect chain (URL + status that sent us onward).
#[derive(Debug, Clone)]
pub struct RedirectInfo {
    pub url: Url,
    pub status: u16,
}

/// KYVELIX-W354A: a body-chunk sink — invoked once per chunk of response body
/// bytes, in wire order, before any response post-processing (decoding, CORB,
/// dictionary learning) runs. The streaming document reader feeds it to the
/// preload scanner (see [`Client::fetch_streaming`]); every non-streaming path
/// passes `&mut |_: &[u8]| {}`.
pub type BodyChunkSink<'a> = &'a mut dyn FnMut(&[u8]);

/// Synchronous fetch client. Cheap to construct; pools connections internally.
///
/// ## KYVELIX-W354A: siblings
///
/// A `Client` is clonable ([`Client::sibling`]), and a clone is NOT an
/// independent client: every piece of state that must survive across the two —
/// the connection pool, the HTTP cache, the compression dictionaries, the
/// `Alt-Svc` cache, the DNS cache, the Early-Hints queue, the FetchLater queue
/// and the stale-while-revalidate backlog — is shared behind one `Arc`, so a
/// sibling's fetches warm exactly the objects the original uses. What is NOT
/// shared is the per-client diagnostic surface (the timing ring) and the cookie
/// jar: the speculative prefetcher attaches the cookies its jobs need to each
/// request before dispatch, so a prefetch is indistinguishable from a fetch the
/// tab itself issued.
///
/// That is what makes the preload scanner's speculative fetches useful rather
/// than merely concurrent: they reuse (and leave warm) the navigation's own
/// connections and cache instead of opening a parallel universe.
pub struct Client {
    config: ClientConfig,
    connector: TlsConnector,
    /// Owned (a sibling gets its own): the jar is per-client state, and the
    /// speculative prefetcher attaches the cookies its jobs need to each
    /// request before it dispatches them (see [`Client::attach_cookies`]).
    jar: CookieJar,
    /// SHARED with every sibling: a prefetch that warms the cache must warm
    /// THIS client's, so the navigation's own requests hit it.
    cache: Arc<Mutex<HttpCache>>,
    /// SHARED: the connection pool is the whole point of a sibling — a
    /// prefetch reuses the sockets and TLS sessions the navigation will use
    /// (and leaves them idle for it afterwards).
    pool: Arc<Mutex<ConnPool>>,
    /// H2 fingerprint profile applied to every `h2` connection this client opens.
    h2_profile: H2Profile,
    /// KYVELIX-W98A: per-origin `Alt-Svc` cache that drives the HTTP/3
    /// upgrade. Learned from every response, whatever protocol carried it.
    alt_svc: Arc<Mutex<AltSvcCache>>,
    /// KYVELIX-W418A: persistent HTTP/3 session workers, keyed per
    /// (profile, identity) scope for named identities.
    h3_pool: Arc<H3Pool>,
    /// KYVELIX-W98A: transport-level facts from the most recent successful
    /// HTTP/3 hop. Diagnostic surface — it is what proves a response really
    /// arrived over QUIC (UDP socket, quinn RTT/cwnd) and not over TCP.
    last_h3: Arc<Mutex<Option<H3Outcome>>>,
    /// KYVELIX-W98A: the error from the most recent failed HTTP/3 attempt.
    last_h3_err: Arc<Mutex<Option<String>>>,
    /// KYVELIX-W142A: the DNS cache this client resolves through. Defaults to
    /// the process-global one (shared with every other client and tab, like
    /// Chrome's per-profile host resolver cache); [`Client::set_dns_cache`]
    /// swaps in a private one (tests, per-identity resolvers).
    dns: Arc<DnsCache>,
    /// KYVELIX-W181A: interim (1xx) responses — Early Hints (RFC 8297) —
    /// collected from every hop this client served, in arrival order. A
    /// redirect chain contributes one group per hop. Drained by the caller
    /// (CDP emits `Network.responseReceivedEarlyHints` from them); capped so a
    /// caller that never drains cannot grow it without bound.
    early_hints: Arc<Mutex<Vec<EarlyHint>>>,
    /// KYVELIX-W190A: the FetchLater queue — requests handed to
    /// [`Client::defer`] that must not touch the wire until their activation
    /// point. Shared (not owned) so a [`DeferredHandle`] can cancel without
    /// the client and can be cloned/stashed by the caller.
    deferred: Arc<Mutex<DeferredQueue>>,
    /// KYVELIX-W247A: the compression-dictionary store (Compression Dictionary
    /// Transport, draft-ietf-httpbis-compression-dictionary). Learned from
    /// every `Use-As-Dictionary` response this client sees, offered back on
    /// matching requests as `Available-Dictionary`, and consulted when a
    /// `Content-Encoding: dcb`/`dcz` body has to be undone.
    ///
    /// Per-client rather than process-global on purpose: a dictionary is
    /// scoped to the origin that served it, exactly like the HTTP cache, and a
    /// client is the unit the rest of the engine already partitions storage by.
    dictionaries: Arc<Mutex<DictionaryStore>>,
    /// KYVELIX-W252A: stale-while-revalidate backlog — the cache keys whose
    /// stale responses were served and whose revalidation has not run yet.
    ///
    /// RFC 5861 wants the revalidation to happen "in the background", i.e.
    /// without the request that found the stale entry waiting for it. This
    /// client is synchronous, so the background is the START of the next
    /// [`Client::fetch`]: the caller already has its stale response by then,
    /// and the WPT poll loop (`fetch/stale-while-revalidate/fetch.any.js`)
    /// observes the revalidation through its own follow-up fetches.
    ///
    /// One entry per cache key (a key already queued is not queued twice), and
    /// the queue is drained on every fetch, so it cannot grow without bound.
    /// SHARED with siblings: a prefetch's backlog is drained by whoever
    /// fetches next, which is the client that learned it.
    revalidate_queue: Arc<Mutex<Vec<(String, Request, Option<ProxyServer>)>>>,
    /// KYVELIX-W339A: bounded ring of per-hop phase timings (t_queued,
    /// t_connect, t_tls, t_first_byte, t_total). Observation only — nothing in
    /// the request path reads it; drained by the caller (diagnostics, the
    /// wait-breakdown table).
    timings: TimingLog,
    /// KYVELIX-W401A: true when this client's pool is the process-wide
    /// per-identity pool (named identity, sharing enabled). Trimming is a
    /// no-op for shared pools so one tab closing never evicts another tab's
    /// warm sockets; the pool's own age/total caps bound memory.
    shared_pool: bool,
    /// KYVELIX-W401A: this client's identity in the pool. Idle connections
    /// remember who created them so a tab close trims only its own sockets.
    pool_owner: u64,
    /// KYVELIX-W414A: set for exactly one fresh open after a TLS 1.3 0-RTT
    /// early-data rejection, so the transparent retry uses a normal 1-RTT
    /// handshake instead of offering early data again. Per-client ephemeral
    /// state (not shared with siblings).
    suppress_0rtt_next_open: bool,
}

/// KYVELIX-W446A: outcome of reserving the shared-pool single-flight open
/// slot for a navigation-origin prewarm.
pub(crate) enum PrewarmExecOutcome {
    /// The pool already holds a live connection for the origin.
    AlreadyWarm,
    /// A shared open is already in flight for the origin (another tab's cold
    /// connect or prewarm); do not open a second socket.
    Opening,
    /// We reserved the open slot and connected; the socket is now pooled.
    Connected(PrewarmConnInfo),
}

/// KYVELIX-W446A: measured phases of a completed prewarm open.
pub(crate) struct PrewarmConnInfo {
    pub protocol: &'static str,
    pub tls_resumed: bool,
    pub pumped_settings: bool,
    pub dns_ms: f64,
    pub tcp_ms: f64,
    pub tls_ms: f64,
    pub total_ms: f64,
}

/// KYVELIX-W446A: why a prewarm open produced no connection.
pub(crate) enum PrewarmExecError {
    Cancelled,
    Net(NetError),
}

/// KYVELIX-W401A: unique id per Client (a sibling keeps its parent's id).
pub(crate) fn next_pool_owner() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// KYVELIX-W540A: turn discovered origin hints into the bounded warm plan
/// used by both the synchronous and spawned preconnect paths. Filtering rules
/// are unchanged from W462A: skip the document's own origin, strongest kind
/// wins via `scan_origin_hints`, a dns-prefetch subsumed by a preconnect is
/// dropped, and first `auto_preconnect_max_origins()` origins in document
/// order win per list.
fn plan_preconnect_origins(
    base: &Url,
    hints: &[crate::preload::OriginHint],
) -> (Vec<Url>, Vec<(String, u16)>) {
    let base_origin = base.origin().ascii_serialization();
    let mut connect_origins: Vec<Url> = Vec::new();
    let mut connect_keys: Vec<String> = Vec::new();
    let mut dns_entries: Vec<(String, u16, String)> = Vec::new();
    for hint in hints {
        let key = hint.origin.origin().ascii_serialization();
        if key == base_origin {
            continue;
        }
        match hint.kind {
            crate::preload::OriginHintKind::DnsPrefetch => {
                if !dns_entries.iter().any(|(_, _, k)| *k == key) {
                    if let (Ok(host), Ok(port)) =
                        (urlh::host(&hint.origin), urlh::port(&hint.origin))
                    {
                        dns_entries.push((host, port, key));
                    }
                }
            }
            _ => {
                if !connect_keys.contains(&key) {
                    connect_keys.push(key);
                    connect_origins.push(hint.origin.clone());
                }
            }
        }
    }
    // A dns-prefetch hint for an origin we are also preconnecting is
    // subsumed by the preconnect (which resolves DNS itself).
    let dns_hosts: Vec<(String, u16)> = dns_entries
        .into_iter()
        .filter(|(_, _, key)| !connect_keys.contains(key))
        .map(|(host, port, _)| (host, port))
        .collect();
    // Bound the total work a single document can trigger: a page naming
    // dozens of third-party origins must not open a socket storm. First
    // origins in document order win.
    let max_origins = crate::preload::auto_preconnect_max_origins();
    connect_origins.truncate(max_origins);
    let dns_hosts: Vec<(String, u16)> = dns_hosts.into_iter().take(max_origins).collect();
    (connect_origins, dns_hosts)
}

impl Client {
    pub fn new(config: ClientConfig) -> Result<Self, NetError> {
        let connector = TlsConnector::new(&config.tls)?;
        let mut config = config;
        // The QUIC ClientHello must be molded from the SAME persona as the TCP
        // one (readme §16.1.3 identity-as-data) — `QuicTransportImpl::new`
        // reads it from here under `quinn-glue`.
        config.quic.tls_config = config.tls.clone();
        // KYVELIX-W401A: tabs of the same persona identity share one pool,
        // keyed by (persona_profile, identity). The un-named `default`
        // identity keeps its legacy private pool so unrelated un-named
        // callers/tests cannot couple. Kill switch KYVELIX_NET_SHARED_POOL=0.
        let trimmed = config.tls.identity.trim();
        let identity = if trimmed.is_empty() {
            crate::tls::DEFAULT_IDENTITY
        } else {
            trimmed
        };
        let share = crate::shared_pool::enabled() && identity != crate::tls::DEFAULT_IDENTITY;
        let pool = if share {
            crate::shared_pool::pool_for(config.tls.persona_profile.name(), identity)
        } else {
            Arc::new(Mutex::new(ConnPool::default()))
        };
        // W418A: Alt-Svc cache and H3 session pool follow the same partition.
        // The un-named default identity keeps private objects so unrelated
        // un-named callers/tests cannot couple.
        let alt_svc = if share {
            crate::alt_svc::shared_cache(config.tls.persona_profile.name(), identity)
        } else {
            Arc::new(Mutex::new(AltSvcCache::new()))
        };
        if config.h3_enabled {
            if let Ok(mut cache) = alt_svc.lock() {
                cache.seed_known_h3();
            }
        }
        let h3_pool = if share {
            crate::h3::pool::pool_for(config.tls.persona_profile.name(), identity)
        } else {
            Arc::new(H3Pool::new())
        };
        // KYVELIX-W462A: per-identity DNS cache. The scope is the same
        // (persona_profile, identity) partition the shared pool and TLS
        // session cache use; the un-named default identity gets its own scope
        // too, so no two identities ever share a resolved address.
        let dns = dns::for_scope(config.tls.persona_profile.name(), identity);
        Ok(Self {
            config,
            connector,
            jar: CookieJar::new(),
            cache: Arc::new(Mutex::new(HttpCache::default())),
            pool,
            h2_profile: H2Profile::default(),
            alt_svc,
            h3_pool,
            last_h3: Arc::new(Mutex::new(None)),
            last_h3_err: Arc::new(Mutex::new(None)),
            dns,
            early_hints: Arc::new(Mutex::new(Vec::new())),
            deferred: Arc::new(Mutex::new(DeferredQueue::new())),
            dictionaries: Arc::new(Mutex::new(DictionaryStore::new())),
            revalidate_queue: Arc::new(Mutex::new(Vec::new())),
            timings: TimingLog::new(),
            shared_pool: share,
            pool_owner: next_pool_owner(),
            suppress_0rtt_next_open: false,
        })
    }

    /// KYVELIX-W354A: a second handle to the SAME client state — the preload
    /// scanner's loader half runs on its own thread and needs `&mut Client`
    /// while the caller keeps driving the document download.
    ///
    /// The clone shares the pool, the HTTP cache, the dictionaries, the
    /// `Alt-Svc` cache, the DNS cache, the Early-Hints queue, the FetchLater
    /// queue and the stale-while-revalidate backlog with this client; it gets
    /// its own cookie jar entries (a speculative request carries the cookies
    /// the caller attached) and its own timing ring, which the caller reads
    /// back from the prefetch outcome. See the struct docs for why every
    /// shared field is shared.
    pub fn sibling(&self) -> Self {
        Self {
            config: self.config.clone(),
            connector: self.connector.clone(),
            jar: CookieJar::new(),
            cache: Arc::clone(&self.cache),
            pool: Arc::clone(&self.pool),
            h2_profile: self.h2_profile.clone(),
            alt_svc: Arc::clone(&self.alt_svc),
            h3_pool: Arc::clone(&self.h3_pool),
            last_h3: Arc::clone(&self.last_h3),
            last_h3_err: Arc::clone(&self.last_h3_err),
            dns: Arc::clone(&self.dns),
            early_hints: Arc::clone(&self.early_hints),
            deferred: Arc::clone(&self.deferred),
            dictionaries: Arc::clone(&self.dictionaries),
            revalidate_queue: Arc::clone(&self.revalidate_queue),
            timings: TimingLog::new(),
            shared_pool: self.shared_pool,
            pool_owner: self.pool_owner,
            suppress_0rtt_next_open: false,
        }
    }

    // ------------------------------------------------------------------
    // KYVELIX-W339A: per-request timing surface.
    //
    // Every hop pushes one [`RequestTiming`] onto a bounded ring; these
    // accessors read it back. Nothing in the fetch path consults the ring, so
    // a caller that never looks cannot change any behaviour.
    // ------------------------------------------------------------------

    /// Snapshot of the finished hops recorded so far (oldest first).
    pub fn request_timings(&self) -> Vec<RequestTiming> {
        self.timings.snapshot()
    }

    /// Drain the recorded hop timings.
    pub fn take_request_timings(&self) -> Vec<RequestTiming> {
        self.timings.take()
    }

    /// Forget every recorded hop timing.
    pub fn clear_request_timings(&self) {
        self.timings.clear();
    }

    /// Aggregate "where does the wait go" table over the hops recorded so far.
    pub fn wait_breakdown(&self) -> timing::WaitBreakdown {
        timing::wait_breakdown(&self.timings.snapshot())
    }

    /// Push one finished hop onto the ring.
    fn record_hop_timing(&self, hop: &HopTiming) {
        self.timings.push(RequestTiming::from_hop(hop));
    }

    /// KYVELIX-W142A: resolve through a private DNS cache instead of the
    /// process-global one. Used by tests (scripted resolvers) and available
    /// for per-identity resolution.
    pub fn set_dns_cache(&mut self, cache: DnsCache) {
        self.dns = Arc::new(cache);
    }

    /// KYVELIX-W181A: drain the interim (1xx) responses — Early Hints
    /// (RFC 8297) — collected since the last call, in arrival order.
    ///
    /// Every hop contributes its own group (a redirect chain therefore yields
    /// one group per hop, in chain order). This is the CDP hook: the `Network`
    /// domain emits `Network.responseReceivedEarlyHints` from what this
    /// returns, against the request whose hop produced them.
    pub fn take_early_hints(&self) -> Vec<EarlyHint> {
        match self.early_hints.lock() {
            Ok(mut slot) => std::mem::take(&mut *slot),
            Err(_) => Vec::new(),
        }
    }

    /// KYVELIX-W181A: move the interim responses a hop's connection collected
    /// into this client's queue, so they survive the connection going back into
    /// the keep-alive pool (and are never attributed to a later request).
    fn absorb_early_hints(&self, conn: &mut Conn) {
        self.absorb_hints(conn.take_early_hints())
    }

    /// KYVELIX-W351A: push Early Hints already taken off a connection onto
    /// the client's queue. Split out of [`Client::absorb_early_hints`] so a
    /// concurrent HTTP/1.1 group — which holds its bare `H1Conn`s outside the
    /// `Conn` enum — absorbs its members' hints the same way.
    fn absorb_hints(&self, hints: Vec<EarlyHint>) {
        if hints.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.early_hints.lock() {
            for hint in hints {
                if slot.len() < MAX_EARLY_HINTS_PER_CONN {
                    slot.push(hint);
                }
            }
        }
    }

    /// KYVELIX-W142A: the DNS cache this client resolves through.
    pub fn dns_cache(&self) -> &DnsCache {
        &self.dns
    }

    // ------------------------------------------------------------------
    // KYVELIX-W190A: FetchLater — the deferred-request queue.
    //
    // `defer` only *queues*: nothing is written to a socket, no connection is
    // opened, no cookie or cache entry is touched. Activation is what sends,
    // and it goes through [`Client::fetch`] — the ordinary path — so pooling,
    // CORB/ORB, cookies, the RFC 9111 cache, redirects and the persona-molded
    // TLS ClientHello all apply exactly as they would to a live `fetch()`.
    // ------------------------------------------------------------------

    /// The shared deferred-fetch queue, for callers that want to inspect or
    /// drive it without going through a [`DeferredHandle`].
    pub fn deferred_queue(&self) -> Arc<Mutex<DeferredQueue>> {
        Arc::clone(&self.deferred)
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, DeferredQueue> {
        // A panicked lifecycle hook must not make the subsystem unusable.
        self.deferred
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue a request for later (FetchLater's `fetchLater()`), released only
    /// by an explicit [`Client::activate`].
    ///
    /// Nothing is sent. The returned handle is the caller's token: keep it to
    /// activate or cancel the request later, or drop it to leave the request
    /// queued until its (never-arriving) activation point.
    pub fn defer(&mut self, req: Request) -> DeferredHandle {
        match self.defer_with(req, ActivationTrigger::Manual, None) {
            Ok(handle) => handle,
            // `defer` is the ergonomic entry point: the default quota is far
            // above any real page's deferred-fetch count, so a refusal here is
            // an engine misconfiguration rather than a page-visible outcome.
            // `defer_with` is the fallible form for callers that lower the
            // quota and want to surface the refusal.
            Err(_) => unreachable!("the default deferred quota cannot be exhausted by one push"),
        }
    }

    /// [`Client::defer`] with an explicit activation trigger and timeout.
    ///
    /// `trigger` is the navigation lifecycle event that releases the request
    /// ([`ActivationTrigger::Manual`] = only an explicit `activate()`);
    /// `timeout` is how long the request may sit in the queue before it is
    /// swept as expired (`None` = never expires).
    pub fn defer_with(
        &mut self,
        req: Request,
        trigger: ActivationTrigger,
        timeout: Option<std::time::Duration>,
    ) -> Result<DeferredHandle, NetError> {
        let id = self.deferred().push_with(req, trigger, timeout)?;
        Ok(DeferredHandle::new(Arc::clone(&self.deferred), id))
    }

    /// How many entries the queue retains in total (pending + terminal).
    pub fn deferred_len(&self) -> usize {
        self.deferred().len()
    }

    /// How many entries are still waiting to be sent.
    pub fn deferred_pending_len(&self) -> usize {
        self.deferred().pending_len()
    }

    /// A snapshot of every retained entry, in insertion order.
    pub fn deferred_requests(&self) -> Vec<DeferredRequest> {
        self.deferred().entries().to_vec()
    }

    /// Register a callback fired on every navigation lifecycle event, before
    /// the queue auto-activates.
    ///
    /// This is the hook the engine's navigation layer uses to observe (and
    /// log) the queue as it stood when `pageshow` / `DOMContentLoaded` /
    /// `load` arrived. It receives a shared reference, so it can never
    /// reorder or drain the queue behind the client's back.
    pub fn register_lifecycle_hook(&mut self, hook: LifecycleHook) {
        self.deferred().register_hook(hook);
    }

    /// How many lifecycle hooks are registered.
    pub fn lifecycle_hook_count(&self) -> usize {
        self.deferred().hook_count()
    }

    /// Report a navigation lifecycle event.
    ///
    /// Fires every registered hook, then auto-activates — in FIFO order —
    /// every pending entry whose trigger is released by `event`. Returns one
    /// result per request actually sent, in send order.
    ///
    /// This is the net-side counterpart of the browser firing `pageshow` /
    /// `DOMContentLoaded` / `load`: the CDP `Page` domain calls it, and the
    /// deferred beacons go out on the normal path.
    pub fn on_lifecycle_event(
        &mut self,
        event: LifecycleEvent,
    ) -> Vec<(u64, Result<Response, NetError>)> {
        self.sweep_deferred();
        let released = self.deferred().release_for(event);
        self.send_released(released)
    }

    /// Send one deferred request through the normal fetch path.
    ///
    /// [`NetError::DeferredNotPending`] when the handle's entry has already
    /// been sent, cancelled, expired or trimmed — activation is exactly-once,
    /// so a second call can never put the same request on the wire twice.
    pub fn activate(&mut self, handle: &DeferredHandle) -> Result<Response, NetError> {
        self.sweep_deferred();
        let req = match self.deferred().take(handle.id()) {
            Some(req) => req,
            None => return Err(NetError::DeferredNotPending(handle.id())),
        };
        self.fetch(req).map(|(resp, _chain)| resp)
    }

    /// Send every pending deferred request, in FIFO (deferral) order.
    ///
    /// Returns one `(id, result)` pair per request actually sent, in send
    /// order — the order the queue was filled, which is what makes a page's
    /// deferred beacons observable as a stable sequence.
    pub fn activate_all(&mut self) -> Vec<(u64, Result<Response, NetError>)> {
        self.sweep_deferred();
        let released = self.deferred().drain_all();
        self.send_released(released)
    }

    /// Cancel a deferred request without sending it. `true` when this call is
    /// the one that removed it from the queue.
    pub fn cancel_deferred(&mut self, handle: &DeferredHandle) -> bool {
        handle.cancel()
    }

    /// Expire every pending entry past its deadline and trim terminal entries
    /// past the retention cap. Returns how many entries expired.
    pub fn sweep_deferred(&self) -> usize {
        self.deferred().sweep(Instant::now())
    }

    /// Send a drained batch through [`Client::fetch`], preserving order.
    ///
    /// The queue lock is NOT held across the sends: a fetch opens sockets and
    /// can block for the whole read timeout, and nothing else may be starved
    /// of the queue meanwhile.
    fn send_released(
        &mut self,
        released: Vec<(u64, Request)>,
    ) -> Vec<(u64, Result<Response, NetError>)> {
        released
            .into_iter()
            .map(|(id, req)| {
                let outcome = self.fetch(req).map(|(resp, _chain)| resp);
                (id, outcome)
            })
            .collect()
    }

    pub fn cookies(&self) -> &CookieJar {
        &self.jar
    }

    pub fn cookies_mut(&mut self) -> &mut CookieJar {
        &mut self.jar
    }

    /// Fetch with redirect following, cookie handling, and cache.
    /// Returns `(final_response, redirect_chain)`.
    ///
    /// KYVELIX-W149A: the cache half is RFC 9111 §4–§5. A fresh entry answers
    /// without touching the network; a stale (or `no-cache`) entry that still
    /// has an `ETag`/`Last-Modified` turns the hop into a conditional request
    /// (`If-None-Match`/`If-Modified-Since`), and a 304 is served from the
    /// store with freshened headers instead of being handed back bodyless.
    ///
    /// KYVELIX-W252A: RFC 5861 `stale-while-revalidate` — a stale entry inside
    /// its window is served immediately and its revalidation is queued (drained
    /// at the start of the next fetch); `stale-if-error` keeps the stale body
    /// as the fallback for a hop that fails.
    pub fn fetch(&mut self, req: Request) -> Result<(Response, Vec<RedirectInfo>), NetError> {
        self.fetch_with_proxy(req, self.config.proxy.clone())
    }

    /// [`Client::fetch`] with an explicit proxy for this request (and every
    /// redirect hop it takes).
    ///
    /// KYVELIX-W155A: `None` means direct — the config's proxy is not
    /// consulted, so a caller can route one navigation around a configured
    /// proxy. The override is per-request and never mutates the client, so the
    /// next `fetch` behaves exactly as configured.
    pub fn fetch_with_proxy(
        &mut self,
        req: Request,
        proxy: Option<ProxyServer>,
    ) -> Result<(Response, Vec<RedirectInfo>), NetError> {
        // KYVELIX-W339A: the stale-while-revalidate backlog is drained
        // synchronously right here — a queued revalidation is exactly queue
        // delay the foreground request has not paid for yet, so its duration
        // is charged to the first hop's `t_queued`.
        let queue_overhead = self.drain_revalidate_queue();
        let mut req = req;
        let mut chain = Vec::new();
        let mut first_hop = true;
        loop {
            // Cache first: only GET, and only when the jar adds nothing special.
            let key = HttpCache::key(&req.method, req.url.as_str());
            let mut revalidating = false;
            // KYVELIX-W252A: the stale body to fall back on if this hop fails
            // (`stale-if-error`).
            let mut sie_fallback: Option<Response> = None;
            if req.method.eq_ignore_ascii_case("GET") {
                // KYVELIX-W354A: the cache is shared (behind `Arc<Mutex<_>>`)
                // so a lookup and a mutation are separate short critical
                // sections rather than one held across the redirect loop.
                let outcome = self
                    .cache
                    .lock()
                    .expect("cache lock")
                    .lookup(&key, &req);
                match outcome {
                    CacheLookup::Fresh(hit) => return Ok((hit, chain)),
                    CacheLookup::Revalidate => {
                        self.cache
                            .lock()
                            .expect("cache lock")
                            .add_conditional_headers(&key, &mut req);
                        revalidating = true;
                    }
                    CacheLookup::StaleWhileRevalidate(hit) => {
                        // Serve the stale body now; the revalidation is queued
                        // and runs before the NEXT fetch touches the wire.
                        self.queue_revalidation(key.clone(), req.clone(), proxy.clone());
                        return Ok((hit, chain));
                    }
                    CacheLookup::StaleIfError(hit) => sie_fallback = Some(hit),
                    CacheLookup::Miss => {}
                }
            }

            self.attach_cookies(&mut req);
            let resp = match self.fetch_once_with_proxy_timed(
                &req,
                proxy.clone(),
                if first_hop { queue_overhead } else { Duration::ZERO },
                true,
                &mut |_| {},
                chain.len() as u32,
                true,
            ) {
                Ok(r) => r,
                Err(e) => {
                    // RFC 5861 §4: the origin is unreachable (or the hop
                    // failed for any other reason) and the stored entry is
                    // inside its `stale-if-error` window — serve it rather than
                    // surfacing the error.
                    if let Some(stale) = sie_fallback {
                        return Ok((stale, chain));
                    }
                    return Err(e);
                }
            };
            first_hop = false;
            for set in resp.headers.get_all("Set-Cookie") {
                self.jar.set_from_header(&req.url, set);
            }

            // 304 on a conditional request: the stored entry was revalidated,
            // so serve ITS body with the freshened headers.
            if resp.status == 304 && revalidating {
                let stored = self.cache.lock().expect("cache lock").revalidated(&key, &req, &resp);
                if let Some(stored) = stored {
                    return Ok((stored, chain));
                }
                // Nothing left to freshen (evicted, or the 304 said
                // `no-store`): retry once unconditionally rather than handing
                // the caller a bodyless 304.
                req.headers.remove("If-None-Match");
                req.headers.remove("If-Modified-Since");
                continue;
            }

            if !(resp.is_redirect() && resp.header("Location").is_some()) {
                self.cache
                    .lock()
                    .expect("cache lock")
                    .put(key, &req.method, &req, &resp);
                return Ok((resp, chain));
            }
            if chain.len() as u32 >= self.config.max_redirects {
                return Err(NetError::TooManyRedirects(self.config.max_redirects));
            }
            chain.push(RedirectInfo {
                url: req.url.clone(),
                status: resp.status,
            });
            req = redirect_request(&req, &resp)?;
        }
    }

    /// KYVELIX-W261A: attach the jar's cookies for this hop under the request's
    /// credentials mode and SameSite rules.
    ///
    /// The initiator comes from the request's Fetch Metadata (absent for a
    /// browser-initiated request, which is same-site AND same-origin with
    /// itself). `top_level_navigation` is a `Navigate`-mode request using a
    /// safe method — the one case where a `SameSite=Lax` cookie may cross a
    /// site boundary. Both are properties of the REQUEST, so they are stable
    /// across a redirect chain.
    pub(crate) fn attach_cookies(&self, req: &mut Request) {
        req.headers.remove("Cookie");
        let meta = req.fetch_metadata.as_ref();
        let initiator = meta.and_then(|m| m.initiator.as_ref());
        let top_level_navigation = meta
            .map(|m| matches!(m.mode, fetch_metadata::FetchMode::Navigate) && is_safe_method(&req.method))
            .unwrap_or(false);
        let ctx = cookies::CookieRequest {
            url: &req.url,
            initiator,
            top_level_navigation,
            credentials: req.credentials,
        };
        if let Some(v) = self.jar.header_for_request(&ctx) {
            req.headers.append("Cookie", v);
        }
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W252A: stale-while-revalidate backlog
    // -----------------------------------------------------------------------

    /// Queue the background revalidation for a stale entry that was just
    /// served. One entry per cache key: a key already waiting is not queued
    /// twice (a poll loop that finds the same stale entry repeatedly must not
    /// multiply the work).
    ///
    /// The proxy the queued request came in on travels with it, so a
    /// revalidation never egresses through a different route than the fetch
    /// that found the stale entry.
    fn queue_revalidation(&mut self, key: String, mut req: Request, proxy: Option<ProxyServer>) {
        let mut queue = self.revalidate_queue.lock().expect("revalidate lock");
        if queue.iter().any(|(k, _, _)| *k == key) {
            return;
        }
        // The queued request is re-armed from scratch: no conditional headers
        // (the drain attaches the CURRENT stored validators), no cookies (the
        // drain attaches them too), and nothing the foreground request added.
        req.headers.remove("If-None-Match");
        req.headers.remove("If-Modified-Since");
        req.headers.remove("Cookie");
        queue.push((key, req, proxy));
    }

    /// Run every queued revalidation, oldest first, and clear the queue.
    ///
    /// Each entry is fetched exactly like a foreground GET would be — cookies
    /// attached, stored validators sent conditionally, a 304 freshening the
    /// stored entry and a 200 replacing it. A failure is swallowed on purpose:
    /// the stale entry stays in the cache and the next foreground fetch
    /// revalidates it synchronously, which is the RFC 5861 behaviour when the
    /// background attempt cannot complete.
    fn drain_revalidate_queue_inner(&mut self) {
        // The lock is released immediately (the queue is moved out), so the
        // per-entry cache lock below is never taken while it is held.
        let queued = std::mem::take(&mut *self.revalidate_queue.lock().expect("revalidate lock"));
        if queued.is_empty() {
            return;
        }
        for (key, mut req, proxy) in queued {
            self.attach_cookies(&mut req);
            let conditional = self
                .cache
                .lock()
                .expect("cache lock")
                .add_conditional_headers(&key, &mut req);
            // Recorded inside the foreground hop's `t_queued` (via
            // `fetch_with_proxy`'s drain charge), never as its own ring entry.
            let resp = match self.fetch_once_with_proxy_timed(
                &req,
                proxy.clone(),
                Duration::ZERO,
                false,
                &mut |_| {},
                0,
                true,
            ) {
                Ok(r) => r,
                // The background attempt failed: keep the stale entry, the
                // foreground path will deal with it.
                Err(_) => continue,
            };
            for set in resp.headers.get_all("Set-Cookie") {
                self.jar.set_from_header(&req.url, set);
            }
            if resp.status == 304 && conditional {
                // A 304 with nothing stored to freshen (evicted meanwhile)
                // falls through to the unconditional store below, which is the
                // honest outcome: the entry is gone, so keep the fresh body.
                let freshened = self
                    .cache
                    .lock()
                    .expect("cache lock")
                    .revalidated(&key, &req, &resp);
                if freshened.is_some() {
                    continue;
                }
            }
            // A redirect (or any non-storable status) is left alone: the
            // foreground path follows redirects, the background one must not.
            if resp.is_redirect() {
                continue;
            }
            self.cache
                .lock()
                .expect("cache lock")
                .put(key, &req.method, &req, &resp);
        }
    }

    /// KYVELIX-W166A: apply CORB/ORB to one completed hop.
    ///
    /// Sits at the single choke point every finished response passes through
    /// (`fetch_once_with_proxy` covers both the HTTP/3 and the TCP hop), so a
    /// caller that reaches the network through [`Client::fetch`],
    /// [`Client::fetch_once`] or the CDP `Fetch` interception path all get the
    /// same answer.
    ///
    /// A CORB block is rewritten into an empty 200 — the page sees a resource
    /// that loaded and did nothing. An ORB block becomes
    /// [`NetError::BlockedByOrb`], which the CDP layer maps onto a network
    /// error the page observes as a failed load. Requests that carry no Fetch
    /// Metadata are same-origin as far as this is concerned and pass through
    /// untouched, which is what keeps every existing caller behaving exactly
    /// as it did before.
    fn enforce_corb_orb_response(
        &self,
        req: &Request,
        resp: Response,
    ) -> Result<Response, NetError> {
        match corb::enforce_corb_orb(req, &resp) {
            corb::ResponseEnforcement::Pass => Ok(resp),
            corb::ResponseEnforcement::CorbEmptyBody => Ok(corb::corb_empty_response(&resp)),
            corb::ResponseEnforcement::OrbError => Err(NetError::BlockedByOrb),
        }
    }

    /// KYVELIX-W188A: resolve `host:port` to an address class through this
    /// client's DNS cache.
    ///
    /// Returns `None` when the name does not resolve, which the LNA decision
    /// treats as "unknown" and fails open on (see [`crate::lna`]): a name that
    /// resolves to nothing cannot be connected to either, so the hop is about
    /// to fail at the transport layer regardless.
    ///
    /// A name with several addresses is classified by the FIRST one — the
    /// address the connection attempt would actually use, which is the space
    /// Chrome's own preflight decision is made against.
    fn resolve_address_class(&self, host: &str, port: u16) -> Option<AddressClass> {
        let addrs = self.dns.resolve(host, port).ok()?;
        let addr = addrs.first()?;
        Some(lna::classify_ip(addr.ip()))
    }

    /// KYVELIX-W188A: Local Network Access preflight for one hop.
    ///
    /// Sits at the same single choke point as CORB/ORB
    /// ([`Client::enforce_corb_orb_response`]), so every caller — the
    /// redirect-following [`Client::fetch`], [`Client::fetch_once`], the CDP
    /// document fetch and the CDP `Fetch` interception path — gets the same
    /// answer.
    ///
    /// The preflight is an `OPTIONS` to the target URL carrying
    /// `Access-Control-Request-Local-Network: true` (plus the legacy
    /// `Access-Control-Request-Private-Network: true` spelling) and the
    /// initiator's `Origin`. It is sent through this same proxy, and it is
    /// flagged [`crate::h1::Request::skip_lna`] so it can never recurse.
    ///
    /// A refusal — a non-2xx answer, or a 2xx without
    /// `Access-Control-Allow-Local-Network: true` — becomes
    /// [`NetError::BlockedByLna`], which the CDP layer maps onto a network
    /// error the page observes as a failed load. There is deliberately no
    /// preflight-result cache: the answer is per-target and per-origin, and a
    /// cache would make the decision depend on request order.
    fn lna_preflight(
        &mut self,
        req: &Request,
        proxy: Option<&ProxyServer>,
    ) -> Result<(), NetError> {
        let Some(initiator) = req
            .fetch_metadata
            .as_ref()
            .and_then(|m| m.initiator.clone())
        else {
            return Ok(());
        };
        let required = lna::preflight_required(&req.url, Some(&initiator), |host, port| {
            self.resolve_address_class(host, port)
        });
        if !required {
            return Ok(());
        }
        let pre = lna::preflight_request(&req.url, &initiator);
        // Same non-recording variant as the revalidation drain: its cost is
        // charged to the parent hop's `t_queued` (and reported as
        // `lna_preflight`), not pushed as its own ring entry.
        let answer = self.fetch_once_with_proxy_timed(&pre, proxy.cloned(), Duration::ZERO, false, &mut |_| {}, 0, true)?;
        if lna::preflight_response_allows(&answer) {
            Ok(())
        } else {
            Err(NetError::BlockedByLna)
        }
    }

    /// Single hop with no cookies/cache/redirects. Public for CDP `Fetch` interception.
    ///
    /// KYVELIX-W98A: when this origin has a live `Alt-Svc: h3` advertisement
    /// the hop is attempted over HTTP/3 first. The advertisement is advisory
    /// (RFC 7838) — any QUIC failure falls back to the unchanged TCP path, so
    /// the h1/h2 behaviour below is exactly what it was before.
    /// KYVELIX-W155A: the proxy comes from `ClientConfig`; use
    /// [`Client::fetch_once_with_proxy`] to override it per request.
    pub fn fetch_once(&mut self, req: &Request) -> Result<Response, NetError> {
        self.fetch_once_with_proxy_timed(
            req,
            self.config.proxy.clone(),
            Duration::ZERO,
            true,
            &mut |_| {},
            0,
            true,
        )
    }

    /// [`Client::fetch_once`] with an explicit proxy for this request only.
    ///
    /// `None` means direct (the config's proxy is NOT consulted), so a caller
    /// can force one request around a configured proxy. The override is
    /// per-request: nothing about the client's own configuration changes, and
    /// connections opened for it are pooled under the override's endpoint so
    /// they are never reused by a request that must go elsewhere.
    ///
    /// The bypass list still applies to the override — an explicitly direct
    /// request to a bypassed host is direct either way, and a request routed
    /// through a proxy that the bypass list claims stays direct.
    pub fn fetch_once_with_proxy(
        &mut self,
        req: &Request,
        proxy: Option<ProxyServer>,
    ) -> Result<Response, NetError> {
        self.fetch_once_with_proxy_timed(req, proxy, Duration::ZERO, true, &mut |_| {}, 0, true)
    }

    /// KYVELIX-W354A: fetch ONE hop of `req` with its body streamed to `sink`
    /// as it arrives — the preload scanner's document download.
    ///
    /// Everything a single fetch does still happens (dictionary offer, coding
    /// negotiation, LNA preflight, the advisory HTTP/3 attempt, the connection
    /// pool with its stale-retry, CORB/ORB, content decoding, `Alt-Svc`
    /// learning) and the returned [`Response`] is byte-identical to
    /// [`Client::fetch_once`]'s. The ONLY difference is that `sink` sees the
    /// body bytes in wire order, before they are buffered — which is what lets
    /// the scanner start subresources while the document is still downloading.
    ///
    /// ONE hop, deliberately: redirects are NOT followed here (a redirect body
    /// is not the document the scanner is for — a caller that follows the
    /// `Location` itself resets its scanner, exactly like
    /// [`hn_timeline::trace_navigation_speculative`] does). Neither is the HTTP
    /// cache consulted: this is the download half of a navigation, and the
    /// caller owns the redirect/cache policy above it.
    ///
    /// `sink` is invoked once per chunk of DECODED-FROM-THE-WIRE body bytes. A
    /// body the scanner cannot read (content-ENCODED, or a content type that
    /// is not markup) is buffered without being fed; see
    /// [`crate::preload::markup_scannable`].
    pub fn fetch_streaming(
        &mut self,
        req: Request,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        self.fetch_streaming_with_proxy(req, self.config.proxy.clone(), sink)
    }

    /// [`Client::fetch_streaming`] with an explicit proxy for this hop only
    /// (`None` means direct, exactly as [`Client::fetch_once_with_proxy`]).
    ///
    /// KYVELIX-W354A: unlike [`Client::fetch_once_with_proxy`], this does NOT
    /// swallow the hop into a 407-authenticated retry below the caller: a
    /// `407` is returned as an ordinary response, because a navigation's
    /// document fetch is driven by the caller (which owns the redirect and
    /// auth policy) rather than by this client's redirect loop.
    pub fn fetch_streaming_with_proxy(
        &mut self,
        req: Request,
        proxy: Option<ProxyServer>,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        let proxy = proxy.as_ref();
        // Cookies ride with the request: the jar belongs to THIS client, and
        // the speculative prefetcher's sibling has its own (it would find none
        // of the tab's cookies otherwise). Exactly what `fetch_with_proxy`'s
        // loop attaches for a foreground hop.
        let mut req = req;
        self.attach_cookies(&mut req);
        let hop_overhead = self.drain_revalidate_queue();
        // Streaming body sinks are borrowed and cannot cross to the shared h2
        // driver thread; streaming takes an exclusive connection.
        self.fetch_once_with_proxy_timed(&req, proxy.cloned(), hop_overhead, true, sink, 0, false)
    }

    /// Drain the stale-while-revalidate backlog and return how long it took,
    /// so the caller can charge it as queue delay on the hop it is about to
    /// make (W339A's charge-point rule).
    pub(crate) fn drain_revalidate_queue(&mut self) -> Duration {
        if self.revalidate_queue.lock().expect("revalidate lock").is_empty() {
            return Duration::ZERO;
        }
        let started = Instant::now();
        self.drain_revalidate_queue_inner();
        started.elapsed()
    }

    /// KYVELIX-W339A: [`Client::fetch_once_with_proxy`] with per-hop phase
    /// timing. `extra_queued` is synchronous background work already spent on
    /// this hop's behalf (the stale-while-revalidate drain) and is charged to
    /// `t_queued`; `record` controls whether the finished hop is pushed onto
    /// the client's timing ring (background fetches drained or preflighted by
    /// another hop are charged inside that hop instead).
    ///
    /// KYVELIX-W354A: `sink` receives the body as it arrives
    /// ([`BodyChunkSink`]); a caller that does not stream passes
    /// `&mut |_| {}`. The response it returns is identical either way.
    fn fetch_once_with_proxy_timed(
        &mut self,
        req: &Request,
        proxy: Option<ProxyServer>,
        extra_queued: Duration,
        record: bool,
        sink: BodyChunkSink<'_>,
        redirect_index: u32,
        allow_shared_h2: bool,
    ) -> Result<Response, NetError> {
        let proxy = proxy.as_ref();
        let mut hop = HopTiming::start(req.method.clone(), req.url.as_str());
        hop.charge_queued(extra_queued);
        hop.redirect_index = redirect_index;
        // KYVELIX-W188A: Local Network Access preflight BEFORE the hop — a
        // public initiator reaching a local address space must be granted
        // access by the target first (wicg.github.io/local-network-access).
        // Requests that opted out (`skip_lna`, i.e. the preflight itself and
        // CDP-driven fetches) go straight through.
        if !req.skip_lna {
            // KYVELIX-W339A: the preflight is an extra OPTIONS round trip that
            // blocks the real hop — its duration is queue delay.
            let lna_start = Instant::now();
            self.lna_preflight(req, proxy)?;
            hop.lna_preflight = lna_start.elapsed();
        }
        // KYVELIX-W175A: negotiate the response coding BEFORE the hop and
        // undo it AFTER, both at this single choke point so every caller
        // (redirect-following `fetch`, the CDP document fetch, the CDP
        // `Fetch` interception path) gets Chrome's behaviour.
        //
        // KYVELIX-W247A: the compression-dictionary halves sit either side of
        // the same choke point — offer the dictionaries this client has
        // learned for this URL before the hop, and register whatever the
        // response advertises after it.
        let req = self.offer_available_dictionaries(req);
        let req = negotiate_accept_encoding(&req);
        // KYVELIX-W339A: everything up to here is queue time; the wire starts
        // at the dispatch below.
        hop.mark_queued();
        let resp = self.dispatch_prepared(&req, proxy, &mut hop, sink, allow_shared_h2);
        // KYVELIX-W378A: mark a hop whose answer is a redirect (3xx + Location).
        if let Ok(r) = &resp {
            if r.is_redirect() && r.header("Location").is_some() {
                hop.redirected = true;
            }
        }
        hop.finish(resp.as_ref().map(|r| r.status).unwrap_or(0), resp.is_err());
        if record {
            self.record_hop_timing(&hop);
        }
        resp
    }

    /// KYVELIX-W300A: hop + post-process an ALREADY-PREPARED request — the
    /// second half of [`Client::fetch_once_with_proxy`]'s choke point,
    /// extracted so [`Client::fetch_many`] can reuse it for the requests it
    /// does not batch (they must behave exactly as a single fetch would,
    /// HTTP/3 attempt included).
    fn dispatch_prepared(
        &mut self,
        req: &Request,
        proxy: Option<&ProxyServer>,
        hop: &mut HopTiming,
        sink: BodyChunkSink<'_>,
        allow_shared_h2: bool,
    ) -> Result<Response, NetError> {
        // KYVELIX-W339A: the advisory QUIC attempt is recorded as an h3 hop;
        // its handshake happens on a private thread (h3.rs), so the
        // connect/TLS marks stay at ~0 and `t_first_byte` covers the whole
        // QUIC exchange.
        let resp = match self.try_h3(req, proxy) {
            Some(resp) => return self.finish_h3_response(req, resp, hop, sink),
            None => self.fetch_once_tcp_with_proxy(req, proxy, hop, sink, allow_shared_h2)?,
        };
        // KYVELIX-W378A: body transfer ends here; post-processing (CORB/ORB,
        // content decoding, dictionary learning) is charged to t_post.
        hop.mark_body_done();
        self.post_process_response(req, resp)
    }

    /// KYVELIX-W519A: finish an H3 response (timing marks, streaming sink,
    /// post-processing) — shared by the single path and `fetch_many`'s
    /// overlapped H3 submissions.
    fn finish_h3_response(
        &mut self,
        req: &Request,
        resp: Response,
        hop: &mut HopTiming,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        hop.h3 = true;
        hop.pooled = false;
        // The QUIC exchange (handshake + request + response) ran on a
        // private thread; with the response in hand its whole cost is
        // charged to the first-byte phase.
        hop.mark_first_byte(None);
        // KYVELIX-W354A: the QUIC exchange already buffered the whole
        // body, so the streaming reader is fed once with it — a
        // speculative scan of an h3 document has no overlap to win,
        // and the buffered response is the same one either way.
        if !resp.body.is_empty() {
            sink(&resp.body);
        }
        hop.mark_body_done();
        self.post_process_response(req, resp)
    }

    /// KYVELIX-W300A: the per-response post-processing every fetch path runs,
    /// extracted so [`Client::fetch_many`] applies exactly the same pipeline
    /// (Alt-Svc learning, CORB/ORB, content decoding, dictionary learning) as
    /// [`Client::fetch_once_with_proxy`] — a batched response must be
    /// indistinguishable from a singly-fetched one.
    fn post_process_response(
        &mut self,
        req: &Request,
        resp: Response,
    ) -> Result<Response, NetError> {
        self.learn_alt_svc(&req.url, &resp);
        // CORB/ORB first: they inspect the body the origin actually sent, and
        // a content-encoded body is not sniffable content (Chromium's ORB
        // does not read through a coding either). Decoding after the check
        // keeps every pre-existing enforcement decision byte-identical.
        let mut resp = self.enforce_corb_orb_response(req, resp)?;
        // The dictionary a `dcb`/`dcz` body names must already be in the store
        // when the body is undone, so the store is read BEFORE this response's
        // own `Use-As-Dictionary` is registered — a response may be both a
        // dictionary and compressed with one (the CDT draft's
        // "dictionary-compressed dictionary" case).
        // KYVELIX-W502A: only touch the dictionary store when the response
        // actually uses a dictionary coding (dcb/dcz); ordinary gzip/br/zstd
        // responses no longer snapshot/clone every registered dictionary.
        if response_uses_dictionary(&resp) {
            let lookup = self.dictionary_lookup();
            content_encoding::decode_response_with_dictionaries(&mut resp, &lookup)?;
        } else {
            content_encoding::decode_response(&mut resp)?;
        }
        // KYVELIX-W475A: a body grown by Vec doubling can retain up to ~2x
        // its length (e.g. a 20 KiB document in a 32 KiB buffer). Trim only
        // when the slack is both large in absolute terms and a meaningful
        // fraction of the body, so a 1 MB document is not copied for 3%.
        shrink_body_if_wasteful(&mut resp.body);
        self.learn_dictionary(&req.url, &resp);
        Ok(resp)
    }

    /// KYVELIX-W300A: fetch many requests, batching the ones that share an
    /// origin onto ONE connection.
    ///
    /// Chrome loads a page's subresources over a single multiplexed HTTP/2
    /// connection per origin; a loop of `fetch_once` calls pays a serialized
    /// round trip per request instead. `fetch_many` groups the requests by
    /// pool key (origin) and, for each group of body-less GET/HEAD requests
    /// served by a negotiated `h2` connection, sends the whole group before
    /// reading any response — the peer processes the streams concurrently, so
    /// the group costs about one round trip plus the slowest transfer instead
    /// of one round trip per request.
    ///
    /// Everything else — requests with bodies, non-idempotent methods, h1
    /// origins, origins with a live HTTP/3 advertisement, proxy hops — runs
    /// through the ordinary single-hop path, so behaviour is identical to
    /// calling it per request. Results are returned in request order. A
    /// batch whose pooled connection was already dead fails whole and is
    /// retried once on a fresh connection (idempotent methods only, exactly
    /// as the single path's stale retry).
    pub fn fetch_many(&mut self, reqs: &[Request]) -> Vec<Result<Response, NetError>> {
        self.fetch_many_with_proxy(reqs, self.config.proxy.clone())
    }

    /// [`Client::fetch_many`] with an explicit proxy for these requests only
    /// (`None` means direct, exactly as [`Client::fetch_once_with_proxy`]).
    pub fn fetch_many_with_proxy(
        &mut self,
        reqs: &[Request],
        proxy: Option<ProxyServer>,
    ) -> Vec<Result<Response, NetError>> {
        let mut slots: Vec<Option<Result<Response, NetError>>> =
            (0..reqs.len()).map(|_| None).collect();
        if reqs.is_empty() {
            return Vec::new();
        }
        let proxy = proxy.as_ref();
        // Per-request preparation, identical to the single path's choke point
        // (dictionary offer + coding negotiation + LNA preflight). A preflight
        // refusal fails only that request's slot.
        let mut prepared: Vec<Option<Request>> = Vec::with_capacity(reqs.len());
        for (i, r) in reqs.iter().enumerate() {
            let r = self.offer_available_dictionaries(r);
            let r = negotiate_accept_encoding(&r);
            if !r.skip_lna {
                if let Err(e) = self.lna_preflight(&r, proxy) {
                    prepared.push(None);
                    slots[i] = Some(Err(e));
                    continue;
                }
            }
            prepared.push(Some(r.into_owned()));
        }

        // Group by pool key, preserving request order inside each group. A
        // URL that yields no key fails exactly as `fetch_once` would.
        let mut groups: Vec<(PoolKey, Vec<usize>)> = Vec::new();
        for (i, req) in prepared.iter().enumerate() {
            let Some(req) = req else { continue };
            match self.pool_key_with_proxy(req, proxy) {
                Ok(key) => {
                    if let Some((_, idxs)) = groups.iter_mut().find(|(k, _)| *k == key) {
                        idxs.push(i);
                    } else {
                        groups.push((key, vec![i]));
                    }
                }
                Err(e) => slots[i] = Some(Err(e)),
            }
        }

        for (key, idxs) in groups {
            // Only body-less idempotent requests on an origin without a live
            // HTTP/3 advertisement take the multiplexed path: a batch whose
            // bodies exceed the connection send window would deadlock against
            // the readers, a non-idempotent request must never be re-issued
            // blind, and an h3 origin must keep its per-request QUIC attempt
            // (with its fallback) rather than being forced onto TCP.
            let batchable = idxs.iter().all(|&i| {
                let Some(r) = &prepared[i] else { return false };
                r.body.is_empty()
                    && (r.method.eq_ignore_ascii_case("GET")
                        || r.method.eq_ignore_ascii_case("HEAD"))
                    && !self.h3_target_cached(&r.url)
            });
            if !batchable {
                // KYVELIX-W519A: when a group has 2+ H3-eligible requests,
                // submit them all non-blocking first and then wait, so their
                // QUIC exchanges overlap on the worker connection instead of
                // serializing one budget each. Non-H3 requests dispatch as
                // before.
                let h3_targets: Vec<(usize, String, u16)> = idxs
                    .iter()
                    .filter_map(|&i| {
                        let req = prepared[i].as_ref()?;
                        self.h3_target_for_request(req, proxy)
                            .map(|(host, port)| (i, host, port))
                    })
                    .collect();
                if !h3_targets.is_empty() {
                    let mut pending: Vec<(usize, String, u16, H3Pending, HopTiming)> =
                        Vec::with_capacity(h3_targets.len());
                    for i in idxs {
                        let Some(req) = &prepared[i] else { continue };
                        let mut hop = HopTiming::start(req.method.clone(), req.url.as_str());
                        hop.mark_queued();
                        if let Some((_, host, port)) =
                            h3_targets.iter().find(|(idx, _, _)| *idx == i)
                        {
                            match self.h3_submit(req, host, *port) {
                                Ok(p) => {
                                    pending.push((i, host.clone(), *port, p, hop));
                                    continue;
                                }
                                Err(e) => {
                                    // Record the failure + cooldown, then fall
                                    // back to TCP through dispatch_prepared.
                                    let _ = self.h3_finish(host, *port, Err(e));
                                }
                            }
                        }
                        let r = self.dispatch_prepared(req, proxy, &mut hop, &mut |_| {}, true);
                        hop.finish(r.as_ref().map(|x| x.status).unwrap_or(0), r.is_err());
                        self.record_hop_timing(&hop);
                        slots[i] = Some(r);
                    }
                    // KYVELIX-W552A: the whole overlapped group shares one
                    // caller-side advisory wait budget instead of each
                    // pending handle blocking for its full hard deadline.
                    let sync_deadline = Instant::now() + h3_sync_wait_budget();
                    for (i, host, port, p, mut hop) in pending {
                        let Some(req) = &prepared[i] else { continue };
                        let left = sync_deadline.saturating_duration_since(Instant::now());
                        let result = self.h3_wait_bounded(p, left);
                        let r = match self.h3_finish(&host, port, result) {
                            Some(resp) => {
                                self.finish_h3_response(req, resp, &mut hop, &mut |_| {})
                            }
                            None => {
                                let r = self.fetch_once_tcp_with_proxy(
                                    req,
                                    proxy,
                                    &mut hop,
                                    &mut |_| {},
                                    true,
                                );
                                match r {
                                    Ok(resp) => {
                                        hop.mark_body_done();
                                        self.post_process_response(req, resp)
                                    }
                                    Err(e) => Err(e),
                                }
                            }
                        };
                        hop.finish(r.as_ref().map(|x| x.status).unwrap_or(0), r.is_err());
                        self.record_hop_timing(&hop);
                        slots[i] = Some(r);
                    }
                    continue;
                }
                for i in idxs {
                    let Some(req) = &prepared[i] else { continue };
                    // KYVELIX-W339A: a request the batch path skipped runs
                    // exactly like a single fetch would, and is timed like one.
                    let mut hop = HopTiming::start(req.method.clone(), req.url.as_str());
                    hop.mark_queued();
                    let r = self.dispatch_prepared(req, proxy, &mut hop, &mut |_| {}, true);
                    hop.finish(r.as_ref().map(|x| x.status).unwrap_or(0), r.is_err());
                    self.record_hop_timing(&hop);
                    slots[i] = Some(r);
                }
                continue;
            }
            // KYVELIX-W339A: one hop record per batched request, started here
            // so the group's shared connection phases land in the records.
            // The group's connect/TLS phase is attributed to the FIRST
            // request's record (Chrome attributes a connection open to the
            // first request that needed it); the rest read ~0 connect/TLS.
            let mut batch_timings: Vec<HopTiming> = idxs
                .iter()
                .map(|&i| {
                    HopTiming::start(
                        prepared[i].as_ref().unwrap().method.clone(),
                        prepared[i].as_ref().unwrap().url.as_str(),
                    )
                })
                .collect();
            // KYVELIX-W351A: a concurrent group's members are all "in the
            // queue" until the group is dispatched, so the queue mark is
            // taken for the whole group here, before any of its bytes move.
            // Marking it per member afterwards would charge the group's own
            // duration to queue time and zero out every member's first-byte
            // phase.
            for t in batch_timings.iter_mut() {
                t.mark_queued();
            }
            let mut batch_reqs: Vec<Request> = idxs
                .iter()
                .map(|&i| prepared[i].as_ref().unwrap().clone())
                .collect();
            // The batch's overall transport TTFB (h2 arm only), set once the
            // reader has seen the first byte.
            let mut batch_ttfb: Option<std::time::Duration> = None;
            // KYVELIX-W351A: per-stream first byte / completion of the h2
            // group, filled by the h2 arm (empty for h1, which records its
            // own per-member instants).
            let mut batch_streams: Vec<BatchStreamTiming> = Vec::new();
            // KYVELIX-W401A: a batch on a shared identity h2 connection goes
            // straight to the multiplexed driver (concurrent with other tabs).
            let shared_batch = if self.shared_pool {
                let shared = self.pool.lock().expect("pool lock").shared_h2(&key);
                match shared {
                    // KYVELIX-W519A: move the batch into the driver instead of
                    // cloning the whole Vec<Request>; rebuild it from
                    // `prepared` only on the rare shared-driver failure.
                    Some(s) => match s.batch(std::mem::take(&mut batch_reqs)) {
                        Ok(b) => Some(b),
                        Err(_) => {
                            self.pool.lock().expect("pool lock").evict_dead();
                            batch_reqs = idxs
                                .iter()
                                .map(|&i| prepared[i].as_ref().unwrap().clone())
                                .collect();
                            None
                        }
                    },
                    None => None,
                }
            } else {
                None
            };
            let (from_pool, took_h2, mut results): (bool, bool, Vec<Result<Response, NetError>>) =
                if let Some(sb) = shared_batch {
                    let SharedBatch {
                        results,
                        ttfb,
                        streams,
                        early_hints,
                        healthy,
                    } = sb;
                    self.absorb_hints(early_hints);
                    batch_ttfb = ttfb;
                    batch_streams = streams;
                    if !healthy {
                        self.pool.lock().expect("pool lock").evict_dead();
                    }
                    (true, true, results)
                } else {
                    let mut conn = self.pool.lock().expect("pool lock").take(&key);
                    let from_pool = conn.is_some();
                    if conn.is_none() {
                        // Open failure is reported per request by the single path
                        // (which also owns the retry), so fall back to it.
                        match self.open_with_proxy(
                            &prepared[idxs[0]].as_ref().unwrap().url,
                            proxy,
                            &mut batch_timings[0],
                            false,
                        ) {
                            Ok((c, _)) => {
                                batch_timings[0].pooled = false;
                                conn = Some(c);
                            }
                            Err(_) => {
                                for i in idxs {
                                    let Some(req) = &prepared[i] else { continue };
                                    let mut hop =
                                        HopTiming::start(req.method.clone(), req.url.as_str());
                                    hop.mark_queued();
                                    let r = self
                                        .dispatch_prepared(req, proxy, &mut hop, &mut |_| {}, true);
                                    hop.finish(r.as_ref().map(|x| x.status).unwrap_or(0), r.is_err());
                                    self.record_hop_timing(&hop);
                                    slots[i] = Some(r);
                                }
                                continue;
                            }
                        }
                    }
                    let took_h2 = conn.as_ref().is_some_and(Conn::is_h2);
                    let results = match conn.take() {
                        Some(Conn::H2(mut c)) => {
                            let rs = c.roundtrip_many(&batch_reqs);
                            let healthy = c.healthy();
                            batch_ttfb = c.take_first_byte_latency();
                            // KYVELIX-W351A: the group is concurrent, so each stream
                            // has its own first byte and completion instant.
                            batch_streams = c.take_batch_stream_timings();
                            let mut conn = Conn::H2(c);
                            self.absorb_early_hints(&mut conn);
                            // Pool it only when the peer is not going away AND the
                            // batch actually got answers: a connection whose every
                            // stream failed was already dead, and pooling it would
                            // hand the next request a socket that cannot work (the
                            // single path drops such a connection too).
                            if healthy && rs.iter().any(|r| r.is_ok()) {
                                self.pool_put(key.clone(), conn);
                            }
                            rs
                        }
                        Some(Conn::H1(first)) => {
                            // Not h2: HTTP/1.1 has no multiplexing, so Chrome's shape
                            // is one connection per request (up to six per origin)
                            // with the whole group written before any response is
                            // read. See [`Client::roundtrip_group_h1`].
                            self.roundtrip_group_h1(
                                first,
                                from_pool,
                                key.clone(),
                                &idxs,
                                &prepared,
                                proxy,
                                &mut batch_timings,
                            )
                        }
                        None => unreachable!("conn was just filled"),
                        Some(Conn::SharedH2(_)) => unreachable!("take never returns shared h2"),
                    };
                    (from_pool, took_h2, results)
                };
            // A pooled connection that was already dead fails the WHOLE batch
            // (every stream errors before any response byte). Retry the group
            // once on a fresh h2 connection — the same stale-retry rule the
            // single path applies per request.
            if from_pool && took_h2 && results.iter().all(|r| r.is_err()) {
                // KYVELIX-W339A: the retry's open phases are attributed to the
                // first request's record, like a fresh group.
                let mut retry_hop = HopTiming::start(
                    prepared[idxs[0]].as_ref().unwrap().method.clone(),
                    prepared[idxs[0]].as_ref().unwrap().url.as_str(),
                );
                retry_hop.stale_retry = true;
                if let Ok((Conn::H2(mut c), _)) = self.open_with_proxy(
                    &prepared[idxs[0]].as_ref().unwrap().url,
                    proxy,
                    &mut retry_hop,
                    false,
                ) {
                    let rs = c.roundtrip_many(&batch_reqs);
                    let healthy = c.healthy();
                    batch_ttfb = c.take_first_byte_latency();
                    let mut conn = Conn::H2(c);
                    self.absorb_early_hints(&mut conn);
                    if healthy && rs.iter().any(|r| r.is_ok()) {
                        self.pool_put(key, conn);
                    }
                    // KYVELIX-W339A: the retry's connect/TLS phase replaces the
                    // (failed) pooled attempt's record for the first request.
                    batch_timings[0] = retry_hop;
                    results = rs;
                }
            }
            // KYVELIX-W339A: record the multiplexed group now — after the
            // retry decision, so each request's record carries the phases that
            // actually served it. Every stream shares the batch's first byte.
            // KYVELIX-W351A: no longer — a concurrent group's streams are
            // answered at different instants, so each one records its OWN
            // first byte and completion; the batch's overall TTFB stays as the
            // fallback for a stream whose timing was not captured.
            if let Some(ttfb) = batch_ttfb {
                // KYVELIX-W378A: members that did not pay the shared open
                // inherit the first member's open marks, so their first-byte
                // phase excludes connection setup.
                let open_marks = batch_timings[0].clone_open_marks();
                for (slot, (t, r)) in batch_timings.iter_mut().zip(results.iter()).enumerate() {
                    if from_pool {
                        t.mark_pooled();
                    } else if slot > 0 {
                        t.adopt_open_marks_from(open_marks);
                    }
                    let status = r.as_ref().map(|x| x.status).unwrap_or(0);
                    let error = r.is_err();
                    match batch_streams.iter().find(|s| s.index == slot).copied() {
                        Some(stream) => {
                            t.mark_first_byte_at(stream.first_byte);
                            t.mark_headers_at(stream.headers_at);
                            t.mark_body_done_at(stream.completed);
                            t.finish_at(stream.completed, status, error);
                        }
                        None => {
                            t.mark_first_byte(Some(ttfb));
                            t.finish(status, error);
                        }
                    }
                    self.record_hop_timing(t);
                }
            }
            for (i, r) in idxs.into_iter().zip(results) {
                let Some(req) = &prepared[i] else { continue };
                slots[i] = Some(match r {
                    Ok(resp) => self.post_process_response(req, resp),
                    Err(e) => Err(e),
                });
            }
        }

        slots
            .into_iter()
            .map(|s| {
                s.unwrap_or_else(|| {
                    Err(NetError::MalformedHttp(
                        "request was never dispatched".into(),
                    ))
                })
            })
            .collect()
    }

    /// KYVELIX-W351A: issue a same-origin HTTP/1.1 group CONCURRENTLY, one
    /// connection per request, writing the whole group before reading any
    /// response.
    ///
    /// HTTP/1.1 cannot multiplex: one request in flight per connection, so a
    /// group driven serially over a single keep-alive pays one FULL round
    /// trip per request — which is exactly the HN subresource shape
    /// (icon → css → gif → script, each member starting only after the
    /// previous one finished). Chrome instead fans a burst out over up to
    /// [`MAX_H1_GROUP_CONN`] connections per origin and, crucially, writes
    /// every request BEFORE reading any response, so the peer's think time
    /// for request N overlaps the send of request N+1. That is the socket
    /// expression of what [`H2Conn::roundtrip_many`] gives an h2 group with
    /// streams, and it is what makes the overlap visible on the wire.
    ///
    /// Each member keeps the single path's semantics exactly: a pooled
    /// connection that was already dead is retried once on a fresh socket
    /// (idempotent methods only), Early Hints are absorbed, keep-alive
    /// connections return to the pool, and every response is post-processed
    /// like any other. Members beyond the connection limit — and members
    /// whose connection could not be opened — run through the single path
    /// afterwards, which is what Chrome's queue-behind-a-free-connection
    /// amounts to here.
    ///
    /// `idxs` indexes `prepared`; `batch_timings` holds one started
    /// [`HopTiming`] per member in the same order and is filled with the
    /// phases that actually served each member (the group's connection opens
    /// are charged to the FIRST member's record, exactly as an h2 batch's
    /// single open is). Returns one result per member, in issue order.
    fn roundtrip_group_h1(
        &mut self,
        first: H1Conn,
        from_pool: bool,
        key: PoolKey,
        idxs: &[usize],
        prepared: &[Option<Request>],
        proxy: Option<&ProxyServer>,
        batch_timings: &mut [HopTiming],
    ) -> Vec<Result<Response, NetError>> {
        let mut results: Vec<Option<Result<Response, NetError>>> =
            (0..idxs.len()).map(|_| None).collect();
        // The wire form, decided ONCE for the group (same origin, same
        // proxy): a forwarded hop serializes in absolute-form, exactly as the
        // single path decides it per request.
        let first_url = &prepared[idxs[0]].as_ref().expect("group member").url;
        let absolute = matches!(self.proxy_hop(first_url, proxy), Ok(ProxyHop::Forward));
        let wire: Vec<Request> = idxs
            .iter()
            .map(|&i| {
                let req = prepared[i].as_ref().expect("group member");
                if absolute {
                    req.as_absolute_form()
                } else {
                    req.clone()
                }
            })
            .collect();

        // One connection per member, up to the per-origin fan-out: the pool's
        // idle sockets first (an earlier burst left them), then fresh opens.
        // The spare list is collected first: a `for` over a pool lock's
        // temporary guard would hold the lock across the whole loop body,
        // which then cannot put a connection back.
        let mut conns: Vec<Option<(H1Conn, bool)>> = Vec::with_capacity(idxs.len());
        conns.push(Some((first, from_pool)));
        let limit = idxs.len().min(MAX_H1_GROUP_CONN);
        let spares = self.pool.lock().expect("pool lock").take_up_to(&key, limit - 1);
        for spare in spares {
            match spare {
                Conn::H1(c) => conns.push(Some((c, true))),
                // A pooled h2 socket serves the same origin (ALPN is per
                // socket): put it back and stop fanning out — the member that
                // would have used it runs on the single path, which checks
                // the pool out again and finds it.
                other => {
                    self.pool_put(key.clone(), other);
                    break;
                }
            }
        }
        while conns.len() < limit {
            let url = prepared[idxs[conns.len()]]
                .as_ref()
                .expect("group member")
                .url
                .clone();
            match self.open_with_proxy(&url, proxy, &mut batch_timings[0], false) {
                Ok((Conn::H1(c), _)) => conns.push(Some((c, false))),
                // Open failure (or a transport without fan-out): the remaining
                // members run on the single path below.
                _ => break,
            }
        }

        // Write the whole group before reading any response: the peer starts
        // working on member 0 while member 1 is still going out, which is the
        // overlap the serialized form does not have.
        let mut live: Vec<(usize, H1Conn, bool)> = Vec::with_capacity(conns.len());
        for (slot, conn) in conns.iter_mut().enumerate() {
            let Some((mut c, pooled)) = conn.take() else {
                continue;
            };
            match c.send_request(&wire[slot]) {
                Ok(()) => {
                    // Dispatch starts here: everything before the write is
                    // this member's queue time.
                    batch_timings[slot].mark_queued();
                    live.push((slot, c, pooled));
                }
                // The write failed: this connection is dead and the member
                // fails with the error the single path would have reported.
                Err(e) => {
                    batch_timings[slot].finish(0, true);
                    results[slot] = Some(Err(e));
                }
            }
        }

        // Read the members in issue order: each one's response has been
        // arriving while the later ones were being written.
        for (slot, mut c, mut pooled) in live {
            let method = wire[slot].method.clone();
            let retryable = is_idempotent(&method);
            let mut retried = false;
            // (response, its TTFB, when its read started, when it completed,
            //  the error if it failed) — the per-member record the group
            // reports, instead of one shared "the batch returned".
            let outcome: (
                Option<Response>,
                Option<Duration>,
                Instant,
                Instant,
                Option<Instant>,
                Option<NetError>,
            ) = loop {
                let read_start = Instant::now();
                match c.read_response(&method) {
                    Ok(r) => {
                        let ttfb = c.take_first_byte_latency();
                        let headers_at = c.take_headers_at();
                        let completed = Instant::now();
                        break (Some(r), ttfb, read_start, completed, headers_at, None);
                    }
                    Err(e) if !retried && pooled && retryable && is_stale_conn_error(&e) => {
                        // Stale idle connection (the peer closed it while it
                        // sat in the pool): retry ONCE on a fresh socket —
                        // idempotent methods only, exactly as the single path
                        // does per request.
                        retried = true;
                        pooled = false;
                        let url = &prepared[idxs[slot]].as_ref().expect("group member").url;
                        let hop = &mut batch_timings[slot];
                        hop.stale_retry = true;
                        match self.open_with_proxy(url, proxy, hop, false) {
                            Ok((Conn::H1(mut fresh), _)) => {
                                if let Err(e2) = fresh.send_request(&wire[slot]) {
                                    break (None, None, read_start, Instant::now(), None, Some(e2));
                                }
                                c = fresh;
                            }
                            _ => break (None, None, read_start, Instant::now(), None, Some(e)),
                        }
                    }
                    Err(e) => break (None, None, read_start, Instant::now(), None, Some(e)),
                }
            };
            let (resp, ttfb, read_start, completed, headers_at, err) = outcome;
            let hop = &mut batch_timings[slot];
            if pooled {
                hop.mark_pooled();
            }
            match resp {
                Some(r) => {
                    // This member's own first byte and completion: members of
                    // a concurrent group finish at different instants, and a
                    // record that says otherwise is a fiction.
                    hop.mark_first_byte_at(
                        read_start
                            .checked_add(ttfb.unwrap_or_default())
                            .unwrap_or(read_start),
                    );
                    if let Some(at) = headers_at {
                        hop.mark_headers_at(at);
                    }
                    hop.mark_body_done_at(completed);
                    hop.finish_at(completed, r.status, false);
                    self.absorb_hints(c.take_early_hints());
                    if r.keep_alive {
                        self.pool_put(key.clone(), Conn::H1(c));
                    }
                    let req = prepared[idxs[slot]].as_ref().expect("group member");
                    results[slot] = Some(self.post_process_response(req, r));
                }
                None => {
                    hop.finish_at(completed, 0, true);
                    results[slot] = Some(Err(err.unwrap_or_else(|| {
                        NetError::MalformedHttp("h1 group member never completed".into())
                    })));
                }
            }
        }

        // Members that got no connection (beyond the fan-out, or an open
        // failure) run exactly as a single fetch would.
        for (slot, &i) in idxs.iter().enumerate() {
            if results[slot].is_some() {
                continue;
            }
            let Some(req) = &prepared[i] else { continue };
            let hop = &mut batch_timings[slot];
            hop.mark_queued();
            let r = self.dispatch_prepared(req, proxy, hop, &mut |_| {}, true);
            hop.finish(r.as_ref().map(|x| x.status).unwrap_or(0), r.is_err());
            results[slot] = Some(r);
        }

        // One ring entry per member, in issue order.
        for hop in batch_timings.iter() {
            self.record_hop_timing(hop);
        }
        results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(NetError::MalformedHttp(
                        "h1 group member was never dispatched".into(),
                    ))
                })
            })
            .collect()
    }

    /// KYVELIX-W300A: open (and pool) a connection to `url`'s origin WITHOUT
    /// sending a request — DNS, TCP, TLS and the HTTP/2 preface all happen
    /// now, so the first real request to the origin starts on a warm
    /// connection instead of paying two round trips of setup.
    ///
    /// KYVELIX-W300A: open (and pool) a connection to `url`'s origin WITHOUT
    /// sending a request — DNS, TCP, TLS and the HTTP/2 preface all happen
    /// now, so the first real request to the origin starts on a warm
    /// connection instead of paying two round trips of setup.
    ///
    /// A no-op when the pool already holds a fresh idle connection for the
    /// origin. This is the navigation-time call: a loader that knows the
    /// origins a page is about to need (the document host plus its
    /// `<link rel=preconnect>` hints / the subresource hosts it will
    /// discover) warms them while the document is still being parsed.
    pub fn preconnect(&mut self, url: &Url) -> Result<(), NetError> {
        let key = self.pool_key_with_proxy(&Request::get(url.clone()), self.config.proxy.as_ref())?;
        if self.pool.lock().expect("pool lock").has_idle(&key) {
            return Ok(());
        }
        // KYVELIX-W339A: a preconnect is connection setup with no request behind
        // it — its phases are observable through the NEXT request's pooled
        // record, so the open hop itself is not pushed onto the ring.
        let mut pre = HopTiming::start("PRECONNECT", url.as_str());
        // Preconnect carries no request, so no early data: the next request on
        // this socket could be non-idempotent (KYVELIX-W414A).
        let (conn, _) = self.open_with_proxy(url, self.config.proxy.as_ref(), &mut pre, false)?;
        self.pool_put(key, conn);
        Ok(())
    }

    /// KYVELIX-W300A: whether this client's Alt-Svc cache currently holds a
    /// live HTTP/3 target for `url`'s origin — the condition under which the
    /// single path would attempt QUIC first. [`Client::fetch_many`] checks it
    /// so a batched group never bypasses an origin's h3 advertisement (and
    /// its TCP fallback) by forcing the requests onto a pooled h2 socket.
    fn h3_target_cached(&self, url: &Url) -> bool {
        if !self.config.h3_enabled || !h3_env_on() {
            return false;
        }
        let (Ok(host), Ok(port)) = (urlh::host(url), urlh::port(url)) else {
            return false;
        };
        match self.alt_svc.lock() {
            Ok(cache) => cache.h3_target(&host, port).is_some(),
            Err(_) => false,
        }
    }

    /// KYVELIX-W300A: preconnect every URL's origin, resolving all the hosts
    /// in PARALLEL first (the `getaddrinfo` calls are the part that would
    /// otherwise serialize), then opening one connection per URL.
    ///
    /// Errors are per-URL and best-effort: a host that fails to resolve or
    /// connect simply has no warm connection, and its first real request pays
    /// the normal setup.
    pub fn preconnect_all(&mut self, urls: &[Url]) -> Vec<Result<(), NetError>> {
        // Distinct hosts, resolved concurrently into the shared DNS cache.
        let mut hosts: Vec<(String, u16)> = Vec::new();
        for u in urls {
            if let (Ok(host), Ok(port)) = (urlh::host(u), urlh::port(u)) {
                if !hosts.contains(&(host.clone(), port)) {
                    hosts.push((host, port));
                }
            }
        }
        self.dns.warm_all(&hosts);
        urls.iter().map(|u| self.preconnect(u)).collect()
    }

    /// KYVELIX-W462A: resolve `hosts` with bounded concurrency (at most
    /// `max_concurrency` resolver calls in flight), populating this client's
    /// per-identity DNS cache. Used by the dns-prefetch path so a page naming
    /// many third-party hosts does not spawn one thread per host.
    pub fn warm_dns_bounded(&self, hosts: &[(String, u16)], max_concurrency: usize) {
        if hosts.is_empty() {
            return;
        }
        let workers = max_concurrency.max(1).min(hosts.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let dns = Arc::clone(&self.dns);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let _ = std::thread::Builder::new()
                    .name("kyvelix-dns".into())
                    .stack_size(256 * 1024)
                    .spawn_scoped(scope, || loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= hosts.len() {
                            break;
                        }
                        let (host, port) = &hosts[i];
                        let _ = dns.resolve(host, *port);
                    });
            }
        });
    }

    /// KYVELIX-W462A: auto-preconnect a set of origins with bounded
    /// concurrency. Each origin is warmed on THIS client's per-identity pool
    /// and DNS cache (siblings share both), so no cross-identity reuse is
    /// possible; an origin already holding an idle connection is a no-op.
    /// Returns the number of distinct origins considered. Kill switch:
    /// `KYVELIX_NET_AUTO_PRECONNECT=0` (or `KYVELIX_NET_PRECONNECT=0`).
    pub fn preconnect_origins(&mut self, origins: &[Url]) -> usize {
        if !crate::preload::auto_preconnect_enabled() {
            return 0;
        }
        let mut unique: Vec<Url> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for u in origins {
            if !matches!(u.scheme(), "http" | "https") {
                continue;
            }
            let key = u.origin().ascii_serialization();
            if seen.iter().any(|s| *s == key) {
                continue;
            }
            seen.push(key);
            unique.push(u.clone());
        }
        let n = unique.len();
        if n == 0 {
            return 0;
        }
        if n == 1 {
            let _ = self.preconnect(&unique[0]);
            return 1;
        }
        let workers = crate::preload::auto_preconnect_concurrency().min(n);
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(unique)));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let mut worker = self.sibling();
            let q = Arc::clone(&queue);
            if let Ok(h) = std::thread::Builder::new()
                .name("kyvelix-preconnect".into())
                .stack_size(512 * 1024)
                .spawn(move || loop {
                    let next = {
                        q.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .pop_front()
                    };
                    let Some(url) = next else { break };
                    let _ = worker.preconnect(&url);
                })
            {
                handles.push(h);
            }
        }
        for h in handles {
            let _ = h.join();
        }
        n
    }

    /// KYVELIX-W462A: scan `html` for every origin it names (explicit
    /// `<link rel=preconnect>` / `<link rel=dns-prefetch>` hints plus the
    /// origins of subresource tags) and warm them on this client's
    /// per-identity pool/DNS cache. `dns-prefetch` origins only resolve DNS;
    /// preconnect/subresource origins open a normal connection (same persona
    /// ClientHello, same identity, no request bytes). The document's own
    /// origin is skipped (the navigation already connected to it). Bounded
    /// concurrency; kill switch `KYVELIX_NET_AUTO_PRECONNECT=0` (or
    /// `KYVELIX_NET_PRECONNECT=0`). Returns the number of origins warmed.
    pub fn preconnect_origins_from_html(&mut self, base: &Url, html: &str) -> usize {
        if !crate::preload::auto_preconnect_enabled() {
            return 0;
        }
        let hints = crate::preload::scan_origin_hints(base, html);
        self.preconnect_origins_from_hints(base, &hints)
    }

    /// KYVELIX-W540A: same as [`Client::preconnect_origins_from_html`] for a
    /// caller that already scanned the document (e.g. an HTML streaming
    /// driver or cdp's pre-check), so the HTML is scanned once instead of
    /// twice. Does not retain or copy the HTML.
    pub fn preconnect_origins_from_hints(
        &mut self,
        base: &Url,
        hints: &[crate::preload::OriginHint],
    ) -> usize {
        if !crate::preload::auto_preconnect_enabled() {
            return 0;
        }
        let (connect_origins, dns_hosts) = plan_preconnect_origins(base, hints);
        let mut warmed = 0usize;
        if !dns_hosts.is_empty() {
            self.warm_dns_bounded(&dns_hosts, crate::preload::auto_preconnect_concurrency());
            warmed += dns_hosts.len();
        }
        if !connect_origins.is_empty() {
            warmed += self.preconnect_origins(&connect_origins);
        }
        warmed
    }

    /// KYVELIX-W540A: run a planned preconnect job on the shared bounded
    /// worker pool with a sibling client (same per-identity pool and DNS
    /// cache). The HTML is never copied: planning happens in the caller on the
    /// borrowed `&str`, and only the compact origin lists move to the worker.
    fn spawn_preconnect_plan(
        &self,
        connect_origins: Vec<Url>,
        dns_hosts: Vec<(String, u16)>,
    ) -> Option<crate::preconnect_pool::PreconnectTask> {
        if connect_origins.is_empty() && dns_hosts.is_empty() {
            return None;
        }
        let mut worker = self.sibling();
        let rx = crate::preconnect_pool::submit(move || {
            if !crate::preload::auto_preconnect_enabled() {
                return 0;
            }
            let mut warmed = 0usize;
            if !dns_hosts.is_empty() {
                worker.warm_dns_bounded(&dns_hosts, crate::preload::auto_preconnect_concurrency());
                warmed += dns_hosts.len();
            }
            if !connect_origins.is_empty() {
                warmed += worker.preconnect_origins(&connect_origins);
            }
            warmed
        })?;
        Some(crate::preconnect_pool::PreconnectTask::new(rx))
    }

    /// KYVELIX-W540A: non-blocking variant of
    /// [`Client::preconnect_origins_from_html`] for the navigation hook.
    /// Scans the borrowed `&str` synchronously (no full-HTML clone — before
    /// this copied the whole document into a `String`), then hands only the
    /// compact origin plan to a bounded shared worker pool (no OS thread per
    /// navigation) with a sibling client (same per-identity pool and DNS
    /// cache). Returns immediately so the preconnect overlaps the document
    /// parse. Returns `None` when the kill switch is off, the document names
    /// no warmable origin, or the bounded queue is full.
    pub fn spawn_preconnect_origins_from_html(
        &self,
        base: &Url,
        html: &str,
    ) -> Option<crate::preconnect_pool::PreconnectTask> {
        if !crate::preload::auto_preconnect_enabled() {
            return None;
        }
        let hints = crate::preload::scan_origin_hints(base, html);
        let (connect_origins, dns_hosts) = plan_preconnect_origins(base, &hints);
        self.spawn_preconnect_plan(connect_origins, dns_hosts)
    }

    /// KYVELIX-W540A: non-blocking variant taking pre-scanned hints (avoids
    /// a duplicate HTML scan when the caller already ran
    /// [`crate::preload::scan_origin_hints`] or a streaming
    /// `PreloadScanner`). Keeps kill switch / isolation / bounds identical.
    pub fn spawn_preconnect_origins_from_hints(
        &self,
        base: &Url,
        hints: &[crate::preload::OriginHint],
    ) -> Option<crate::preconnect_pool::PreconnectTask> {
        if !crate::preload::auto_preconnect_enabled() {
            return None;
        }
        let (connect_origins, dns_hosts) = plan_preconnect_origins(base, hints);
        self.spawn_preconnect_plan(connect_origins, dns_hosts)
    }

    /// KYVELIX-W462A: non-blocking variant of [`Client::preconnect_origins`].
    /// KYVELIX-W540A: runs on the shared bounded preconnect worker pool
    /// instead of spawning a thread per call.
    pub fn spawn_preconnect_origins(
        &self,
        origins: &[Url],
    ) -> Option<crate::preconnect_pool::PreconnectTask> {
        if !crate::preload::auto_preconnect_enabled() {
            return None;
        }
        let mut worker = self.sibling();
        let origins = origins.to_vec();
        let rx = crate::preconnect_pool::submit(move || {
            if !crate::preload::auto_preconnect_enabled() {
                return 0;
            }
            worker.preconnect_origins(&origins)
        })?;
        Some(crate::preconnect_pool::PreconnectTask::new(rx))
    }

    // ------------------------------------------------------------------
    // KYVELIX-W446A: navigation-origin prewarm (crates/net side).
    //
    // A prewarm is a deliberate connect with no request: DNS + TCP + TLS +
    // the HTTP/2 client preface (SETTINGS) are started as soon as a job's
    // navigation URL is known, on the SAME per-(persona_profile, identity)
    // shared pool W401A/W407A use, and the resulting socket is left in the
    // pool for the navigation's own Client to reuse. It reserves the pool's
    // single-flight open slot, so a navigation that starts while the
    // handshake is still running waits for this open instead of racing a
    // second TCP+TLS handshake.
    // ------------------------------------------------------------------

    /// KYVELIX-W446A: whether this client participates in the shared
    /// per-identity pool at all (named identity + `KYVELIX_NET_SHARED_POOL`
    /// on). An un-named/private client has no pool another Client can reuse,
    /// so prewarm reports `Unshared` instead of wasting a handshake.
    pub(crate) fn prewarm_scope_shared(&self) -> bool {
        self.shared_pool
    }

    /// KYVELIX-W446A: the shared pool handle (lets a `PrewarmHandle` cancel /
    /// idle-close its own pooled connection after the worker exits).
    pub(crate) fn prewarm_pool_handle(&self) -> Arc<Mutex<ConnPool>> {
        Arc::clone(&self.pool)
    }

    /// KYVELIX-W446A: a live, non-cooled-down HTTP/3 Alt-Svc target for `url`
    /// under this client's `(profile, identity)` scope, if the H3 path would
    /// be tried first. Used by prewarm to avoid warming a TCP socket the
    /// navigation will not use; the H3 path itself is untouched.
    pub(crate) fn prewarm_h3_target(&self, url: &Url) -> Option<(String, u16)> {
        if !self.config.h3_enabled || !h3_env_on() || !urlh::is_secure(url) {
            return None;
        }
        // A proxy hop (not bypassed) disables QUIC for this request.
        if let Some(px) = self.config.proxy.as_ref() {
            let active = !matches!(px.proxy_type, ProxyType::NoProxy)
                && !proxy::bypass_matches(url, &self.config.proxy_bypass);
            if active {
                return None;
            }
        }
        let (Ok(host), Ok(port)) = (urlh::host(url), urlh::port(url)) else {
            return None;
        };
        let cache = self.alt_svc.lock().ok()?;
        cache.h3_target(&host, port)
    }

    /// KYVELIX-W446A: reserve the pool open slot for `url`'s origin, open the
    /// connection (DNS + TCP + TLS + h2 preface + a bounded server-SETTINGS
    /// pump), and pool it under `owner`. Cancellation is checked before the
    /// open, after the open (drop + release slot), and after pooling (evict if
    /// not yet used by a request).
    pub(crate) fn prewarm_execute(
        &self,
        url: &Url,
        owner: u64,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<PrewarmExecOutcome, PrewarmExecError> {
        use std::sync::atomic::Ordering;
        if cancel.load(Ordering::SeqCst) {
            return Err(PrewarmExecError::Cancelled);
        }
        let key = match self.pool_key_with_proxy(
            &Request::get(url.clone()),
            self.config.proxy.as_ref(),
        ) {
            Ok(k) => k,
            Err(e) => return Err(PrewarmExecError::Net(e)),
        };
        {
            let mut pool = self.pool.lock().expect("pool lock");
            if pool.has_idle(&key) {
                return Ok(PrewarmExecOutcome::AlreadyWarm);
            }
            if pool.opening_count(&key) > 0 {
                return Ok(PrewarmExecOutcome::Opening);
            }
            if !pool.try_reserve_open(&key, crate::shared_pool::burst_max_conns(), 0) {
                return Ok(PrewarmExecOutcome::Opening);
            }
        }
        let started = Instant::now();
        let mut hop = HopTiming::start("PREWARM", url.as_str());
        let opened = self.open_prewarm_with_proxy(url, self.config.proxy.as_ref(), &mut hop);
        let (conn, _absolute, pumped) = match opened {
            Ok(c) => c,
            Err(e) => {
                self.pool
                    .lock()
                    .expect("pool lock")
                    .finish_open(&key, None, 0);
                return if cancel.load(Ordering::SeqCst) {
                    Err(PrewarmExecError::Cancelled)
                } else {
                    Err(PrewarmExecError::Net(e))
                };
            }
        };
        if cancel.load(Ordering::SeqCst) {
            self.pool
                .lock()
                .expect("pool lock")
                .finish_open(&key, None, 0);
            return Err(PrewarmExecError::Cancelled);
        }
        let protocol = match &conn {
            Conn::H2(_) => "h2",
            _ => "h1",
        };
        let info = PrewarmConnInfo {
            protocol,
            tls_resumed: hop.tls_resumed,
            pumped_settings: pumped,
            dns_ms: hop.t_dns().as_secs_f64() * 1e3,
            tcp_ms: hop.t_tcp().as_secs_f64() * 1e3,
            tls_ms: hop.t_tls().as_secs_f64() * 1e3,
            total_ms: started.elapsed().as_secs_f64() * 1e3,
        };
        self.pool
            .lock()
            .expect("pool lock")
            .finish_prewarm(&key, conn, owner);
        if cancel.load(Ordering::SeqCst) {
            self.pool
                .lock()
                .expect("pool lock")
                .remove_prewarmed_unused(owner);
            return Err(PrewarmExecError::Cancelled);
        }
        Ok(PrewarmExecOutcome::Connected(info))
    }

    /// KYVELIX-W247A: add the `Available-Dictionary` request header.
    ///
    /// Returns `req` untouched unless this client holds a registered
    /// dictionary that serves the request's URL and destination — the CDT
    /// draft's rule is that a dictionary is only offered to the origin that
    /// registered it, for the URL patterns and destinations its
    /// `Use-As-Dictionary` named. A caller that already set the header (a test
    /// asserting the engine does NOT offer one) keeps its value.
    ///
    /// `Dictionary-ID` rides along whenever a dictionary is offered: it names
    /// the offered dictionary's `id`, which is how an origin tells which of
    /// its dictionaries the client actually picked.
    fn offer_available_dictionaries<'a>(&self, req: &'a Request) -> Cow<'a, Request> {
        if req.headers.contains(dictionary::AVAILABLE_DICTIONARY) {
            return Cow::Borrowed(req);
        }
        let dest = req
            .fetch_metadata
            .as_ref()
            .map(|m| m.dest)
            .unwrap_or(fetch_metadata::FetchDest::Empty);
        let store = self.dictionaries.lock().expect("dictionary lock");
        let Some(value) = store.available_dictionary(&req.url, dest) else {
            return Cow::Borrowed(req);
        };
        let id = store.dictionary_id(&req.url, dest);
        drop(store);
        let mut req = req.clone();
        req.headers.append(dictionary::AVAILABLE_DICTIONARY, &value);
        if let Some(id) = id {
            req.headers.append(dictionary::DICTIONARY_ID, &id);
        }
        Cow::Owned(req)
    }

    /// KYVELIX-W247A: register the dictionary `resp` advertises, if any.
    ///
    /// Must be called with the response body already content-decoded: the
    /// dictionary's content IS the body, and a dictionary response may itself
    /// be `gzip`/`br`/`zstd`/`dcb`/`dcz` encoded.
    ///
    /// A `Clear-Site-Data: "cache"` / `"cookies"` response drops the whole
    /// store first — the CDT draft ties dictionary lifetime to those two
    /// directives, and a `"storage"` clear must NOT drop them.
    fn learn_dictionary(&self, url: &Url, resp: &Response) {
        if clears_dictionaries(resp) {
            self.clear_dictionaries();
        }
        let mut store = self.dictionaries.lock().expect("dictionary lock");
        store.register(url, &resp.headers, &resp.body);
    }

    /// KYVELIX-W247A: a `dcb`/`dcz` dictionary resolver backed by this client's
    /// store, for [`content_encoding::decode_response_with_dictionaries`].
    fn dictionary_lookup(&self) -> impl Fn(&[u8; 32]) -> Option<Vec<u8>> + '_ {
        // KYVELIX-W502A: lock per lookup and clone only the dictionary the
        // payload names (was snapshotting + cloning every registered
        // dictionary on every response). `learn_dictionary` runs after the
        // decode returns, so this lock is never held across it.
        move |hash: &[u8; 32]| {
            let store = self.dictionaries.lock().expect("dictionary lock");
            store.lookup(hash).map(|b| b.to_vec())
        }
    }

    /// KYVELIX-W247A: register a dictionary from outside a fetch.
    ///
    /// This is the entry point for the `<link rel=compression-dictionary>`
    /// path: the element's fetch is an ordinary request, so it lands in
    /// [`Client::fetch`] and is registered automatically — a caller that
    /// obtained the dictionary bytes some other way (a service worker, a
    /// test) uses this instead. Returns the hash it was stored under.
    pub fn register_dictionary(
        &mut self,
        url: &Url,
        headers: &Headers,
        body: &[u8],
    ) -> Option<[u8; 32]> {
        self.dictionaries
            .lock()
            .expect("dictionary lock")
            .register(url, headers, body)
    }

    /// KYVELIX-W247A: the `Available-Dictionary` value for a request to `url`
    /// with destination `dest`, or `None` when nothing registered serves it.
    pub fn available_dictionary(
        &self,
        url: &Url,
        dest: fetch_metadata::FetchDest,
    ) -> Option<String> {
        self.dictionaries
            .lock()
            .expect("dictionary lock")
            .available_dictionary(url, dest)
    }

    /// KYVELIX-W247A: the `Dictionary-ID` value for a request to `url` with
    /// destination `dest` — the offered dictionary's `id`, quoted.
    pub fn dictionary_id(&self, url: &Url, dest: fetch_metadata::FetchDest) -> Option<String> {
        self.dictionaries
            .lock()
            .expect("dictionary lock")
            .dictionary_id(url, dest)
    }

    /// KYVELIX-W247A: the bytes of the dictionary stored under `hash`.
    pub fn dictionary_bytes(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
        self.dictionaries
            .lock()
            .expect("dictionary lock")
            .lookup(hash)
            .map(|b| b.to_vec())
    }

    /// KYVELIX-W247A: how many dictionaries this client has registered.
    pub fn dictionary_count(&self) -> usize {
        self.dictionaries.lock().expect("dictionary lock").len()
    }

    /// KYVELIX-W247A: drop every registered dictionary.
    pub fn clear_dictionaries(&self) {
        self.dictionaries.lock().expect("dictionary lock").clear();
    }

    /// KYVELIX-W401B: pick (or open) a shared h2 driver for one request and
    /// reserve a stream slot on it. Scaling rules:
    ///
    /// * least-loaded connection wins;
    /// * if every live connection already has >= `burst_conn_streams()`
    ///   streams in flight and fewer than `burst_max_conns()` exist, open
    ///   another (single-flighted through the per-key gate);
    /// * cold start opens the first connection under that same gate;
    /// * non-h2 / existing h1 idle connections keep the ordinary path.
    fn acquire_shared_h2(
        &mut self,
        key: &PoolKey,
        url: &Url,
        proxy: Option<&ProxyServer>,
        hop: &mut HopTiming,
    ) -> Result<Option<(Arc<SharedH2>, bool)>, NetError> {
        let threshold = crate::shared_pool::burst_conn_streams();
        let max_conns = crate::shared_pool::burst_max_conns();
        let secure = urlh::is_secure(url);
        let mut waited = std::time::Duration::ZERO;
        let wait_start = std::time::Instant::now();
        // Wait up to the connect budget for the FIRST drivers of a burst to
        // land; falling through earlier would exceed the per-key cap.
        let wait_budget = self.config.connect_timeout + std::time::Duration::from_secs(1);
        // Once at least one driver exists, wait only a short grace for the
        // remaining parallel opens so one slow handshake cannot hold the tail
        // of the burst behind it.
        let mut settle = std::time::Duration::ZERO;
        let mut settle_start: Option<std::time::Instant> = None;
        let mut counted_wait = false;
        const SETTLE_GRACE: std::time::Duration = std::time::Duration::from_millis(25);

        loop {
            enum Step {
                Use(Arc<SharedH2>),
                Open,
                WaitCold,
                WaitSettle,
                NoShared,
            }
            let mut pool = self.pool.lock().expect("pool lock");
            let step = {
                let list = pool.shared_h2_list(key);
                let opening = pool.opening_count(key);
                if !list.is_empty() {
                    let min = list[0].inflight();
                    // Let a burst's parallel opens all land before assigning
                    // requests: an early waiter would otherwise pile onto the
                    // first finished connection while later ones are idle.
                    if opening > 0 && settle < SETTLE_GRACE {
                        Step::WaitSettle
                    } else if min < threshold || list.len() >= max_conns || !secure {
                        // Least-loaded connection wins; reserve atomically.
                        let d = Arc::clone(&list[0]);
                        d.reserve_slot();
                        Step::Use(d)
                    } else if pool.try_reserve_open(key, max_conns, list.len()) {
                        Step::Open
                    } else {
                        let d = Arc::clone(&list[0]);
                        d.reserve_slot();
                        Step::Use(d)
                    }
                } else if !secure {
                    Step::NoShared
                } else if pool.has_non_shared_idle(key) {
                    Step::NoShared
                } else if opening == 0 {
                    if pool.try_reserve_open(key, max_conns, 0) {
                        Step::Open
                    } else {
                        Step::NoShared
                    }
                } else {
                    // Cold burst: the FIRST connect is single-flight (a lone
                    // tab, or a second tab racing it, waits for it). Once a
                    // third tab queues up, the burst is real, so open the
                    // remaining connections in parallel up to `max_conns` —
                    // waiting a whole handshake per socket would serialize the
                    // burst behind the slowest RTT.
                    let queued = pool.waiting_count(key) + if counted_wait { 0 } else { 1 };
                    if queued >= COLD_FANOUT_WAITERS && pool.try_reserve_open(key, max_conns, 0) {
                        Step::Open
                    } else {
                        if !counted_wait {
                            pool.add_waiter(key);
                            counted_wait = true;
                        }
                        Step::WaitCold
                    }
                }
            };
            match step {
                Step::Use(d) => {
                    drop(pool);
                    if counted_wait {
                        self.pool.lock().expect("pool lock").remove_waiter(key);
                    }
                    return Ok(Some((d, true)));
                }
                Step::NoShared => {
                    drop(pool);
                    if counted_wait {
                        self.pool.lock().expect("pool lock").remove_waiter(key);
                    }
                    return Ok(None);
                }
                Step::WaitCold => {
                    if waited >= wait_budget {
                        drop(pool);
                        if counted_wait {
                            self.pool.lock().expect("pool lock").remove_waiter(key);
                        }
                        return Ok(None);
                    }
                    // KYVELIX-W519A: block on the pool condvar until an open
                    // completes (was a 1 ms sleep-poll loop).
                    let left = wait_budget - waited;
                    let cv = Arc::clone(&pool.cv);
                    let (g, _) = cv
                        .wait_timeout(pool, left)
                        .unwrap_or_else(|p| p.into_inner());
                    drop(g);
                    waited = wait_start.elapsed();
                }
                Step::WaitSettle => {
                    let start = *settle_start.get_or_insert_with(std::time::Instant::now);
                    let left = SETTLE_GRACE.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        settle = SETTLE_GRACE;
                        drop(pool);
                        continue;
                    }
                    let cv = Arc::clone(&pool.cv);
                    let (g, _) = cv
                        .wait_timeout(pool, left)
                        .unwrap_or_else(|p| p.into_inner());
                    drop(g);
                    settle = start.elapsed();
                }
                Step::Open => {
                    drop(pool);
                    if counted_wait {
                        self.pool.lock().expect("pool lock").remove_waiter(key);
                    }
                    // KYVELIX-W414A: no 0-RTT on a shared h2 driver open —
                    // another tab's POST could be the first request the driver
                    // writes on this socket, and a non-idempotent request must
                    // never ride early data.
                    let opened = self.open_with_proxy(url, proxy, hop, false);
                    let (driver, keep) = match opened {
                        Ok((Conn::H2(c), _)) => {
                            let d = SharedH2::new(c);
                            d.reserve_slot();
                            (Some(Arc::clone(&d)), Some(d))
                        }
                        Ok((other, _)) => {
                            // ALPN chose HTTP/1.1 (or plaintext): not a shared
                            // h2 driver. Keep the socket in the pool so the
                            // ordinary path reuses it instead of paying a
                            // second TCP+TLS handshake.
                            self.pool.lock().expect("pool lock").finish_open(key, None, 0);
                            self.pool_put(key.clone(), other);
                            return Ok(None);
                        }
                        Err(e) => {
                            self.pool.lock().expect("pool lock").finish_open(key, None, 0);
                            return Err(e);
                        }
                    };
                    self.pool
                        .lock()
                        .expect("pool lock")
                        .finish_open(key, driver.clone(), self.pool_owner);
                    // KYVELIX-W401B: let the burst's parallel opens settle
                    // before any opener submits its first request. Otherwise
                    // the fastest connection sends a small batch, and tabs
                    // assigned to it later queue behind that batch for a
                    // whole extra RTT. Waiting for the slowest handshake is
                    // what the pre-pool baseline paid anyway.
                    // KYVELIX-W519A: condvar wait instead of 1 ms polling.
                    let mut settle_wait = std::time::Duration::ZERO;
                    let settle_deadline = std::time::Instant::now() + wait_budget;
                    while keep.is_some() && settle_wait < wait_budget {
                        let pool = self.pool.lock().expect("pool lock");
                        let open_left = pool.opening_count(key);
                        if open_left == 0 {
                            break;
                        }
                        let left = settle_deadline
                            .saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        let cv = Arc::clone(&pool.cv);
                        let (g, _) = cv
                            .wait_timeout(pool, left)
                            .unwrap_or_else(|p| p.into_inner());
                        drop(g);
                        settle_wait = settle_deadline
                            .saturating_duration_since(std::time::Instant::now());
                    }
                    match keep {
                        Some(d) => return Ok(Some((d, false))),
                        None => return Ok(None),
                    }
                }
            }
        }
    }

    /// KYVELIX-W401A: submit one request to a shared h2 driver and fold its
    /// reply into this hop's timing. `pooled` is false only for the tab that
    /// just opened the connection and is paying its connect/TLS phases.
    ///
    /// `Ok(None)` means "the shared connection died and the request is
    /// idempotent — re-open on the ordinary path"; a non-idempotent request
    /// that may already be on the wire surfaces the error instead of being
    /// re-sent.
    fn submit_shared(
        &mut self,
        shared: &Arc<SharedH2>,
        req: &Request,
        hop: &mut HopTiming,
        pooled: bool,
    ) -> Result<Option<Response>, NetError> {
        match shared.request_reserved(req.clone()) {
            Ok(reply) => {
                self.absorb_hints(reply.early_hints);
                if pooled {
                    hop.mark_pooled();
                }
                if let Some(at) = reply.first_byte {
                    hop.mark_first_byte_at(at);
                } else {
                    hop.mark_first_byte(None);
                }
                if let Some(at) = reply.headers_at {
                    hop.mark_headers_at(at);
                }
                match reply.result {
                    Ok(r) => Ok(Some(r)),
                    Err(e) => {
                        self.pool.lock().expect("pool lock").evict_dead();
                        if !is_idempotent(&req.method) {
                            return Err(e);
                        }
                        hop.stale_retry = true;
                        if pooled {
                            hop.reset_connection_marks();
                        }
                        Ok(None)
                    }
                }
            }
            Err(_) => {
                self.pool.lock().expect("pool lock").evict_dead();
                if !is_idempotent(&req.method) {
                    return Err(NetError::MalformedHttp(
                        "shared h2 driver closed".into(),
                    ));
                }
                hop.stale_retry = true;
                if pooled {
                    hop.reset_connection_marks();
                }
                Ok(None)
            }
        }
    }

    /// The TCP hop: pooled keep-alive → stale-conn retry → fresh open (ALPN
    /// picks h2 vs h1). Split out of [`Client::fetch_once`] by W98A so
    /// the H3 attempt can sit in front of it without touching it.
    ///
    /// KYVELIX-W137A: the stale-conn retry now POOLS the fresh connection it
    /// opened (it used to drop a perfectly good keep-alive socket, so every
    /// request after a server-side idle close paid a new TCP+TLS handshake),
    /// and the retry is gated on idempotency (GET/HEAD) — re-issuing a POST
    /// whose request bytes were already delivered could submit it twice.
    /// KYVELIX-W155A: takes the proxy explicitly, and answers a `407` from a
    /// proxy hop with one authenticated retry (see the tail of the body).
    fn fetch_once_tcp_with_proxy(
        &mut self,
        req: &Request,
        proxy: Option<&ProxyServer>,
        hop: &mut HopTiming,
        sink: BodyChunkSink<'_>,
        allow_shared_h2: bool,
    ) -> Result<Response, NetError> {
        let key = self.pool_key_with_proxy(req, proxy)?;
        // A forwarded plaintext hop serializes in absolute-form; every other
        // hop (direct, tunnel, secure) keeps origin-form. Decided from the
        // hop, so a pooled connection and a freshly opened one agree.
        let absolute = matches!(self.proxy_hop(&req.url, proxy)?, ProxyHop::Forward);
        // KYVELIX-W502A: borrow the caller's request on the common origin-form
        // path instead of cloning it for every hop.
        let absolute_req;
        let req: &Request = if absolute {
            absolute_req = req.as_absolute_form();
            &absolute_req
        } else {
            req
        };
        // KYVELIX-W401A: shared per-identity h2. Concurrent tabs submit to the
        // same driver (coalesced into one stream group); sequential tabs clone
        // the driver out of the shared pool without checking it out. A COLD
        // pool is single-flighted: one tab opens + pools the driver before its
        // first request, so 20 simultaneously-started tabs pay one handshake.
        let mut shared_success: Option<Response> = None;
        if allow_shared_h2 && self.shared_pool && !absolute {
            if let Some((shared, pooled)) =
                self.acquire_shared_h2(&key, &req.url, proxy, hop)?
            {
                shared_success = self.submit_shared(&shared, req, hop, pooled)?;
            }
        }
        let resp = if let Some(r) = shared_success {
            r
        } else {
        let mut conn = self.pool.lock().expect("pool lock").take(&key);
        match conn.take() {
            Some(mut c) => {
                // KYVELIX-W339A: a pooled keep-alive pays no connect/TLS phase.
                hop.mark_pooled();
                // KYVELIX-W690A: count the body bytes this hop hands to the
                // caller's sink. A pooled stale-retry is only sound while
                // NOTHING of the response has been observed yet — see
                // [`stale_retry_allowed`].
                let sink_bytes = std::cell::Cell::new(0usize);
                let mut counting_sink = |chunk: &[u8]| {
                    sink_bytes.set(sink_bytes.get().saturating_add(chunk.len()));
                    (*sink)(chunk);
                };
                match c.roundtrip(req, &mut counting_sink) {
                    Ok(r) => {
                        let ttfb = c.take_first_byte_latency();
                        let headers_at = c.take_headers_at();
                        // KYVELIX-W181A: keep the hop's Early Hints before the
                        // connection goes back into the pool.
                        self.absorb_early_hints(&mut c);
                        if r.keep_alive {
                            self.pool_put(key, c);
                        }
                        hop.mark_first_byte(ttfb);
                        if let Some(at) = headers_at {
                            hop.mark_headers_at(at);
                        }
                        r
                    }
                    // Stale idle connection (the server closed it while it sat in
                    // the pool): retry ONCE on a fresh socket — and only for
                    // idempotent methods, since the request bytes may already have
                    // been delivered to a server that then hung up.
                    //
                    // KYVELIX-W690A: ALSO only when no part of the response has
                    // been observed yet (no head parsed, no body byte handed to
                    // the sink). An `Interrupted`/`UnexpectedEof` that escapes
                    // after the head and after body chunks reached the sink would
                    // otherwise re-run the request on a fresh socket and append
                    // the whole body a second time to the caller's buffer. This
                    // mirrors the W457A 0-RTT arm below, which gates on
                    // `take_headers_at().is_none()` alone.
                    Err(e) => {
                        let no_head = c.take_headers_at().is_none();
                        if !stale_retry_allowed(&e, &req.method, no_head, sink_bytes.get()) {
                            // Any other error evicts the connection with it (the
                            // `Conn` is dropped, never returned to the pool).
                            return Err(e);
                        }
                        // The stale conn is evicted here: `c` is shadowed and dropped.
                        hop.stale_retry = true;
                        hop.reset_connection_marks();
                        let (mut c, _) = self.open_with_proxy(&req.url, proxy, hop, false)?;
                        let r = c.roundtrip(req, &mut counting_sink)?;
                        let ttfb = c.take_first_byte_latency();
                        let headers_at = c.take_headers_at();
                        self.absorb_early_hints(&mut c);
                        if r.keep_alive {
                            self.pool_put(key, c);
                        }
                        hop.mark_first_byte(ttfb);
                        if let Some(at) = headers_at {
                            hop.mark_headers_at(at);
                        }
                        r
                    }
                }
            }
            None => {
                // KYVELIX-W414A: a fresh connection for an idempotent GET/HEAD
                // may offer TLS 1.3 early data (0-RTT) when a cached ticket
                // exists. If the server rejects early data, BoringSSL surfaces
                // SSL_ERROR_EARLY_DATA_REJECTED on the first read/write; retry
                // EXACTLY once on a fresh 1-RTT connection. GET/HEAD are
                // idempotent, so the (already-discarded) 0-RTT attempt plus the
                // retry cannot double a side effect. Non-idempotent methods
                // never enable early data in the first place.
                let mut allow_early = is_idempotent(&req.method)
                    && crate::tls::early_data_enabled()
                    && !self.suppress_0rtt_next_open;
                self.suppress_0rtt_next_open = false;
                let mut attempts = 0u8;
                loop {
                    attempts += 1;
                    match self.open_with_proxy(&req.url, proxy, hop, allow_early) {
                        Ok((mut c, _)) => match c.roundtrip(req, &mut *sink) {
                            Ok(r) => {
                                let ttfb = c.take_first_byte_latency();
                                let headers_at = c.take_headers_at();
                                self.absorb_early_hints(&mut c);
                                if r.keep_alive {
                                    self.pool_put(key.clone(), c);
                                }
                                hop.mark_first_byte(ttfb);
                                if let Some(at) = headers_at {
                                    hop.mark_headers_at(at);
                                }
                                break r;
                            }
                            Err(e)
                                if allow_early
                                    && attempts == 1
                                    && is_idempotent(&req.method)
                                    && crate::tls::is_early_data_rejected(&e) =>
                            {
                                // The peer declined 0-RTT. Its handshake state
                                // cannot be continued through the wrapper (it
                                // exposes no SSL_reset_early_data_reject), so
                                // follow RFC 8446 D.3 with a FRESH connection
                                // and early data off.
                                drop(c);
                                self.note_early_data_rejection(&req.url);
                                allow_early = false;
                                hop.stale_retry = true;
                                hop.reset_connection_marks();
                            }
                            Err(e) => {
                                // KYVELIX-W457A belt: a server may accept the
                                // 0-RTT ticket yet close the connection without
                                // answering (e.g. it dropped the early-data
                                // request). Retry an idempotent GET/HEAD ONCE
                                // on a fresh 1-RTT connection, but only when no
                                // response head was received — a mid-body reset
                                // after response bytes is not retried here.
                                if allow_early
                                    && attempts == 1
                                    && is_idempotent(&req.method)
                                    && is_stale_conn_error(&e)
                                    && c.take_headers_at().is_none()
                                {
                                    drop(c);
                                    allow_early = false;
                                    hop.stale_retry = true;
                                    hop.reset_connection_marks();
                                    continue;
                                }
                                return Err(e);
                            }
                        },
                        Err(e)
                            if allow_early
                                && attempts == 1
                                && is_idempotent(&req.method)
                                && crate::tls::is_early_data_rejected(&e) =>
                        {
                            // Rejection can surface during the open itself when
                            // the early-data write (h2 preface / h1 request)
                            // crosses the ticket's max_early_data_size and
                            // BoringSSL drives the handshake inside SSL_write.
                            self.note_early_data_rejection(&req.url);
                            allow_early = false;
                            hop.stale_retry = true;
                            hop.reset_connection_marks();
                        }
                        // KYVELIX-W457A belt: the early-data connection reset
                        // during the open (before any response bytes exist).
                        Err(e)
                            if allow_early
                                && attempts == 1
                                && is_idempotent(&req.method)
                                && is_stale_conn_error(&e) =>
                        {
                            allow_early = false;
                            hop.stale_retry = true;
                            hop.reset_connection_marks();
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        };
        // KYVELIX-W155A: a proxy that wants credentials answers 407 with a
        // challenge. Answer it once — the guard on `Proxy-Authorization` is
        // what stops the retry from recursing (and a proxy that 407s the
        // authenticated retry gets its own 407 handed back, which is the
        // honest answer: the credentials are wrong, and re-sending them
        // cannot make them right).
        if resp.status == 407 {
            if let Some(px) = proxy {
                if !req.headers.contains("Proxy-Authorization") {
                    let uri = urlh::absolute_form(&req.url);
                    if let Some(auth) =
                        proxy::proxy_authorization_for(px, &resp.headers, &req.method, &uri)
                    {
                        let retry = {
                            let mut r = (*req).clone();
                            r.headers.set("Proxy-Authorization", auth);
                            r
                        };
                        return self.fetch_once_tcp_with_proxy(&retry, proxy, hop, sink, allow_shared_h2);
                    }
                }
            }
        }
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W98A: the `Alt-Svc` → HTTP/3 upgrade.
    //
    // Chrome's shape: learn the advertisement from a response, then serve
    // subsequent requests to that origin over QUIC until the advertisement
    // expires or an attempt fails. Everything here is best-effort — the TCP
    // path above is the fallback, never the other way round.
    // -----------------------------------------------------------------------

    /// Learn `Alt-Svc` from a response so the NEXT request to that origin can
    /// take the HTTP/3 path. Runs for every response, whatever protocol
    /// carried it (h1, h2 and h3 responses all may advertise).
    fn learn_alt_svc(&self, url: &Url, resp: &Response) {
        let values = resp.headers.get_all("Alt-Svc");
        if values.is_empty() {
            return;
        }
        let Ok((_, host, port)) = urlh::origin_key(url) else {
            return;
        };
        if let Ok(mut cache) = self.alt_svc.lock() {
            for value in values {
                cache.learn(&alt_origin(&host, port), value);
            }
        }
    }

    /// KYVELIX-W519A: whether `req` is eligible for the advisory HTTP/3
    /// upgrade and which `(host, port)` alternative service it would use.
    fn h3_target_for_request(
        &self,
        req: &Request,
        proxy: Option<&ProxyServer>,
    ) -> Option<(String, u16)> {
        // A proxy is configured for the TCP path; going straight to UDP would
        // silently bypass it (Chrome likewise disables QUIC behind a proxy).
        // KYVELIX-W155A: the proxy is a parameter, so a per-request override
        // disables QUIC exactly when the hop it describes would.
        if !self.config.h3_enabled
            || !h3_env_on()
            || proxy.is_some()
            || !urlh::is_secure(&req.url)
            || !is_idempotent(&req.method)
        {
            return None;
        }
        let (Ok(host), Ok(port)) = (urlh::host(&req.url), urlh::port(&req.url)) else {
            return None;
        };
        let cache = self.alt_svc.lock().ok()?;
        cache.h3_target(&host, port)
    }

    /// KYVELIX-W519A: submit one H3 attempt without waiting for its reply.
    /// The caller waits with [`H3Pool::wait`]; `fetch_many` submits a whole
    /// group before waiting so their QUIC exchanges overlap.
    fn h3_submit(&self, req: &Request, host: &str, port: u16) -> Result<H3Pending, NetError> {
        // `QuicTransportImpl::connect` only understands IP literals, so the
        // alternative service's host is resolved here (honouring `dns_pin`)
        // while the real hostname still goes in the SNI and is what the
        // certificate is validated against.
        let addr = match self.config.dns_pin.get(host) {
            Some(&ip) => SocketAddr::new(ip, port),
            None => {
                let mut addrs = self.dns.resolve(host, port)?;
                if addrs.is_empty() {
                    return Err(NetError::InvalidUrl(format!("no addresses for {host}")));
                }
                // Prefer IPv4 — plenty of H3 servers still have no AAAA.
                if let Some(v4) = addrs.iter().position(|a| a.is_ipv4()) {
                    addrs.swap(0, v4);
                }
                addrs[0]
            }
        };

        let quic = self.config.quic.clone();
        // W418A: a black-holed UDP path must fall back quickly; the H3
        // handshake gets its own short budget (env-tunable) independent of
        // the TCP connect timeout.
        let connect_budget = h3_connect_budget().min(self.config.connect_timeout);
        // KYVELIX-W534A: cap the advisory H3 I/O budget (was read_timeout,
        // 30 s default) so a stalled H3 response cannot block the caller
        // thread for ~31.75 s before the TCP fallback.
        let io_timeout = h3_io_budget().min(self.config.read_timeout);
        let h3req = h3_request_for(req, host, port);
        let budget = connect_budget + io_timeout + Duration::from_millis(250);
        self.h3_pool.submit(
            &quic,
            addr,
            host,
            port,
            h3req,
            connect_budget,
            io_timeout,
            budget,
        )
    }

    /// KYVELIX-W519A: record the outcome of an H3 attempt (diagnostics +
    /// cooldown on failure) and return the response on success.
    fn h3_finish(
        &self,
        host: &str,
        port: u16,
        result: Result<H3Outcome, NetError>,
    ) -> Option<Response> {
        match result {
            Ok(outcome) => {
                if let Ok(mut slot) = self.last_h3.lock() {
                    // KYVELIX-W475A/W519A: keep the transport-level diagnostic
                    // facts (ALPN/UDP/RTT/cwnd) but not a second copy of the
                    // response body — build the diagnostic without cloning the
                    // body (the old `outcome.clone()` copied it first).
                    let diag = H3Outcome {
                        response: Response {
                            status: outcome.response.status,
                            reason: outcome.response.reason.clone(),
                            http_minor: outcome.response.http_minor,
                            headers: outcome.response.headers.clone(),
                            body: Vec::new(),
                            keep_alive: outcome.response.keep_alive,
                        },
                        alpn: outcome.alpn.clone(),
                        local_udp: outcome.local_udp,
                        remote_udp: outcome.remote_udp,
                        rtt: outcome.rtt,
                        cwnd: outcome.cwnd,
                    };
                    *slot = Some(diag);
                }
                Some(outcome.response)
            }
            Err(e) => {
                if let Ok(mut slot) = self.last_h3_err.lock() {
                    *slot = Some(e.to_string());
                }
                if let Ok(mut cache) = self.alt_svc.lock() {
                    cache.mark_h3_broken(host, port, H3_BROKEN_COOLDOWN);
                }
                None
            }
        }
    }

    /// Attempt the advisory HTTP/3 upgrade for `req`.
    ///
    /// `None` means "stay on TCP": either there is nothing to try (feature
    /// off, a proxy is configured, plaintext origin, no live advertisement,
    /// non-idempotent method) or the attempt failed. A failed attempt puts the
    /// origin's alternative on cooldown so a black-holed QUIC path cannot
    /// become a per-request timeout loop.
    ///
    /// Only idempotent methods are upgraded. The fallback re-issues the
    /// request on the TCP path, and an H3 attempt can fail *after* the server
    /// has already processed it (a response read that times out mid-body, a
    /// wedged runtime whose thread has to be abandoned) — re-issuing a POST in
    /// that state would silently submit it twice. GET/HEAD have no such
    /// hazard, so they are upgraded and everything else stays on TCP.
    fn try_h3(&self, req: &Request, proxy: Option<&ProxyServer>) -> Option<Response> {
        let (host, port) = self.h3_target_for_request(req, proxy)?;
        let result = match self.h3_submit(req, &host, port) {
            // KYVELIX-W534A: non-blocking fast path — if the worker already
            // replied by the time submit returns, take it without waiting.
            Ok(mut pending) => match pending.try_wait() {
                Some(result) => result,
                // KYVELIX-W552A: bound the caller's advisory wait (not the
                // worker's full connect+io budget).
                None => self.h3_wait_bounded(pending, h3_sync_wait_budget()),
            },
            Err(e) => Err(e),
        };
        self.h3_finish(&host, port, result)
    }

    /// KYVELIX-W552A: wait for a submitted H3 attempt with a caller-side
    /// budget; on timeout the worker is abandoned/removed (same semantics as
    /// the hard-deadline path) and the caller falls back to TCP.
    fn h3_wait_bounded(
        &self,
        pending: H3Pending,
        timeout: Duration,
    ) -> Result<H3Outcome, NetError> {
        match self.h3_pool.wait_timeout(pending, timeout) {
            Some(result) => result,
            None => Err(NetError::Quic(format!(
                "H3 attempt exceeded sync wait budget ({timeout:?}) — falling back to TCP"
            ))),
        }
    }

    /// KYVELIX-W98A: transport-level facts from the most recent successful
    /// HTTP/3 hop — negotiated ALPN (always `h3`), the local UDP socket, and
    /// quinn's RTT/congestion-window estimates. `None` until this client has
    /// completed an H3 request.
    ///
    /// This is the QUIC-vs-TCP proof: a TCP hop can never produce a UDP local
    /// address or an RTT estimate, and `Response::http_minor` is 3 only on the
    /// H3 path.
    pub fn last_h3_outcome(&self) -> Option<H3Outcome> {
        self.last_h3.lock().ok().and_then(|slot| slot.clone())
    }

    /// KYVELIX-W98A: why the most recent HTTP/3 attempt failed, if it did.
    ///
    /// The upgrade is advisory, so the error is otherwise swallowed and the
    /// request silently continues on the TCP path. This is the diagnostic
    /// surface for "why is this origin not on QUIC" (a blocked UDP path, a
    /// server that advertises `h3` but refuses it, a QPACK/protocol error…).
    pub fn last_h3_error(&self) -> Option<String> {
        self.last_h3_err.lock().ok().and_then(|slot| slot.clone())
    }

    /// The HTTP/3 target `(host, port)` this client would use for `url` right
    /// now, if any. Diagnostic surface for CDP/tests: it reflects the learned
    /// `Alt-Svc` cache, its expiry and any H3 cooldown.
    pub fn h3_target_for(&self, url: &Url) -> Option<(String, u16)> {
        let (_, host, port) = urlh::origin_key(url).ok()?;
        self.alt_svc.lock().ok()?.h3_target(&host, port)
    }

    /// KYVELIX-W65: drop all idle keep-alive connections held by this client.
    pub fn trim_idle(&self) {
        // W401A: a shared pool holds other tabs' sockets too; trim only this
        // tab's own idle connections.
        if let Ok(mut pool) = self.pool.lock() {
            pool.trim_owner(self.pool_owner);
        }
    }

    /// KYVELIX-W69-MEM: drop idle pooled connections that have been idle for
    /// longer than `max_age`. Unlike `trim_idle` (all conns, used on target
    /// close), this keeps freshly-warmed connections — so same-origin
    /// back-to-back navigations still reuse their keep-alive — while bounding
    /// a long-lived tab that navigates across many origins: without this,
    /// every navigation pooled up to MAX_IDLE_TOTAL new conns per client and
    /// the process-global subresource pools grew without bound (measured:
    /// idle_conns 0→97 over 20 navigations, each holding TLS buffers + an
    /// HPACK dynamic table of up to 64 KB).
    pub fn trim_idle_older_than(&self, max_age: std::time::Duration) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.trim_idle_older_than(max_age);
        }
    }

    /// KYVELIX-W69-MEM-V3: drop idle pooled connections to every origin
    /// EXCEPT `url`'s origin (see `ConnPool::trim_idle_except`). Used on
    /// navigation: only the newly navigated-to origin's keep-alive conns
    /// are worth retaining (its subresources reuse them); every other
    /// origin's idle conns are dead weight — TLS buffers + an HPACK
    /// dynamic table each — until a back-navigation.
    ///
    /// KYVELIX-W252A: the partition is derived from the URL alone (the
    /// navigation's destination becomes the top frame, so its site IS the
    /// partition), which keeps a back-navigation to the same site reusing
    /// the sockets this call spared.
    pub fn trim_idle_except_origin(&self, url: &Url) {
        let req = Request::get(url.clone());
        if let Ok(key) = self.pool_key(&req) {
            if let Ok(mut pool) = self.pool.lock() {
                if self.shared_pool {
                    pool.trim_except_owner(&key, self.pool_owner);
                } else {
                    pool.trim_idle_except(&key);
                }
            }
        }
    }

    /// KYVELIX-W69: number of idle pooled connections (diagnostic).
    pub fn idle_count(&self) -> usize {
        self.pool.lock().map(|p| p.total).unwrap_or(0)
    }

    fn pool_key(&self, req: &Request) -> Result<PoolKey, NetError> {
        self.pool_key_with_proxy(req, self.config.proxy.as_ref())
    }

    /// KYVELIX-W401A: return a connection to the pool. In shared mode a fresh
    /// h2 connection becomes the identity pool's multiplexed driver; h1 and
    /// private-pool connections take the unchanged path.
    fn pool_put(&self, key: PoolKey, conn: Conn) {
        let mut pool = self.pool.lock().expect("pool lock");
        if self.shared_pool {
            match conn {
                Conn::H2(c) => pool.put_shared(key, c),
                other => pool.put_owned(key, other, self.pool_owner),
            }
        } else {
            pool.put_owned(key, conn, self.pool_owner);
        }
    }

    /// [`Client::pool_key`] for an explicit proxy.
    ///
    /// The proxy endpoint is part of the key, so a connection opened through
    /// one proxy is never handed to a request that must go through another
    /// (or direct) — the tunnel it carries would reach the wrong place.
    ///
    /// KYVELIX-W161A: the endpoint is scheme-qualified ([`proxy::pool_tag`]),
    /// because the transport TO the proxy is part of what a pooled connection
    /// is: `http://p:3128` and `https://p:3128` are the same endpoint speaking
    /// two different protocols, and a socket from one is useless to the other.
    ///
    /// KYVELIX-W252A: the network partition key (the request's top-frame
    /// site) is part of the key too, so a connection opened for one frame
    /// tree is never handed to a request from another — the cross-site
    /// tracking leak Fetch's "network partition key" exists to close.
    fn pool_key_with_proxy(
        &self,
        req: &Request,
        proxy: Option<&ProxyServer>,
    ) -> Result<PoolKey, NetError> {
        let (s, h, p) = urlh::origin_key(&req.url)?;
        let px = proxy.map(proxy::pool_tag);
        let partition = Some(partition::key_for_request(req));
        Ok((s, h, p, px, partition))
    }

    /// Which shape of hop `url` takes under `proxy` — decided without I/O, so
    /// the caller can ask twice (once for the pool key, once to open) and get
    /// the same answer.
    ///
    /// KYVELIX-W155A: a PLAINTEXT origin through an HTTP proxy is FORWARDED,
    /// not tunnelled. CONNECT exists to carry TLS through a proxy; with no TLS
    /// to carry, the proxy is an ordinary HTTP endpoint that resolves the
    /// origin itself from an absolute-form request line, and tunnelling would
    /// ask it to do something most plaintext proxies refuse.
    fn proxy_hop(&self, url: &Url, proxy: Option<&ProxyServer>) -> Result<ProxyHop, NetError> {
        let Some(px) = proxy else {
            return Ok(ProxyHop::Direct);
        };
        // `ProxyType` (core) derives no `PartialEq`, so match instead of `==`.
        if matches!(px.proxy_type, ProxyType::NoProxy) {
            return Ok(ProxyHop::Direct);
        }
        // Bypass list wins over the configured proxy, per entry.
        if proxy::bypass_matches(url, &self.config.proxy_bypass) {
            return Ok(ProxyHop::Direct);
        }
        match px.proxy_type {
            ProxyType::Socks5 | ProxyType::Socks4 => Ok(ProxyHop::Tunnel),
            // Secure origin: CONNECT, always (the TLS handshake must be
            // end-to-end with the origin, so the proxy only relays bytes).
            _ if urlh::is_secure(url) => Ok(ProxyHop::Tunnel),
            // Plaintext origin through an HTTP proxy: forward in absolute-form.
            _ => Ok(ProxyHop::Forward),
        }
    }

    /// KYVELIX-W414A: mark the cached ticket for `url`'s origin (under this
    /// client's `(profile, identity)` partition) as rejected for TLS 1.3
    /// early data. The session cache then suppresses 0-RTT for that ticket
    /// until a fresh NewSessionTicket is harvested.
    fn note_early_data_rejection(&self, url: &Url) {
        if let (Ok(host), Ok(port)) = (urlh::host(url), urlh::port(url)) {
            self.connector.note_early_data_rejected(&host, Some(port));
        }
    }

    /// Open (and tunnel/TLS-wrap) a fresh connection to `url`'s origin.
    ///
    /// On a secure origin the negotiated ALPN (from `wrap_with_alpn`) selects the
    /// protocol: `h2` drives the HTTP/2 module, anything else (or `http/1.1`)
    /// keeps the unchanged HTTP/1.1 path. Plaintext is always HTTP/1.1.
    ///
    /// Returns the connection plus whether requests over it must be serialized
    /// in absolute-form (only true for a forwarded plaintext proxy hop).
    ///
    /// KYVELIX-W161A: the transport the origin handshake runs over is chosen by
    /// the hop (see [`Transport`]) — raw TCP for a direct or plaintext-proxy
    /// hop (BoringSSL, fd-bound), an already-TLS stream for a hop through an
    /// `https://` proxy (rustls, TLS-in-TLS).
    fn open_with_proxy(
        &self,
        url: &Url,
        proxy: Option<&ProxyServer>,
        hop: &mut HopTiming,
        allow_early_data: bool,
    ) -> Result<(Conn, bool), NetError> {
        let (host, port) = (urlh::host(url)?, urlh::port(url)?);
        let hop2 = self.proxy_hop(url, proxy)?;
        let transport = match hop2 {
            ProxyHop::Direct => Transport::Tcp(self.connect_direct(&host, port, hop)?),
            ProxyHop::Tunnel => {
                let px = proxy.expect("tunnel hop implies a proxy");
                Transport::Tls(self.open_proxy_tunnel(px, &host, port, hop)?)
            }
            ProxyHop::Forward => {
                // No CONNECT: the hop to the proxy IS the connection, and the
                // request line carries the absolute URI so the proxy resolves
                // the origin itself. W161A: for an `https://` proxy that hop
                // is TLS-wrapped first.
                let px = proxy.expect("forward hop implies a proxy");
                return Ok((Conn::H1(H1Conn::new(self.open_proxy_stream(px, hop)?)), true));
            }
        };
        self.finish_open(url, &host, port, transport, hop, allow_early_data)
    }

    /// TCP to the origin (direct hop), with the client's socket timeouts.
    fn connect_direct(
        &self,
        host: &str,
        port: u16,
        hop: &mut HopTiming,
    ) -> Result<TcpStream, NetError> {
        let tcp = connect_tcp(
            host,
            port,
            self.config.connect_timeout,
            &self.config.dns_pin,
            &self.dns,
            hop,
        )?;
        // KYVELIX-W339A: DNS + Happy-Eyeballs + (tunnel) CONNECT all happen
        // inside the marks above — this is the end of the `t_connect` phase.
        hop.mark_connected();
        tcp.set_read_timeout(Some(self.config.read_timeout))?;
        tcp.set_write_timeout(Some(self.config.read_timeout))?;
        tcp.set_nodelay(true)?;
        Ok(tcp)
    }

    /// The transport to the PROXY: plaintext TCP, or — KYVELIX-W161A — a TLS
    /// session to the proxy itself when it is an `https://` endpoint.
    ///
    /// SNI and certificate validation are the PROXY's: the ClientHello this
    /// hop emits names the proxy host, and the existing
    /// `danger_accept_invalid_certs` flag decides whether its certificate is
    /// verified (a self-signed corporate proxy is a test/danger-mode shape,
    /// exactly as for an origin).
    fn open_proxy_stream(
        &self,
        px: &ProxyServer,
        hop: &mut HopTiming,
    ) -> Result<Box<dyn Io>, NetError> {
        let tcp = self.connect_direct(&px.host, px.port, hop)?;
        if !proxy::requires_tls(px) {
            return Ok(Box::new(tcp));
        }
        let (tls, _alpn) = self
            .connector
            .wrap_with_alpn_on(tcp, &px.host, Some(px.port), None)?;
        hop.mark_tls_done();
        Ok(Box::new(tls))
    }

    /// Open the CONNECT/SOCKS5 tunnel through `px`, reconnecting once when the
    /// proxy hangs up mid-handshake — the one failure a retry can fix, because
    /// a proxy that answers `407` and then closes the socket (NTLM/Kerberos
    /// front-ends do, and so do some Basic ones) leaves the in-place auth
    /// retry inside `http_connect` undeliverable. Any other failure is
    /// returned as-is: reconnecting cannot fix a refused or misconfigured
    /// proxy, and looping against a dead one is worse than an error.
    ///
    /// W161A: the reconnect re-establishes the whole hop — TCP *and*, for an
    /// `https://` proxy, the TLS session to it.
    fn open_proxy_tunnel(
        &self,
        px: &ProxyServer,
        host: &str,
        port: u16,
        hop: &mut HopTiming,
    ) -> Result<Box<dyn Io>, NetError> {
        let mut io = self.open_proxy_stream(px, hop)?;
        match px.proxy_type {
            ProxyType::Socks5 | ProxyType::Socks4 => {
                proxy::socks5_connect(&mut io, px, host, port)?;
            }
            _ => {
                if let Err(e) = proxy::http_connect(&mut io, px, host, port) {
                    if !proxy::is_connect_eof(&e) {
                        return Err(e);
                    }
                    let mut fresh = self.open_proxy_stream(px, hop)?;
                    proxy::http_connect(&mut fresh, px, host, port)?;
                    io = fresh;
                }
            }
        }
        Ok(io)
    }

    /// Finish a fresh connection: origin TLS on a secure origin (protocol from
    /// the negotiated ALPN), plaintext HTTP/1.1 otherwise.
    fn finish_open(
        &self,
        url: &Url,
        host: &str,
        port: u16,
        transport: Transport,
        hop: &mut HopTiming,
        allow_early_data: bool,
    ) -> Result<(Conn, bool), NetError> {
        if !urlh::is_secure(url) {
            // Plaintext: there is no TLS phase (the marks coincide).
            hop.mark_connected();
            hop.mark_tls_done();
            return Ok((Conn::H1(H1Conn::new(transport.into_io())), false));
        }
        let (io, alpn, preface_sent): (Box<dyn Io>, Option<String>, bool) = match transport {
            Transport::Tcp(tcp) => {
                // W138A: pass the port so the TLS session cache keys on
                // host:port — two services on one host must never share a session.
                //
                // KYVELIX-W414A: `allow_early_data` is true only for an
                // idempotent GET/HEAD request (and only while the kill switch
                // and the per-ticket rejection mark permit it). The BoringSSL
                // wrapper uses `Some(..)` solely as `SSL_set_early_data_enabled`;
                // it does NOT write this slice. The actual 0-RTT bytes are the
                // first `SSL_write`s the HTTP layer makes after this returns —
                // the h2 preface / h1 request line — because BoringSSL routes
                // `SSL_write` through early data while the handshake is paused
                // (`SSL_in_early_data`). Passing the preface bytes here would
                // be a lie (nothing consumes them), so it is an empty slice.
                let early_data: Option<&[u8]> = if allow_early_data {
                    Some(&[])
                } else {
                    None
                };
                let (tls, alpn) = self
                    .connector
                    .wrap_with_alpn_on(tcp, host, Some(port), early_data)?;
                // KYVELIX-W378A: record whether the handshake resumed a cached
                // TLS 1.3 session.
                hop.tls_resumed = tls.session_reused();
                // KYVELIX-W339A: the origin TLS handshake finished here. On an
                // accepted 0-RTT offer this mark is right after the ClientHello
                // write (BoringSSL returns early), so the saved RTT shows up in
                // `t_tls` and the request rides the first flight.
                hop.mark_tls_done();
                // The h2 preface is ALWAYS sent by H2Conn: the wrapper never
                // writes early_data itself. When the handshake returned early,
                // H2Conn's preface write is the first early-data write.
                (Box::new(tls), alpn, false)
            }
            Transport::Tls(io) => {
                // TLS-in-TLS: this hop already runs inside a TLS session to an
                // `https://` proxy, so the origin handshake cannot take the
                // fd-bound BoringSSL path and goes through rustls instead.
                // No 0-RTT on the nested path.
                let (tls, alpn) = self.connector.wrap_stream_with_alpn(io, host)?;
                hop.mark_tls_done();
                (Box::new(tls), alpn, false)
            }
        };
        match alpn.as_deref() {
            Some("h2") => Ok((Conn::H2(H2Conn::new(io, self.h2_profile.clone(), preface_sent)?), false)),
            _ => Ok((Conn::H1(H1Conn::new(io)), false)),
        }
    }

    /// KYVELIX-W446A: [`Self::open_with_proxy`] for a prewarm — no request
    /// bytes, no early data, and for h2 a short bounded pump of the server's
    /// SETTINGS/TLS ticket right after the client preface. Returns
    /// `(connection, absolute_form, settings_pumped)`.
    fn open_prewarm_with_proxy(
        &self,
        url: &Url,
        proxy: Option<&ProxyServer>,
        hop: &mut HopTiming,
    ) -> Result<(Conn, bool, bool), NetError> {
        let (host, port) = (urlh::host(url)?, urlh::port(url)?);
        let hop2 = self.proxy_hop(url, proxy)?;
        let transport = match hop2 {
            ProxyHop::Direct => Transport::Tcp(self.connect_direct(&host, port, hop)?),
            ProxyHop::Tunnel => {
                let px = proxy.expect("tunnel hop implies a proxy");
                Transport::Tls(self.open_proxy_tunnel(px, &host, port, hop)?)
            }
            ProxyHop::Forward => {
                let px = proxy.expect("forward hop implies a proxy");
                let conn = Conn::H1(H1Conn::new(self.open_proxy_stream(px, hop)?));
                return Ok((conn, true, false));
            }
        };
        self.finish_open_prewarm(url, &host, port, transport, hop)
    }

    /// KYVELIX-W446A: finish a prewarm connection the same way
    /// [`Self::finish_open`] does, plus the bounded h2 SETTINGS/ticket pump.
    fn finish_open_prewarm(
        &self,
        url: &Url,
        host: &str,
        port: u16,
        transport: Transport,
        hop: &mut HopTiming,
    ) -> Result<(Conn, bool, bool), NetError> {
        if !urlh::is_secure(url) {
            hop.mark_connected();
            hop.mark_tls_done();
            return Ok((Conn::H1(H1Conn::new(transport.into_io())), false, false));
        }
        let (io, alpn, ctl): (Box<dyn Io>, Option<String>, Option<TcpStream>) = match transport {
            Transport::Tcp(tcp) => {
                // Keep a dup'd handle to the same socket so the h2 pump can
                // apply a short SO_RCVTIMEO without touching the pooled
                // connection's configured read timeout.
                let ctl = tcp.try_clone().ok();
                let (tls, alpn) = self
                    .connector
                    .wrap_with_alpn_on(tcp, host, Some(port), None)?;
                hop.tls_resumed = tls.session_reused();
                hop.mark_tls_done();
                (Box::new(tls), alpn, ctl)
            }
            Transport::Tls(io) => {
                let (tls, alpn) = self.connector.wrap_stream_with_alpn(io, host)?;
                hop.mark_tls_done();
                (Box::new(tls), alpn, None)
            }
        };
        match alpn.as_deref() {
            Some("h2") => {
                let read_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counted: Box<dyn Io> = Box::new(CountingIo {
                    inner: io,
                    read_bytes: Arc::clone(&read_bytes),
                });
                let mut h2 = H2Conn::new(counted, self.h2_profile.clone(), false)?;
                let mut pumped = false;
                if let Some(ctl) = ctl {
                    // If the server's SETTINGS (and TLS 1.3 NST) is already on
                    // the socket, give the pump a generous bound; if nothing is
                    // readable yet, probe for only 3 ms so prewarm never adds
                    // an RTT of wait (the navigation's own await_server_settings
                    // handles a late SETTINGS with zero change).
                    let ready = socket_readable(&ctl, Duration::ZERO);
                    let probe = if ready {
                        Duration::from_millis(PREWARM_PUMP_READY_MS)
                    } else {
                        Duration::from_millis(PREWARM_PUMP_PROBE_MS)
                    };
                    let prev = self.config.read_timeout;
                    if ctl.set_read_timeout(Some(probe)).is_ok() {
                        pumped = h2.prewarm_pump_settings();
                        let _ = ctl.set_read_timeout(Some(prev));
                        if !pumped
                            && read_bytes.load(std::sync::atomic::Ordering::Relaxed) > 0
                        {
                            // The pump consumed part of a frame before timing
                            // out; the H2 framing state cannot be resumed, so
                            // drop this socket instead of pooling a corrupt one.
                            return Err(NetError::MalformedHttp(
                                "prewarm: truncated server preface while waiting for SETTINGS"
                                    .into(),
                            ));
                        }
                    }
                }
                Ok((Conn::H2(h2), false, pumped))
            }
            _ => Ok((Conn::H1(H1Conn::new(io)), false, false)),
        }
    }
}

/// KYVELIX-W446A: socket read timeout applied when server SETTINGS is already
/// readable at prewarm time (the pump should complete immediately).
const PREWARM_PUMP_READY_MS: u64 = 100;
/// KYVELIX-W446A: tiny probe bound when SETTINGS is not yet readable — catches
/// bytes BoringSSL already buffered during the handshake without adding an RTT.
const PREWARM_PUMP_PROBE_MS: u64 = 3;

/// KYVELIX-W446A: transport wrapper counting plaintext bytes read by the h2
/// preface pump, so a timed-out pump can tell "nothing consumed → safe to
/// pool" from "partial frame consumed → drop the connection".
struct CountingIo {
    inner: Box<dyn Io>,
    read_bytes: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::io::Read for CountingIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read_bytes
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

impl std::io::Write for CountingIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// KYVELIX-W446A: non-blocking readiness check on a dup'd TCP handle (Unix
/// `poll`; on other platforms the caller falls back to the probe timeout).
fn socket_readable(ctl: &TcpStream, wait: Duration) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = ctl.as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = wait.as_millis().min(i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    }
    #[cfg(not(unix))]
    {
        let _ = (ctl, wait);
        false
    }
}

/// KYVELIX-W190A: the handle-side view of activation.
///
/// The client is passed explicitly because [`Client`] is a `&mut self`
/// synchronous object — its cookie jar and HTTP cache are plain fields, not
/// interior-mutability cells, and an activated request must update them
/// exactly as a live `fetch()` would. A handle therefore carries the *queue*
/// (so [`DeferredHandle::cancel`] works without the client) and borrows the
/// *transport* only for the duration of the send.
impl DeferredHandle {
    /// Send this deferred request through its client's normal fetch path.
    ///
    /// Equivalent to [`Client::activate`]; see there for the exactly-once
    /// semantics and the [`NetError::DeferredNotPending`] refusal.
    pub fn activate(&self, client: &mut Client) -> Result<Response, NetError> {
        client.activate(self)
    }
}

/// The transport a fresh connection to an origin runs over, before any
/// origin-side TLS (KYVELIX-W161A).
enum Transport {
    /// A raw TCP socket: a direct hop, or a CONNECT/SOCKS tunnel through a
    /// plaintext proxy. The origin handshake molds through BoringSSL
    /// (`wrap_with_alpn_on`), which is fd-bound.
    Tcp(TcpStream),
    /// A stream that is ALREADY TLS: the hop to an `https://` proxy. Whatever
    /// runs inside it — absolute-form requests, or the origin's own handshake
    /// — is TLS-in-TLS and takes the rustls path.
    Tls(Box<dyn Io>),
}

impl Transport {
    /// The transport as the boxed `Io` the H1/H2 connections take.
    fn into_io(self) -> Box<dyn Io> {
        match self {
            Transport::Tcp(tcp) => Box::new(tcp),
            Transport::Tls(io) => io,
        }
    }
}

/// How a request reaches its origin (KYVELIX-W155A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyHop {
    /// Straight to the origin: no proxy, bypassed, or `ProxyType::NoProxy`.
    Direct,
    /// TCP to the proxy, then CONNECT/SOCKS5 to the origin.
    Tunnel,
    /// TCP to the proxy, plaintext, absolute-form request line.
    Forward,
}

/// A pooled connection: HTTP/1.1, an exclusively-checked-out HTTP/2 connection
/// (streaming / private pools), or a shared multiplexed HTTP/2 connection owned
/// by the W401A per-identity driver.
enum Conn {
    H1(H1Conn),
    H2(H2Conn),
    SharedH2(Arc<SharedH2>),
}

impl Conn {
    /// KYVELIX-W354A: one round-trip, with the body streamed to `sink` as it
    /// arrives. Either protocol keeps its buffered response byte-identical —
    /// only the streaming differs, and the non-streaming drivers pass
    /// `&mut |_| {}`. This is now the single path every round-trip takes.
    fn roundtrip(
        &mut self,
        req: &Request,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        match self {
            Conn::H1(c) => c.roundtrip_with_sink(req, sink),
            Conn::H2(c) => c.roundtrip_with_sink(req, sink),
            Conn::SharedH2(_) => Err(NetError::MalformedHttp(
                "shared h2 connection cannot be checked out exclusively".into(),
            )),
        }
    }

    /// KYVELIX-W339A: the transport-level TTFB this connection's last
    /// round-trip took (request bytes handed to the transport → first
    /// response byte read back). Either protocol records it per round-trip,
    /// so a pooled keep-alive reports one value per request it serves.
    fn take_first_byte_latency(&mut self) -> Option<std::time::Duration> {
        match self {
            Conn::H1(c) => c.take_first_byte_latency(),
            Conn::H2(c) => c.take_first_byte_latency(),
            Conn::SharedH2(_) => None,
        }
    }

    /// KYVELIX-W378A: instant the last response head completed (for t_headers).
    fn take_headers_at(&mut self) -> Option<std::time::Instant> {
        match self {
            Conn::H1(c) => c.take_headers_at(),
            Conn::H2(c) => c.take_headers_at(),
            Conn::SharedH2(_) => None,
        }
    }

    /// KYVELIX-W181A: drain the interim (1xx) responses — Early Hints
    /// (RFC 8297) — this connection's last roundtrip collected. HTTP/1.1 has
    /// no stream id, so every recorded block comes back; HTTP/2 keys them by
    /// stream, and a single-request driver has only the one.
    fn take_early_hints(&mut self) -> Vec<EarlyHint> {
        match self {
            Conn::H1(c) => c.take_early_hints(),
            Conn::H2(c) => c.take_all_early_hints(),
            Conn::SharedH2(_) => Vec::new(),
        }
    }

    /// KYVELIX-W137A: which protocol this pooled connection speaks. Chrome
    /// multiplexes every request to an origin over ONE h2 connection, so the
    /// idle cap for h2 is 1 per origin (not 6 like h1).
    fn is_h2(&self) -> bool {
        matches!(self, Conn::H2(_) | Conn::SharedH2(_))
    }

    fn is_shared_h2(&self) -> bool {
        matches!(self, Conn::SharedH2(_))
    }
}

/// Keep-alive pool keyed by origin (`PoolKey`), holding either protocol.
#[derive(Default)]
pub(crate) struct ConnPool {
    idle: HashMap<PoolKey, Vec<(std::time::Instant, Conn, u64)>>,
    total: usize,
    /// KYVELIX-W401B: shared h2 opens currently in progress per key. A burst
    /// may open up to `burst_max_conns()` sockets IN PARALLEL (never more);
    /// waiters catch the completed drivers instead of serializing handshakes.
    opening: HashMap<PoolKey, usize>,
    /// Waiters currently waiting for a cold burst's drivers to land. Used to
    /// keep the very first cold connect single-flight: a second tab waits for
    /// it unless enough tabs are queued to justify a parallel open.
    waiting: HashMap<PoolKey, usize>,
    /// KYVELIX-W519A: wakes cold/settle waiters when an open completes
    /// (replaces the 1 ms sleep-poll loops).
    cv: Arc<Condvar>,
}

/// Chrome idles up to 6 connections per origin.
const MAX_IDLE_PER_ORIGIN: usize = 6;

/// KYVELIX-W137A: Chrome multiplexes every request to an origin over a single
/// HTTP/2 connection, so the idle h2 cap per origin is 1 (a second h2 socket
/// to the same origin buys nothing — streams, not sockets, are the unit of
/// concurrency — and each one pins an HPACK dynamic table).
const MAX_IDLE_H2_PER_ORIGIN: usize = 1;

/// KYVELIX-W351A: how many connections a concurrent HTTP/1.1 group fans a
/// same-origin burst out over. Chrome's `kMaxConnectionsPerOrigin` is 6, and
/// it keeps those sockets idle for the next burst — so a page's subresource
/// group costs one round trip plus the slowest member instead of one round
/// trip per member. One connection is also the correct degenerate case: a
/// single-member group pays exactly what the single path pays.
const MAX_H1_GROUP_CONN: usize = 6;

/// W407A: how many tabs must already be queued behind a cold shared h2
/// connect before the burst opens additional connections in parallel (up to
/// the per-key cap). 1 waiter keeps the very first connect single-flight for
/// a lone tab (and a two-tab race); from the third tab on the burst fans out.
const COLD_FANOUT_WAITERS: usize = 2;

/// KYVELIX-W137A: how long an idle pooled connection may sit before checkout
/// evicts it instead of reusing it. Chrome closes idle keep-alive sockets
/// after ~60 s (`ClientSocketPoolManager::kIdleSocketTimeout`); a server may
/// also have closed its side at any point, and a socket that died silently
/// costs one failed round-trip before the stale-retry path reconnects. The
/// external `trim_idle_older_than` (5 s, on navigation) is an aggressive
/// memory measure; this is the pool's own safety net for clients nobody
/// trims.
const MAX_IDLE_AGE: Duration = Duration::from_secs(60);

/// KYVELIX-W98A: how long a failed HTTP/3 alternative stays on cooldown before
/// the client tries it again (RFC 7838 §5). Short enough that a transient
/// failure does not disable QUIC for the origin's whole `Alt-Svc` lifetime,
/// long enough that a black-holed endpoint cannot turn into a per-request
/// timeout loop.
const H3_BROKEN_COOLDOWN: Duration = Duration::from_secs(15);

/// KYVELIX-W418A: default H3 handshake budget before falling back to TCP.
/// Large enough for a ~150 ms RTT WAN handshake (1 RTT QUIC), short enough
/// that a UDP-blocked origin does not stall navigation for the TCP timeout.

fn h3_connect_budget() -> Duration {
    Duration::from_millis(crate::envcfg::env().h3_connect_timeout_ms)
}

/// KYVELIX-W534A: cap on the H3 response I/O budget (and therefore on how
/// long the H3 worker itself keeps a stalled exchange alive before giving
/// up). Before this the H3 wait inherited `read_timeout` (30 s default), so a
/// server that completed the QUIC handshake and then stalled could block the
/// worker ~31.75 s before the TCP fallback. Default 3 s, env-tunable via
/// `KYVELIX_NET_H3_IO_TIMEOUT_MS`.

fn h3_io_budget() -> Duration {
    Duration::from_millis(crate::envcfg::env().h3_io_timeout_ms)
}

/// KYVELIX-W552A: cap on how long a synchronous `Client::fetch` (or a
/// `fetch_many` group) waits for an advisory H3 attempt before abandoning it
/// and falling back to TCP. The hard attempt budget is
/// `connect_budget + io_budget + 250 ms` (4.75 s with defaults), which a
/// black-holed or post-handshake-stalled QUIC path could pin the caller
/// thread for; the advisory sync wait is capped at this smaller budget
/// (default 2 s, env `KYVELIX_NET_H3_SYNC_WAIT_MS`, must be > 0). The worker
/// keeps its own (longer) I/O budget in the background; only the caller's
/// wait is shortened. Non-blocking `h3_submit`/`H3Pending` APIs keep the full
/// deadline.

fn h3_sync_wait_budget() -> Duration {
    Duration::from_millis(crate::envcfg::env().h3_sync_wait_ms)
}

/// KYVELIX-W418A kill switch: `KYVELIX_NET_H3=0` (also false/off/no) keeps
/// every request on TCP. Default ON when the `quinn-glue` feature is built.
pub(crate) fn h3_env_on() -> bool {
    crate::envcfg::env().h3
}

/// KYVELIX-W175A: put Chrome's `Accept-Encoding` on `req` for the hop.
///
/// Chrome advertises the codings it can undo on EVERY ordinary request —
/// document navigations, subresources, XHR/fetch, POSTs — captured in
/// `tests/fixtures/request-will-be-sent/wire-order.json` as the LAST header
/// on the wire for all four request kinds, which is exactly where appending
/// it here lands it: on h1 after the `sec-fetch-*` splice
/// ([`fetch_metadata::inject`] runs inside the serializer), and on h2/h3
/// before the RFC 9218 `priority` header the transports append last (see the
/// h2 golden in `tests/h2_fingerprint_golden.rs`, which pins
/// `accept-encoding: gzip, deflate, br, zstd` in that position).
///
/// Two requests are left alone:
///
/// * one that already carries an `Accept-Encoding` — the caller negotiated
///   for itself (a test, or a caller that wants `identity`), and overriding
///   it would be worse than not sending one;
/// * a protocol upgrade (`Upgrade:` / `Connection: Upgrade`, i.e. the
///   WebSocket handshake) — Chrome sends no `Accept-Encoding` there, and an
///   upgrade response is never content-encoded anyway.
/// KYVELIX-W475A: release over-capacity body storage when a response body's
/// Vec grew by doubling and left a large tail unused.
fn shrink_body_if_wasteful(body: &mut Vec<u8>) {
    let len = body.len();
    let cap = body.capacity();
    if cap > len + 4096 && cap > len + len / 8 {
        body.shrink_to_fit();
    }
}

fn negotiate_accept_encoding(req: &Request) -> Cow<'_, Request> {
    if req.headers.contains("Accept-Encoding") {
        return Cow::Borrowed(req);
    }
    let upgrading = req.headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("upgrade")
            || (n.eq_ignore_ascii_case("connection")
                && v.split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("upgrade")))
    });
    if upgrading {
        return Cow::Borrowed(req);
    }
    let mut req = req.clone();
    req.headers
        .append("Accept-Encoding", content_encoding::ACCEPT_ENCODING);
    Cow::Owned(req)
}

/// KYVELIX-W502A: whether a response's `Content-Encoding` names a dictionary
/// coding (`dcb`/`dcz`) that needs the dictionary store.
fn response_uses_dictionary(resp: &Response) -> bool {
    resp.headers
        .get_all("Content-Encoding")
        .iter()
        .flat_map(|v| v.split(','))
        .any(|t| {
            let name = t.split(';').next().unwrap_or("").trim();
            name.eq_ignore_ascii_case("dcb") || name.eq_ignore_ascii_case("dcz")
        })
}

/// KYVELIX-W247A: whether `resp` asks for the compression-dictionary store to
/// be dropped.
///
/// The CDT draft ties a dictionary's lifetime to `Clear-Site-Data`'s `"cache"`
/// and `"cookies"` directives — a dictionary is cached, per-origin state, so
/// clearing either clears it. A `"storage"` clear deliberately does NOT: the
/// draft calls that out, and treating it as a cache clear would drop
/// dictionaries Chrome keeps.
fn clears_dictionaries(resp: &Response) -> bool {
    resp.headers
        .get_all("Clear-Site-Data")
        .into_iter()
        .flat_map(|v| v.split(','))
        .any(|token| {
            let token = token.trim().trim_matches('"');
            token.eq_ignore_ascii_case("cache") || token.eq_ignore_ascii_case("cookies")
        })
}

/// Whether re-issuing `method` after a failed attempt is safe.
///
/// The HTTP/3 upgrade is advisory and its failures fall back to the TCP path,
/// which re-sends the request. That is only sound when the server processing
/// the request twice is harmless, so the upgrade is limited to these methods
/// (RFC 9110 §9.2.1 idempotent methods minus TRACE, which no server usefully
/// answers over QUIC in practice).
///
/// KYVELIX-W137A: the same predicate now gates the stale-connection retry in
/// [`Client::fetch_once_tcp_with_proxy`] — a pooled socket the server closed
/// while it sat idle is retried once on a fresh connection, but only for these
/// methods.
fn is_idempotent(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

/// Whether `e` means "this pooled connection was already dead before the
/// request went out" — the only case where re-issuing on a fresh socket is
/// safe (for idempotent methods).
///
/// KYVELIX-W137A: covers the h1 stale cases (peer FIN/RST before any response
/// byte: `UnexpectedEof`, `ConnectionReset`, `BrokenPipe`, and the parser's
/// "EOF before response head") plus h2's GOAWAY. A mid-body EOF
/// ("unexpected EOF inside body") is deliberately NOT stale: the response was
/// partially delivered, so the request WAS processed and a retry could
/// duplicate it.
fn is_stale_conn_error(e: &NetError) -> bool {
    match e {
        NetError::Io(io) => matches!(
            io.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
                // KYVELIX-W682A: EINTR. The JSC API lock SIGUSR1-suspends peer
                // threads, so a blocking read/write on a pooled socket can be
                // interrupted mid-request. It carries no evidence about
                // whether the peer saw the request, so it takes the same
                // idempotent-only fresh-socket retry as a stale keep-alive
                // (the h1 response reader already retries EINTR in place —
                // see `h1::H1Conn::fill`; this covers every remaining hop).
                | ErrorKind::Interrupted
        ),
        NetError::MalformedHttp(m) => {
            m.starts_with("EOF") || m.starts_with("h2 connection sent GOAWAY")
        }
        _ => false,
    }
}

/// KYVELIX-W690A: whether a pooled-connection error may be replayed on a fresh
/// socket. `is_stale_conn_error` says the error *kind* is one a dead idle
/// connection produces; this adds the two conditions that make a replay
/// observationally safe:
///
/// * `no_response_head` — the peer never completed a response head for this
///   request (caller passes `Conn::take_headers_at().is_none()`), and
/// * `sink_bytes == 0` — no body byte has been handed to the caller's sink.
///
/// Without them, an `Interrupted`/`UnexpectedEof` raised *after* the head and
/// *after* body chunks reached the sink would re-send an idempotent GET on a
/// fresh socket and the caller would receive the body prefix twice (the first
/// attempt's bytes are already in its buffer, the retry appends the whole
/// body again). Retrying is also gated on idempotency, since the request may
/// already have been processed.
fn stale_retry_allowed(
    e: &NetError,
    method: &str,
    no_response_head: bool,
    sink_bytes: usize,
) -> bool {
    is_stale_conn_error(e) && is_idempotent(method) && no_response_head && sink_bytes == 0
}

/// KYVELIX-W69: bound on TOTAL idle pooled connections per client. Before
/// this, a pool kept up to 6 × (distinct origins ever visited) idle
/// connections — each holding TLS buffers, an HPACK dynamic table and a
/// read stash — and `trim_idle` only ran on target close, never on
/// navigation, so one long-lived tab navigating across many sites grew
/// the process-global subresource pools without bound.
/// KYVELIX-W72B: 16 → 8. Each idle conn pins TLS buffers + an HPACK
/// dynamic table + a read stash (~50–150 KB), and there are 20 clients
/// (16 FG + 4 BG), so the old cap allowed ~320 idle conns ≈ up to ~30 MB
/// of pinned buffers on a multi-origin page (measured: idle_conns=16 on
/// github.com alone). 8 per client still covers the parallel-fetch burst
/// of a heavy page (per-origin cap 6 is the binding limit for same-origin
/// subresources anyway); the W69 nav-time trim keeps the rest at zero.
const MAX_IDLE_TOTAL: usize = 8;

impl ConnPool {
    /// KYVELIX-W300A: whether the pool holds a FRESH idle connection for `key`
    /// — what [`Client::preconnect`] checks before opening one. Mirrors
    /// [`ConnPool::take`]'s expiry rule so a preconnect never opens a second
    /// connection while a usable one sits in the pool.
    fn has_idle(&self, key: &PoolKey) -> bool {
        let now = std::time::Instant::now();
        self.idle
            .get(key)
            .map(|v| {
                v.iter().any(|(idle_since, c, _)| {
                    now.duration_since(*idle_since) < MAX_IDLE_AGE
                        && !matches!(c, Conn::SharedH2(s) if !s.is_alive())
                })
            })
            .unwrap_or(false)
    }

    /// Check out an idle connection for `key`, evicting any that have been
    /// idle longer than [`MAX_IDLE_AGE`] (Chrome's ~60 s idle-socket timeout).
    ///
    /// KYVELIX-W137A: before this, `take` handed out connections of ANY age —
    /// a socket the server had closed hours earlier was reused, the round-trip
    /// failed, and only the stale-retry path recovered (one wasted request per
    /// dead socket). Newest-first (LIFO) so the freshest connection stays hot.
    fn take(&mut self, key: &PoolKey) -> Option<Conn> {
        let now = std::time::Instant::now();
        let mut chosen = None;
        {
            let v = self.idle.get_mut(key)?;
            let mut i = v.len();
            while i > 0 {
                i -= 1;
                let stale = now.duration_since(v[i].0) >= MAX_IDLE_AGE;
                let is_shared = matches!(&v[i].1, Conn::SharedH2(_));
                let dead_shared =
                    matches!(&v[i].1, Conn::SharedH2(s) if !s.is_alive());
                if stale || dead_shared {
                    v.remove(i);
                    self.total = self.total.saturating_sub(1);
                    continue;
                }
                // Shared h2 is owned by the driver and may be used
                // concurrently; it is never checked out exclusively.
                if is_shared {
                    continue;
                }
                let (_, conn, _) = v.remove(i);
                self.total = self.total.saturating_sub(1);
                chosen = Some(conn);
                break;
            }
            if v.is_empty() {
                self.idle.remove(key);
            }
        }
        chosen
    }

    /// KYVELIX-W401A: live shared h2 drivers for `key`, least-loaded first.
    fn shared_h2_list(&mut self, key: &PoolKey) -> Vec<Arc<SharedH2>> {
        let now = std::time::Instant::now();
        let mut out: Vec<Arc<SharedH2>> = Vec::new();
        {
            let Some(v) = self.idle.get_mut(key) else {
                return out;
            };
            let mut i = 0;
            while i < v.len() {
                let stale = now.duration_since(v[i].0) >= MAX_IDLE_AGE;
                let dead = matches!(&v[i].1, Conn::SharedH2(s) if !s.is_alive());
                if stale || dead {
                    v.remove(i);
                    self.total = self.total.saturating_sub(1);
                    continue;
                }
                if let Conn::SharedH2(s) = &v[i].1 {
                    out.push(Arc::clone(s));
                }
                i += 1;
            }
            if v.is_empty() {
                self.idle.remove(key);
            }
        }
        out.sort_by_key(|s| s.inflight());
        out
    }

    /// First (least-loaded) shared h2 driver, for the fetch_many batch path.
    fn shared_h2(&mut self, key: &PoolKey) -> Option<Arc<SharedH2>> {
        self.shared_h2_list(key).into_iter().next()
    }

    /// Whether the pool holds a fresh non-shared (h1/exclusive h2) idle conn
    /// for `key` — the condition that keeps the ordinary path in charge.
    fn has_non_shared_idle(&mut self, key: &PoolKey) -> bool {
        let now = std::time::Instant::now();
        let Some(v) = self.idle.get_mut(key) else {
            return false;
        };
        v.retain(|(t, c, _)| {
            now.duration_since(*t) < MAX_IDLE_AGE
                && !matches!(c, Conn::SharedH2(_))
        });
        let any = !v.is_empty();
        if v.is_empty() {
            self.idle.remove(key);
        }
        self.total = self.idle.values().map(|v| v.len()).sum();
        any
    }

    /// Drop dead shared drivers and stale entries across every origin.
    fn evict_dead(&mut self) {
        let now = std::time::Instant::now();
        self.idle.retain(|_, v| {
            v.retain(|(t, c, _)| {
                now.duration_since(*t) < MAX_IDLE_AGE
                    && !matches!(c, Conn::SharedH2(s) if !s.is_alive())
            });
            !v.is_empty()
        });
        self.total = self.idle.values().map(|v| v.len()).sum();
    }

    /// Reserve one in-progress open slot for `key` if `existing + opening`
    /// is below `max`. Returns false when the per-key cap is reached.
    fn try_reserve_open(&mut self, key: &PoolKey, max: usize, existing: usize) -> bool {
        let cur = self.opening.get(key).copied().unwrap_or(0);
        if existing + cur >= max {
            return false;
        }
        *self.opening.entry(key.clone()).or_insert(0) += 1;
        true
    }

    fn opening_count(&self, key: &PoolKey) -> usize {
        self.opening.get(key).copied().unwrap_or(0)
    }

    fn waiting_count(&self, key: &PoolKey) -> usize {
        self.waiting.get(key).copied().unwrap_or(0)
    }

    fn add_waiter(&mut self, key: &PoolKey) {
        *self.waiting.entry(key.clone()).or_insert(0) += 1;
    }

    fn remove_waiter(&mut self, key: &PoolKey) {
        if let Some(n) = self.waiting.get_mut(key) {
            if *n <= 1 {
                self.waiting.remove(key);
            } else {
                *n -= 1;
            }
        }
    }

    /// Complete an in-progress open: optionally pool the new driver and
    /// release the open slot atomically under the pool lock.
    fn finish_open(&mut self, key: &PoolKey, shared: Option<Arc<SharedH2>>, owner: u64) {
        if let Some(d) = shared {
            self.evict_dead();
            self.put_owned(key.clone(), Conn::SharedH2(d), owner);
        }
        if let Some(n) = self.opening.get_mut(key) {
            if *n <= 1 {
                self.opening.remove(key);
            } else {
                *n -= 1;
            }
        }
        self.cv.notify_all();
    }

    /// KYVELIX-W446A: pool a prewarmed connection under `owner` and release
    /// the single-flight open slot in one critical section, so a navigation
    /// waiting on this open wakes to a warm pool instead of racing a second
    /// handshake.
    fn finish_prewarm(&mut self, key: &PoolKey, conn: Conn, owner: u64) {
        self.evict_dead();
        match conn {
            Conn::H2(c) => self.put_owned(key.clone(), Conn::SharedH2(SharedH2::new(c)), owner),
            other => self.put_owned(key.clone(), other, owner),
        }
        if let Some(n) = self.opening.get_mut(key) {
            if *n <= 1 {
                self.opening.remove(key);
            } else {
                *n -= 1;
            }
        }
        self.cv.notify_all();
    }

    /// KYVELIX-W446A: drop a prewarmed connection that no request has used
    /// yet (explicit cancel or the ≤30 s idle reaper). A shared h2 driver a
    /// navigation has already touched (`used`) or is using (`inflight > 0`)
    /// is ordinary warm pool state and is left alone; an h1 socket still in
    /// the idle map was never checked out, so it is unused by construction.
    pub(crate) fn remove_prewarmed_unused(&mut self, owner: u64) -> bool {
        let mut removed = false;
        self.idle.retain(|_, v| {
            v.retain(|(_, c, o)| {
                if *o != owner {
                    return true;
                }
                match c {
                    Conn::SharedH2(s) if s.is_alive() && (s.inflight() > 0 || s.used()) => true,
                    _ => {
                        removed = true;
                        false
                    }
                }
            });
            !v.is_empty()
        });
        self.total = self.idle.values().map(|v| v.len()).sum();
        removed
    }

    /// KYVELIX-W401A: pool a fresh h2 connection as a shared multiplexed
    /// driver. If a live shared h2 already exists for this key, the extra
    /// socket is closed (Chrome idles one h2 connection per origin).
    fn put_shared(&mut self, key: PoolKey, conn: H2Conn) {
        self.evict_dead();
        // W401B: keep up to the burst cap; the per-key cap in put_owned
        // decides whether this extra socket survives.
        self.put_owned(key, Conn::SharedH2(SharedH2::new(conn)), 0);
    }

    /// KYVELIX-W351A: take up to `n` connections for `key` — the fan-out a
    /// concurrent HTTP/1.1 group needs (Chrome opens up to six connections
    /// per origin and keeps the idle ones for the next burst).
    ///
    /// Fewer than `n` come back when the pool holds fewer; the caller opens
    /// the rest. A group that only ever needs one connection pays exactly
    /// what [`ConnPool::take`] costs.
    fn take_up_to(&mut self, key: &PoolKey, n: usize) -> Vec<Conn> {
        let mut out = Vec::new();
        while out.len() < n {
            match self.take(key) {
                Some(c) => out.push(c),
                None => break,
            }
        }
        out
    }

    /// KYVELIX-W65: drop all idle pooled connections (and their buffers).
    /// Called when a tab closes so the process-global subresource pools do
    /// not retain per-origin connections/buffers forever (measured: RSS grew
    /// ~7 MB per closed github.com tab; pools were the retained memory).
    #[allow(dead_code)] // unit-test helper; clients use trim_owner
    fn trim_idle(&mut self) {
        self.idle.clear();
        self.total = 0;
    }

    /// KYVELIX-W401A: drop only the idle connections created by `owner` (a
    /// shared pool holds other tabs' sockets too; one tab closing must not
    /// evict them).
    fn trim_owner(&mut self, owner: u64) {
        self.idle.retain(|_, v| {
            v.retain(|(_, _, o)| *o != owner);
            !v.is_empty()
        });
        self.total = self.idle.values().map(|v| v.len()).sum();
    }

    /// KYVELIX-W69-MEM: drop idle connections idle longer than `max_age`
    /// (across all origins), keeping the fresh ones. Recomputes `total` and
    /// removes emptied origin buckets so the map itself stays small.
    fn trim_idle_older_than(&mut self, max_age: std::time::Duration) {
        let now = std::time::Instant::now();
        self.idle.retain(|_, v| {
            v.retain(|(t, _, _)| now.duration_since(*t) < max_age);
            !v.is_empty()
        });
        self.total = self.idle.values().map(|v| v.len()).sum();
    }

    /// KYVELIX-W69-MEM-V3: drop every idle connection whose origin key
    /// differs from `keep`, then recompute `total`. On navigation commit
    /// only the new document's origin is worth keeping — all other
    /// origins' idle conns (TLS buffers + HPACK dynamic table each) are
    /// dropped instead of accumulating across navigations.
    fn trim_idle_except(&mut self, keep: &PoolKey) {
        self.idle.retain(|k, _| k == keep);
        self.total = self.idle.values().map(|v| v.len()).sum();
    }

    /// KYVELIX-W401A: owner-scoped origin trim for shared pools.
    fn trim_except_owner(&mut self, keep: &PoolKey, owner: u64) {
        self.idle.retain(|k, v| {
            if k == keep {
                return true;
            }
            v.retain(|(_, _, o)| *o != owner);
            !v.is_empty()
        });
        self.total = self.idle.values().map(|v| v.len()).sum();
    }

    /// KYVELIX-W137A: per-protocol idle cap. h1 keeps up to
    /// [`MAX_IDLE_PER_ORIGIN`] sockets (Chrome's 6-per-origin socket pool);
    /// h2 keeps at most [`MAX_IDLE_H2_PER_ORIGIN`] because one multiplexed
    /// connection serves every request to the origin.
    #[allow(dead_code)] // unit-test helper; clients use put_owned
    fn put(&mut self, key: PoolKey, conn: Conn) {
        self.put_owned(key, conn, 0);
    }

    fn put_owned(&mut self, key: PoolKey, conn: Conn, owner: u64) {
        let is_h2 = conn.is_h2();
        let cap = if conn.is_shared_h2() {
            // KYVELIX-W401B: a shared identity key may fan out for a burst.
            crate::shared_pool::burst_max_conns()
        } else if is_h2 {
            MAX_IDLE_H2_PER_ORIGIN
        } else {
            MAX_IDLE_PER_ORIGIN
        };
        let v = self.idle.entry(key).or_default();
        let same_protocol = v.iter().filter(|(_, c, _)| c.is_h2() == is_h2).count();
        if same_protocol >= cap {
            self.cv.notify_all();
            return; // per-origin, per-protocol cap reached: drop the connection
        }
        v.push((std::time::Instant::now(), conn, owner));
        self.total += 1;
        // KYVELIX-W69: evict the oldest idle connection (across origins)
        // while over the total cap. O(origins) per eviction, origins are
        // few dozen at most.
        while self.total > MAX_IDLE_TOTAL {
            let victim = self
                .idle
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .min_by_key(|(_, v)| {
                    v.iter()
                        .map(|(t, _, _)| *t)
                        .min()
                        .unwrap_or_else(std::time::Instant::now)
                })
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    let removed = if let Some(v) = self.idle.get_mut(&k) {
                        let pos = v
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, (t, _, _))| *t)
                            .map(|(i, _)| i)
                            .unwrap_or(0);
                        v.remove(pos);
                        if v.is_empty() {
                            self.idle.remove(&k);
                        }
                        true
                    } else {
                        false
                    };
                    if removed {
                        self.total = self.total.saturating_sub(1);
                    } else {
                        break;
                    }
                }
                None => break,
            }
        }
        self.cv.notify_all();
    }
}

/// KYVELIX-W142A: Happy Eyeballs (RFC 8305) TCP connect.
///
/// Resolution goes through the client's [`DnsCache`] (process-global by
/// default), then the resolved families are RACED with a
/// [`dns::CONNECTION_ATTEMPT_DELAY`] stagger instead of being tried in
/// resolver order — a black-holed IPv6 (or IPv4) path no longer stalls the
/// connect for the full timeout before the working family is tried.
fn connect_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
    dns_pin: &HashMap<String, IpAddr>,
    dns: &DnsCache,
    hop: &mut HopTiming,
) -> Result<TcpStream, NetError> {
    // Check for DNS pin first (skips resolution: t_dns ~0, t_tcp is connect).
    if let Some(&ip) = dns_pin.get(host) {
        hop.mark_dns_done();
        let addr = SocketAddr::new(ip, port);
        return TcpStream::connect_timeout(&addr, timeout).map_err(NetError::Io);
    }
    // KYVELIX-W378A: split DNS from the TCP/Happy-Eyeballs race.
    let addrs = dns.resolve(host, port)?;
    hop.mark_dns_done();
    // KYVELIX-W387A: diagnostic A/B override for the RFC 8305 stagger.
    let stagger = crate::envcfg::env()
        .happy_eyeballs_ms
        .map(Duration::from_millis)
        .unwrap_or(dns::CONNECTION_ATTEMPT_DELAY);
    dns::connect_happy_eyeballs(&addrs, timeout, stagger)
}

/// RFC 9110 §15.4 redirect semantics: 303 always becomes GET (except HEAD);
/// 301/302 historically downgrade POST to GET (Chrome behavior); 307/308 preserve.
pub fn redirect_request(prev: &Request, resp: &Response) -> Result<Request, NetError> {
    let location = resp
        .header("Location")
        .ok_or_else(|| NetError::MalformedHttp("redirect without Location".into()))?;
    let url = prev
        .url
        .join(location.trim())
        .map_err(|e| NetError::InvalidUrl(e.to_string()))?;

    let downgrade = match resp.status {
        303 => !prev.method.eq_ignore_ascii_case("HEAD"),
        301 | 302 => prev.method.eq_ignore_ascii_case("POST"),
        _ => false,
    };

    let mut headers = prev.headers.clone();
    if downgrade {
        headers.remove("Content-Length");
        headers.remove("Content-Type");
    }
    // Validators are per-URL: a conditional header minted for `prev` says
    // nothing about the redirect target (KYVELIX-W149A).
    headers.remove("If-None-Match");
    headers.remove("If-Modified-Since");
    headers.remove("If-Match");
    headers.remove("If-Unmodified-Since");
    headers.remove("If-Range");
    // Strip Authorization on origin change.
    if let (Ok(a), Ok(b)) = (urlh::origin_key(&prev.url), urlh::origin_key(&url)) {
        if a != b {
            headers.remove("Authorization");
        }
    }
    // KYVELIX-W150A: mirror Chrome's `MaybeRemoveSecHeaders`. A hop that drops
    // from a trustworthy URL to a non-trustworthy one would not have had
    // `sec-ch-*`/`sec-fetch-*` added to it, so anything the previous hop (or
    // the persona wire builder) put there has to go.
    if fetch_metadata::is_potentially_trustworthy(&prev.url)
        && !fetch_metadata::is_potentially_trustworthy(&url)
    {
        let stale: Vec<String> = headers
            .iter()
            .filter(|(n, _)| {
                let ln = n.to_ascii_lowercase();
                ln.starts_with("sec-ch-") || ln.starts_with("sec-fetch-")
            })
            .map(|(n, _)| n.to_string())
            .collect();
        for n in stale {
            headers.remove(&n);
        }
    }

    // KYVELIX-W205A: Referrer Policy §8.2 "set request's referrer policy on
    // redirect". The REFERRER URL itself does not move to the redirecting URL —
    // Fetch keeps `request`'s referrer fixed at the original initiator, so a
    // chain `a.com → b.com → c.com` reports `a.com` on the `c.com` request.
    // Only the POLICY is replaced, and only when this response declared one.
    let referrer = prev.referrer.clone();
    let referrer_policy =
        referrer::policy_from_response(&resp.headers).unwrap_or(prev.referrer_policy);

    // KYVELIX-W150A: Fetch Metadata is a property of the REQUEST, not of the
    // hop, so it carries across — but the URL list grows, and `Sec-Fetch-Site`
    // is recomputed from the whole chain on every hop (a chain that ever went
    // cross-site keeps reporting `cross-site`).
    let mut fetch_metadata = prev.fetch_metadata.clone();
    if let Some(meta) = fetch_metadata.as_mut() {
        meta.push_url(url.clone());
    }

    Ok(Request {
        method: if downgrade {
            "GET".into()
        } else {
            prev.method.clone()
        },
        url,
        headers,
        body: if downgrade {
            Vec::new()
        } else {
            prev.body.clone()
        },
        // Priority is a property of the original request, not of the redirect
        // hop: carry it across so a redirected navigation keeps HIGHEST.
        priority: prev.priority,
        // A redirect hop is a fresh request: the absolute-form flag belongs to
        // the proxy hop that carried the PREVIOUS one, and the next hop picks
        // its own (KYVELIX-W155A).
        absolute_form: false,
        fetch_metadata,
        // KYVELIX-W205A: the referrer URL stays the initiator's; the policy is
        // this response's `Referrer-Policy` when it declared one (§8.2).
        referrer,
        referrer_policy,
        // KYVELIX-W188A: the LNA bypass is a property of the caller's request,
        // not of one hop — a CDP-driven fetch that redirects stays bypassed.
        skip_lna: prev.skip_lna,
        // KYVELIX-W252A: the partition belongs to the frame that started the
        // request, not to the URL being fetched — it carries across the chain
        // unchanged, so a redirect never re-partitions a connection.
        top_frame_site: prev.top_frame_site.clone(),
        // KYVELIX-W261A: the credentials mode is a property of the REQUEST, so
        // it carries across the chain (Fetch §4.4 step 8). A `same-origin`
        // request therefore stops attaching cookies the moment a redirect
        // leaves its origin, and an `include` one keeps attaching subject to
        // SameSite on every hop.
        credentials: prev.credentials,
    })
}

/// The HTTP "safe" methods (RFC 9110 §9.2.1) — the ones a `SameSite=Lax`
/// cookie is allowed to ride on a cross-site top-level navigation.
fn is_safe_method(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "OPTIONS" | "TRACE"
    )
}

/// Headers builder helper for CDP (`Network.requestWillBeSent` style maps).
pub fn headers_from_pairs(pairs: &[(String, String)]) -> Headers {
    let mut h = Headers::new();
    for (n, v) in pairs {
        h.append(n.clone(), v.clone());
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h1::Response;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    fn resp(status: u16, location: Option<&str>) -> Response {
        let mut headers = Headers::new();
        if let Some(l) = location {
            headers.append("Location", l);
        }
        Response {
            status,
            reason: "R".into(),
            http_minor: 1,
            headers,
            body: Vec::new(),
            keep_alive: false,
        }
    }

    fn req(method: &str, url: &str) -> Request {
        let mut r = Request::get(Url::parse(url).unwrap());
        r.method = method.into();
        if method == "POST" {
            r.body = b"data".to_vec();
            r.headers.append("Content-Type", "text/plain");
        }
        r
    }

    #[test]
    fn redirect_303_and_relative() {
        let prev = req("POST", "http://example.com/a");
        let r = redirect_request(&prev, &resp(303, Some("/b?x=1"))).unwrap();
        assert_eq!(r.method, "GET");
        assert!(r.body.is_empty());
        assert_eq!(r.url.as_str(), "http://example.com/b?x=1");
        assert!(!r.headers.contains("Content-Type"));
    }

    #[test]
    fn redirect_307_preserves_body() {
        let prev = req("POST", "http://example.com/a");
        let r = redirect_request(&prev, &resp(307, Some("http://example.com/b"))).unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.body, b"data");
    }

    #[test]
    fn redirect_strips_auth_cross_origin() {
        let mut prev = req("GET", "http://a.example.com/");
        prev.headers.append("Authorization", "Bearer t");
        let same = redirect_request(&prev, &resp(302, Some("/x"))).unwrap();
        assert!(same.headers.contains("Authorization"));
        let cross = redirect_request(&prev, &resp(302, Some("http://b.example.com/"))).unwrap();
        assert!(!cross.headers.contains("Authorization"));
    }

    #[test]
    fn redirect_loop_hits_limit() {
        // Client-level: feed a fake always-redirect server via loopback.
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..32 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n",
                    );
                }
            }
        });
        let mut client = Client::new(ClientConfig {
            max_redirects: 3,
            ..ClientConfig::default()
        })
        .unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{port}/loop")).unwrap();
        let err = client.fetch(Request::get(url)).unwrap_err();
        assert!(matches!(err, NetError::TooManyRedirects(3)));
        drop(server); // detached; harmlessly exits on accept failure
    }

    #[test]
    fn fetch_real_local_server_cookies_and_cache() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut hits = 0;
            while hits < 3 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                hits += 1;
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let cookie_seen = String::from_utf8_lossy(&buf).contains("Cookie: sid=1");
                let body = if cookie_seen {
                    "with-cookie"
                } else {
                    "no-cookie"
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: max-age=600\r\nSet-Cookie: sid=1; Path=/\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(body.as_bytes());
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let (r1, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r1.body, b"no-cookie");
        // Second fetch is a cache hit — no new connection (server would do "with-cookie").
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r2.body, b"no-cookie");
        drop(server);
    }

    // -------------------------------------------------------------------
    // KYVELIX-W690A: the pooled stale-retry is gated on "no response bytes
    // yet". A replay after the head and body chunks reached the sink would
    // append the body prefix a second time to the caller's buffer.
    // -------------------------------------------------------------------

    /// The guard itself: a stale-classified error is replayable only for an
    /// idempotent method, with no response head parsed and no sink byte
    /// written.
    #[test]
    fn stale_retry_only_before_any_response_byte() {
        let rst = NetError::Io(std::io::Error::from(ErrorKind::ConnectionReset));
        let eintr = NetError::Io(std::io::Error::from(ErrorKind::Interrupted));
        let eof = NetError::Io(std::io::Error::from(ErrorKind::UnexpectedEof));
        let mid_body = NetError::MalformedHttp("unexpected EOF inside body".into());
        // The stale cases still retry when NOTHING of the response was seen…
        assert!(stale_retry_allowed(&rst, "GET", true, 0));
        assert!(stale_retry_allowed(&eintr, "HEAD", true, 0));
        assert!(stale_retry_allowed(&eof, "get", true, 0));
        // …but never once a head was parsed…
        assert!(!stale_retry_allowed(&rst, "GET", false, 0));
        assert!(!stale_retry_allowed(&eintr, "GET", false, 0));
        // …nor after a single body byte reached the sink…
        assert!(!stale_retry_allowed(&rst, "GET", true, 1));
        assert!(!stale_retry_allowed(&eintr, "GET", false, 5));
        // …nor for a non-idempotent method (POST must never be re-sent)…
        assert!(!stale_retry_allowed(&rst, "POST", true, 0));
        // …and a mid-body EOF is not stale in the first place.
        assert!(!stale_retry_allowed(&mid_body, "GET", true, 0));
    }

    /// A pooled keep-alive that dies after the head and half the body must
    /// surface the error with the prefix delivered EXACTLY once — no fresh
    /// connection, no replayed request, no duplicated bytes.
    #[test]
    fn pooled_partial_body_is_not_replayed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            // Request #1: a complete keep-alive answer, so the conn is pooled.
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            let _ = s.flush();
            // Request #2 on the SAME pooled socket: head + half the body, then
            // close, so the read ends in a truncated body.
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabcde");
            let _ = s.flush();
            drop(s);
            // A replay would open a NEW connection here; give it a moment.
            let _ = listener.set_nonblocking(true);
            std::thread::sleep(std::time::Duration::from_millis(100));
            let _ = tx.send(listener.accept().is_ok());
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let (r1, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r1.body, b"ok");
        let mut streamed = Vec::new();
        let err = client
            .fetch_streaming(Request::get(url), &mut |c: &[u8]| streamed.extend_from_slice(c))
            .expect_err("a truncated body is an error, never a replay");
        assert!(
            err.to_string().contains("unexpected EOF"),
            "expected the mid-body EOF to surface, got {err}"
        );
        assert_eq!(
            streamed, b"abcde",
            "the body prefix must be handed to the sink exactly once"
        );
        let reconnected = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("server thread must report");
        assert!(!reconnected, "the request must NOT be re-sent on a new socket");
        let _ = server.join();
    }

    // -------------------------------------------------------------------
    // KYVELIX-W149A: HTTP cache conditional revalidation (RFC 9111 §4–§5).
    //
    // Each test drives the real client against a loopback server whose
    // responses are scripted per hit, so what is asserted is wire behaviour:
    // which requests the client actually sends, and what it hands back.
    // -------------------------------------------------------------------

    /// Format epoch seconds as an IMF-fixdate (`Date` / `Expires` value).
    fn http_date(secs: i64) -> String {
        const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        // civil_from_days (Howard Hinnant), the inverse of days_from_civil.
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let year = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if month <= 2 { year + 1 } else { year };
        // 1970-01-01 was a Thursday.
        let weekday = (days.rem_euclid(7) + 4) % 7;
        format!(
            "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
            WEEKDAYS[weekday as usize],
            day,
            MONTHS[(month - 1) as usize],
            year,
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    }

    /// Loopback server answering each connection with `script(hit, head)`,
    /// recording every request head it saw. Every scripted response carries
    /// `Connection: close`, so one connection == one request and
    /// `seen.len()` counts requests exactly. The thread exits after
    /// `max_hits` connections — a test that needs more fails loudly on
    /// connection-refused rather than hanging.
    fn scripted_server(
        max_hits: usize,
        script: impl Fn(usize, &str) -> String + Send + 'static,
    ) -> (
        SocketAddr,
        std::thread::JoinHandle<()>,
        Arc<Mutex<Vec<String>>>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = seen.clone();
        let handle = std::thread::spawn(move || {
            for hit in 0..max_hits {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let _ = s.set_read_timeout(Some(Duration::from_millis(2000)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                seen_writer.lock().unwrap().push(head.clone());
                let _ = s.write_all(script(hit, &head).as_bytes());
                let _ = s.flush();
            }
        });
        (addr, handle, seen)
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    #[test]
    fn cache_304_revalidation_serves_cached_body_with_merged_headers() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            if hit == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nCache-Control: max-age=0\r\nETag: \"v1\"\r\nContent-Type: text/plain\r\nDate: {date}\r\nConnection: close\r\n\r\nv1-body"
                )
            } else {
                format!(
                    "HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=600\r\nETag: \"v2\"\r\nContent-Type: text/html\r\nDate: {date}\r\nConnection: close\r\n\r\n"
                )
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        let (r1, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r1.body, b"v1-body");
        assert_eq!(r1.headers.get("Content-Type"), Some("text/plain"));

        // Stale (max-age=0) but it has a validator → conditional request.
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        {
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                2,
                "the stale entry must be revalidated over the wire"
            );
            assert!(
                seen[1].contains("If-None-Match: \"v1\""),
                "revalidation must send the stored ETag, got: {}",
                seen[1]
            );
        }
        // 304 → serve the STORED body, with the 304's headers merged in.
        assert_eq!(r2.status, 200);
        assert_eq!(r2.body, b"v1-body");
        assert_eq!(r2.headers.get("ETag"), Some("\"v2\""));
        assert_eq!(r2.headers.get("Content-Type"), Some("text/html"));

        // The 304 refreshed freshness to max-age=600 → pure cache hit.
        let (r3, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r3.body, b"v1-body");
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "third fetch must not touch the network"
        );
        drop(server);
    }

    #[test]
    fn cache_revalidation_200_replaces_stored_entry() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            match hit {
            0 => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nCache-Control: max-age=0\r\nETag: \"v1\"\r\nDate: {date}\r\nConnection: close\r\n\r\nold"
            ),
            _ => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nCache-Control: max-age=60\r\nETag: \"v2\"\r\nDate: {date}\r\nConnection: close\r\n\r\nnew"
            ),
        }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        let (r1, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r1.body, b"old");
        // A 200 to the conditional request replaces the entry wholesale.
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r2.body, b"new");
        assert!(seen.lock().unwrap()[1].contains("If-None-Match: \"v1\""));
        // The replacement is fresh (max-age=60): no third round-trip.
        let (r3, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r3.body, b"new");
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "the replaced entry is served from cache"
        );
        drop(server);
    }

    #[test]
    fn cache_no_cache_response_always_revalidates() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(3, move |hit, _| {
            if hit == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: no-cache\r\nETag: \"nc\"\r\nDate: {date}\r\nConnection: close\r\n\r\nnc"
                )
            } else {
                format!(
                    "HTTP/1.1 304 Not Modified\r\nCache-Control: no-cache\r\nETag: \"nc\"\r\nDate: {date}\r\nConnection: close\r\n\r\n"
                )
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"nc"
        );
        // `no-cache` is stored (so it can be revalidated) but never served
        // without a conditional round-trip.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"nc"
        );
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"nc"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "no-cache must revalidate on every fetch");
        for head in seen.iter().skip(1) {
            assert!(head.contains("If-None-Match: \"nc\""), "got: {head}");
        }
        drop(server);
    }

    #[test]
    fn cache_expired_entry_revalidates_instead_of_refetching() {
        // Expires in the past + ETag: stale, but revalidatable — the body
        // must come back from the store, not from a second full download.
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            if hit == 0 {
                "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nExpires: Thu, 01 Jan 1970 00:00:00 GMT\r\nETag: \"e1\"\r\nConnection: close\r\n\r\nstale!".to_string()
            } else {
                "HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=60\r\nETag: \"e1\"\r\nConnection: close\r\n\r\n".to_string()
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"stale!"
        );
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r2.body, b"stale!", "304 serves the stored body");
        assert!(seen.lock().unwrap()[1].contains("If-None-Match: \"e1\""));
        // Freshened to max-age=60 → cache hit.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"stale!"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);
        drop(server);
    }

    #[test]
    fn cache_freshness_expires_in_real_time() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            if hit == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: max-age=2\r\nETag: \"t1\"\r\nDate: {date}\r\nConnection: close\r\n\r\ntt"
                )
            } else {
                format!(
                    "HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=60\r\nETag: \"t1\"\r\nDate: {date}\r\nConnection: close\r\n\r\n"
                )
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"tt"
        );
        // Still inside max-age=2 (a second boundary costs at most 1s of age):
        // served from cache, no wire traffic.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"tt"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "fresh entry must not hit the network"
        );
        // Past max-age=2: revalidate instead of serving stale.
        std::thread::sleep(Duration::from_millis(2200));
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"tt"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "expired entry must be revalidated");
        assert!(seen[1].contains("If-None-Match: \"t1\""));
        drop(server);
    }

    #[test]
    fn cache_vary_negotiates_per_request_header() {
        let (addr, server, seen) = scripted_server(2, move |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nCache-Control: max-age=600\r\nVary: Accept-Encoding\r\nETag: \"v\"\r\nConnection: close\r\n\r\nx".to_string()
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();
        let gzip = {
            let mut r = Request::get(url.clone());
            r.headers.append("Accept-Encoding", "gzip");
            r
        };
        let br = {
            let mut r = Request::get(url.clone());
            r.headers.append("Accept-Encoding", "br");
            r
        };

        assert_eq!(client.fetch(gzip.clone()).unwrap().0.body, b"x");
        // A different `Accept-Encoding` is a different cache entry.
        assert_eq!(client.fetch(br).unwrap().0.body, b"x");
        assert_eq!(seen.lock().unwrap().len(), 2, "Vary mismatch must miss");
        // The gzip variant is still fresh and reusable.
        assert_eq!(client.fetch(gzip).unwrap().0.body, b"x");
        assert_eq!(seen.lock().unwrap().len(), 2, "Vary match must hit");
        drop(server);
    }

    #[test]
    fn cache_no_store_response_is_never_reused() {
        let (addr, server, seen) = scripted_server(2, move |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nns".to_string()
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"ns"
        );
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"ns"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "no-store must never be reused"
        );
        drop(server);
    }

    // -------------------------------------------------------------------
    // KYVELIX-W252A: RFC 5861 stale-while-revalidate / stale-if-error.
    //
    // The first test is the WPT `fetch/stale-while-revalidate/fetch.any.js`
    // scenario end to end: a `max-age=0, stale-while-revalidate=60` response
    // is served stale from the cache, the revalidation runs in the
    // background, and a follow-up fetch observes the revalidated body.
    // -------------------------------------------------------------------

    #[test]
    fn swr_serves_stale_then_revalidates_in_the_background() {
        let date = http_date(now_secs());
        // hit 0: the original response. hit 1: the BACKGROUND revalidation.
        // hit 2: the poll fetch (a different URL, like the WPT test's).
        let (addr, server, seen) = scripted_server(3, move |hit, _| {
            let body = if hit == 0 { "v1-body" } else { "v2-body" };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: max-age=0, stale-while-revalidate=60\r\nUnique-Id: u{hit}\r\nDate: {date}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();
        let poll = Url::parse(&format!("http://127.0.0.1:{}/poll", addr.port())).unwrap();

        let (r1, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r1.body, b"v1-body");
        assert_eq!(r1.headers.get("Unique-Id"), Some("u0"));

        // Stale (max-age=0) but inside the SWR window: the SAME body comes
        // back immediately and NOTHING is put on the wire for it.
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r2.body, b"v1-body");
        assert_eq!(r2.headers.get("Unique-Id"), Some("u0"));
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the stale answer must not block on the network"
        );

        // The next fetch drains the queue FIRST: the revalidation hits the
        // wire before the poll request does.
        let (poll_resp, _) = client.fetch(Request::get(poll.clone())).unwrap();
        assert_eq!(poll_resp.status, 200);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3, "revalidation + the poll request itself");
            assert!(
                seen[1].starts_with("GET /res "),
                "the drained revalidation is for the stale URL, got: {}",
                seen[1]
            );
            assert!(
                seen[2].starts_with("GET /poll "),
                "then the caller's own request"
            );
        }

        // The revalidated entry is what the next fetch of the URL serves.
        let (r3, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r3.body, b"v2-body");
        assert_eq!(r3.headers.get("Unique-Id"), Some("u1"));
        drop(server);
    }

    #[test]
    fn swr_background_revalidation_is_conditional_when_validators_exist() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(3, move |hit, _| {
            if hit == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nCache-Control: max-age=0, stale-while-revalidate=60\r\nETag: \"v1\"\r\nDate: {date}\r\nConnection: close\r\n\r\nold"
                )
            } else if hit == 1 {
                // The background revalidation answers 304 and widens the
                // freshness, so the stored body survives.
                format!(
                    "HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=600\r\nETag: \"v1\"\r\nDate: {date}\r\nConnection: close\r\n\r\n"
                )
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nok".to_string()
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();
        let other = Url::parse(&format!("http://127.0.0.1:{}/other", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        // Served stale, nothing on the wire.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Draining the queue sends the stored validator conditionally.
        assert_eq!(
            client.fetch(Request::get(other.clone())).unwrap().0.body,
            b"ok"
        );
        assert!(seen.lock().unwrap()[1].contains("If-None-Match: \"v1\""));

        // The 304 freshened the entry to max-age=600: a pure cache hit, and
        // the stored body is still what is served.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "the freshened entry is served from cache"
        );
        drop(server);
    }

    #[test]
    fn swr_revalidation_failure_keeps_the_stale_entry() {
        // The background attempt cannot complete (the listener is gone): the
        // stale entry stays, and the next foreground fetch revalidates it
        // synchronously — RFC 5861's fallback when the background fails.
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(1, move |_, _| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nCache-Control: max-age=0, stale-while-revalidate=60\r\nETag: \"v1\"\r\nDate: {date}\r\nConnection: close\r\n\r\nold"
            )
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        // Served stale; the queued revalidation finds no listener and is
        // dropped silently.
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        // The entry survived, so it is still answerable (stale again — the
        // window is still open, and the queue was emptied by the failed try).
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "only the first fetch reached the server"
        );
        drop(server);
    }

    #[test]
    fn stale_if_error_serves_the_stale_body_when_the_origin_is_unreachable() {
        let date = http_date(now_secs());
        // One hit only: after it the listener is dropped, so the port is dead.
        let (addr, server, seen) = scripted_server(1, move |_, _| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nCache-Control: max-age=0, stale-if-error=86400\r\nDate: {date}\r\nConnection: close\r\n\r\noffline"
            )
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"offline"
        );
        // The origin is now unreachable: the stored entry stands in for the
        // failed hop instead of the error surfacing.
        let (r2, _) = client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(r2.body, b"offline");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the failed hop never reached the server"
        );
        drop(server);
    }

    #[test]
    fn stale_if_error_does_not_mask_a_successful_response() {
        // A live origin answers: the fresh body replaces the stale entry and
        // the error fallback is never consulted.
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            let body = if hit == 0 { "old" } else { "new" };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: max-age=0, stale-if-error=86400\r\nDate: {date}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();

        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"old"
        );
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"new"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "the origin answered, so it was asked"
        );
        drop(server);
    }

    #[test]
    fn revalidation_queue_is_deduped_per_key() {
        // White-box: the same cache key queued twice is one entry, so a poll
        // loop that keeps finding the same stale entry cannot multiply the
        // background work.
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse("http://127.0.0.1:1/res").unwrap();
        let key = HttpCache::key("GET", url.as_str());
        client.queue_revalidation(key.clone(), Request::get(url.clone()), None);
        client.queue_revalidation(key.clone(), Request::get(url.clone()), None);
        assert_eq!(
            client
                .revalidate_queue
                .lock()
                .expect("revalidate lock")
                .len(),
            1,
            "one queued entry per cache key"
        );
        // A different key is its own entry.
        let other = Url::parse("http://127.0.0.1:1/other").unwrap();
        client.queue_revalidation(
            HttpCache::key("GET", other.as_str()),
            Request::get(other),
            None,
        );
        assert_eq!(
            client
                .revalidate_queue
                .lock()
                .expect("revalidate lock")
                .len(),
            2
        );
    }

    #[test]
    fn cache_request_no_cache_forces_revalidation_of_fresh_entry() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(2, move |hit, _| {
            if hit == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: max-age=600\r\nETag: \"r1\"\r\nDate: {date}\r\nConnection: close\r\n\r\nrc"
                )
            } else {
                format!(
                    "HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=600\r\nETag: \"r1\"\r\nDate: {date}\r\nConnection: close\r\n\r\n"
                )
            }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/res", addr.port())).unwrap();
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"rc"
        );
        // A request that says `no-cache` may not be answered from cache.
        let mut forced = Request::get(url.clone());
        forced.headers.append("Cache-Control", "no-cache");
        let (r2, _) = client.fetch(forced).unwrap();
        assert_eq!(r2.body, b"rc");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "request no-cache must revalidate");
        assert!(seen[1].contains("If-None-Match: \"r1\""));
        drop(server);
    }

    #[test]
    fn cache_conditional_headers_not_leaked_across_redirect() {
        let date = http_date(now_secs());
        let (addr, server, seen) = scripted_server(3, move |hit, _| {
            match hit {
            0 => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: max-age=0\r\nETag: \"a\"\r\nDate: {date}\r\nConnection: close\r\n\r\naa"
            ),
            1 => "HTTP/1.1 302 Found\r\nLocation: /moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            _ => format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: max-age=600\r\nETag: \"b\"\r\nDate: {date}\r\nConnection: close\r\n\r\nbb"
            ),
        }
        });
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/a", addr.port())).unwrap();
        assert_eq!(
            client.fetch(Request::get(url.clone())).unwrap().0.body,
            b"aa"
        );
        // Revalidating /a redirects to /moved: the validator belongs to /a.
        let (r2, chain) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r2.body, b"bb");
        assert_eq!(chain.len(), 1);
        let seen = seen.lock().unwrap();
        assert!(
            seen[1].contains("If-None-Match: \"a\""),
            "the /a hop is conditional"
        );
        assert!(
            !seen[2].contains("If-None-Match"),
            "the redirect target must not inherit /a's validator, got: {}",
            seen[2]
        );
        drop(server);
    }

    // KYVELIX-W69: the idle pool must stay bounded no matter how many
    // distinct origins a long-lived client visits.
    struct DummyIo;
    impl std::io::Read for DummyIo {
        fn read(&mut self, _b: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }
    impl std::io::Write for DummyIo {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn dummy_conn() -> Conn {
        Conn::H1(H1Conn::new(Box::new(DummyIo)))
    }

    fn dummy_h2_conn() -> Conn {
        // H2Conn::new writes the connection preface + SETTINGS + WINDOW_UPDATE
        // into the DummyIo, which swallows writes — no socket needed.
        Conn::H2(H2Conn::new(Box::new(DummyIo), H2Profile::default(), false).expect("h2 conn builds"))
    }

    #[test]
    fn conn_pool_total_cap_evicts_oldest() {
        let mut pool = ConnPool::default();
        // 40 distinct origins, 6 conns each — far beyond MAX_IDLE_TOTAL.
        for o in 0..40u16 {
            let key: PoolKey = ("http".into(), format!("host{o}.example"), 80, None, None);
            for _ in 0..6 {
                pool.put(key.clone(), dummy_conn());
            }
        }
        assert!(
            pool.total <= MAX_IDLE_TOTAL,
            "total idle {} exceeds cap {}",
            pool.total,
            MAX_IDLE_TOTAL
        );
        let counted: usize = pool.idle.values().map(|v| v.len()).sum();
        assert_eq!(counted, pool.total);
        // take() still works and decrements the counter.
        let some_key = pool.idle.keys().next().cloned().unwrap();
        assert!(pool.take(&some_key).is_some());
        assert_eq!(pool.total, counted - 1);
        // trim_idle clears everything.
        pool.trim_idle();
        assert_eq!(pool.total, 0);
        assert!(pool.idle.is_empty());
    }

    #[test]
    fn conn_pool_per_origin_cap_kept() {
        let mut pool = ConnPool::default();
        let key: PoolKey = ("http".into(), "a.example".into(), 80, None, None);
        for _ in 0..10 {
            pool.put(key.clone(), dummy_conn());
        }
        assert_eq!(
            pool.idle.get(&key).map(|v| v.len()),
            Some(MAX_IDLE_PER_ORIGIN)
        );
        assert_eq!(pool.total, MAX_IDLE_PER_ORIGIN);
    }

    // KYVELIX-W137A: checkout evicts connections idle longer than
    // MAX_IDLE_AGE (Chrome's ~60 s idle-socket timeout) instead of handing
    // out a socket the server may have closed, and keeps the fresh ones.
    #[test]
    fn conn_pool_take_evicts_stale_idle() {
        let mut pool = ConnPool::default();
        let key: PoolKey = ("http".into(), "a.example".into(), 80, None, None);
        pool.put(key.clone(), dummy_conn());
        // Backdate the only pooled conn past MAX_IDLE_AGE.
        let old_t = std::time::Instant::now() - MAX_IDLE_AGE - std::time::Duration::from_secs(1);
        if let Some(v) = pool.idle.get_mut(&key) {
            v[0].0 = old_t;
        }
        assert!(
            pool.take(&key).is_none(),
            "a stale conn must be evicted, not reused"
        );
        assert_eq!(pool.total, 0, "the eviction decrements the counter");
        assert!(
            pool.idle.get(&key).is_none(),
            "the emptied bucket is removed"
        );

        // A fresh conn still checks out, and a stale one behind it is skipped.
        pool.put(key.clone(), dummy_conn());
        if let Some(v) = pool.idle.get_mut(&key) {
            v.insert(0, (old_t, dummy_conn(), 0)); // stale entry at the front
        }
        pool.total += 1;
        // LIFO: the newest (fresh) conn is handed out first.
        assert!(pool.take(&key).is_some(), "the fresh conn is handed out");
        assert_eq!(pool.total, 1, "the stale entry stays parked in the bucket");
        // The next checkout pops it, evicts it, and finds nothing behind it.
        assert!(
            pool.take(&key).is_none(),
            "the stale entry is evicted, not reused"
        );
        assert_eq!(pool.total, 0, "both entries are accounted for");
        assert!(pool.idle.is_empty());
    }

    // KYVELIX-W137A: h2 is capped at ONE idle connection per origin (Chrome
    // multiplexes over a single h2 socket); h1 keeps its 6.
    #[test]
    fn conn_pool_h2_cap_one_per_origin() {
        let mut pool = ConnPool::default();
        let key: PoolKey = ("https".into(), "a.example".into(), 443, None, None);
        for _ in 0..3 {
            pool.put(key.clone(), dummy_h2_conn());
        }
        assert_eq!(
            pool.idle.get(&key).map(|v| v.len()),
            Some(MAX_IDLE_H2_PER_ORIGIN),
            "only one idle h2 conn per origin"
        );
        assert_eq!(pool.total, MAX_IDLE_H2_PER_ORIGIN);

        // h1 conns to the same origin are unaffected by the h2 cap.
        for _ in 0..10 {
            pool.put(key.clone(), dummy_conn());
        }
        let v = pool.idle.get(&key).expect("bucket present");
        assert_eq!(
            v.iter().filter(|(_, c, _)| c.is_h2()).count(),
            MAX_IDLE_H2_PER_ORIGIN
        );
        assert_eq!(
            v.iter().filter(|(_, c, _)| !c.is_h2()).count(),
            MAX_IDLE_PER_ORIGIN
        );
        assert_eq!(pool.total, MAX_IDLE_H2_PER_ORIGIN + MAX_IDLE_PER_ORIGIN);
    }

    // KYVELIX-W137A: only "the connection was already dead" errors qualify for
    // the stale-retry path; a mid-body EOF (request WAS processed) does not.
    #[test]
    fn stale_conn_error_classification() {
        let io = |kind: ErrorKind| NetError::Io(std::io::Error::from(kind));
        assert!(is_stale_conn_error(&io(ErrorKind::UnexpectedEof)));
        assert!(is_stale_conn_error(&io(ErrorKind::ConnectionReset)));
        assert!(is_stale_conn_error(&io(ErrorKind::BrokenPipe)));
        assert!(is_stale_conn_error(&NetError::MalformedHttp(
            "EOF before response head".into()
        )));
        assert!(is_stale_conn_error(&NetError::MalformedHttp(
            "h2 connection sent GOAWAY".into()
        )));
        // Not stale: the request was delivered and (partially) answered.
        assert!(!is_stale_conn_error(&NetError::MalformedHttp(
            "unexpected EOF inside body".into()
        )));
        assert!(!is_stale_conn_error(&NetError::MalformedHttp(
            "bad status line".into()
        )));
        assert!(!is_stale_conn_error(&io(ErrorKind::NotFound)));
        assert!(!is_stale_conn_error(&NetError::Tls("handshake".into())));
        // The retry itself stays idempotent-only.
        assert!(is_idempotent("GET") && is_idempotent("HEAD"));
        assert!(!is_idempotent("POST") && !is_idempotent("PUT"));
    }

    // KYVELIX-W69-MEM: age-based trim drops only the stale conns and keeps
    // the fresh ones (so same-origin reloads stay warm), and recomputes
    // `total` + emptied buckets.
    #[test]
    fn conn_pool_trim_idle_older_than_keeps_fresh() {
        let mut pool = ConnPool::default();
        let old_key: PoolKey = ("http".into(), "old.example".into(), 80, None, None);
        let new_key: PoolKey = ("http".into(), "new.example".into(), 80, None, None);
        // Seed an "old" conn by backdating its timestamp.
        pool.put(old_key.clone(), dummy_conn());
        let old_t = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        if let Some(v) = pool.idle.get_mut(&old_key) {
            v[0].0 = old_t;
        }
        pool.put(new_key.clone(), dummy_conn());
        assert_eq!(pool.total, 2);

        pool.trim_idle_older_than(std::time::Duration::from_secs(60));
        assert_eq!(pool.total, 1, "stale conn should be dropped, fresh kept");
        assert!(pool.idle.get(&old_key).is_none(), "emptied bucket removed");
        assert_eq!(pool.idle.get(&new_key).map(|v| v.len()), Some(1));

        // Everything older than the age goes, including the fresh one when
        // the age is tiny.
        pool.trim_idle_older_than(std::time::Duration::ZERO);
        assert_eq!(pool.total, 0);
        assert!(pool.idle.is_empty());
    }

    // KYVELIX-W69-MEM-V3: the origin-aware trim keeps only the given
    // origin's conns, drops every other origin bucket, and recomputes
    // `total` (so `take`/`idle_count` stay consistent).
    #[test]
    fn conn_pool_trim_idle_except_keeps_one_origin() {
        let mut pool = ConnPool::default();
        let keep: PoolKey = ("https".into(), "new.example".into(), 443, None, None);
        let other: PoolKey = ("https".into(), "old.example".into(), 443, None, None);
        let cdn: PoolKey = ("https".into(), "cdn.example".into(), 443, None, None);
        for _ in 0..3 {
            pool.put(keep.clone(), dummy_conn());
        }
        for _ in 0..2 {
            pool.put(other.clone(), dummy_conn());
        }
        pool.put(cdn.clone(), dummy_conn());
        assert_eq!(pool.total, 6);

        pool.trim_idle_except(&keep);
        assert_eq!(pool.total, 3, "only the kept origin's conns survive");
        assert!(
            pool.idle.get(&other).is_none(),
            "other origin bucket removed"
        );
        assert!(pool.idle.get(&cdn).is_none(), "cdn origin bucket removed");
        assert_eq!(pool.idle.get(&keep).map(|v| v.len()), Some(3));
        // take() from the kept origin still works and decrements total.
        assert!(pool.take(&keep).is_some());
        assert_eq!(pool.total, 2);
        // Trimming with a key that is not pooled drops everything.
        let absent: PoolKey = ("https".into(), "absent.example".into(), 443, None, None);
        pool.trim_idle_except(&absent);
        assert_eq!(pool.total, 0);
        assert!(pool.idle.is_empty());
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W98A: the `Alt-Svc` → HTTP/3 upgrade.
    // -----------------------------------------------------------------------

    fn h3_client() -> Client {
        let mut cfg = ClientConfig::default();
        cfg.h3_enabled = true;
        Client::new(cfg).expect("client")
    }

    fn response_with_alt_svc(value: &str) -> Response {
        let mut headers = Headers::new();
        headers.append("Alt-Svc", value);
        Response {
            status: 200,
            reason: "OK".into(),
            http_minor: 1,
            headers,
            body: Vec::new(),
            keep_alive: false,
        }
    }

    #[test]
    fn h3_toggle_default_follows_the_feature() {
        assert_eq!(
            ClientConfig::default().h3_enabled,
            cfg!(feature = "quinn-glue"),
            "the QUIC upgrade must default ON only where the molded ClientHello exists"
        );
    }

    #[test]
    fn alt_svc_is_learned_from_a_tcp_response() {
        let client = h3_client();
        let url = Url::parse("https://example.com/").unwrap();
        assert_eq!(client.h3_target_for(&url), None, "nothing learned yet");

        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=86400"#));
        assert_eq!(
            client.h3_target_for(&url),
            Some(("example.com".into(), 443)),
            "the NEXT request to this origin takes the H3 path"
        );

        // A different origin is unaffected.
        let other = Url::parse("https://other.example/").unwrap();
        assert_eq!(client.h3_target_for(&other), None);
    }

    #[test]
    fn alt_svc_clear_and_non_h3_do_not_upgrade() {
        let client = h3_client();
        let url = Url::parse("https://example.com/").unwrap();
        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h2=":443"; ma=60"#));
        assert_eq!(client.h3_target_for(&url), None, "h2 is not an upgrade");

        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=60"#));
        assert!(client.h3_target_for(&url).is_some());
        client.learn_alt_svc(&url, &response_with_alt_svc("clear"));
        assert_eq!(client.h3_target_for(&url), None);
    }

    #[test]
    fn no_alt_svc_means_no_h3_attempt() {
        let client = h3_client();
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        // No advertisement: the TCP path is taken, unchanged.
        assert!(client.try_h3(&req, None).is_none());
        assert!(client.last_h3_outcome().is_none(), "no H3 hop happened");
    }

    #[test]
    fn h3_disabled_or_proxied_means_no_attempt() {
        let url = Url::parse("https://example.com/").unwrap();
        let req = Request::get(url.clone());

        let off = {
            let mut cfg = ClientConfig::default();
            cfg.h3_enabled = false;
            Client::new(cfg).unwrap()
        };
        off.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443""#));
        assert!(off.h3_target_for(&url).is_some(), "the cache still learns");
        assert!(
            off.try_h3(&req, None).is_none(),
            "but the toggle keeps it on TCP"
        );

        // A proxy is configured: QUIC would bypass it, so no attempt.
        let proxied = {
            let mut cfg = ClientConfig::default();
            cfg.h3_enabled = true;
            cfg.proxy = Some(ProxyServer {
                host: "127.0.0.1".into(),
                port: 8080,
                proxy_type: ProxyType::Http,
                username: None,
                password: None,
            });
            Client::new(cfg).unwrap()
        };
        proxied.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443""#));
        // KYVELIX-W155A: `try_h3` takes the proxy as a parameter (the hop's
        // proxy, not the config's), so the assertion passes it explicitly.
        assert!(proxied
            .try_h3(&req, proxied.config.proxy.as_ref())
            .is_none());

        // Plaintext origins are never upgraded.
        let plain = Request::get(Url::parse("http://example.com/").unwrap());
        let client = h3_client();
        client.learn_alt_svc(&plain.url, &response_with_alt_svc(r#"h3=":80""#));
        assert!(client.try_h3(&plain, None).is_none());
    }

    /// A live advertisement pointing at a dead endpoint must fall back to TCP
    /// and cool the alternative down (no per-request timeout loop).
    #[test]
    fn failed_h3_attempt_cools_down_and_falls_back() {
        let mut cfg = ClientConfig::default();
        cfg.h3_enabled = true;
        // 127.0.0.1 with nothing listening: the QUIC handshake cannot complete.
        cfg.dns_pin
            .insert("example.com".into(), "127.0.0.1".parse().unwrap());
        cfg.connect_timeout = Duration::from_millis(400);
        cfg.read_timeout = Duration::from_millis(400);
        let client = Client::new(cfg).unwrap();

        let url = Url::parse("https://example.com/").unwrap();
        let req = Request::get(url.clone());
        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=600"#));
        assert!(client.h3_target_for(&url).is_some());

        assert!(
            client.try_h3(&req, None).is_none(),
            "the failed H3 hop is swallowed"
        );
        assert_eq!(
            client.h3_target_for(&url),
            None,
            "and the alternative is on cooldown, so the next hop goes straight to TCP"
        );
    }

    /// A non-idempotent request is never upgraded: the TCP fallback re-issues
    /// the request, and an H3 attempt can fail after the server has already
    /// acted on it — which would submit a POST twice.
    #[test]
    fn non_idempotent_requests_stay_on_tcp() {
        let client = h3_client();
        let url = Url::parse("https://example.com/").unwrap();
        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=600"#));
        assert!(
            client.h3_target_for(&url).is_some(),
            "the cache still learns"
        );

        let mut post = Request::get(url.clone());
        post.method = "POST".into();
        post.body = b"payload".to_vec();
        assert!(
            client.try_h3(&post, None).is_none(),
            "a POST must not be upgraded, however live the advertisement is"
        );
        assert!(client.last_h3_outcome().is_none(), "no H3 hop happened");

        // A GET to the same origin is still upgraded (the cache is untouched
        // by the POST's refusal).
        let get = Request::get(url);
        assert!(client.h3_target_for(&get.url).is_some());
    }

    // ------------------------------------------------------------------
    // KYVELIX-W418A: Alt-Svc per-identity sharing, known-H3 seeding,
    // kill switch, and bounded UDP-blocked fallback.
    // ------------------------------------------------------------------

    #[test]
    fn w418a_known_h3_origins_are_seeded() {
        let client = h3_client();
        let g = Url::parse("https://google.com/").unwrap();
        assert_eq!(
            client.h3_target_for(&g),
            Some(("google.com".into(), 443))
        );
        let other = Url::parse("https://w418a-unknown.example/").unwrap();
        assert_eq!(client.h3_target_for(&other), None);
    }

    #[test]
    fn w418a_alt_svc_cache_is_shared_per_identity_and_profile_isolated() {
        use kyvelix_fp::persona::PersonaProfile;
        let mk = |id: &str, prof: PersonaProfile| {
            let mut c = ClientConfig::default();
            c.h3_enabled = true;
            c.tls.identity = id.to_string();
            c.tls.persona_profile = prof;
            Client::new(c).unwrap()
        };
        let a1 = mk("w418a-iso-a", PersonaProfile::Chrome131Win11);
        let a2 = mk("w418a-iso-a", PersonaProfile::Chrome131Win11);
        let b = mk("w418a-iso-b", PersonaProfile::Chrome131Win11);
        let c = mk("w418a-iso-a", PersonaProfile::FirefoxLinux);
        let url = Url::parse("https://w418a-isolation.example/").unwrap();
        a1.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=600"#));
        assert!(
            a2.h3_target_for(&url).is_some(),
            "same (profile, identity) sees the learned Alt-Svc"
        );
        assert!(
            b.h3_target_for(&url).is_none(),
            "another identity never shares the Alt-Svc cache"
        );
        assert!(
            c.h3_target_for(&url).is_none(),
            "another persona profile never shares the Alt-Svc cache"
        );
    }

    #[test]
    fn w418a_kill_switch_keeps_requests_on_tcp() {
        let client = h3_client();
        let url = Url::parse("https://google.com/").unwrap();
        let req = Request::get(url.clone());
        assert!(client.h3_target_for(&url).is_some());
        std::env::set_var("KYVELIX_NET_H3", "0");
        crate::envcfg::reset_env_config_for_tests();
        let attempted = client.try_h3(&req, None);
        std::env::remove_var("KYVELIX_NET_H3");
        crate::envcfg::reset_env_config_for_tests();
        assert!(
            attempted.is_none(),
            "KYVELIX_NET_H3=0 must suppress the H3 attempt"
        );
        // Config default also follows the switch.
        std::env::set_var("KYVELIX_NET_H3", "0");
        crate::envcfg::reset_env_config_for_tests();
        let off = ClientConfig::default().h3_enabled;
        std::env::remove_var("KYVELIX_NET_H3");
        crate::envcfg::reset_env_config_for_tests();
        assert!(!off);
    }

    #[test]
    fn w418a_blackholed_udp_falls_back_within_bounded_budget() {
        let mut cfg = ClientConfig::default();
        cfg.h3_enabled = true;
        cfg.tls.identity = format!("w418a-blackhole-{}", std::process::id());
        cfg.connect_timeout = Duration::from_secs(10);
        cfg.read_timeout = Duration::from_secs(10);
        cfg.dns_pin.insert(
            "w418a-blackhole.example".into(),
            "192.0.2.1".parse().unwrap(),
        );
        let client = Client::new(cfg).unwrap();
        let url = Url::parse("https://w418a-blackhole.example/").unwrap();
        client.learn_alt_svc(&url, &response_with_alt_svc(r#"h3=":443"; ma=600"#));
        let req = Request::get(url.clone());
        let t = Instant::now();
        assert!(client.try_h3(&req, None).is_none(), "falls back to TCP");
        let elapsed = t.elapsed();
        assert!(
            elapsed < Duration::from_millis(3000),
            "bounded H3 budget, took {elapsed:?}"
        );
        assert!(
            client.h3_target_for(&url).is_none(),
            "failed alternative is on cooldown"
        );
    }

    #[test]
    fn w534a_h3_io_budget_is_bounded() {
        std::env::remove_var("KYVELIX_NET_H3_IO_TIMEOUT_MS");
        crate::envcfg::reset_env_config_for_tests();
        let d = h3_io_budget();
        assert!(d <= Duration::from_secs(3), "H3 I/O budget capped: {d:?}");
        assert!(d >= Duration::from_millis(100), "H3 I/O budget sane: {d:?}");
        std::env::set_var("KYVELIX_NET_H3_IO_TIMEOUT_MS", "250");
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(h3_io_budget(), Duration::from_millis(250));
        std::env::remove_var("KYVELIX_NET_H3_IO_TIMEOUT_MS");
        crate::envcfg::reset_env_config_for_tests();
    }

    #[test]
    fn w552a_h3_sync_wait_budget_is_bounded() {
        std::env::remove_var("KYVELIX_NET_H3_SYNC_WAIT_MS");
        crate::envcfg::reset_env_config_for_tests();
        let d = h3_sync_wait_budget();
        assert!(
            d <= Duration::from_secs(2),
            "sync H3 wait capped at 2 s: {d:?}"
        );
        assert!(d >= Duration::from_millis(5), "sync H3 wait sane: {d:?}");
        // Strictly below the default connect+io hard budget (4.75 s).
        assert!(d < h3_connect_budget() + h3_io_budget() + Duration::from_millis(250));
        std::env::set_var("KYVELIX_NET_H3_SYNC_WAIT_MS", "300");
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(h3_sync_wait_budget(), Duration::from_millis(300));
        std::env::set_var("KYVELIX_NET_H3_SYNC_WAIT_MS", "0");
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(
            h3_sync_wait_budget(),
            Duration::from_millis(2000),
            "zero falls back to default"
        );
        std::env::remove_var("KYVELIX_NET_H3_SYNC_WAIT_MS");
        crate::envcfg::reset_env_config_for_tests();
    }

    // ------------------------------------------------------------------
    // KYVELIX-W142A: DNS cache + Happy Eyeballs through the real client path.
    // ------------------------------------------------------------------

    /// Loopback fixture: answers every connection with a tiny uncacheable
    /// response and closes, so each fetch pays a fresh TCP connect (and
    // therefore a fresh resolution).
    fn spawn_close_server(hits: usize) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..hits {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let body = "ok";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(body.as_bytes());
            }
        });
        (port, server)
    }

    /// A resolver that maps any host onto the requested port, so client tests
    /// drive the connect path without touching the system resolver. Counts
    /// its invocations.
    struct LoopbackResolver {
        calls: AtomicUsize,
        ttl: Duration,
        addrs: Vec<IpAddr>,
    }

    impl LoopbackResolver {
        fn new(ttl: Duration) -> Arc<Self> {
            Self::with_addrs(ttl, vec![[127, 0, 0, 1].into()])
        }

        fn with_addrs(ttl: Duration, addrs: Vec<IpAddr>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                ttl,
                addrs,
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl crate::dns::DnsResolver for LoopbackResolver {
        fn resolve(
            &self,
            _host: &str,
            port: u16,
        ) -> Result<Vec<crate::dns::DnsRecord>, crate::dns::DnsFailure> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .addrs
                .iter()
                .map(|&ip| crate::dns::DnsRecord {
                    addr: SocketAddr::new(ip, port),
                    ttl: self.ttl,
                })
                .collect())
        }
    }

    struct FailingResolver {
        calls: AtomicUsize,
    }

    impl crate::dns::DnsResolver for FailingResolver {
        fn resolve(
            &self,
            _host: &str,
            _port: u16,
        ) -> Result<Vec<crate::dns::DnsRecord>, crate::dns::DnsFailure> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(crate::dns::DnsFailure::new(
                NetError::Io(std::io::Error::new(
                    ErrorKind::NotFound,
                    "name or service not known",
                )),
                Duration::from_secs(60),
            ))
        }
    }

    /// N fresh connects to one origin must resolve exactly once.
    #[test]
    fn dns_cache_resolves_once_for_n_connects() {
        let (port, _srv) = spawn_close_server(5);
        let resolver = LoopbackResolver::new(Duration::from_secs(600));
        let mut client = Client::new(ClientConfig::default()).unwrap();
        client.set_dns_cache(DnsCache::with_resolver(resolver.clone()));
        let url = Url::parse(&format!("http://kyvelix-loopback.test:{port}/")).unwrap();
        for _ in 0..5 {
            let (r, _) = client.fetch(Request::get(url.clone())).unwrap();
            assert_eq!(r.body, b"ok");
        }
        assert_eq!(
            resolver.calls(),
            1,
            "five fresh connects, one resolver call"
        );
        let stats = client.dns_cache().stats();
        assert_eq!(stats.resolver_calls, 1);
        assert_eq!(stats.hits, 4);
    }

    /// An expired entry must reach the resolver again.
    #[test]
    fn dns_cache_ttl_expiry_reaches_the_resolver_again() {
        let (port, _srv) = spawn_close_server(2);
        let resolver = LoopbackResolver::new(Duration::from_millis(120));
        let mut client = Client::new(ClientConfig::default()).unwrap();
        client.set_dns_cache(DnsCache::with_resolver(resolver.clone()));
        let url = Url::parse(&format!("http://kyvelix-loopback.test:{port}/")).unwrap();
        client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(resolver.calls(), 1);
        std::thread::sleep(Duration::from_millis(200));
        client.fetch(Request::get(url.clone())).unwrap();
        assert_eq!(resolver.calls(), 2, "the expired entry re-resolves");
    }

    /// A DNS pin still short-circuits resolution entirely.
    #[test]
    fn dns_pin_short_circuits_resolution() {
        let (port, _srv) = spawn_close_server(1);
        // The resolver would send us to 127.0.0.2, where nothing listens; the
        // pin must win and the fetch must still succeed.
        let resolver =
            LoopbackResolver::with_addrs(Duration::from_secs(600), vec![[127, 0, 0, 2].into()]);
        let mut cfg = ClientConfig::default();
        cfg.dns_pin
            .insert("kyvelix-loopback.test".into(), [127, 0, 0, 1].into());
        let mut client = Client::new(cfg).unwrap();
        client.set_dns_cache(DnsCache::with_resolver(resolver.clone()));
        let url = Url::parse(&format!("http://kyvelix-loopback.test:{port}/")).unwrap();
        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok");
        assert_eq!(
            resolver.calls(),
            0,
            "the pinned host never reaches the resolver"
        );
    }

    /// Happy Eyeballs through the real path: the first address refuses, the
    /// second one carries the request.
    #[test]
    fn happy_eyeballs_falls_back_to_the_working_address() {
        let (port, _srv) = spawn_close_server(1);
        let resolver = LoopbackResolver::with_addrs(
            Duration::from_secs(600),
            vec![[127, 0, 0, 2].into(), [127, 0, 0, 1].into()],
        );
        let mut client = Client::new(ClientConfig::default()).unwrap();
        client.set_dns_cache(DnsCache::with_resolver(resolver.clone()));
        let url = Url::parse(&format!("http://kyvelix-loopback.test:{port}/")).unwrap();
        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(
            r.body, b"ok",
            "the refused first address is skipped for the live one"
        );
        assert_eq!(resolver.calls(), 1);
    }

    /// A resolver failure surfaces from the client as the resolver's error.
    #[test]
    fn dns_failure_surfaces_from_the_client() {
        let mut client = Client::new(ClientConfig::default()).unwrap();
        client.set_dns_cache(DnsCache::with_resolver(Arc::new(FailingResolver {
            calls: AtomicUsize::new(0),
        })));
        let url = Url::parse("http://kyvelix-nonexistent.test/").unwrap();
        let err = client.fetch(Request::get(url)).unwrap_err();
        assert!(
            matches!(err, NetError::Io(ref e) if e.kind() == ErrorKind::NotFound),
            "got {err:?}"
        );
    }

    // -----------------------------------------------------------------
    // KYVELIX-W155A: proxy behaviour, exercised against loopback fakes.
    //
    // Every fixture here is a real `TcpListener` on 127.0.0.1, so what is
    // asserted is what actually crossed a socket: the request line the proxy
    // received, the CONNECT it answered, the credentials the retry carried.
    // -----------------------------------------------------------------

    /// A `ProxyServer` pointing at `addr`, optionally with credentials.
    fn proxy_at(addr: SocketAddr, user: Option<(&str, &str)>) -> ProxyServer {
        let mut p = ProxyServer::new(ProxyType::Http, "127.0.0.1".into(), addr.port());
        if let Some((u, pw)) = user {
            p = p.with_auth(u.into(), pw.into());
        }
        p
    }

    /// A loopback HTTP proxy that records each request head it is sent and
    /// answers from `script`.
    ///
    /// Unlike `scripted_server` this does NOT assume one connection per
    /// request: a proxy hop legitimately reuses a connection, and the 407
    /// retry opens a second one, so the head count is asserted explicitly by
    /// each test rather than implied.
    fn fake_proxy(
        max_conns: usize,
        script: impl Fn(usize, &str) -> String + Send + 'static,
    ) -> (
        SocketAddr,
        std::thread::JoinHandle<()>,
        Arc<Mutex<Vec<String>>>,
    ) {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = seen.clone();
        let handle = std::thread::spawn(move || {
            for hit in 0..max_conns {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let _ = s.set_read_timeout(Some(Duration::from_millis(2000)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                seen_writer.lock().unwrap().push(head.clone());
                let _ = s.write_all(script(hit, &head).as_bytes());
                let _ = s.flush();
            }
        });
        (addr, handle, seen)
    }

    /// A plaintext origin through an HTTP proxy is FORWARDED, not tunnelled:
    /// the request line carries the absolute URI (RFC 9110 §7.1) so the proxy
    /// can resolve the origin itself, and `Host` stays the origin's authority.
    #[test]
    fn plaintext_through_proxy_uses_absolute_form_request_line() {
        let (px_addr, px, px_seen) = fake_proxy(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
        });
        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(px_addr, None));
        let mut client = Client::new(cfg).unwrap();
        // The origin is a name that resolves nowhere: reaching the proxy is
        // the only way this request can succeed, which is what makes the
        // assertion below meaningful.
        let url = Url::parse("http://origin.example.test/page?q=1").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok");

        let seen = px_seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let head = &seen[0];
        assert!(
            head.starts_with("GET http://origin.example.test/page?q=1 HTTP/1.1\r\n"),
            "plaintext proxy hop must be absolute-form, got: {head}"
        );
        assert!(
            head.contains("Host: origin.example.test\r\n"),
            "Host is the ORIGIN's authority in absolute-form, got: {head}"
        );
        assert!(
            !head.contains("CONNECT"),
            "no tunnel for a plaintext origin: {head}"
        );
        drop(px);
    }

    /// A secure origin through the same proxy IS tunnelled: CONNECT first,
    /// then the TLS handshake runs end-to-end through the tunnel.
    #[test]
    fn secure_through_proxy_sends_connect_then_tunnels_tls() {
        // Answers the CONNECT, then records whatever the client sends through
        // the tunnel (it will be a TLS ClientHello).
        let tunnel: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let tunnel_w = tunnel.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connects = Arc::new(Mutex::new(Vec::new()));
        let connects_w = connects.clone();
        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let _ = s.set_read_timeout(Some(Duration::from_millis(2000)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            connects_w
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            let _ = s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
            let _ = s.flush();
            // Drain the tunnel: the client's ClientHello arrives here.
            loop {
                match s.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => tunnel_w.lock().unwrap().extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
        });

        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(addr, None));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse("https://secure.example.test/").unwrap();
        // The handshake cannot complete (the fake proxy is not a TLS server),
        // so the fetch fails — but the CONNECT and the tunneled bytes are
        // already on the record.
        let err = client.fetch(Request::get(url)).unwrap_err();
        assert!(
            err.to_string().contains("tls")
                || err.to_string().contains("handshake")
                || !err.to_string().is_empty(),
            "got {err}"
        );

        let seen = connects.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].starts_with("CONNECT secure.example.test:443 HTTP/1.1\r\n"),
            "secure origin must be tunnelled, got: {}",
            seen[0]
        );
        assert!(seen[0].contains("Host: secure.example.test:443\r\n"));
        let tunneled = tunnel.lock().unwrap();
        assert!(
            tunneled.len() >= 3 && tunneled[0] == 0x16 && tunneled[1] == 0x03,
            "the tunnel must carry a TLS ClientHello, got {} bytes: {:02x?}",
            tunneled.len(),
            &tunneled[..tunneled.len().min(8)]
        );
        drop(handle);
    }

    /// A proxy that answers `407` with a Basic challenge gets one
    /// authenticated retry — and the retry carries the credentials.
    #[test]
    fn proxy_407_triggers_basic_authenticated_retry() {
        let (px_addr, px, px_seen) = fake_proxy(2, |hit, _| {
            if hit == 0 {
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
            }
        });
        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(px_addr, Some(("u", "p"))));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse("http://origin.example.test/").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok", "the authenticated retry must succeed");

        let seen = px_seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "407 then the authenticated retry");
        assert!(
            !seen[0].contains("Proxy-Authorization"),
            "nothing to send before the challenge: {}",
            seen[0]
        );
        assert!(
            seen[1].contains("Proxy-Authorization: Basic dTpw\r\n"),
            "the retry answers the Basic challenge: {}",
            seen[1]
        );
        assert!(
            seen[1].starts_with("GET http://origin.example.test/ HTTP/1.1\r\n"),
            "the retry is still absolute-form: {}",
            seen[1]
        );
        drop(px);
    }

    /// A Digest challenge upgrades the retry from Basic to Digest, with the
    /// hash composed over the forwarded request's absolute URI.
    #[test]
    fn proxy_407_digest_challenge_upgrades_the_retry() {
        let (px_addr, px, px_seen) = fake_proxy(2, |hit, _| {
            if hit == 0 {
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Digest realm=\"corp\", nonce=\"abc123\", qop=\"auth\", opaque=\"FQ4/\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
            }
        });
        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(px_addr, Some(("u", "p"))));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse("http://origin.example.test/private").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok");

        let seen = px_seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let retry = &seen[1];
        assert!(
            retry.contains("Proxy-Authorization: Digest username=\"u\""),
            "got: {retry}"
        );
        assert!(retry.contains("realm=\"corp\""), "got: {retry}");
        assert!(retry.contains("nonce=\"abc123\""), "got: {retry}");
        assert!(retry.contains("opaque=\"FQ4/\""), "got: {retry}");
        assert!(
            retry.contains("qop=auth, nc=00000001, cnonce=\""),
            "got: {retry}"
        );
        // The digest-uri is the forwarded request's absolute URI.
        assert!(
            retry.contains("uri=\"http://origin.example.test/private\""),
            "got: {retry}"
        );
        drop(px);
    }

    /// A 407 that offers no challenge the engine implements is handed back
    /// as-is: re-sending the same credentials cannot make them right, and
    /// inventing an answer to a `Negotiate` challenge is worse than failing.
    #[test]
    fn proxy_407_without_a_usable_challenge_surfaces() {
        let (px_addr, px, px_seen) = fake_proxy(1, |_, _| {
            "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Negotiate\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });
        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(px_addr, Some(("u", "p"))));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse("http://origin.example.test/").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.status, 407, "the proxy's own answer is the honest one");
        assert_eq!(px_seen.lock().unwrap().len(), 1, "no blind retry");
        drop(px);
    }

    /// A bypassed host goes DIRECT even with a proxy configured: the request
    /// reaches the origin in origin-form, and the proxy is never contacted.
    #[test]
    fn bypass_list_sends_the_request_direct() {
        let (origin_addr, origin, origin_seen) = scripted_server(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
        });
        let mut cfg = ClientConfig::default();
        // A proxy port with nothing listening: if the bypass list is ignored
        // the fetch fails with connection-refused instead of succeeding.
        cfg.proxy = Some(ProxyServer::new(ProxyType::Http, "127.0.0.1".into(), 1));
        cfg.proxy_bypass = vec!["127.0.0.1".to_string(), "<local>".to_string()];
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/direct", origin_addr.port())).unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok");

        let seen = origin_seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].starts_with("GET /direct HTTP/1.1\r\n"),
            "a bypassed host is origin-form, got: {}",
            seen[0]
        );
        assert!(!seen[0].contains("Proxy-Authorization"));
        drop(origin);
    }

    /// A per-request override routes ONE request through a proxy the client
    /// was not configured with — and leaves the client's own config alone.
    #[test]
    fn per_request_proxy_override_routes_through_the_given_proxy() {
        let (px_addr, px, px_seen) = fake_proxy(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nproxy".to_string()
        });
        let (origin_addr, origin, origin_seen) = scripted_server(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect".to_string()
        });
        // No proxy configured at all.
        let mut client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse("http://origin.example.test/").unwrap();

        let (r, _) = client
            .fetch_with_proxy(Request::get(url.clone()), Some(proxy_at(px_addr, None)))
            .unwrap();
        assert_eq!(r.body, b"proxy", "the override routed through the proxy");
        assert_eq!(px_seen.lock().unwrap().len(), 1);
        assert_eq!(
            origin_seen.lock().unwrap().len(),
            0,
            "the origin was never contacted"
        );

        // The client's own configuration is untouched: the next fetch is direct.
        let direct = Url::parse(&format!("http://127.0.0.1:{}/x", origin_addr.port())).unwrap();
        let (r2, _) = client.fetch(Request::get(direct)).unwrap();
        assert_eq!(r2.body, b"direct");
        assert_eq!(
            px_seen.lock().unwrap().len(),
            1,
            "the proxy saw no second request"
        );
        drop(px);
        drop(origin);
    }

    /// `None` as the per-request override means DIRECT, even when the client
    /// HAS a proxy configured — the config's proxy is not consulted.
    #[test]
    fn per_request_none_override_goes_direct() {
        let (px_addr, px, px_seen) = fake_proxy(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nproxy".to_string()
        });
        let (origin_addr, origin, origin_seen) = scripted_server(1, |_, _| {
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect".to_string()
        });
        let mut cfg = ClientConfig::default();
        cfg.proxy = Some(proxy_at(px_addr, None));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/x", origin_addr.port())).unwrap();

        let (r, _) = client.fetch_with_proxy(Request::get(url), None).unwrap();
        assert_eq!(r.body, b"direct");
        assert_eq!(origin_seen.lock().unwrap().len(), 1);
        assert_eq!(
            px_seen.lock().unwrap().len(),
            0,
            "the configured proxy was bypassed"
        );

        // And the configured proxy is still there for the next plain fetch.
        let via_px = Url::parse("http://origin.example.test/").unwrap();
        let (r2, _) = client.fetch(Request::get(via_px)).unwrap();
        assert_eq!(r2.body, b"proxy");
        assert_eq!(px_seen.lock().unwrap().len(), 1);
        drop(px);
        drop(origin);
    }

    /// The absolute-form flag is a per-hop property: it must not leak into a
    /// request the caller reuses, and a redirect hop picks its own.
    #[test]
    fn absolute_form_flag_does_not_leak_across_hops() {
        let url = Url::parse("http://example.test/a?b=c").unwrap();
        let original = Request::get(url.clone());
        let absolute = original.as_absolute_form();

        let origin = String::from_utf8(original.to_bytes().unwrap()).unwrap();
        let abs = String::from_utf8(absolute.to_bytes().unwrap()).unwrap();
        assert!(origin.starts_with("GET /a?b=c HTTP/1.1\r\n"), "{origin}");
        assert!(
            abs.starts_with("GET http://example.test/a?b=c HTTP/1.1\r\n"),
            "{abs}"
        );
        // The original is untouched by the conversion.
        assert!(!original.absolute_form);
        assert!(absolute.absolute_form);
        // Both carry the same Host.
        assert!(origin.contains("Host: example.test\r\n"));
        assert!(abs.contains("Host: example.test\r\n"));
    }

    // -----------------------------------------------------------------
    // KYVELIX-W161A: an `https://` proxy — the hop to the proxy is ITSELF
    // TLS. Same loopback discipline as W155A: every fixture is a real
    // listener, and what is asserted is what crossed a socket.
    // -----------------------------------------------------------------

    /// Self-signed fixture certificate (the one `tests/tls_session_resumption`
    /// uses): CN=localhost, SAN DNS:localhost + IP:127.0.0.1.
    const W161A_CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
    const W161A_KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

    /// A rustls server config for the fixture proxy.
    ///
    /// ALPN offers `http/1.1` ONLY: the client offers `h2` first, and an `h2`
    /// negotiation on either hop would drag the HTTP/2 module into a fixture
    /// with no SETTINGS-driven server behind it.
    fn w161a_server_config() -> Arc<rustls::ServerConfig> {
        let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
            rustls_pemfile::certs(&mut W161A_CERT_PEM.as_bytes())
                .expect("parse certificates")
                .into_iter()
                .map(rustls::pki_types::CertificateDer::from)
                .collect();
        let key_der = rustls_pemfile::pkcs8_private_keys(&mut W161A_KEY_PEM.as_bytes())
            .expect("parse private keys")
            .into_iter()
            .next()
            .expect("private key present");
        let key: rustls::pki_types::PrivateKeyDer<'static> =
            rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("server config");
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    }

    /// A stream that keeps every byte it READ from the socket — the raw
    /// ClientHello the proxy hop starts with.
    struct W161aRecordingStream {
        inner: TcpStream,
        raw: Arc<Mutex<Vec<u8>>>,
    }

    impl std::io::Read for W161aRecordingStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.raw.lock().unwrap().extend_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    impl std::io::Write for W161aRecordingStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    /// What the fixture proxy observed.
    #[derive(Default)]
    struct W161aRecord {
        /// Request heads the proxy read INSIDE its own TLS session.
        heads: Vec<String>,
        /// SNI each client handshake named (the proxy hop's ClientHello).
        sni: Vec<Option<String>>,
        /// The raw bytes the proxy hop began with (a TLS ClientHello).
        client_hello: Vec<u8>,
        /// Request heads read inside the NESTED (origin) TLS session.
        inner_heads: Vec<String>,
    }

    /// What the fixture proxy does after terminating its own TLS.
    #[derive(Clone, Copy)]
    enum W161aMode {
        /// Answer the absolute-form request directly (plaintext origin).
        Forward,
        /// Answer the CONNECT, then run a nested TLS server for the origin
        /// — which is what makes the origin handshake TLS-in-TLS.
        Tunnel,
    }

    /// Read through `s` until a full request head (`\r\n\r\n`) has arrived.
    fn w161a_read_head(s: &mut impl std::io::Read) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    /// A loopback proxy that terminates TLS itself, then speaks the proxy
    /// protocol inside that session (one connection, then EOF).
    fn tls_fake_proxy(
        mode: W161aMode,
        script: impl Fn(&str) -> String + Send + 'static,
    ) -> (
        SocketAddr,
        std::thread::JoinHandle<()>,
        Arc<Mutex<W161aRecord>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let record = Arc::new(Mutex::new(W161aRecord::default()));
        let record_w = record.clone();
        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let Ok((s, _)) = listener.accept() else {
                return;
            };
            s.set_read_timeout(Some(Duration::from_millis(5000))).ok();
            s.set_nodelay(true).ok();
            let raw = Arc::new(Mutex::new(Vec::new()));
            let recording = W161aRecordingStream {
                inner: s,
                raw: raw.clone(),
            };
            let conn = match rustls::ServerConnection::new(w161a_server_config()) {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut tls = rustls::StreamOwned::new(conn, recording);
            // The first read drives the server's handshake flight and then
            // returns the proxy-protocol request head sent inside it.
            let head = w161a_read_head(&mut tls);
            {
                let mut r = record_w.lock().unwrap();
                r.heads.push(head.clone());
                r.sni.push(tls.conn.server_name().map(str::to_string));
                r.client_hello = raw.lock().unwrap().clone();
            }
            match mode {
                W161aMode::Forward => {
                    let _ = tls.write_all(script(&head).as_bytes());
                    let _ = tls.flush();
                    let mut sink = [0u8; 256];
                    while tls.read(&mut sink).unwrap_or(0) > 0 {}
                }
                W161aMode::Tunnel => {
                    let _ = tls.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                    let _ = tls.flush();
                    // The origin handshake now runs INSIDE the proxy's TLS
                    // session: a second rustls server over the same stream.
                    let inner_conn = match rustls::ServerConnection::new(w161a_server_config()) {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    let mut inner = rustls::StreamOwned::new(inner_conn, &mut tls);
                    let inner_head = w161a_read_head(&mut inner);
                    record_w
                        .lock()
                        .unwrap()
                        .inner_heads
                        .push(inner_head.clone());
                    let _ = inner.write_all(script(&inner_head).as_bytes());
                    let _ = inner.flush();
                    let mut sink = [0u8; 256];
                    while inner.read(&mut sink).unwrap_or(0) > 0 {}
                }
            }
        });
        (addr, handle, record)
    }

    /// An `https://` proxy is TLS to the PROXY first: the hop's ClientHello
    /// names the proxy host, and only then does the absolute-form request
    /// for the plaintext origin go out inside that session.
    #[test]
    fn https_proxy_tls_wraps_the_hop_with_the_proxy_sni() {
        let (px_addr, px, record) = tls_fake_proxy(W161aMode::Forward, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
        });
        let mut cfg = ClientConfig::default();
        // The fixture cert is self-signed: the same danger flag an origin
        // handshake would need.
        cfg.tls.danger_accept_invalid_certs = true;
        cfg.proxy = Some(ProxyServer::new(
            ProxyType::Https,
            "localhost".into(),
            px_addr.port(),
        ));
        let mut client = Client::new(cfg).unwrap();
        // The origin resolves nowhere: reaching the proxy is the only way
        // this request can succeed, which is what makes the assertions
        // below meaningful.
        let url = Url::parse("http://origin.example.test/page?q=1").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(r.body, b"ok");

        let rec = record.lock().unwrap();
        assert_eq!(rec.heads.len(), 1, "one request inside the proxy session");
        let head = &rec.heads[0];
        assert!(
            head.starts_with("GET http://origin.example.test/page?q=1 HTTP/1.1\r\n"),
            "plaintext origin through an https proxy is still absolute-form: {head}"
        );
        assert!(head.contains("Host: origin.example.test\r\n"), "{head}");
        assert!(
            !head.contains("CONNECT"),
            "no tunnel for a plaintext origin: {head}"
        );
        // The hop itself was TLS, and its ClientHello named the PROXY.
        assert_eq!(
            rec.sni[0].as_deref(),
            Some("localhost"),
            "the proxy hop's SNI is the proxy host, not the origin"
        );
        assert!(
            rec.client_hello.len() >= 3
                && rec.client_hello[0] == 0x16
                && rec.client_hello[1] == 0x03,
            "the proxy must see a TLS ClientHello first, got {} bytes: {:02x?}",
            rec.client_hello.len(),
            &rec.client_hello[..rec.client_hello.len().min(8)]
        );
        drop(px);
    }

    /// A secure origin through an `https://` proxy is CONNECT inside the
    /// proxy's TLS session, and the origin handshake then runs TLS-in-TLS
    /// through that tunnel.
    #[test]
    fn https_proxy_connect_tunnels_the_origin_tls_inside_the_proxy_tls() {
        let (px_addr, px, record) = tls_fake_proxy(W161aMode::Tunnel, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ntunnel".to_string()
        });
        let mut cfg = ClientConfig::default();
        cfg.tls.danger_accept_invalid_certs = true;
        cfg.proxy = Some(ProxyServer::new(
            ProxyType::Https,
            "localhost".into(),
            px_addr.port(),
        ));
        let mut client = Client::new(cfg).unwrap();
        let url = Url::parse("https://origin.example.test/").unwrap();

        let (r, _) = client.fetch(Request::get(url)).unwrap();
        assert_eq!(
            r.body, b"tunnel",
            "the response came back through both TLS layers"
        );

        let rec = record.lock().unwrap();
        assert_eq!(rec.heads.len(), 1);
        assert!(
            rec.heads[0].starts_with("CONNECT origin.example.test:443 HTTP/1.1\r\n"),
            "secure origin is tunnelled: {}",
            rec.heads[0]
        );
        assert!(rec.heads[0].contains("Host: origin.example.test:443\r\n"));
        assert_eq!(
            rec.sni[0].as_deref(),
            Some("localhost"),
            "the proxy hop's SNI is the proxy host"
        );
        assert!(
            rec.client_hello.len() >= 3 && rec.client_hello[0] == 0x16,
            "the proxy must see a TLS ClientHello first, got {} bytes",
            rec.client_hello.len()
        );
        // Inside the tunnel, the origin's own TLS session carried an
        // origin-form request — TLS-in-TLS end to end.
        assert_eq!(rec.inner_heads.len(), 1);
        let inner = &rec.inner_heads[0];
        assert!(
            inner.starts_with("GET / HTTP/1.1\r\n"),
            "origin-form inside the tunnel: {inner}"
        );
        assert!(inner.contains("Host: origin.example.test\r\n"), "{inner}");
        drop(px);
    }

    /// The pool key is scheme-qualified for the proxy: `http://p:3128` and
    /// `https://p:3128` are the same endpoint speaking two different
    /// transports TO the proxy, and a socket from one is useless to the
    /// other — one is plaintext, the other a TLS handshake.
    #[test]
    fn pool_key_separates_http_and_https_proxies_at_one_endpoint() {
        let client = Client::new(ClientConfig::default()).unwrap();
        let url = Url::parse("http://origin.example.test/").unwrap();
        let http_px = ProxyServer::new(ProxyType::Http, "p.example.test".into(), 3128);
        let https_px = ProxyServer::new(ProxyType::Https, "p.example.test".into(), 3128);

        let direct = client
            .pool_key_with_proxy(&Request::get(url.clone()), None)
            .unwrap();
        let via_http = client
            .pool_key_with_proxy(&Request::get(url.clone()), Some(&http_px))
            .unwrap();
        let via_https = client
            .pool_key_with_proxy(&Request::get(url.clone()), Some(&https_px))
            .unwrap();

        assert_ne!(direct, via_http);
        assert_ne!(direct, via_https);
        assert_ne!(
            via_http, via_https,
            "same endpoint, different transport to the proxy"
        );
    }
}
