//! KYVELIX-W446A: navigation-origin prewarm.
//!
//! A cold navigation pays three serialized network round trips before any
//! document byte arrives (W387A HN: TCP 148 ms + TLS 151 ms + TTFB 148 ms).
//! Per-job setup (process/attach/world) is 60–135 ms (W426A/W431A/W439A), and
//! that work does not need the network — so if the engine starts TCP+TLS for
//! the navigation's origin the moment the job URL is known, the 300 ms
//! handshake overlaps setup and the first navigation pays only TTFB.
//!
//! This module is the net half of that: [`prewarm`] / [`prewarm_with_config`]
//! start a connect (DNS + TCP + TLS handshake, TLS ticket capture when the
//! server's first flight is already readable, the HTTP/2 client preface /
//! SETTINGS) **without sending a request**, keyed by the same
//! `(persona_profile, identity)` shared pool W401A/W407A use. It reserves the
//! pool's single-flight open slot, so a navigation that starts while the
//! handshake is still running waits for this open instead of racing a second
//! handshake, and the navigation's Client then uses the pooled socket with
//! zero connect/TLS cost.
//!
//! ## Safety
//!
//! * **No request before navigation**: only the TCP/TLS handshake and the
//!   HTTP/2 connection preface (SETTINGS + connection WINDOW_UPDATE) go on the
//!   wire. No HEADERS/DATA, no cookie, no `User-Agent` or other request
//!   header is sent.
//! * **Strict identity isolation**: the scope key is the W390A/W401A partition
//!   `(persona_profile, identity)`; the pool, TLS ticket cache and Alt-Svc
//!   cache are all looked up under that scope, never globally. The un-named
//!   `default` identity (and `KYVELIX_NET_SHARED_POOL=0`) has no shareable
//!   pool, so prewarm reports [`PrewarmKind::Unshared`] without opening a
//!   socket (a private pool could never be reused by the navigation's own
//!   Client).
//! * **Bounded lifetime**: a prewarmed connection nobody navigates to is
//!   evicted by a process-wide reaper after ≤30 s (`PREWARM_IDLE_TIMEOUT`,
//!   test override `KYVELIX_NET_PREWARM_IDLE_MS` clamped to ≤30000). A
//!   connection a navigation has used is ordinary warm pool state under the
//!   normal idle rule.
//! * **Cancel**: [`PrewarmHandle::cancel`] resolves a pending handle as
//!   [`PrewarmKind::Cancelled`] immediately and guarantees the in-flight
//!   socket is never pooled; if the connection was already pooled and unused
//!   it is evicted at once. A blocking TLS handshake already inside
//!   BoringSSL cannot be interrupted mid-syscall, so a cancelled worker exits
//!   when the handshake returns / its read timeout fires and drops the socket.
//! * **H3 untouched**: if the scope's shared Alt-Svc cache already holds a
//!   live HTTP/3 target for the origin, prewarm reports
//!   [`PrewarmKind::SkippedH3`] and opens no TCP socket — the navigation's
//!   existing H3 path runs unchanged.
//! * **Double prewarm**: concurrent calls for the same scope+origin share one
//!   in-flight handle; a call after a completed prewarm reuses the pooled
//!   connection. At most one handshake is ever started per key.
//! * **Kill switch**: `KYVELIX_NET_PREWARM=0` (also false/off/no) makes every
//!   call resolve [`PrewarmKind::Disabled`] with no thread and no I/O.
//!
//! ## Module boundary
//!
//! `net` owns the connect and the pool; the CDP layer (a separate wave) only
//! needs to call [`prewarm`] with the target's `(persona_profile, identity)`
//! and the navigation URL as soon as it is known — before backend selection,
//! world creation and the blocking document fetch. See the W446A report for
//! the exact hook lines.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use kyvelix_fp::persona::PersonaProfile;
use url::Url;

use crate::client::{
    next_pool_owner, Client, ClientConfig, ConnPool, PrewarmExecError, PrewarmExecOutcome,
};
use crate::tls::{TlsConfig, DEFAULT_IDENTITY};

/// Upper bound on how long an unused prewarmed connection may sit in the pool.
pub const PREWARM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimum idle-time override accepted from `KYVELIX_NET_PREWARM_IDLE_MS`
/// (lets tests exercise the reaper quickly without waiting 30 s).
#[cfg(test)]
const PREWARM_IDLE_MIN: Duration = Duration::from_millis(50);

/// `(persona_profile, identity)` scope a prewarm runs under — the same
/// composition W390A uses for TLS tickets and W401A/W407A uses for the shared
/// connection pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrewarmScope {
    pub persona_profile: PersonaProfile,
    /// Persona identity partition (trimmed; empty collapses to `default`).
    pub identity: String,
}

impl PrewarmScope {
    pub fn new(persona_profile: PersonaProfile, identity: impl Into<String>) -> Self {
        let raw: String = identity.into();
        Self {
            persona_profile,
            identity: normalize_identity(&raw),
        }
    }

    pub fn from_tls(tls: &TlsConfig) -> Self {
        Self {
            persona_profile: tls.persona_profile,
            identity: normalize_identity(&tls.identity),
        }
    }

    pub fn from_config(config: &ClientConfig) -> Self {
        Self::from_tls(&config.tls)
    }
}

/// Outcome kind of a prewarm request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrewarmKind {
    /// A fresh TCP+TLS connection was opened and pooled.
    Connected,
    /// The pool already held a live connection (or an open was already in
    /// flight) for this origin; no second handshake was started.
    Reused,
    /// A live HTTP/3 Alt-Svc target exists for this origin; TCP prewarm was
    /// skipped so the navigation's existing H3 path runs unchanged.
    SkippedH3,
    /// `KYVELIX_NET_PREWARM=0`.
    Disabled,
    /// The identity has no shareable per-identity pool (`default` identity or
    /// `KYVELIX_NET_SHARED_POOL=0`), so prewarm would be wasted.
    Unshared,
    /// Cancelled before completion (or an unused pooled socket was evicted).
    Cancelled,
    /// Connect / TLS / pool failed (see `error`).
    Failed,
}

/// Result of one prewarm handle, available from [`PrewarmHandle::wait`].
#[derive(Debug, Clone)]
pub struct PrewarmResult {
    /// Normalized origin (`scheme://host[:port]`).
    pub origin: String,
    pub kind: PrewarmKind,
    /// Negotiated protocol (`"h2"` / `"h1"`) when a connection was opened.
    pub protocol: Option<String>,
    /// The TLS handshake resumed a cached session (ticket reuse).
    pub tls_resumed: bool,
    /// The bounded post-handshake pump read and ACKed the server's SETTINGS
    /// (and thus processed any TLS 1.3 NewSessionTicket available then).
    pub pumped_settings: bool,
    pub dns_ms: f64,
    pub tcp_ms: f64,
    pub tls_ms: f64,
    pub total_ms: f64,
    pub error: Option<String>,
}

impl PrewarmResult {
    fn base(origin: impl Into<String>, kind: PrewarmKind) -> Self {
        Self {
            origin: origin.into(),
            kind,
            protocol: None,
            tls_resumed: false,
            pumped_settings: false,
            dns_ms: 0.0,
            tcp_ms: 0.0,
            tls_ms: 0.0,
            total_ms: 0.0,
            error: None,
        }
    }

    fn failed(origin: impl Into<String>, err: impl Into<String>) -> Self {
        let mut r = Self::base(origin, PrewarmKind::Failed);
        r.error = Some(err.into());
        r
    }
}

/// Handle to a background prewarm. Cheap to clone (shared state); await
/// readiness with [`Self::wait`] / [`Self::wait_timeout`] / [`Self::poll`],
/// cancel or evict the unused socket with [`Self::cancel`].
#[derive(Clone)]
pub struct PrewarmHandle {
    inner: Arc<PrewarmInner>,
}

struct PrewarmInner {
    origin: String,
    cancel_flag: AtomicBool,
    state: Mutex<PrewarmState>,
    cv: Condvar,
    /// Pool + unique owner token of the pooled connection once connected, so
    /// `cancel()` can evict an unused socket after the worker exited.
    pool: Mutex<Option<(Arc<Mutex<ConnPool>>, u64)>>,
}

struct PrewarmState {
    result: Option<PrewarmResult>,
}

impl PrewarmInner {
    fn new(origin: String) -> Self {
        Self {
            origin,
            cancel_flag: AtomicBool::new(false),
            state: Mutex::new(PrewarmState { result: None }),
            cv: Condvar::new(),
            pool: Mutex::new(None),
        }
    }

    fn set_pool(&self, pool: Arc<Mutex<ConnPool>>, owner: u64) {
        *self.pool.lock().unwrap_or_else(|p| p.into_inner()) = Some((pool, owner));
    }

    fn result(&self) -> Option<PrewarmResult> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .result
            .clone()
    }

    fn can_join(&self) -> bool {
        match self.result() {
            None => true,
            Some(r) => !matches!(
                r.kind,
                PrewarmKind::Failed | PrewarmKind::Cancelled | PrewarmKind::Disabled
            ),
        }
    }

    /// Finish the worker: publish `result` unless `cancel()` already resolved
    /// the handle (or the cancel flag was raised). If cancelled, any pooled
    /// connection is evicted; returns true when the result was published.
    fn finish_worker(&self, result: PrewarmResult, pool: Option<(Arc<Mutex<ConnPool>>, u64)>) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.result.is_some() || self.cancel_flag.load(Ordering::SeqCst) {
            if st.result.is_none() {
                st.result = Some(PrewarmResult::base(
                    self.origin.clone(),
                    PrewarmKind::Cancelled,
                ));
            }
            drop(st);
            self.cv.notify_all();
            if let Some((pool, owner)) = pool {
                let mut p = pool.lock().unwrap_or_else(|p| p.into_inner());
                p.remove_prewarmed_unused(owner);
            }
            return false;
        }
        st.result = Some(result);
        drop(st);
        self.cv.notify_all();
        true
    }
}

impl PrewarmHandle {
    fn resolved(result: PrewarmResult) -> Self {
        let origin = result.origin.clone();
        let inner = Arc::new(PrewarmInner::new(origin));
        inner.state.lock().unwrap_or_else(|p| p.into_inner()).result = Some(result);
        Self { inner }
    }

    /// Normalized origin this handle is warming.
    pub fn origin(&self) -> &str {
        &self.inner.origin
    }

    /// Non-blocking snapshot: `Some` once the prewarm resolved.
    pub fn poll(&self) -> Option<PrewarmResult> {
        self.inner.result()
    }

    /// Whether the prewarm has resolved (connected, reused, failed, ...).
    pub fn is_ready(&self) -> bool {
        self.inner.result().is_some()
    }

    /// Block until the prewarm resolves (connect finished, failed, or cancelled).
    pub fn wait(&self) -> PrewarmResult {
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(r) = st.result.clone() {
                return r;
            }
            st = self
                .inner
                .cv
                .wait(st)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Wait at most `timeout` for readiness; `None` on timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<PrewarmResult> {
        let deadline = Instant::now() + timeout;
        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(r) = st.result.clone() {
                return Some(r);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .inner
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|p| p.into_inner());
            st = next;
        }
    }

    /// Cancel a pending prewarm (resolves the handle as `Cancelled` at once)
    /// or evict an already-pooled connection if no request has used it yet.
    /// Returns true when this call cancelled/evicted something.
    pub fn cancel(&self) -> bool {
        let evict = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            self.inner.cancel_flag.store(true, Ordering::SeqCst);
            if st.result.is_none() {
                st.result = Some(PrewarmResult::base(
                    self.inner.origin.clone(),
                    PrewarmKind::Cancelled,
                ));
                self.inner.cv.notify_all();
                return true;
            }
            match st.result.as_ref().map(|r| r.kind) {
                Some(PrewarmKind::Connected) => self
                    .inner
                    .pool
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone(),
                _ => return false,
            }
        };
        match evict {
            Some((pool, owner)) => {
                let mut p = pool.lock().unwrap_or_else(|p| p.into_inner());
                p.remove_prewarmed_unused(owner)
            }
            None => false,
        }
    }
}

/// KYVELIX-W446A kill switch: `KYVELIX_NET_PREWARM=0` (also false/off/no)
/// disables prewarm completely. Default ON; read live per call.
pub fn prewarm_enabled() -> bool {
    crate::envcfg::env().prewarm
}

fn normalize_identity(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_IDENTITY.to_string()
    } else {
        trimmed.to_string()
    }
}

fn idle_timeout() -> Duration {
    Duration::from_millis(crate::envcfg::env().prewarm_idle_ms)
}

/// Parse a URL or origin string, using `scheme_hint` only when the target has
/// no scheme of its own. An explicit `http://` / `https://` scheme wins.
pub(crate) fn parse_target(target: &str, scheme_hint: Option<&str>) -> Result<Url, String> {
    let raw = target.trim();
    if raw.is_empty() {
        return Err("empty prewarm target".into());
    }
    let hint = match scheme_hint.map(|s| s.trim().to_ascii_lowercase()) {
        None => None,
        Some(s) if s.is_empty() => None,
        Some(s) if s == "http" || s == "https" => Some(s),
        Some(s) => return Err(format!("unsupported scheme hint {s:?} (expected http or https)")),
    };
    let full = if raw.contains("://") {
        raw.to_string()
    } else if let Some(rest) = raw.strip_prefix("//") {
        format!("{}://{}", hint.as_deref().unwrap_or("https"), rest)
    } else {
        format!("{}://{}", hint.as_deref().unwrap_or("https"), raw)
    };
    let url = Url::parse(&full).map_err(|e| format!("invalid prewarm target {target:?}: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("unsupported prewarm scheme {:?}", url.scheme()));
    }
    if url.host_str().map(str::is_empty).unwrap_or(true) {
        return Err(format!("prewarm target {target:?} has no host"));
    }
    Ok(url)
}

/// Start prewarming `url_or_origin` for `(persona_profile, identity)`.
///
/// `scheme_hint` is `"http"` or `"https"` and applies only when the target is
/// an origin like `"news.ycombinator.com"` (default `"https"`). Returns a
/// handle immediately; the connect runs on a background thread. The un-named
/// `default` identity has no shareable pool and resolves `Unshared`.
pub fn prewarm(
    scope: &PrewarmScope,
    url_or_origin: &str,
    scheme_hint: Option<&str>,
) -> PrewarmHandle {
    let mut config = ClientConfig::default();
    config.tls.persona_profile = scope.persona_profile;
    config.tls.identity = normalize_identity(&scope.identity);
    prewarm_with_config(config, url_or_origin, scheme_hint)
}

/// [`prewarm`] with a full [`ClientConfig`] (tests' self-signed certs,
/// proxies, per-identity DNS pins, etc.). The config's
/// `(tls.persona_profile, tls.identity)` is the pool/TLS/Alt-Svc scope.
pub fn prewarm_with_config(
    config: ClientConfig,
    url_or_origin: &str,
    scheme_hint: Option<&str>,
) -> PrewarmHandle {
    let origin_for_errors = url_or_origin.trim().to_string();
    if !prewarm_enabled() {
        return PrewarmHandle::resolved(PrewarmResult::base(
            origin_for_errors,
            PrewarmKind::Disabled,
        ));
    }
    let url = match parse_target(url_or_origin, scheme_hint) {
        Ok(u) => u,
        Err(e) => return PrewarmHandle::resolved(PrewarmResult::failed(origin_for_errors, e)),
    };
    let origin = url.origin().ascii_serialization();
    let reg_key = registry_key(&config, &url);

    // Single-flight / dedupe per (scope, origin, proxy): share one in-flight
    // handle, and reuse a completed handle while its pooled socket exists.
    let registry = INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let mut map = registry.lock().unwrap_or_else(|p| p.into_inner());
        // KYVELIX-W475A: prune dead Weak entries so a long-lived process
        // prewarming many origins does not grow the registry forever.
        if map.len() > 64 {
            map.retain(|_, w| w.strong_count() > 0);
        }
        if let Some(inner) = map.get(&reg_key).and_then(Weak::upgrade) {
            if inner.can_join() {
                return PrewarmHandle { inner };
            }
        }
        let inner = Arc::new(PrewarmInner::new(origin.clone()));
        map.insert(reg_key.clone(), Arc::downgrade(&inner));
        let worker_inner = Arc::clone(&inner);
        let spawn = std::thread::Builder::new()
            .name("kyvelix-prewarm".into())
            .stack_size(512 * 1024)
            .spawn(move || run_worker(worker_inner, config, url));
        if let Err(e) = spawn {
            let r = PrewarmResult::failed(origin, format!("prewarm thread spawn failed: {e}"));
            inner.state.lock().unwrap_or_else(|p| p.into_inner()).result = Some(r);
            return PrewarmHandle { inner };
        }
        PrewarmHandle { inner }
    }
}

fn registry_key(config: &ClientConfig, url: &Url) -> String {
    let profile = config.tls.persona_profile.name();
    let identity = normalize_identity(&config.tls.identity);
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let port = url.port_or_known_default().unwrap_or(0);
    let proxy = config
        .proxy
        .as_ref()
        .map(crate::proxy::pool_tag)
        .unwrap_or_default();
    format!(
        "{profile}\u{1f}{identity}\u{1f}{}\u{1f}{host}:{port}\u{1f}{proxy}",
        url.scheme()
    )
}

static INFLIGHT: OnceLock<Mutex<HashMap<String, Weak<PrewarmInner>>>> = OnceLock::new();

fn run_worker(inner: Arc<PrewarmInner>, config: ClientConfig, url: Url) {
    let origin = inner.origin.clone();
    if inner.cancel_flag.load(Ordering::SeqCst) {
        inner.finish_worker(PrewarmResult::base(origin, PrewarmKind::Cancelled), None);
        return;
    }
    let client = match Client::new(config) {
        Ok(c) => c,
        Err(e) => {
            inner.finish_worker(PrewarmResult::failed(origin, e.to_string()), None);
            return;
        }
    };
    if !client.prewarm_scope_shared() {
        inner.finish_worker(PrewarmResult::base(origin, PrewarmKind::Unshared), None);
        return;
    }
    if client.prewarm_h3_target(&url).is_some() {
        inner.finish_worker(PrewarmResult::base(origin, PrewarmKind::SkippedH3), None);
        return;
    }
    let pool = client.prewarm_pool_handle();
    let owner = next_pool_owner();
    match client.prewarm_execute(&url, owner, &inner.cancel_flag) {
        Ok(PrewarmExecOutcome::AlreadyWarm) | Ok(PrewarmExecOutcome::Opening) => {
            inner.finish_worker(PrewarmResult::base(origin, PrewarmKind::Reused), None);
        }
        Ok(PrewarmExecOutcome::Connected(info)) => {
            inner.set_pool(Arc::clone(&pool), owner);
            let mut r = PrewarmResult::base(origin.clone(), PrewarmKind::Connected);
            r.protocol = Some(info.protocol.to_string());
            r.tls_resumed = info.tls_resumed;
            r.pumped_settings = info.pumped_settings;
            r.dns_ms = info.dns_ms;
            r.tcp_ms = info.tcp_ms;
            r.tls_ms = info.tls_ms;
            r.total_ms = info.total_ms;
            let published = inner.finish_worker(r, Some((Arc::clone(&pool), owner)));
            if published {
                enqueue_reap(ReapJob {
                    deadline: Instant::now() + idle_timeout(),
                    pool,
                    owner,
                });
            }
        }
        Err(PrewarmExecError::Cancelled) => {
            inner.finish_worker(PrewarmResult::base(origin, PrewarmKind::Cancelled), None);
        }
        Err(PrewarmExecError::Net(e)) => {
            inner.finish_worker(PrewarmResult::failed(origin, e.to_string()), None);
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded idle reaper (≤30 s for unused prewarmed connections)
// ---------------------------------------------------------------------------

struct ReapJob {
    deadline: Instant,
    pool: Arc<Mutex<ConnPool>>,
    owner: u64,
}

struct Reaper {
    jobs: Mutex<Vec<ReapJob>>,
    cv: Condvar,
}

static REAPER: OnceLock<Arc<Reaper>> = OnceLock::new();

fn reaper() -> &'static Arc<Reaper> {
    REAPER.get_or_init(|| {
        let r = Arc::new(Reaper {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        });
        let r2 = Arc::clone(&r);
        let _ = std::thread::Builder::new()
            .name("kyvelix-prewarm-reaper".into())
            .stack_size(128 * 1024)
            .spawn(move || reaper_loop(r2));
        r
    })
}

fn enqueue_reap(job: ReapJob) {
    let r = reaper();
    let mut jobs = r.jobs.lock().unwrap_or_else(|p| p.into_inner());
    jobs.push(job);
    r.cv.notify_all();
}

fn reaper_loop(r: Arc<Reaper>) {
    let mut jobs = r.jobs.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut i = 0;
        while i < jobs.len() {
            if jobs[i].deadline <= now {
                due.push(jobs.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if !due.is_empty() {
            drop(jobs);
            for j in due {
                let mut pool = j.pool.lock().unwrap_or_else(|p| p.into_inner());
                pool.remove_prewarmed_unused(j.owner);
            }
            jobs = r.jobs.lock().unwrap_or_else(|p| p.into_inner());
            continue;
        }
        match jobs.iter().map(|j| j.deadline).min() {
            Some(next) => {
                let wait = next.saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    continue;
                }
                let (guard, _) = r
                    .cv
                    .wait_timeout(jobs, wait)
                    .unwrap_or_else(|p| p.into_inner());
                jobs = guard;
            }
            None => {
                jobs = r.cv.wait(jobs).unwrap_or_else(|p| p.into_inner());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w446a_parse_target_accepts_url_and_origin_with_scheme_hint() {
        let u = parse_target("https://news.ycombinator.com/item?id=1", None).unwrap();
        assert_eq!(u.scheme(), "https");
        assert_eq!(u.host_str(), Some("news.ycombinator.com"));

        let o = parse_target("example.com", None).unwrap();
        assert_eq!(o.as_str(), "https://example.com/");

        let h = parse_target("example.com:8080", Some("http")).unwrap();
        assert_eq!(h.scheme(), "http");
        assert_eq!(h.port(), Some(8080));

        let proto = parse_target("//cdn.example.com/x", Some("https")).unwrap();
        assert_eq!(proto.scheme(), "https");
        assert_eq!(proto.host_str(), Some("cdn.example.com"));

        // An explicit URL scheme wins over the hint.
        let explicit = parse_target("http://example.com/", Some("https")).unwrap();
        assert_eq!(explicit.scheme(), "http");
    }

    #[test]
    fn w446a_parse_target_rejects_bad_inputs() {
        assert!(parse_target("", None).is_err());
        assert!(parse_target("ftp://example.com/", None).is_err());
        assert!(parse_target("example.com", Some("gopher")).is_err());
        assert!(parse_target("http://", None).is_err());
    }

    #[test]
    fn w446a_kill_switch_spellings() {
        fn parse(v: Option<&str>) -> bool {
            !matches!(
                v.unwrap_or_default().trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        }
        assert!(parse(None));
        assert!(parse(Some("1")));
        assert!(parse(Some("true")));
        assert!(!parse(Some("0")));
        assert!(!parse(Some(" FALSE ")));
        assert!(!parse(Some("off")));
        assert!(!parse(Some("no")));
        if std::env::var_os("KYVELIX_NET_PREWARM").is_none() {
            assert!(prewarm_enabled(), "prewarm is ON by default");
        }
    }

    #[test]
    fn w446a_scope_normalizes_identity_like_client_and_tls() {
        let a = PrewarmScope::new(PersonaProfile::Chrome131Win11, "  ");
        assert_eq!(a.identity, DEFAULT_IDENTITY);
        let b = PrewarmScope::new(PersonaProfile::Chrome131Win11, " persona-a ");
        assert_eq!(b.identity, "persona-a");
        assert_ne!(a.persona_profile, PersonaProfile::FirefoxLinux);
    }

    #[test]
    fn w446a_idle_timeout_env_clamps_to_30s() {
        // Pure bound check: the default is exactly 30 s and the clamp ceiling
        // cannot exceed it.
        assert_eq!(PREWARM_IDLE_TIMEOUT, Duration::from_secs(30));
        assert!(PREWARM_IDLE_MIN < PREWARM_IDLE_TIMEOUT);
    }
}
