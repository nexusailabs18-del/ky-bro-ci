//! KYVELIX-W339A: per-request fetch-path timing instrumentation.
//!
//! The `net` client is a synchronous, blocking object: every phase of a hop
//! (cache/queue work, the LNA preflight, TCP connect, the TLS handshake, the
//! request write, the server's first response byte, the body transfer and
//! post-processing) runs inline on the caller's thread. This module makes the
//! cost of each phase observable without changing any wire behaviour:
//!
//!  * [`HopTiming`] is the in-flight record threaded through one hop's
//!    dispatch ([`Client::fetch_once_with_proxy`](crate::client::Client)) down
//!    into the connection open (`connect`/`tls` phases) and back out of the
//!    transport round-trip (`first_byte` phase).
//!  * [`RequestTiming`] is the immutable per-hop snapshot pushed onto the
//!    client's bounded ring ([`TimingLog`]) when the hop finishes.
//!  * [`wait_breakdown`] aggregates a slice of snapshots into the
//!    [`WaitBreakdown`] table that answers "where does the wait go", including
//!    which phase dominates and how often the queue is the dominant one.
//!
//! Semantics of the five phases (all in milliseconds):
//!
//! | phase        | measured from → to |
//! |--------------|-------------------|
//! | `t_queued`   | hop entry (after any synchronously-drained background work is added) → dispatch start: LNA preflight, dictionary offer, `Accept-Encoding` negotiation, stale-while-revalidate drain |
//! | `t_dns`      | dispatch start → name resolved (cache hit ≈0); part of `t_connect` |
//! | `t_tcp`      | name resolved → TCP established (Happy-Eyeballs race + CONNECT/SOCKS tunnel); part of `t_connect` |
//! | `t_connect`  | dispatch start → TCP established (= `t_dns` + `t_tcp`); ~0 for a pooled keep-alive |
//! | `t_tls`      | TCP established → TLS handshake (+ 0-RTT preface write) complete; ~0 pooled/plaintext |
//! | `t_first_byte` | request bytes handed to the transport → first response byte read back (server think time included; EXCLUDES connect/TLS) |
//! | `t_headers`  | first response byte → response head (status + headers) complete |
//! | `t_transfer` | head complete → response body fully transferred |
//! | `t_rest`     | body complete → hop finished (post-processing: CORB/ORB, content decoding, dictionary learning) |
//! | `t_total`    | hop entry → hop finished |
//!
//! `redirect_index` counts the hop's position in a redirect chain (0 = the
//! initial request) and `redirected` marks a hop whose 3xx answer was (or
//! would be) followed. `pooled` is the connection-reuse flag: true when the
//! hop ran on an idle keep-alive socket, so connect/TLS are not paid.
//!
//! The instrumentation is read-only observation: it never retries, reorders,
//! delays or drops a request, and nothing in the CDP-visible response path
//! reads from it.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How many finished hops a client retains. Bounded so a caller that never
/// drains cannot grow memory without bound; the capacity is preallocated, so
/// steady-state pushes do not allocate.
pub const TIMING_RING_CAPACITY: usize = 512;

/// One in-flight hop's phase marks.
///
/// Threaded by `&mut` through the dispatch path — the client is synchronous,
/// so a hop's phases always happen on one thread in order. Phase marks are
/// `Instant`s rather than accumulated durations so a phase that is skipped
/// (no TLS on a plaintext hop, no connect on a pooled one) reads as ~0
/// instead of corrupting the neighbouring phases.
#[derive(Debug)]
pub struct HopTiming {
    /// HTTP method of the hop being timed.
    pub method: String,
    /// URL of the hop being timed.
    pub url: String,
    started: Instant,
    /// Background work drained synchronously before this hop's dispatch
    /// (stale-while-revalidate backlog), charged to `t_queued`.
    extra_queued: Duration,
    queued_done: Option<Instant>,
    /// KYVELIX-W378A: name resolution finished (DNS cache hit or resolver).
    dns_done: Option<Instant>,
    connected: Option<Instant>,
    tls_done: Option<Instant>,
    first_byte: Option<Instant>,
    /// KYVELIX-W378A: response head (status + headers) fully parsed.
    headers_done: Option<Instant>,
    /// KYVELIX-W378A: response body fully transferred (before post-processing).
    body_done: Option<Instant>,
    finished: Option<Instant>,
    /// KYVELIX-W378A: position in a redirect chain (0 = initial hop).
    pub redirect_index: u32,
    /// KYVELIX-W378A: this hop's response was a redirect (3xx + Location).
    pub redirected: bool,
    /// KYVELIX-W378A: the TLS handshake resumed a cached session.
    pub tls_resumed: bool,
    /// The hop was served by a pooled keep-alive connection (no connect/TLS).
    pub pooled: bool,
    /// A stale pooled connection failed and the hop was re-issued on a fresh
    /// one — the connect/TLS phases then reflect the retry, not the attempt.
    pub stale_retry: bool,
    /// The hop was attempted over HTTP/3 (QUIC); the connect/TLS phases are
    /// not separable client-side and read as 0.
    pub h3: bool,
    /// How long the Local Network Access preflight (an extra OPTIONS round
    /// trip that runs before the real hop) took, when one was required.
    pub lna_preflight: Duration,
    /// Final response status (0 when the hop failed).
    pub status: u16,
    /// Whether the hop failed.
    pub error: bool,
}

impl HopTiming {
    /// Start timing a hop.
    pub fn start(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            started: Instant::now(),
            extra_queued: Duration::ZERO,
            queued_done: None,
            dns_done: None,
            connected: None,
            tls_done: None,
            first_byte: None,
            headers_done: None,
            body_done: None,
            finished: None,
            redirect_index: 0,
            redirected: false,
            tls_resumed: false,
            pooled: false,
            stale_retry: false,
            h3: false,
            lna_preflight: Duration::ZERO,
            status: 0,
            error: false,
        }
    }

    /// Charge background work (e.g. the stale-while-revalidate drain that runs
    /// synchronously at the start of a fetch) to this hop's queue time.
    pub fn charge_queued(&mut self, extra: Duration) {
        self.extra_queued += extra;
    }

    /// Dispatch starts here: everything before this mark is `t_queued`.
    pub fn mark_queued(&mut self) {
        if self.queued_done.is_none() {
            self.queued_done = Some(Instant::now());
        }
    }

    /// KYVELIX-W378A: name resolution finished; the gap from `mark_queued`
    /// to here is `t_dns`, and from here to `mark_connected` is `t_tcp`.
    pub fn mark_dns_done(&mut self) {
        if self.dns_done.is_none() {
            self.dns_done = Some(Instant::now());
        }
    }

    /// TCP is established (or a pooled connection was taken — the gap between
    /// `mark_queued` and this mark is the `t_connect` phase either way).
    pub fn mark_connected(&mut self) {
        self.connected = Some(Instant::now());
    }

    /// KYVELIX-W378A: clear the setup marks before re-opening a connection
    /// (a stale pooled socket that had to be replaced). The failed attempt's
    /// marks must not be read as the retry's phases.
    pub fn reset_connection_marks(&mut self) {
        self.dns_done = None;
        self.connected = None;
        self.tls_done = None;
        self.tls_resumed = false;
        self.pooled = false;
    }

    /// KYVELIX-W378A: a pooled keep-alive was taken: no DNS, TCP or TLS was
    /// paid, so all three marks coincide with the queue mark (zero phases),
    /// and the first-byte clock starts at dispatch.
    pub fn mark_pooled(&mut self) {
        self.pooled = true;
        let at = self.queued_done.unwrap_or(self.started);
        self.dns_done = Some(at);
        self.connected = Some(at);
        self.tls_done = Some(at);
    }

    /// KYVELIX-W378A: inherit the connection-open marks of a sibling hop that
    /// paid the shared open (the first member of a concurrent batch), so this
    /// member's first-byte phase is measured from request handoff rather than
    /// re-counting the shared open.
    pub fn adopt_open_marks(&mut self, from: &HopTiming) {
        if self.dns_done.is_none() {
            self.dns_done = from.dns_done;
        }
        if self.connected.is_none() {
            self.connected = from.connected;
        }
        if self.tls_done.is_none() {
            self.tls_done = from.tls_done;
        }
        if !self.tls_resumed {
            self.tls_resumed = from.tls_resumed;
        }
    }

    /// The TLS handshake finished (no-op on a plaintext hop: `mark_connected`
    /// and this mark coincide, so `t_tls` reads ~0).
    pub fn mark_tls_done(&mut self) {
        self.tls_done = Some(Instant::now());
    }

    /// The first response byte came back from the transport. `rel` is the
    /// transport-level TTFB the connection recorded (from handing the request
    /// bytes to the transport to that first byte).
    pub fn mark_first_byte(&mut self, rel: Option<Duration>) {
        // KYVELIX-W378A: place the first-byte mark at request-handoff + the
        // transport-reported TTFB, not at "now" (the round-trip has already
        // buffered the whole response by the time the client sees it, which
        // used to fold the header/body wait into `t_first_byte`). A pooled or
        // fully-buffered response with no TTFB falls back to "now".
        let base = self
            .tls_done
            .or(self.connected)
            .or(self.queued_done)
            .unwrap_or(self.started);
        self.first_byte = Some(match rel {
            Some(d) => base + d,
            None => Instant::now(),
        });
    }

    /// KYVELIX-W351A: mark the first response byte at a KNOWN instant — a
    /// member of a concurrent group (one multiplexed h2 stream, or one of
    /// several parallel h1 connections) whose first byte was observed by that
    /// stream/connection, not by the caller that issued the whole group.
    ///
    /// Without this, every member of a concurrent group would carry the
    /// instant its group returned, which is the LAST member's first byte, and
    /// the phase split of a multiplexed fetch would be a fiction.
    pub fn mark_first_byte_at(&mut self, at: Instant) {
        self.first_byte = Some(at);
    }

    /// KYVELIX-W378A: the response head (status + headers) finished parsing.
    pub fn mark_headers(&mut self) {
        self.headers_done = Some(Instant::now());
    }

    /// KYVELIX-W378A: the response head finished parsing at a known instant
    /// (recorded by the transport when it parsed the head).
    pub fn mark_headers_at(&mut self, at: Instant) {
        self.headers_done = Some(at);
    }

    /// KYVELIX-W378A: the response body finished transferring (before
    /// post-processing).
    pub fn mark_body_done(&mut self) {
        self.body_done = Some(Instant::now());
    }

    /// KYVELIX-W378A: body complete at a known instant (concurrent group).
    pub fn mark_body_done_at(&mut self, at: Instant) {
        self.body_done = Some(at);
    }

    /// The hop finished; freeze the record.
    pub fn finish(&mut self, status: u16, error: bool) {
        self.status = status;
        self.error = error;
        self.finished = Some(Instant::now());
    }

    /// KYVELIX-W378A: the shared connection-open marks of a batch (paid once
    /// by its first member), for the other members to inherit.
    pub(crate) fn clone_open_marks(&self) -> OpenMarks {
        OpenMarks {
            dns_done: self.dns_done,
            connected: self.connected,
            tls_done: self.tls_done,
            tls_resumed: self.tls_resumed,
        }
    }

    /// KYVELIX-W378A: inherit a batch's shared open marks (see
    /// [`HopTiming::clone_open_marks`]).
    pub(crate) fn adopt_open_marks_from(&mut self, marks: OpenMarks) {
        if self.dns_done.is_none() {
            self.dns_done = marks.dns_done;
        }
        if self.connected.is_none() {
            self.connected = marks.connected;
        }
        if self.tls_done.is_none() {
            self.tls_done = marks.tls_done;
        }
        self.tls_resumed |= marks.tls_resumed;
    }

    /// KYVELIX-W351A: freeze the record with a KNOWN completion instant — the
    /// instant the member of a concurrent group actually finished, rather
    /// than the instant the group's last member was collected.
    pub fn finish_at(&mut self, at: Instant, status: u16, error: bool) {
        self.status = status;
        self.error = error;
        self.finished = Some(at);
    }

    fn since_start(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.started)
    }

    /// Queue time: synchronous background work + everything the hop did
    /// before it touched the transport (LNA preflight, negotiation).
    pub fn t_queued(&self) -> Duration {
        self.extra_queued
            + self
                .queued_done
                .map(|t| self.since_start(t))
                .unwrap_or_else(|| self.started.elapsed())
    }

    /// TCP connect time (DNS + Happy Eyeballs + proxy tunnel), 0 when pooled.
    pub fn t_connect(&self) -> Duration {
        match (self.queued_done, self.connected) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// KYVELIX-W378A: name-resolution part of `t_connect`.
    pub fn t_dns(&self) -> Duration {
        match (self.queued_done, self.dns_done) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// KYVELIX-W378A: socket-connect part of `t_connect` (after resolution).
    pub fn t_tcp(&self) -> Duration {
        match (self.dns_done, self.connected) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// TLS handshake time, 0 when pooled or plaintext.
    pub fn t_tls(&self) -> Duration {
        match (self.connected, self.tls_done) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// Time from request handoff (TLS done / connected / queued) to the first
    /// response byte — the request write + server think time. Connect and TLS
    /// are NOT double-counted here (W378A fixed the overlap).
    pub fn t_first_byte(&self) -> Duration {
        let base = self.tls_done.or(self.connected).or(self.queued_done);
        match (base, self.first_byte) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// KYVELIX-W378A: first response byte → response head complete.
    pub fn t_headers(&self) -> Duration {
        match (self.first_byte, self.headers_done) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// KYVELIX-W378A: response head complete → body fully transferred.
    pub fn t_transfer(&self) -> Duration {
        match (self.headers_done, self.body_done) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// KYVELIX-W378A: body complete → hop finished (post-processing).
    pub fn t_post(&self) -> Duration {
        match (self.body_done, self.finished) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        }
    }

    /// Whole-hop wall time.
    pub fn t_total(&self) -> Duration {
        match self.finished {
            Some(f) => self.since_start(f),
            None => self.started.elapsed(),
        }
    }
}

/// KYVELIX-W378A: the connection-open marks a batch paid once, shared by its
/// members (see [`HopTiming::clone_open_marks`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenMarks {
    dns_done: Option<Instant>,
    connected: Option<Instant>,
    tls_done: Option<Instant>,
    tls_resumed: bool,
}

/// Immutable per-hop snapshot pushed onto the client's timing ring.
#[derive(Debug, Clone)]
pub struct RequestTiming {
    pub method: String,
    pub url: String,
    pub status: u16,
    pub error: bool,
    /// See [`HopTiming::t_queued`].
    pub t_queued_ms: f64,
    /// See [`HopTiming::t_connect`].
    pub t_connect_ms: f64,
    /// See [`HopTiming::t_tls`].
    pub t_tls_ms: f64,
    /// See [`HopTiming::t_dns`].
    pub t_dns_ms: f64,
    /// See [`HopTiming::t_tcp`].
    pub t_tcp_ms: f64,
    /// See [`HopTiming::t_first_byte`].
    pub t_first_byte_ms: f64,
    /// See [`HopTiming::t_headers`].
    pub t_headers_ms: f64,
    /// See [`HopTiming::t_transfer`].
    pub t_transfer_ms: f64,
    /// See [`HopTiming::t_post`].
    pub t_post_ms: f64,
    /// See [`HopTiming::t_total`].
    pub t_total_ms: f64,
    pub pooled: bool,
    pub stale_retry: bool,
    pub h3: bool,
    /// W378A: position in a redirect chain (0 = initial request).
    pub redirect_index: u32,
    /// W378A: this hop's response was a followed/observable redirect.
    pub redirected: bool,
    /// W378A: the TLS handshake resumed a cached session.
    pub tls_resumed: bool,
    pub lna_preflight_ms: f64,
}

impl RequestTiming {
    /// Freeze a finished hop into a snapshot.
    pub fn from_hop(hop: &HopTiming) -> Self {
        Self {
            method: hop.method.clone(),
            url: hop.url.clone(),
            status: hop.status,
            error: hop.error,
            t_queued_ms: ms(hop.t_queued()),
            t_connect_ms: ms(hop.t_connect()),
            t_tls_ms: ms(hop.t_tls()),
            t_dns_ms: ms(hop.t_dns()),
            t_tcp_ms: ms(hop.t_tcp()),
            t_first_byte_ms: ms(hop.t_first_byte()),
            t_headers_ms: ms(hop.t_headers()),
            t_transfer_ms: ms(hop.t_transfer()),
            t_post_ms: ms(hop.t_post()),
            t_total_ms: ms(hop.t_total()),
            pooled: hop.pooled,
            stale_retry: hop.stale_retry,
            h3: hop.h3,
            redirect_index: hop.redirect_index,
            redirected: hop.redirected,
            tls_resumed: hop.tls_resumed,
            lna_preflight_ms: ms(hop.lna_preflight),
        }
    }

    /// The remainder of `t_total` the named phases do not cover (post-
    /// processing when a hop was recorded by a transport that cannot mark
    /// headers/body; else ~0).
    pub fn t_rest_ms(&self) -> f64 {
        (self.t_total_ms
            - self.t_queued_ms
            - self.t_connect_ms
            - self.t_tls_ms
            - self.t_first_byte_ms
            - self.t_headers_ms
            - self.t_transfer_ms)
            .max(0.0)
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Bounded ring of finished-hop snapshots. Capacity is preallocated, so
/// pushing after the first fill does not allocate.
#[derive(Debug)]
pub struct TimingLog {
    ring: Mutex<VecDeque<RequestTiming>>,
}

impl Default for TimingLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TimingLog {
    /// KYVELIX-W475A: the ring starts EMPTY and grows on demand. The old
    /// constructor preallocated `TIMING_RING_CAPACITY` (512) `RequestTiming`
    /// slots (152 B each = 77,824 B) for every `Client` — 20 subresource
    /// clients paid ~1.56 MB and ~0.4 ms of startup for a diagnostic ring
    /// most tabs never fill. `TIMING_RING_CAPACITY` remains the hard bound.
    pub fn new() -> Self {
        Self {
            ring: Mutex::new(VecDeque::new()),
        }
    }

    pub fn push(&self, t: RequestTiming) {
        if let Ok(mut ring) = self.ring.lock() {
            if ring.len() == TIMING_RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(t);
        }
    }

    /// Snapshot (oldest first) without draining.
    pub fn snapshot(&self) -> Vec<RequestTiming> {
        match self.ring.lock() {
            Ok(ring) => ring.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Drain the ring.
    pub fn take(&self) -> Vec<RequestTiming> {
        match self.ring.lock() {
            Ok(mut ring) => {
                let out: Vec<RequestTiming> = ring.drain(..).collect();
                // Release a large ring's backing storage after a drain so a
                // burst of hops does not pin ~78 KB for the client's lifetime.
                if ring.capacity() > 64 {
                    ring.shrink_to_fit();
                }
                out
            }
            Err(_) => Vec::new(),
        }
    }

    pub fn clear(&self) {
        if let Ok(mut ring) = self.ring.lock() {
            ring.clear();
            if ring.capacity() > 64 {
                ring.shrink_to_fit();
            }
        }
    }
}

/// Aggregate "where does the wait go" table over finished hops.
#[derive(Debug, Clone)]
pub struct WaitBreakdown {
    pub requests: usize,
    pub avg_queued_ms: f64,
    pub avg_connect_ms: f64,
    pub avg_tls_ms: f64,
    pub avg_dns_ms: f64,
    pub avg_tcp_ms: f64,
    pub avg_first_byte_ms: f64,
    pub avg_headers_ms: f64,
    pub avg_transfer_ms: f64,
    pub avg_post_ms: f64,
    pub avg_rest_ms: f64,
    pub avg_total_ms: f64,
    pub p95_queued_ms: f64,
    pub p95_connect_ms: f64,
    pub p95_tls_ms: f64,
    pub p95_dns_ms: f64,
    pub p95_tcp_ms: f64,
    pub p95_first_byte_ms: f64,
    pub p95_headers_ms: f64,
    pub p95_transfer_ms: f64,
    pub p95_rest_ms: f64,
    pub p95_total_ms: f64,
    /// W378A: hops whose response was a redirect (part of a redirect chain).
    pub redirect_hops: usize,
    /// W378A: share of hops whose TLS handshake resumed a cached session.
    pub tls_resumed_share: f64,
    /// Phase with the largest average across the sample.
    pub dominant: &'static str,
    /// Share of requests whose largest single phase is `t_queued`.
    pub queued_dominant_share: f64,
    /// Share of requests served from the pool (no connect/TLS paid).
    pub pooled_share: f64,
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

fn p95(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // Nearest-rank p95 (no interpolation) — deterministic for tests.
    let idx = ((0.95 * s.len() as f64).ceil() as usize).saturating_sub(1);
    s[idx.min(s.len() - 1)]
}

/// Build the wait-breakdown table for a slice of snapshots.
pub fn wait_breakdown(timings: &[RequestTiming]) -> WaitBreakdown {
    let queued: Vec<f64> = timings.iter().map(|t| t.t_queued_ms).collect();
    let connect: Vec<f64> = timings.iter().map(|t| t.t_connect_ms).collect();
    let tls: Vec<f64> = timings.iter().map(|t| t.t_tls_ms).collect();
    let dns: Vec<f64> = timings.iter().map(|t| t.t_dns_ms).collect();
    let tcp: Vec<f64> = timings.iter().map(|t| t.t_tcp_ms).collect();
    let first: Vec<f64> = timings.iter().map(|t| t.t_first_byte_ms).collect();
    let headers: Vec<f64> = timings.iter().map(|t| t.t_headers_ms).collect();
    let transfer: Vec<f64> = timings.iter().map(|t| t.t_transfer_ms).collect();
    let post: Vec<f64> = timings.iter().map(|t| t.t_post_ms).collect();
    let rest: Vec<f64> = timings.iter().map(|t| t.t_rest_ms()).collect();
    let total: Vec<f64> = timings.iter().map(|t| t.t_total_ms).collect();

    let avgs = [
        ("queued", avg(&queued)),
        ("connect", avg(&connect)),
        ("tls", avg(&tls)),
        ("first_byte", avg(&first)),
        ("headers", avg(&headers)),
        ("transfer", avg(&transfer)),
        ("body/post", avg(&rest)),
    ];
    let dominant = avgs
        .iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(n, _)| *n)
        .unwrap_or("queued");

    let queued_dominant_share = if timings.is_empty() {
        0.0
    } else {
        timings
            .iter()
            .filter(|t| {
                t.t_queued_ms >= t.t_connect_ms
                    && t.t_queued_ms >= t.t_tls_ms
                    && t.t_queued_ms >= t.t_first_byte_ms
                    && t.t_queued_ms >= t.t_rest_ms()
            })
            .count() as f64
            / timings.len() as f64
    };
    let pooled_share = if timings.is_empty() {
        0.0
    } else {
        timings.iter().filter(|t| t.pooled).count() as f64 / timings.len() as f64
    };

    let redirect_hops = timings.iter().filter(|t| t.redirected).count();
    let tls_resumed_share = if timings.is_empty() {
        0.0
    } else {
        timings.iter().filter(|t| t.tls_resumed).count() as f64 / timings.len() as f64
    };

    WaitBreakdown {
        requests: timings.len(),
        avg_queued_ms: avgs[0].1,
        avg_connect_ms: avgs[1].1,
        avg_tls_ms: avgs[2].1,
        avg_dns_ms: avg(&dns),
        avg_tcp_ms: avg(&tcp),
        avg_first_byte_ms: avgs[3].1,
        avg_headers_ms: avg(&headers),
        avg_transfer_ms: avg(&transfer),
        avg_post_ms: avg(&post),
        avg_rest_ms: avg(&rest),
        avg_total_ms: avg(&total),
        p95_queued_ms: p95(&queued),
        p95_connect_ms: p95(&connect),
        p95_tls_ms: p95(&tls),
        p95_dns_ms: p95(&dns),
        p95_tcp_ms: p95(&tcp),
        p95_first_byte_ms: p95(&first),
        p95_headers_ms: p95(&headers),
        p95_transfer_ms: p95(&transfer),
        p95_rest_ms: p95(&rest),
        p95_total_ms: p95(&total),
        dominant,
        queued_dominant_share,
        pooled_share,
        redirect_hops,
        tls_resumed_share,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing(queued: f64, connect: f64, tls: f64, first: f64, total: f64) -> RequestTiming {
        RequestTiming {
            method: "GET".into(),
            url: "https://example.com/".into(),
            status: 200,
            error: false,
            t_queued_ms: queued,
            t_connect_ms: connect,
            t_tls_ms: tls,
            t_dns_ms: 0.0,
            t_tcp_ms: connect,
            t_first_byte_ms: first,
            t_headers_ms: 0.0,
            t_transfer_ms: 0.0,
            t_post_ms: 0.0,
            t_total_ms: total,
            pooled: false,
            stale_retry: false,
            h3: false,
            redirect_index: 0,
            redirected: false,
            tls_resumed: false,
            lna_preflight_ms: 0.0,
        }
    }

    #[test]
    fn hop_phases_are_monotonic() {
        let mut hop = HopTiming::start("GET", "https://example.com/");
        hop.mark_queued();
        hop.mark_connected();
        hop.mark_tls_done();
        hop.mark_first_byte(None);
        hop.finish(200, false);
        assert!(hop.t_connect() <= hop.t_tls() + Duration::from_millis(50));
        assert!(hop.t_first_byte() <= hop.t_total());
        assert!(hop.t_queued() <= hop.t_total());
    }

    #[test]
    fn pooled_hop_reads_zero_connect_and_tls() {
        let mut hop = HopTiming::start("GET", "https://example.com/");
        hop.pooled = true;
        hop.mark_queued();
        hop.mark_connected();
        hop.mark_tls_done();
        hop.mark_first_byte(None);
        hop.finish(200, false);
        assert!(hop.t_connect() < Duration::from_millis(5));
        assert!(hop.t_tls() < Duration::from_millis(5));
    }

    #[test]
    fn extra_queued_is_charged() {
        let mut hop = HopTiming::start("GET", "https://example.com/");
        hop.charge_queued(Duration::from_millis(30));
        hop.mark_queued();
        assert!(hop.t_queued() >= Duration::from_millis(30));
    }

    #[test]
    fn ring_is_bounded_and_drainable() {
        let log = TimingLog::new();
        for i in 0..(TIMING_RING_CAPACITY + 20) {
            log.push(timing(1.0, i as f64, 0.0, 2.0, 3.0 + i as f64));
        }
        assert_eq!(log.snapshot().len(), TIMING_RING_CAPACITY);
        // Oldest entries were evicted: the first retained hop is #20.
        let snap = log.snapshot();
        assert!((snap[0].t_connect_ms - 20.0).abs() < f64::EPSILON);
        assert_eq!(log.take().len(), TIMING_RING_CAPACITY);
        assert!(log.snapshot().is_empty());
    }

    #[test]
    fn breakdown_names_the_dominant_phase() {
        // Queue-heavy sample: background drain + LNA dominates the hop.
        let rows: Vec<RequestTiming> = (0..8)
            .map(|_| timing(40.0, 3.0, 8.0, 12.0, 70.0))
            .collect();
        let b = wait_breakdown(&rows);
        assert_eq!(b.requests, 8);
        assert_eq!(b.dominant, "queued");
        assert_eq!(b.queued_dominant_share, 1.0);
        assert!(b.avg_first_byte_ms > 0.0);

        // Server-heavy sample: the first byte is the wait.
        let rows: Vec<RequestTiming> = (0..8)
            .map(|_| timing(2.0, 3.0, 8.0, 90.0, 110.0))
            .collect();
        let b = wait_breakdown(&rows);
        assert_eq!(b.dominant, "first_byte");
        assert_eq!(b.queued_dominant_share, 0.0);
    }

    #[test]
    fn rest_is_the_uncovered_tail() {
        let t = timing(10.0, 5.0, 7.0, 20.0, 45.0);
        assert!((t.t_rest_ms() - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn w378a_phases_are_disjoint_and_cover_the_hop() {
        let mut hop = HopTiming::start("GET", "https://example.com/");
        hop.redirect_index = 1;
        hop.redirected = true;
        hop.mark_queued();
        std::thread::sleep(Duration::from_millis(2));
        hop.mark_dns_done();
        std::thread::sleep(Duration::from_millis(2));
        hop.mark_connected();
        hop.mark_tls_done();
        std::thread::sleep(Duration::from_millis(2));
        hop.mark_first_byte(None);
        std::thread::sleep(Duration::from_millis(2));
        hop.mark_headers();
        std::thread::sleep(Duration::from_millis(2));
        hop.mark_body_done();
        hop.finish(200, false);

        assert!(hop.t_dns() >= Duration::from_millis(1));
        assert!(hop.t_tcp() >= Duration::from_millis(1));
        assert!(hop.t_connect() >= hop.t_dns() + hop.t_tcp());
        assert!(hop.t_first_byte() >= Duration::from_millis(1));
        assert!(hop.t_headers() >= Duration::from_millis(1));
        assert!(hop.t_transfer() >= Duration::from_millis(1));
        let sum = hop.t_queued()
            + hop.t_connect()
            + hop.t_tls()
            + hop.t_first_byte()
            + hop.t_headers()
            + hop.t_transfer()
            + hop.t_post();
        assert!(sum <= hop.t_total() + Duration::from_millis(1));
        let t = RequestTiming::from_hop(&hop);
        assert_eq!(t.redirect_index, 1);
        assert!(t.redirected);
        assert!(t.t_dns_ms > 0.0 && t.t_tcp_ms > 0.0);
        assert!(t.t_headers_ms > 0.0 && t.t_transfer_ms > 0.0);
    }

    #[test]
    fn w378a_pooled_hop_zeroes_setup_and_reports_reuse() {
        let mut hop = HopTiming::start("GET", "https://example.com/");
        hop.mark_queued();
        hop.mark_pooled();
        hop.mark_first_byte(None);
        hop.finish(200, false);
        assert!(hop.pooled);
        assert_eq!(hop.t_connect(), Duration::ZERO);
        assert_eq!(hop.t_dns(), Duration::ZERO);
        assert_eq!(hop.t_tcp(), Duration::ZERO);
        assert_eq!(hop.t_tls(), Duration::ZERO);
    }
}