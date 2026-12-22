//! KYVELIX-W418A: persistent HTTP/3 session pool.
//!
//! Before W418A every `Alt-Svc` upgrade built a fresh tokio runtime, a fresh
//! UDP endpoint, a fresh QUIC handshake and a fresh H3 control stream, on a
//! brand-new thread, and tore all of it down after one request. That made a
//! warm H3 hop pay a full handshake (and ~0.5-0.9 s of server-uni-stream
//! timeouts) on every request, so it could never beat a pooled h2 socket.
//!
//! This module keeps ONE worker thread per `(identity-scope, host, port, addr)`
//! holding:
//!
//! * a tokio current-thread runtime,
//! * one `QuicTransportImpl` (the UDP endpoint),
//! * one live `quinn::Connection` with the H3 control stream and a background
//!   drainer for the server's unidirectional streams.
//!
//! Requests arrive on a channel and run concurrently as separate H3 request
//! streams on that connection. We advertise `SETTINGS_QPACK_MAX_TABLE_CAPACITY
//! = 0` (Chrome parity), so the peer's dynamic table is empty and every
//! response header block decodes with a stateless static-table decoder — no
//! shared QPACK state is needed across streams.
//!
//! Isolation: the registry key is `(persona_profile, identity)` (the W390A /
//! W401A partition); callers with the un-named `default` identity get a
//! private pool instead of the process-wide one, mirroring W401A.
//!
//! Failure: a worker whose connection dies reconnects on the next request; a
//! worker that stops answering is abandoned by the caller's hard deadline and
//! removed from the registry, so a wedged BoringSSL poll cannot poison later
//! requests. The caller then falls back to TCP and puts the origin's Alt-Svc
//! on cooldown.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use tokio::sync::mpsc::UnboundedSender;
use std::time::{Duration, Instant};

use quinn::Connection;
use tokio::time::timeout;

use crate::error::NetError;
use crate::h1::Response;
use crate::h3::client::{to_h1_response, H3Outcome};
use crate::h3::qpack::{QpackDecoder, QpackEncoder};
use crate::h3::quic::{QuicConfig, QuicTransport, QuicTransportImpl};
use crate::h3::session::{H3Frame, H3Request, H3Response, H3StreamType, Settings};

/// Hard cap on a buffered H3 response body (same as the one-shot path).
const MAX_H3_BODY: usize = 64 * 1024 * 1024;

/// KYVELIX-W502A: cache the trace env flag once (was `env::var_os` per stage).
fn trace_enabled() -> bool {
    crate::envcfg::env().h3_trace
}

fn trace(stage: &str) {
    if trace_enabled() {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        let t0 = START.get_or_init(std::time::Instant::now);
        eprintln!("[h3pool {:>7.1}ms] {stage}", t0.elapsed().as_secs_f64() * 1e3);
    }
}

/// Idle lifetime of a worker thread + its QUIC connection.
/// KYVELIX-W475A: 45 s -> 20 s. A worker pins a tokio runtime, a quinn
/// endpoint/UDP socket and a live QUIC connection; 20 s still covers a page's
/// warm H3 reuse while releasing that footprint sooner after the page ends.
const WORKER_IDLE: Duration = Duration::from_secs(20);

/// KYVELIX-W569A: one-shot reply cell shared by a worker and its `H3Pending`.
/// Supports sync bounded wait (condvar), non-blocking poll, and a real
/// async wait via `Waker` — no `spawn_blocking` thread per wait.
struct ReplyCell {
    inner: Mutex<ReplyInner>,
    cv: Condvar,
}

struct ReplyInner {
    result: Option<Result<H3Outcome, NetError>>,
    /// Sender dropped without a reply.
    closed: bool,
    /// The single result has already been taken by the receiver.
    consumed: bool,
    waker: Option<Waker>,
}

fn reply_channel() -> (ReplySender, ReplyReceiver) {
    let cell = Arc::new(ReplyCell {
        inner: Mutex::new(ReplyInner {
            result: None,
            closed: false,
            consumed: false,
            waker: None,
        }),
        cv: Condvar::new(),
    });
    (
        ReplySender(Some(cell.clone())),
        ReplyReceiver(cell),
    )
}

struct ReplySender(Option<Arc<ReplyCell>>);

impl ReplySender {
    fn send(mut self, result: Result<H3Outcome, NetError>) {
        let Some(cell) = self.0.take() else { return };
        let waker = {
            let mut g = cell.inner.lock().unwrap_or_else(|p| p.into_inner());
            if g.consumed || g.closed {
                g.waker.take()
            } else if g.result.is_none() {
                g.result = Some(result);
                g.waker.take()
            } else {
                None
            }
        };
        cell.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl Drop for ReplySender {
    fn drop(&mut self) {
        let Some(cell) = self.0.take() else { return };
        let waker = {
            let mut g = cell.inner.lock().unwrap_or_else(|p| p.into_inner());
            if g.result.is_none() {
                g.closed = true;
            }
            g.waker.take()
        };
        cell.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

struct ReplyReceiver(Arc<ReplyCell>);

impl ReplyReceiver {
    /// Non-blocking take: `Some(result)` if replied/closed, `None` if pending.
    fn try_take(&self) -> Option<Result<H3Outcome, NetError>> {
        let mut g = self.0.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = g.result.take() {
            g.consumed = true;
            return Some(r);
        }
        if g.closed || g.consumed {
            return Some(Err(NetError::Quic("H3 worker channel closed".into())));
        }
        None
    }

    /// Bounded sync wait (condvar): `None` on timeout.
    fn wait_timeout(&self, timeout: Duration) -> Option<Result<H3Outcome, NetError>> {
        let deadline = Instant::now() + timeout;
        let mut g = self.0.inner.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(r) = g.result.take() {
                g.consumed = true;
                return Some(r);
            }
            if g.closed || g.consumed {
                return Some(Err(NetError::Quic("H3 worker channel closed".into())));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (next, _) = self
                .0
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(|p| p.into_inner());
            g = next;
        }
    }
}

/// KYVELIX-W569A: waker-driven wait future for `H3Pending::wait_async`.
struct WaitReplyFuture {
    cell: Arc<ReplyCell>,
}

impl Future for WaitReplyFuture {
    type Output = Option<Result<H3Outcome, NetError>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut g = self.cell.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = g.result.take() {
            g.consumed = true;
            return Poll::Ready(Some(r));
        }
        if g.closed || g.consumed {
            return Poll::Ready(Some(Err(NetError::Quic(
                "H3 worker channel closed".into(),
            ))));
        }
        match &g.waker {
            Some(w) if w.will_wake(cx.waker()) => {}
            _ => g.waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl Drop for WaitReplyFuture {
    fn drop(&mut self) {
        let mut g = self.cell.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.waker = None;
    }
}

/// One request handed to a worker.
struct Job {
    req: H3Request,
    reply: ReplySender,
    /// KYVELIX-W497A: 0-RTT rejection retries (at most one).
    retries: u8,
}

/// Only GET/HEAD may ride 0-RTT early data (idempotent, replay-safe).
fn is_idempotent_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

/// Whether a request failed because the server rejected 0-RTT early data.
fn is_zero_rtt_rejected(result: &Result<H3Outcome, NetError>) -> bool {
    matches!(result, Err(NetError::Quic(msg)) if msg.contains("0-RTT rejected"))
}

/// Per-identity-scope registry of persistent H3 workers.
pub struct H3Pool {
    workers: Mutex<HashMap<String, UnboundedSender<Job>>>,
}

impl Default for H3Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl H3Pool {
    pub fn new() -> Self {
        Self {
            workers: Mutex::new(HashMap::new()),
        }
    }

    /// KYVELIX-W519A: submit one H3 request WITHOUT waiting for the reply.
    /// The caller can submit several requests (e.g. a `fetch_many` group) and
    /// then [`H3Pool::wait`] each pending handle, overlapping their QUIC
    /// exchanges on the worker's connection instead of serializing them.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        quic: &QuicConfig,
        addr: SocketAddr,
        host: &str,
        port: u16,
        req: H3Request,
        connect_budget: Duration,
        io_timeout: Duration,
        budget: Duration,
    ) -> Result<H3Pending, NetError> {
        let key = format!("{host}:{port}@{addr}");
        let (tx, rx) = reply_channel();
        let mut job = Job {
            req,
            reply: tx,
            retries: 0,
        };

        // Get-or-spawn under the registry lock, retrying once if a worker
        // exited between lookup and send (idle timeout).
        for attempt in 0..2 {
            let sender = {
                let mut map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
                // KYVELIX-W475A: drop senders whose idle worker already exited.
                if map.len() > 64 {
                    map.retain(|_, tx| !tx.is_closed());
                }
                if let Some(tx) = map.get(&key) {
                    tx.clone()
                } else {
                    let (job_tx, job_rx) = tokio::sync::mpsc::unbounded_channel();
                    spawn_worker(
                        job_rx,
                        quic.clone(),
                        addr,
                        host.to_string(),
                        port,
                        connect_budget,
                        io_timeout,
                    )?;
                    map.insert(key.clone(), job_tx.clone());
                    job_tx
                }
            };
            match sender.send(job) {
                Ok(()) => break,
                Err(tokio::sync::mpsc::error::SendError(returned)) => {
                    job = returned;
                    let mut map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
                    map.remove(&key);
                    if attempt == 1 {
                        return Err(NetError::Quic("H3 worker channel closed".into()));
                    }
                }
            }
        }

        Ok(H3Pending {
            receiver: rx,
            key,
            host: host.to_string(),
            port,
            budget,
            deadline: Instant::now() + budget,
        })
    }

    /// Wait for a handle returned by [`H3Pool::submit`], enforcing its hard
    /// wall-clock deadline. On timeout the worker is abandoned (a wedged
    /// crypto poll cannot be interrupted) and removed from the registry.
    pub fn wait(&self, mut pending: H3Pending) -> Result<H3Outcome, NetError> {
        let left = pending.remaining();
        match pending.wait_timeout(left) {
            Some(result) => result,
            None => {
                let mut map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
                map.remove(&pending.key);
                Err(NetError::Quic(format!(
                    "H3 attempt to {}:{} exceeded its hard deadline ({:?}) — \
                     falling back to TCP",
                    pending.host, pending.port, pending.budget
                )))
            }
        }
    }

    /// KYVELIX-W534A: wait at most `timeout` for a submitted request. Returns
    /// `None` on timeout (the worker is abandoned and removed from the
    /// registry, exactly like [`H3Pool::wait`]'s hard deadline) so a caller
    /// can fall back to TCP without blocking for the full request budget.
    pub fn wait_timeout(
        &self,
        mut pending: H3Pending,
        timeout: Duration,
    ) -> Option<Result<H3Outcome, NetError>> {
        match pending.wait_timeout(timeout) {
            Some(result) => Some(result),
            None => {
                let mut map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
                map.remove(&pending.key);
                None
            }
        }
    }

    /// Run one H3 request, reusing the worker/connection for `(host, port, addr)`
    /// if one is alive. `budget` is the caller's hard wall-clock deadline for
    /// the whole attempt (worker queue wait + connect + exchange).
    #[allow(clippy::too_many_arguments)]
    pub fn fetch(
        &self,
        quic: &QuicConfig,
        addr: SocketAddr,
        host: &str,
        port: u16,
        req: H3Request,
        connect_budget: Duration,
        io_timeout: Duration,
        budget: Duration,
    ) -> Result<H3Outcome, NetError> {
        let pending = self.submit(
            quic,
            addr,
            host,
            port,
            req,
            connect_budget,
            io_timeout,
            budget,
        )?;
        self.wait(pending)
    }
}

/// KYVELIX-W519A: a submitted H3 request awaiting its reply.
pub struct H3Pending {
    receiver: ReplyReceiver,
    key: String,
    host: String,
    port: u16,
    budget: Duration,
    deadline: Instant,
}

impl H3Pending {
    /// KYVELIX-W534A: non-blocking poll. `Some` once the worker replied (or
    /// the worker channel closed); `None` while the request is still in
    /// flight. Never blocks the caller thread.
    pub fn try_wait(&mut self) -> Option<Result<H3Outcome, NetError>> {
        self.receiver.try_take()
    }

    /// KYVELIX-W534A: bounded wait. Returns `None` if no reply arrived within
    /// `timeout` (capped by this handle's own hard deadline). The worker is
    /// left running; the caller decides whether to abandon it.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<Result<H3Outcome, NetError>> {
        let left = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(timeout);
        self.receiver.wait_timeout(left)
    }

    /// KYVELIX-W569A: async wait with timeout, woken directly by the worker's
    /// reply (no `spawn_blocking` thread). On a tokio runtime the wait is a
    /// timer + waker future; outside a runtime it falls back to the bounded
    /// sync condvar wait. The handle's hard deadline still caps `timeout`.
    pub async fn wait_async(self, timeout: Duration) -> Option<Result<H3Outcome, NetError>> {
        if tokio::runtime::Handle::try_current().is_ok() {
            if let Some(r) = self.receiver.try_take() {
                return Some(r);
            }
            let left = self.remaining().min(timeout);
            if left.is_zero() {
                return None;
            }
            let wait = WaitReplyFuture {
                cell: self.receiver.0.clone(),
            };
            match tokio::time::timeout(left, wait).await {
                Ok(result) => result,
                Err(_) => None,
            }
        } else {
            let left = self.remaining().min(timeout);
            self.receiver.wait_timeout(left)
        }
    }

    /// Time left before this handle's hard deadline.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Absolute hard deadline for this handle.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
}

/// Scope key `(persona_profile, identity)` — identical to W390A/W401A.
fn scope_key(profile: &str, identity: &str) -> String {
    format!("{profile}\u{1f}{identity}")
}

/// KYVELIX-W502A: cap on live per-identity H3 pools (LRU eviction). Each
/// scope can pin worker threads, so this is tighter than the DNS/pool caps.
const MAX_H3_SCOPES: usize = 128;

static POOLS: OnceLock<Mutex<crate::scope_map::ScopeMap<Arc<H3Pool>>>> = OnceLock::new();

/// KYVELIX-W497A: drop every live H3 worker in one `(profile, identity)`
/// scope (diagnostics / benchmarks that need a fresh QUIC connection while
/// keeping the harvested session tickets). Workers exit and close their
/// connections when their channel sender is dropped.
pub fn clear_scope(profile: &str, identity: &str) {
    let key = scope_key(profile, identity);
    let map = POOLS.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_H3_SCOPES)));
    let map = map.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(pool) = map.get(&key) {
        pool.workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

/// The process-wide H3 pool for one `(profile, identity)` scope.
pub(crate) fn pool_for(profile: &str, identity: &str) -> Arc<H3Pool> {
    let key = scope_key(profile, identity);
    let map = POOLS.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_H3_SCOPES)));
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.get_or_insert_with(key, || Arc::new(H3Pool::new()))
}

fn spawn_worker(
    rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
    quic: QuicConfig,
    addr: SocketAddr,
    host: String,
    port: u16,
    connect_budget: Duration,
    io_timeout: Duration,
) -> Result<(), NetError> {
    let thread_host = host.clone();
    std::thread::Builder::new()
        .name(format!("kyvelix-h3/{thread_host}"))
        // KYVELIX-W475A: 512 KiB stack (default 2 MiB) — the worker runs a
        // current-thread tokio runtime + quinn poll loop, no deep recursion.
        .stack_size(512 * 1024)
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            runtime.block_on(worker_loop(
                rx,
                quic,
                addr,
                host,
                port,
                connect_budget,
                io_timeout,
            ));
        })
        .map_err(|e| NetError::Quic(format!("H3 thread spawn: {e}")))?;
    Ok(())
}

async fn worker_loop(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
    quic: QuicConfig,
    addr: SocketAddr,
    host: String,
    port: u16,
    connect_budget: Duration,
    io_timeout: Duration,
) {
    let mut transport: Option<QuicTransportImpl> = None;
    let mut conn: Option<Connection> = None;
    // The client control stream must stay open for the connection's lifetime;
    // dropping a quinn SendStream resets it.
    let mut _control: Vec<quinn::SendStream> = Vec::new();
    let mut uni_task: Option<tokio::task::JoinHandle<()>> = None;
    // KYVELIX-W497A: whether the current connection was opened with 0-RTT
    // (so a "0-RTT rejected" request error is retried on a fresh 1-RTT conn).
    let mut conn_was_0rtt = false;
    // Retry queue for 0-RTT-rejected requests (kept separate from `rx` so the
    // worker can pick them up without blocking the caller's channel).
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel::<Job>();

    loop {
        let job = tokio::select! {
            biased;
            Some(j) = retry_rx.recv() => j,
            r = timeout(WORKER_IDLE, rx.recv()) => match r {
                Ok(Some(j)) => j,
                _ => break,
            },
        };

        let need_new = match &conn {
            Some(c) => c.close_reason().is_some(),
            None => true,
        };
        if trace_enabled() {
            trace(&format!("job host={host} need_new={need_new}"));
        }
        if need_new {
            if let Some(t) = uni_task.take() {
                t.abort();
            }
            _control.clear();
            conn = None;
            conn_was_0rtt = false;
            if transport.is_none() {
                match QuicTransportImpl::new(quic.clone()) {
                    Ok(t) => transport = Some(t),
                    Err(e) => {
                        let _ = job.reply.send(Err(e));
                        continue;
                    }
                }
            }
            let t = transport.as_ref().unwrap();
            trace("connect start");
            // KYVELIX-W497A: 0-RTT only for idempotent GET/HEAD; the crypto
            // layer additionally suppresses it when the kill switch is off or
            // the partition is in a post-rejection cooldown.
            let allow_0rtt = is_idempotent_method(&job.req.method) && {
                #[cfg(feature = "m4-tls")]
                {
                    crate::h3::resume::early_data_enabled()
                }
                #[cfg(not(feature = "m4-tls"))]
                {
                    false
                }
            };
            match connect_and_open(t, addr, &host, port, connect_budget, allow_0rtt).await {
                Ok((c, streams, is_0rtt)) => {
                    trace("connect done");
                    uni_task = Some(tokio::spawn(drain_server_uni(c.clone())));
                    conn = Some(c);
                    _control = streams;
                    conn_was_0rtt = is_0rtt;
                }
                Err(e) => {
                    let _ = job.reply.send(Err(e));
                    continue;
                }
            }
        }

        let c = conn.clone().unwrap();
        let local_udp = transport.as_ref().and_then(|t| t.endpoint().local_addr().ok());
        let reply = job.reply;
        let req = job.req;
        let retries = job.retries;
        let was_0rtt = conn_was_0rtt;
        let retry_tx = retry_tx.clone();
        tokio::spawn(async move {
            trace("request start");
            let result = request_on_conn(&c, &req, io_timeout, local_udp).await;
            if trace_enabled() {
                trace(&format!("request done ok={}", result.is_ok()));
            }
            if was_0rtt && retries == 0 && is_zero_rtt_rejected(&result) {
                // Server declined 0-RTT: close this connection and re-queue
                // the request; the crypto layer already recorded the 60 s
                // cooldown, so the retry is a 1-RTT resumed/full handshake.
                c.close(0u32.into(), b"0rtt rejected");
                let _ = retry_tx.send(Job {
                    req,
                    reply,
                    retries: retries + 1,
                });
            } else {
                let _ = reply.send(result);
            }
        });
        // Give the request task a chance to start (and the idle loop a tick).
        tokio::task::yield_now().await;
    }

    if let Some(t) = uni_task.take() {
        t.abort();
    }
    if let Some(c) = conn {
        c.close(0u32.into(), b"done");
    }
}

async fn connect_and_open(
    transport: &QuicTransportImpl,
    addr: SocketAddr,
    host: &str,
    port: u16,
    connect_budget: Duration,
    allow_0rtt: bool,
) -> Result<(Connection, Vec<quinn::SendStream>, bool), NetError> {
    let connecting = transport
        .connect_with_0rtt(addr, host, port, allow_0rtt)
        .map_err(|e| NetError::Quic(format!("H3 connect {host}@{addr}: {e}")))?;
    // KYVELIX-W497A: when the crypto layer offered 0-RTT, take the early
    // connection so the H3 control streams + request ride the first flight.
    let (conn, is_0rtt) = if allow_0rtt {
        match connecting.into_0rtt() {
            Ok((conn, _accepted)) => (conn, true),
            Err(connecting) => {
                let conn = match timeout(connect_budget, connecting).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        return Err(NetError::Quic(format!(
                            "H3 handshake {host}@{addr} failed: {e}"
                        )));
                    }
                    Err(_) => {
                        return Err(NetError::Quic(format!(
                            "H3 handshake {host}@{addr} timed out after {connect_budget:?}"
                        )));
                    }
                };
                (conn, false)
            }
        }
    } else {
        let conn = match timeout(connect_budget, connecting).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return Err(NetError::Quic(format!(
                    "H3 handshake {host}@{addr} failed: {e}"
                )));
            }
            Err(_) => {
                return Err(NetError::Quic(format!(
                    "H3 handshake {host}@{addr} timed out after {connect_budget:?}"
                )));
            }
        };
        (conn, false)
    };

    // ALPN must be h3. A 0-RTT connection has not completed its handshake yet
    // (BoringSSL predicts ALPN from the resumed session), so only enforce the
    // check when the handshake data is already available.
    let negotiated: Option<Vec<u8>> = conn.handshake_data().and_then(|d| {
        #[cfg(feature = "quinn-glue")]
        {
            d.downcast_ref::<crate::h3::bsl_session::HandshakeData>()
                .and_then(|h| h.protocol.clone())
        }
        #[cfg(not(feature = "quinn-glue"))]
        {
            d.downcast_ref::<quinn::crypto::rustls::HandshakeData>()
                .and_then(|h| h.protocol.clone())
        }
    });
    if let Some(proto) = negotiated.as_deref() {
        if proto != b"h3".as_slice() {
            conn.close(0u32.into(), b"not h3");
            return Err(NetError::Quic(format!(
                "QUIC connection to {host} negotiated {:?}, not h3",
                negotiated.map(|p| String::from_utf8_lossy(&p).into_owned())
            )));
        }
    } else if !is_0rtt {
        conn.close(0u32.into(), b"not h3");
        return Err(NetError::Quic(format!(
            "QUIC connection to {host} negotiated no ALPN, not h3"
        )));
    }

    // Client control stream + SETTINGS (kept open, never finished).
    let mut ctrl = timeout(connect_budget, conn.open_uni())
        .await
        .map_err(|_| NetError::Quic("H3 control stream open timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 open_uni: {e}")))?;
    let mut ctrl_buf = vec![H3StreamType::Control as u8];
    H3Frame::Settings {
        settings: Settings::chrome_defaults().to_settings_vec(),
    }
    .encode(&mut ctrl_buf);
    timeout(connect_budget, ctrl.write_all(&ctrl_buf))
        .await
        .map_err(|_| NetError::Quic("H3 control stream write timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 control stream write: {e}")))?;

    // QPACK encoder (0x02) and decoder (0x03) streams, kept open like Chrome.
    let mut streams = vec![ctrl];
    for ty in [0x02u8, 0x03u8] {
        if let Ok(Ok(mut s)) = timeout(connect_budget, conn.open_uni()).await {
            if timeout(connect_budget, s.write_all(&[ty])).await.is_ok() {
                streams.push(s);
            }
        }
    }
    Ok((conn, streams, is_0rtt))
}

/// Drain every server-initiated unidirectional stream (control, QPACK
/// encoder/decoder, push, GREASE) until the connection closes. We advertise a
/// zero-size QPACK dynamic table, so nothing on these streams is needed to
/// decode responses — draining keeps flow control open and avoids the old
/// 500 ms per-stream accept timeouts.
async fn drain_server_uni(conn: Connection) {
    loop {
        let Ok(mut uni) = conn.accept_uni().await else {
            return;
        };
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(Some(_)) = uni.read(&mut chunk).await {}
        });
    }
}

async fn request_on_conn(
    conn: &Connection,
    req: &H3Request,
    io_timeout: Duration,
    local_udp: Option<SocketAddr>,
) -> Result<H3Outcome, NetError> {
    let (mut send, mut recv) = timeout(io_timeout, conn.open_bi())
        .await
        .map_err(|_| NetError::Quic("H3 request stream open timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 open_bi: {e}")))?;

    let mut encoder = QpackEncoder::new(0);
    let header_block = req
        .build_header_block(&mut encoder)
        .map_err(|e| NetError::MalformedHttp(format!("H3 QPACK encode: {e}")))?;
    let mut frame = Vec::new();
    H3Frame::Headers {
        header_block,
        fin: req.body.is_empty(),
    }
    .encode(&mut frame);
    timeout(io_timeout, send.write_all(&frame))
        .await
        .map_err(|_| NetError::Quic("H3 request write timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 request write: {e}")))?;
    if !req.body.is_empty() {
        // KYVELIX-W519A: write the DATA frame header + shared body slice
        // directly (no body clone, no intermediate frame buffer copy).
        let mut hdr = Vec::with_capacity(16);
        crate::h3::session::encode_data_header(req.body.len(), &mut hdr);
        timeout(io_timeout, send.write_all(&hdr))
            .await
            .map_err(|_| NetError::Quic("H3 request body write timed out".into()))?
            .map_err(|e| NetError::Quic(format!("H3 request body write: {e}")))?;
        timeout(io_timeout, send.write_all(&req.body))
            .await
            .map_err(|_| NetError::Quic("H3 request body write timed out".into()))?
            .map_err(|e| NetError::Quic(format!("H3 request body write: {e}")))?;
    }
    send.finish()
        .map_err(|e| NetError::Quic(format!("H3 request finish: {e}")))?;

    let raw = timeout(io_timeout, recv.read_to_end(MAX_H3_BODY))
        .await
        .map_err(|_| NetError::Quic(format!("H3 response timed out after {io_timeout:?}")))?
        .map_err(|e| NetError::Quic(format!("H3 response read: {e}")))?;

    // Our SETTINGS advertise QPACK dynamic table capacity 0, so the peer uses
    // only the static table / literals: a fresh decoder per response suffices.
    let mut decoder = QpackDecoder::new(0);
    let mut status = 0u16;
    let mut headers = Vec::new();
    let mut body = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let (frame, used) = H3Frame::decode(&raw[pos..])
            .map_err(|e| NetError::MalformedHttp(format!("H3 response frame: {e}")))?;
        pos += used;
        match frame {
            H3Frame::Headers { header_block, .. } => {
                let (decoded, blocked) = decoder
                    .decode_header_block(&header_block, 0)
                    .map_err(|e| NetError::MalformedHttp(format!("H3 QPACK decode: {e}")))?;
                if let Some(ric) = blocked {
                    return Err(NetError::MalformedHttp(format!(
                        "H3 response headers blocked on Required Insert Count {ric}"
                    )));
                }
                for (name, value) in decoded {
                    if name == ":status" {
                        status = value.parse::<u16>().map_err(|_| {
                            NetError::MalformedHttp(format!("bad H3 :status {value:?}"))
                        })?;
                    } else {
                        headers.push((name, value));
                    }
                }
            }
            H3Frame::Data { data, .. } => body.extend_from_slice(&data),
            _ => {}
        }
    }

    let stats = conn.stats();
    let response: Response = to_h1_response(H3Response {
        status,
        headers,
        body,
        trailers: None,
    });
    Ok(H3Outcome {
        response,
        alpn: Some("h3".into()),
        local_udp,
        remote_udp: Some(conn.remote_address()),
        rtt: Some(stats.path.rtt),
        cwnd: Some(stats.path.cwnd),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_for(key: &str, budget: Duration) -> (ReplySender, H3Pending) {
        let (tx, rx) = reply_channel();
        (
            tx,
            H3Pending {
                receiver: rx,
                key: key.into(),
                host: "h".into(),
                port: 443,
                budget,
                deadline: Instant::now() + budget,
            },
        )
    }

    #[test]
    fn w502a_scope_map_is_bounded() {
        let profile = "w502a-h3-cap-profile";
        let first = pool_for(profile, "cap-id-0");
        for i in 1..(MAX_H3_SCOPES + 20) {
            let _ = pool_for(profile, &format!("cap-id-{i}"));
        }
        let map = POOLS.get().expect("pools");
        let map = map.lock().unwrap_or_else(|p| p.into_inner());
        assert!(map.len() <= MAX_H3_SCOPES, "h3 scope map bounded: {}", map.len());
        drop(map);
        let again = pool_for(profile, "cap-id-0");
        assert!(!Arc::ptr_eq(&first, &again), "evicted h3 scope recreated");
    }

    #[test]
    fn w534a_pending_try_wait_is_non_blocking_and_wait_timeout_is_bounded() {
        let (tx, mut pending) = pending_for("w534a-k", Duration::from_secs(30));
        let t0 = Instant::now();
        assert!(pending.try_wait().is_none(), "no reply yet");
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "try_wait must not block the caller thread: {:?}",
            t0.elapsed()
        );
        // wait_timeout honours the requested bound, not the 30 s deadline.
        let t0 = Instant::now();
        assert!(pending.wait_timeout(Duration::from_millis(20)).is_none());
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(15) && elapsed < Duration::from_millis(500),
            "bounded wait_timeout: {elapsed:?}"
        );
        drop(tx);

        // A reply already queued is observed by try_wait without blocking.
        let (tx2, mut pending2) = pending_for("w534a-k2", Duration::from_secs(1));
        tx2.send(Err(NetError::Quic("boom".into())));
        assert!(matches!(pending2.try_wait(), Some(Err(NetError::Quic(_)))));
    }

    #[test]
    fn w534a_pending_wait_async_is_bounded() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (tx, pending) = pending_for("w534a-async", Duration::from_secs(30));
        let t0 = Instant::now();
        let res = rt.block_on(pending.wait_async(Duration::from_millis(20)));
        assert!(res.is_none());
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(15) && elapsed < Duration::from_millis(500),
            "async bounded wait: {elapsed:?}"
        );
        drop(tx);
    }

    fn threads_now() -> usize {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Threads:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(0)
    }

    #[test]
    fn w569a_wait_async_does_not_spawn_blocking_threads() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let before = threads_now();
        let (peak, timed_out) = rt.block_on(async move {
            let mut senders = Vec::new();
            let mut handles = Vec::new();
            for i in 0..16 {
                let (tx, pending) = pending_for(&format!("w569a-nb-{i}"), Duration::from_secs(5));
                senders.push(tx);
                handles.push(tokio::spawn(async move {
                    pending.wait_async(Duration::from_millis(60)).await.is_none()
                }));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            let peak = threads_now();
            let mut all = true;
            for h in handles {
                all &= h.await.expect("join");
            }
            (peak, all)
        });
        assert!(timed_out, "all waits time out cleanly");
        assert!(
            peak <= before + 1,
            "wait_async must not spawn blocking-pool threads: before={before} peak={peak}"
        );
    }

    #[test]
    fn w569a_wait_async_wakes_on_reply() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (tx, pending) = pending_for("w569a-wake", Duration::from_secs(5));
        rt.block_on(async {
            let h = tokio::spawn(async move { pending.wait_async(Duration::from_secs(2)).await });
            tokio::time::sleep(Duration::from_millis(10)).await;
            let t0 = Instant::now();
            tx.send(Err(NetError::Quic("w569a-wake".into())));
            let res = h.await.expect("join");
            let elapsed = t0.elapsed();
            assert!(matches!(res, Some(Err(NetError::Quic(_)))), "got reply");
            assert!(
                elapsed < Duration::from_millis(200),
                "reply wake should be prompt: {elapsed:?}"
            );
        });
    }

    #[test]
    fn w569a_wait_async_immediate_reply_does_not_wait_for_timeout() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (tx, pending) = pending_for("w569a-immediate", Duration::from_secs(5));
        tx.send(Err(NetError::Quic("ready".into())));
        let t0 = Instant::now();
        let res = rt.block_on(pending.wait_async(Duration::from_secs(2)));
        assert!(matches!(res, Some(Err(NetError::Quic(_)))));
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "already-queued reply must not wait: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn w569a_wait_async_honours_handle_deadline_cap() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (tx, pending) = pending_for("w569a-deadline", Duration::from_millis(25));
        let t0 = Instant::now();
        let res = rt.block_on(pending.wait_async(Duration::from_secs(5)));
        let elapsed = t0.elapsed();
        assert!(res.is_none());
        assert!(
            elapsed >= Duration::from_millis(15) && elapsed < Duration::from_millis(500),
            "handle deadline must cap async wait: {elapsed:?}"
        );
        drop(tx);
    }

    #[test]
    fn w569a_wait_async_disconnected_returns_error() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (tx, pending) = pending_for("w569a-drop", Duration::from_secs(5));
        drop(tx);
        let t0 = Instant::now();
        let res = rt.block_on(pending.wait_async(Duration::from_secs(2)));
        assert!(matches!(res, Some(Err(NetError::Quic(_)))));
        assert!(t0.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn w569a_reply_cell_is_one_shot() {
        let (tx, mut pending) = pending_for("w569a-oneshot", Duration::from_secs(1));
        tx.send(Err(NetError::Quic("first".into())));
        assert!(matches!(pending.try_wait(), Some(Err(NetError::Quic(_)))));
        assert!(
            matches!(pending.try_wait(), Some(Err(NetError::Quic(_)))),
            "second poll reports closed after consumption"
        );
        // Reply delivered while a sync wait is blocked wakes it promptly.
        let (tx2, mut pending2) = pending_for("w569a-sync", Duration::from_secs(1));
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            tx2.send(Err(NetError::Quic("sync".into())));
        });
        let t0 = Instant::now();
        let res = pending2.wait_timeout(Duration::from_millis(500));
        assert!(matches!(res, Some(Err(NetError::Quic(_)))));
        assert!(t0.elapsed() >= Duration::from_millis(3));
        assert!(t0.elapsed() < Duration::from_millis(200));
        t.join().unwrap();
    }

    #[test]
    fn w569a_wait_async_without_runtime_falls_back_to_bounded_sync() {
        use std::task::{Context, Poll, Waker};
        let (tx, pending) = pending_for("w569a-nort", Duration::from_secs(1));
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            tx.send(Err(NetError::Quic("sync".into())));
        });
        let mut fut = Box::pin(pending.wait_async(Duration::from_millis(500)));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let t0 = Instant::now();
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Some(Err(NetError::Quic(_)))) => {}
            other => panic!("expected ready quic error, got {:?}", other.is_ready()),
        }
        assert!(t0.elapsed() >= Duration::from_millis(3));
        assert!(t0.elapsed() < Duration::from_millis(200));
        t.join().unwrap();
    }

    /// KYVELIX-W569A: measurement harness (run with `--ignored --nocapture`).
    /// Reports OS thread count / RSS while 24 concurrent `wait_async` waits are
    /// outstanding, bounded timeout latency, and reply wake latency.
    #[test]
    #[ignore]
    fn w569a_wait_async_metrics() {
        fn proc_threads() -> usize {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("Threads:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse().ok())
                })
                .unwrap_or(0)
        }
        fn proc_rss_kb() -> usize {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("VmRSS:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse().ok())
                })
                .unwrap_or(0)
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let base_threads = proc_threads();
        let base_rss = proc_rss_kb();

        // 24 concurrent waits, 120 ms each, no reply -> measures blocking
        // pool thread usage (before) vs waker-only waits (after).
        let peak = rt.block_on(async {
            let mut senders = Vec::new();
            let mut handles = Vec::new();
            for i in 0..24 {
                let (tx, pending) = pending_for(&format!("w569a-m-{i}"), Duration::from_secs(5));
                senders.push(tx);
                handles.push(tokio::spawn(async move {
                    let t0 = Instant::now();
                    let res = pending.wait_async(Duration::from_millis(120)).await;
                    (res.is_none(), t0.elapsed())
                }));
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
            let peak_threads = proc_threads();
            let peak_rss = proc_rss_kb();
            let mut total = 0.0;
            for h in handles {
                let (timed_out, el) = h.await.expect("join");
                assert!(timed_out);
                total += el.as_secs_f64() * 1e3;
            }
            (peak_threads, peak_rss, total / 24.0)
        });

        // Bounded timeout latency over 5 runs.
        let mut timeouts = Vec::new();
        for i in 0..5 {
            let (tx, pending) = pending_for(&format!("w569a-t-{i}"), Duration::from_secs(5));
            let t0 = Instant::now();
            let res = rt.block_on(pending.wait_async(Duration::from_millis(20)));
            assert!(res.is_none());
            timeouts.push(t0.elapsed().as_secs_f64() * 1e3);
            drop(tx);
        }

        // Reply wake latency: send after 1 ms, measure to waiter completion.
        let mut wakes = Vec::new();
        for i in 0..50 {
            let (tx, pending) = pending_for(&format!("w569a-w-{i}"), Duration::from_secs(5));
            rt.block_on(async {
                let h = tokio::spawn(async move {
                    pending.wait_async(Duration::from_secs(1)).await
                });
                tokio::time::sleep(Duration::from_millis(1)).await;
                let t0 = Instant::now();
                tx.send(Err(NetError::Quic("w569a-wake".into())));
                let _ = h.await.expect("join");
                wakes.push(t0.elapsed().as_secs_f64() * 1e3);
            });
        }
        wakes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        timeouts.sort_by(|a, b| a.partial_cmp(b).unwrap());

        println!(
            "W569A_METRICS base_threads={base_threads} peak_threads={} delta_threads={} \
             base_rss_kb={base_rss} peak_rss_kb={} delta_rss_kb={} \
             wait_avg_ms={:.2} timeout_p50_ms={:.2} timeout_max_ms={:.2} \
             wake_p50_ms={:.3} wake_p95_ms={:.3}",
            peak.0,
            peak.0.saturating_sub(base_threads),
            peak.1,
            peak.1.saturating_sub(base_rss),
            peak.2,
            timeouts[timeouts.len() / 2],
            timeouts[timeouts.len() - 1],
            wakes[wakes.len() / 2],
            wakes[(wakes.len() * 95) / 100],
        );
    }

    #[test]
    fn pools_are_partitioned_by_profile_and_identity() {
        let a = pool_for("Chrome131Win11", "w418a-pool-a");
        let a2 = pool_for("Chrome131Win11", "w418a-pool-a");
        let b = pool_for("Chrome131Win11", "w418a-pool-b");
        let c = pool_for("FirefoxLinux", "w418a-pool-a");
        assert!(Arc::ptr_eq(&a, &a2));
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
    }
}
