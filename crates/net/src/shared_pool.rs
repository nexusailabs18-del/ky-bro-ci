//! KYVELIX-W401A: per-identity, per-origin connection pooling shared across
//! tabs (readme §16 move 6).
//!
//! Before W401A every `Client` owned a private [`crate::client::ConnPool`].
//! Two tabs of one persona therefore paid TCP + TLS + the request round trip
//! for every origin, even though the persona (identity) is the same. This
//! module owns the process-wide registry that lets tabs of ONE identity share
//! ONE pool, plus the multiplexed HTTP/2 driver that makes a shared h2 socket
//! usable by concurrent tabs.
//!
//! ## Key isolation (strict)
//!
//! The registry key is `(persona_profile, identity)` — the same composition
//! the W390A TLS-ticket cache uses. Inside a pool the existing
//! [`crate::h1::PoolKey`] still separates `(scheme, host, port, proxy,
//! network-partition-key)`. Nothing is shared across identities or personas:
//! a cross-identity socket reuse is a correlation leak (readme §16.1.6), so
//! the pool is looked up per scope, never globally.
//!
//! ## What is shared, and what is not
//!
//! * h2: one multiplexed connection per `PoolKey`, driven by a worker thread.
//!   Tabs submit requests; the worker coalesces concurrently-arriving
//!   requests into ONE `H2Conn::roundtrip_many` batch, so N tabs of one
//!   identity cost ONE handshake and one concurrent stream group.
//! * h1: the existing keep-alive pool is shared unchanged (one in-flight
//!   request per socket, up to six idle sockets per origin).
//! * Streaming (`Client::fetch_streaming`) does NOT go through the driver: a
//!   body sink is a borrowed `&mut dyn FnMut` and cannot cross a thread
//!   boundary. Streaming hops take an EXCLUSIVE h1/h2 connection (the
//!   pre-W401A path); non-streaming requests then share what it pooled.
//!
//! ## Ordering / correlation risks (documented, not hidden)
//!
//! * Requests from different tabs are multiplexed on one h2 connection: they
//!   share HPACK state, SETTINGS/flow control and one GOAWAY fate. Per-restart
//!   isolation is by stream id; a GOAWAY fails the whole batch and the client
//!   re-issues idempotent requests on a fresh connection.
//! * The wire ordering across tabs is not the page's issue order — it is the
//!   worker's coalesce window. Same-origin requests were never ordered across
//!   tabs by HTTP anyway; within one `fetch_many` group the order is preserved
//!   by `roundtrip_many`.
//! * The shared TLS session cache remains `(profile, identity, host:port)` —
//!   no new cross-identity path is introduced here.
//! * Kill switch `KYVELIX_NET_SHARED_POOL=0` (default ON, for NAMED identities;
//!   the `default` identity keeps the legacy private pool so un-named callers
//!   cannot accidentally couple).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::client::ConnPool;
use crate::early_hints::EarlyHint;
use crate::error::NetError;
use crate::h1::Response;
use crate::h2::{BatchStreamTiming, H2Conn};
use crate::h1::Request;

/// How long an idle shared h2 driver waits for work before closing its socket
/// (matches the pool's own 60 s idle-socket timeout).
const DRIVER_IDLE: Duration = Duration::from_secs(60);

// Default cross-tab coalescing window (ms) lives in envcfg (4 ms, env
// `KYVELIX_NET_H2_COALESCE_MS`, clamped 0..=50).

/// Hard cap on how long a caller waits for a shared driver reply before
/// treating the driver as wedged (KYVELIX-W502A: previously `recv()` blocked
/// forever).
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);

/// KYVELIX-W502A: cap on live per-identity shared-pool scopes (LRU eviction).
const MAX_POOL_SCOPES: usize = 256;

fn coalesce_window() -> Duration {
    Duration::from_millis(crate::envcfg::env().h2_coalesce_ms)
}

/// Hard cap on jobs coalesced into one batch (matches the h2 batch ceiling).
const MAX_COALESCE: usize = 128;

/// KYVELIX-W747A: how recently this connection must have dispatched a group
/// for a lone arriving request to be treated as the first of a burst (and so
/// given the coalesce window). Measured on usa.gov: the document fetch
/// dispatches at t≈0 and its five parser-blocking scripts at t≈313 ms, so the
/// window has to span a document fetch to cover the page-load phase; 1 s does
/// that while leaving a page's later sequential XHR chain (measured gap
/// ≈200 ms after the load phase, and only +4 ms per request when it does
/// apply) essentially untouched.
const BURST_HOT: Duration = Duration::from_millis(1000);

// W407A defaults live in envcfg: max h2 connections per (identity, origin)
// = 6 (burst only), in-flight streams before opening another connection = 4.

#[cfg(test)]
fn clamp_env(v: Option<&str>, default: usize, lo: usize, hi: usize) -> usize {
    v.and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(lo, hi)
}

/// Max h2 connections per (identity, origin) for a concurrent burst.
pub(crate) fn burst_max_conns() -> usize {
    crate::envcfg::env().h2_burst_conns
}

/// In-flight streams after which another h2 connection may be opened.
pub(crate) fn burst_conn_streams() -> usize {
    crate::envcfg::env().h2_conn_streams
}

/// Scope key: profile + identity, the same partition W390A uses for tickets.
fn scope_key(profile: &str, identity: &str) -> String {
    format!("{profile}\u{1f}{identity}")
}

static POOLS: OnceLock<Mutex<crate::scope_map::ScopeMap<Arc<Mutex<ConnPool>>>>> = OnceLock::new();

/// The process-wide pool for one identity/profile scope, created on first use.
/// KYVELIX-W502A: the scope map is bounded (LRU, [`MAX_POOL_SCOPES`]).
pub(crate) fn pool_for(profile: &str, identity: &str) -> Arc<Mutex<ConnPool>> {
    let key = scope_key(profile, identity);
    let map = POOLS.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_POOL_SCOPES)));
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.get_or_insert_with(key, || Arc::new(Mutex::new(ConnPool::default())))
}

#[cfg(test)]
pub(crate) fn scope_count() -> usize {
    let map = POOLS.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_POOL_SCOPES)));
    let map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.len()
}

/// KYVELIX_W401A kill switch: `KYVELIX_NET_SHARED_POOL=0` (also false/off/no)
/// disables sharing and restores the per-client pool. Default ON.
pub(crate) fn enabled() -> bool {
    crate::envcfg::env().shared_pool
}

/// Why a shared h2 request could not be served by the driver.
pub(crate) enum SharedFailure {
    /// The driver closed (idle timeout, GOAWAY, socket error): retry by
    /// opening a fresh connection.
    Dead,
}

/// One single-request reply from the driver thread.
pub(crate) struct SharedReply {
    pub result: Result<Response, NetError>,
    pub first_byte: Option<Instant>,
    pub headers_at: Option<Instant>,
    pub early_hints: Vec<EarlyHint>,
}

/// One batch reply from the driver thread.
pub(crate) struct SharedBatch {
    pub results: Vec<Result<Response, NetError>>,
    pub ttfb: Option<Duration>,
    pub streams: Vec<BatchStreamTiming>,
    pub early_hints: Vec<EarlyHint>,
    pub healthy: bool,
}

enum Job {
    Single {
        req: Request,
        reply: Sender<SharedReply>,
    },
    Batch {
        reqs: Vec<Request>,
        reply: Sender<SharedBatch>,
    },
}

/// A multiplexed h2 connection shared by every tab of one identity scope.
pub(crate) struct SharedH2 {
    tx: Mutex<Option<Sender<Job>>>,
    alive: Arc<AtomicBool>,
    /// Streams submitted and not yet answered. The burst selector picks the
    /// least-loaded connection and opens another once every connection has
    /// reached `burst_conn_streams()`. Shared with the driver so it can tell a
    /// lone request (no coalesce wait) from a concurrent burst.
    inflight: Arc<AtomicUsize>,
    /// KYVELIX-W446A: true once any request has reserved a stream on this
    /// connection. A prewarmed driver starts with `used == false`; the W446A
    /// 30 s idle reaper may evict it only while it is still unused and has no
    /// streams in flight (a driver a navigation has touched is ordinary warm
    /// pool state under the normal 60 s idle rule).
    used: AtomicBool,
}

impl SharedH2 {
    /// Wrap an owned h2 connection and start its driver thread.
    pub(crate) fn new(conn: H2Conn) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&alive);
        let inflight = Arc::new(AtomicUsize::new(0));
        let inflight_flag = Arc::clone(&inflight);
        std::thread::Builder::new()
            .name("kyvelix-h2-shared".into())
            // KYVELIX-W475A: 512 KiB stack (default 2 MiB) for the driver loop.
            .stack_size(512 * 1024)
            .spawn(move || driver(conn, rx, flag, inflight_flag))
            .ok();
        Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            alive,
            inflight,
            used: AtomicBool::new(false),
        })
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// KYVELIX-W446A: whether a request has ever reserved a stream on this
    /// driver (false only for a freshly prewarmed, never-navigated driver).
    pub(crate) fn used(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    /// Streams currently submitted on this connection (reserved or in flight).
    pub(crate) fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Acquire)
    }

    /// Reserve one stream slot BEFORE the request is submitted. The burst
    /// selector reserves under the pool lock so concurrent tabs cannot all
    /// pile onto the same connection before any of them has incremented.
    pub(crate) fn reserve_slot(&self) -> bool {
        self.used.store(true, Ordering::Release);
        self.inflight.fetch_add(1, Ordering::AcqRel) < usize::MAX / 2
    }

    fn submit(&self, job: Job) -> bool {
        let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        match tx.as_ref() {
            Some(tx) => tx.send(job).is_ok(),
            None => false,
        }
    }

    /// Submit a request whose stream slot is ALREADY reserved
    /// ([`SharedH2::reserve_slot`]). Releases the slot when the reply arrives.
    pub(crate) fn request_reserved(&self, req: Request) -> Result<SharedReply, SharedFailure> {
        self.request_reserved_timeout(req, REPLY_TIMEOUT)
    }

    fn request_reserved_timeout(
        &self,
        req: Request,
        timeout: Duration,
    ) -> Result<SharedReply, SharedFailure> {
        if !self.is_alive() {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            return Err(SharedFailure::Dead);
        }
        let (tx, rx) = mpsc::channel();
        if !self.submit(Job::Single { req, reply: tx }) {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            return Err(SharedFailure::Dead);
        }
        let out = match rx.recv_timeout(timeout) {
            Ok(reply) => Ok(reply),
            Err(_) => {
                // KYVELIX-W502A: a wedged driver must not hang the caller
                // forever. Mark it dead and drop the sender so the pool
                // evicts it and the driver exits when it next wakes.
                self.alive.store(false, Ordering::Release);
                if let Ok(mut slot) = self.tx.lock() {
                    slot.take();
                }
                Err(SharedFailure::Dead)
            }
        };
        self.inflight.fetch_sub(1, Ordering::AcqRel);
        out
    }

    /// Send a batch (an ordinary `fetch_many` group) through the driver.
    pub(crate) fn batch(&self, reqs: Vec<Request>) -> Result<SharedBatch, SharedFailure> {
        if !self.is_alive() {
            return Err(SharedFailure::Dead);
        }
        for _ in 0..reqs.len() {
            self.reserve_slot();
        }
        let n = reqs.len();
        let (tx, rx) = mpsc::channel();
        let out = if !self.submit(Job::Batch { reqs, reply: tx }) {
            Err(SharedFailure::Dead)
        } else {
            match rx.recv_timeout(REPLY_TIMEOUT) {
                Ok(batch) => Ok(batch),
                Err(_) => {
                    self.alive.store(false, Ordering::Release);
                    if let Ok(mut slot) = self.tx.lock() {
                        slot.take();
                    }
                    Err(SharedFailure::Dead)
                }
            }
        };
        for _ in 0..n {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
        }
        out
    }
}

impl Drop for SharedH2 {
    fn drop(&mut self) {
        // Closing the sender ends the driver's recv loop, which drops the
        // H2Conn and its socket.
        if let Ok(mut slot) = self.tx.lock() {
            slot.take();
        }
        self.alive.store(false, Ordering::Release);
    }
}

fn driver(
    mut conn: H2Conn,
    rx: Receiver<Job>,
    alive: Arc<AtomicBool>,
    inflight: Arc<AtomicUsize>,
) {
    let coalesce = coalesce_window();
    // KYVELIX-W747A: when this driver last dispatched a group (see BURST_HOT).
    let mut last_dispatch: Option<Instant> = None;
    loop {
        let first = match rx.recv_timeout(DRIVER_IDLE) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        };
        // KYVELIX-W747A: start of this dispatch cycle (diagnostics only) —
        // taken once the first job of the cycle has arrived, so the idle wait
        // is not reported as coalescing.
        let loop_start = Instant::now();
        let mut singles: Vec<(Request, Sender<SharedReply>)> = Vec::new();
        let mut batches: Vec<(Vec<Request>, Sender<SharedBatch>)> = Vec::new();
        enqueue(first, &mut singles, &mut batches);

        // Drain everything already queued without blocking.
        while singles.len() < MAX_COALESCE {
            match rx.try_recv() {
                Ok(job) => enqueue(job, &mut singles, &mut batches),
                Err(_) => break,
            }
        }
        // KYVELIX-W747A: a concurrent burst reserves its stream slot BEFORE
        // submitting (`SharedH2::reserve_slot`), so the driver can see how
        // many jobs are still on their way to it. Wait for the reservations
        // it has not collected yet — bounded by the coalesce window — instead
        // of dispatching a partial batch: measured on a 5-script burst
        // (usa.gov) the old "dispatch the moment one job is in the channel"
        // rule answered the burst in three round trips (2+2+1) because the
        // later jobs arrived a few hundred µs after the first. A lone
        // request (reserved == collected) is still dispatched immediately, and
        // a `fetch_many` group already multiplexes, so it is never delayed.
        let reserved = inflight.load(Ordering::Acquire);
        // KYVELIX-W747A: a lone request that arrives on a connection which
        // just served another one is almost always the first of a burst whose
        // siblings are still on their way: measured on usa.gov, 5
        // parser-blocking scripts started within 4 ms of each other, but the
        // driver woke on the first submit and saw `reserved == 1`, so the
        // other four paid a second and third round trip (3 waves, 410 ms
        // instead of 180 ms). Give such a request the coalesce window so the
        // whole burst rides ONE stream group. A request on an idle connection
        // (`hot == false`) is still dispatched immediately, and so is one that
        // is genuinely alone (`reserved == 1` on a cold driver).
        let hot = last_dispatch.is_some_and(|t: Instant| t.elapsed() < BURST_HOT);
        if batches.is_empty()
            && !coalesce.is_zero()
            && singles.len() < MAX_COALESCE
            && (hot || reserved > singles.len())
        {
            // A "hot" driver waits the whole window (the burst's siblings are
            // microseconds behind the first); otherwise only until every
            // already-reserved caller has been collected.
            let target = if hot { MAX_COALESCE } else { reserved };
            let deadline = Instant::now() + coalesce;
            loop {
                if singles.len() >= target || singles.len() >= MAX_COALESCE {
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match rx.recv_timeout(left) {
                    Ok(job) => enqueue(job, &mut singles, &mut batches),
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                // A batch job reserves one slot per request, so it satisfies
                // every outstanding reservation on its own.
                if !batches.is_empty() {
                    break;
                }
            }
        }
        if crate::envcfg::env().driver_debug && (!singles.is_empty() || !batches.is_empty()) {
            eprintln!(
                "[kydrv] singles={} batches={} reserved={} hot={} waited_ms={:.2}",
                singles.len(),
                batches.len(),
                reserved,
                hot,
                loop_start.elapsed().as_secs_f64() * 1e3
            );
        }
        if !singles.is_empty() {
            // KYVELIX-W747A: this group just went out, so a request arriving
            // within BURST_HOT of it is treated as another member of the burst.
            last_dispatch = Some(Instant::now());
            {
                // KYVELIX-W502A: borrow the requests instead of cloning them
                // into a second Vec for every batch.
                let reqs: Vec<&Request> = singles.iter().map(|(r, _)| r).collect();
                let results = conn.roundtrip_many_refs(&reqs);
                let streams = conn.take_batch_stream_timings();
                let _ = conn.take_first_byte_latency();
                let hints = conn.take_all_early_hints();
                let healthy = conn.healthy() && results.iter().any(|r| r.is_ok());
                let mut hints = Some(hints);
                let count = singles.len();
                let mut results_iter = results.into_iter();
                for (slot, (_, reply)) in singles.into_iter().enumerate() {
                    let timing = streams.iter().find(|s| s.index == slot).copied();
                    let result = results_iter.next().unwrap_or_else(|| {
                        Err(NetError::MalformedHttp(
                            "shared h2 stream never completed".into(),
                        ))
                    });
                    let _ = reply.send(SharedReply {
                        result,
                        first_byte: timing.map(|t| t.first_byte),
                        headers_at: timing.map(|t| t.headers_at),
                        // Hints are stream-tagged inside H2Conn but the batch
                        // API only exposes them connection-wide; giving them
                        // to the first tab keeps every hint exactly once.
                        early_hints: hints.take().unwrap_or_default(),
                    });
                }
                let _ = count;
                if !healthy {
                    break;
                }
            }
        }

        for (reqs, reply) in batches {
            let results = conn.roundtrip_many(&reqs);
            let streams = conn.take_batch_stream_timings();
            let ttfb = conn.take_first_byte_latency();
            let hints = conn.take_all_early_hints();
            let healthy = conn.healthy() && results.iter().any(|r| r.is_ok());
            let _ = reply.send(SharedBatch {
                results,
                ttfb,
                streams,
                early_hints: hints,
                healthy,
            });
            if !healthy {
                alive.store(false, Ordering::Release);
                return;
            }
        }
    }
    alive.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w401a_scope_key_separates_profile_and_identity() {
        let a = pool_for("Chrome131Win11", "unit-a");
        let b = pool_for("Chrome131Win11", "unit-a");
        let c = pool_for("Chrome131Win11", "unit-b");
        let d = pool_for("Firefox140Linux", "unit-a");
        assert!(Arc::ptr_eq(&a, &b), "same profile+identity share one pool");
        assert!(!Arc::ptr_eq(&a, &c), "different identity never shares");
        assert!(!Arc::ptr_eq(&a, &d), "different profile never shares");
    }

    #[test]
    fn w407a_burst_env_parsing_clamps() {
        assert_eq!(clamp_env(None, 6, 1, 16), 6);
        assert_eq!(clamp_env(Some("4"), 6, 1, 16), 4);
        assert_eq!(clamp_env(Some(" 8 "), 6, 1, 16), 8);
        assert_eq!(clamp_env(Some("0"), 6, 1, 16), 1);
        assert_eq!(clamp_env(Some("99"), 6, 1, 16), 16);
        assert_eq!(clamp_env(Some("junk"), 6, 1, 16), 6);
    }

    #[test]
    fn w502a_scope_map_is_bounded() {
        let profile = "w502a-pool-cap-profile";
        let first = pool_for(profile, "cap-id-0");
        for i in 1..(MAX_POOL_SCOPES + 20) {
            let _ = pool_for(profile, &format!("cap-id-{i}"));
        }
        assert!(
            scope_count() <= MAX_POOL_SCOPES,
            "pool scope map bounded: {}",
            scope_count()
        );
        let again = pool_for(profile, "cap-id-0");
        assert!(!Arc::ptr_eq(&first, &again), "evicted pool scope recreated");
    }

    #[test]
    fn w502a_request_reserved_times_out_on_wedged_driver() {
        use crate::h2::H2Profile;
        use std::net::{TcpListener, TcpStream};
        use url::Url;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let client_stream = TcpStream::connect(addr).expect("connect");
        let server_stream = server.join().expect("accept").expect("stream");
        let conn = H2Conn::new(
            Box::new(client_stream),
            H2Profile::chrome_131_windows(),
            false,
        )
        .expect("h2 conn");
        let shared = SharedH2::new(conn);
        shared.reserve_slot();
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let t0 = Instant::now();
        let res = shared.request_reserved_timeout(req, Duration::from_millis(60));
        assert!(matches!(res, Err(SharedFailure::Dead)));
        assert!(t0.elapsed() >= Duration::from_millis(50));
        assert!(!shared.is_alive(), "wedged driver marked dead");
        drop(server_stream);
        drop(shared);
    }

    #[test]
    fn w502a_coalesce_window_clamps() {
        // Pure clamp check via env-independent default path.
        assert!(coalesce_window() <= Duration::from_millis(50));
    }

    #[test]
    fn w401a_kill_switch_parses() {
        // The env is process-global: only assert the pure spelling logic by
        // checking the current default (unset) rather than mutating it.
        if std::env::var_os("KYVELIX_NET_SHARED_POOL").is_none() {
            assert!(enabled(), "sharing is ON by default");
        }
    }
}

fn enqueue(
    job: Job,
    singles: &mut Vec<(Request, Sender<SharedReply>)>,
    batches: &mut Vec<(Vec<Request>, Sender<SharedBatch>)>,
) {
    match job {
        Job::Single { req, reply } => singles.push((req, reply)),
        Job::Batch { reqs, reply } => batches.push((reqs, reply)),
    }
}
