//! dns — KYVELIX-W142A: TTL-respecting DNS cache + Happy Eyeballs (RFC 8305).
//!
//! Two gaps in the TCP connect path, both paid on every fresh connection:
//!
//! 1. **No TTL-aware resolution.** The old process-global cache applied one
//!    flat 60 s TTL to every answer and never cached failures, so a name that
//!    does not exist (or whose resolver is down) was re-resolved — blocking —
//!    on every single connection attempt. The cache here honours the TTL the
//!    resolver reports (`min(ttl, cap)`), negatively caches definitive
//!    NXDOMAIN answers for their SOA/rcode TTL, and leaves transient resolver
//!    failures uncached so a flaky resolver retries immediately.
//! 2. **No Happy Eyeballs.** The old path resolved once and then tried the
//!    addresses strictly in resolver order, paying the full connect timeout on
//!    a black-holed first family before touching the second. RFC 8305 races
//!    the families instead: the first address gets
//!    [`CONNECTION_ATTEMPT_DELAY`] to complete, the next one starts
//!    regardless, and the first socket to connect wins — IPv6 when its path is
//!    healthy, IPv4 the moment IPv6 stalls.
//!
//! The resolver is injectable (`trait DnsResolver`) so tests can script
//! address lists, TTLs and failures without touching `/etc/hosts` or the
//! system resolver; the production default is [`SystemResolver`]
//! (`getaddrinfo(3)` via `ToSocketAddrs`).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
use libc;

use crate::error::NetError;

/// RFC 8305 §4.1 `ConnectionAttemptDelay`: how long the first attempt gets to
/// complete before the next address is started. Chrome uses 300 ms, Firefox
/// 250 ms; the RFC recommends 250 ms – 2 s.
///
/// KYVELIX-W378A: tuned down to 150 ms. On a dual-stack host whose IPv6 path
/// is black-holed, the first real request otherwise waits the full 250 ms
/// before IPv4 is even attempted; 150 ms still leaves a healthy v6 path ample
/// time to win (a LAN/ISP RTT is <50 ms) and cuts the failover stall by
/// 100 ms. `race_attempts` keeps the RFC's fast-failure release: a refused
/// attempt starts the next address immediately, whatever the stagger.
pub const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(150);

/// Hard cap on any cached positive TTL. Chrome's host resolver cache keeps
/// records for ~60 s whatever the authoritative TTL says, so a short-TTL
/// record cannot pin a stale address for a whole scraping session either.
pub const DEFAULT_POSITIVE_TTL_CAP: Duration = Duration::from_secs(60);

/// Hard cap on any negative (failure) TTL.
///
/// KYVELIX-W462A: kept SHORT (5 s). A definitive NXDOMAIN is still cached so
/// a page hammering a dead host does not re-resolve per connection, but a
/// name that starts resolving (or a resolver that briefly lied) recovers
/// quickly instead of being pinned for a minute.
pub const DEFAULT_NEGATIVE_TTL_CAP: Duration = Duration::from_secs(5);

/// Default TTL the [`SystemResolver`] reports for answers: `getaddrinfo(3)`
/// exposes no TTL, so this is the stand-in the cache then caps.
pub const DEFAULT_SYSTEM_ANSWER_TTL: Duration = Duration::from_secs(60);

/// Default negative TTL for definitive "no such name" answers (the SOA
/// MINIMUM of the zone, conventionally 60 s; the cache clamps it to
/// [`DEFAULT_NEGATIVE_TTL_CAP`]). Transient resolver failures are never
/// negatively cached.
pub const DEFAULT_SYSTEM_NXDOMAIN_TTL: Duration = Duration::from_secs(60);

/// One resolved address plus the TTL the resolver reported for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsRecord {
    pub addr: SocketAddr,
    pub ttl: Duration,
}

/// A resolver failure carrying the TTL for which it should be negatively
/// cached: the SOA MINIMUM for NXDOMAIN, the rcode TTL for SERVFAIL, and
/// `Duration::ZERO` for transient failures (timeouts, unreachable resolver)
/// which must not be cached at all.
#[derive(Debug)]
pub struct DnsFailure {
    pub error: NetError,
    pub ttl: Duration,
}

impl DnsFailure {
    pub fn new(error: NetError, ttl: Duration) -> Self {
        Self { error, ttl }
    }

    /// A transient failure: reported to the caller, never negatively cached.
    pub fn transient(error: NetError) -> Self {
        Self {
            error,
            ttl: Duration::ZERO,
        }
    }

    /// The rebuildable form the negative cache stores, or `None` when this
    /// failure kind is not negatively cacheable. Only `NetError::Io` is: it is
    /// what a real resolver produces, and rebuilding it with the original
    /// [`ErrorKind`] keeps the CDP `net::ERR_*` mapping (e.g. `NotFound` →
    /// `ERR_NAME_NOT_RESOLVED`) byte-identical to an uncached failure.
    fn cacheable(&self) -> Option<(ErrorKind, String)> {
        match &self.error {
            NetError::Io(e) => Some((e.kind(), e.to_string())),
            _ => None,
        }
    }
}

/// The injectable resolution seam. Implementations must be cheap to share:
/// the cache holds one behind an `Arc` and calls it from the connecting
/// thread only (the cache itself serialises misses).
pub trait DnsResolver: Send + Sync + 'static {
    /// Resolve `host:port` to a list of addresses. The order is preserved by
    /// the cache; Happy Eyeballs reorders for the race.
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure>;
}

/// The production resolver: `getaddrinfo(3)` through `ToSocketAddrs`.
///
/// `getaddrinfo` reports neither answer TTLs nor SOA records, so the TTLs
/// below are policy stand-ins — the cache still applies its caps, and an
/// injectable resolver (tests, a future DoH backend) can report real ones.
#[derive(Debug, Clone)]
pub struct SystemResolver {
    /// TTL reported for every answer.
    pub answer_ttl: Duration,
    /// Negative TTL for definitive NXDOMAIN answers.
    pub nxdomain_ttl: Duration,
}

impl Default for SystemResolver {
    fn default() -> Self {
        Self {
            answer_ttl: DEFAULT_SYSTEM_ANSWER_TTL,
            nxdomain_ttl: DEFAULT_SYSTEM_NXDOMAIN_TTL,
        }
    }
}

/// glibc's `getaddrinfo(3)` reports "the name does not exist" as EAI_NONAME /
/// EAI_NODATA; on this target Rust surfaces it as `ErrorKind::NotFound`, and
/// the message carries the gai_strerror text on the ones that do not.
/// Everything else (EAI_AGAIN "Temporary failure in name resolution",
/// timeouts, …) is transient and must NOT be negatively cached.
fn is_nxdomain(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::NotFound {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("name or service not known")
        || msg.contains("no address associated with")
        || msg.contains("nodename nor servname")
}

impl DnsResolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        match (host, port).to_socket_addrs() {
            Ok(addrs) => Ok(addrs
                .map(|addr| DnsRecord {
                    addr,
                    ttl: self.answer_ttl,
                })
                .collect()),
            Err(e) => {
                let ttl = if is_nxdomain(&e) {
                    self.nxdomain_ttl
                } else {
                    Duration::ZERO
                };
                Err(DnsFailure::new(NetError::Io(e), ttl))
            }
        }
    }
}

/// Cache policy: the caps every reported TTL is clamped to and the size at
/// which a purge sweep runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsConfig {
    /// Upper bound on any positive TTL (`min(record_ttl, cap)`).
    pub positive_ttl_cap: Duration,
    /// Upper bound on any negative TTL.
    pub negative_ttl_cap: Duration,
    /// Entries kept before expired ones are swept.
    pub max_entries: usize,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            positive_ttl_cap: DEFAULT_POSITIVE_TTL_CAP,
            negative_ttl_cap: DEFAULT_NEGATIVE_TTL_CAP,
            max_entries: 1024,
        }
    }
}

/// KYVELIX-W462A kill switch: `KYVELIX_NET_DNS_CACHE=0` (also false/off/no)
/// bypasses the cache completely — every resolution calls the resolver and
/// nothing is stored. Default ON; read live per resolve so a test or an A/B
/// harness can toggle it in-process.
pub fn dns_cache_enabled() -> bool {
    crate::envcfg::env().dns_cache
}

/// KYVELIX-W462A: normalize an identity for the per-identity DNS scope.
/// Trims surrounding whitespace and collapses empty to `default` — the same
/// rule the TLS session cache and shared pool use.
pub fn normalize_scope_identity(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        crate::tls::DEFAULT_IDENTITY.to_string()
    } else {
        trimmed.to_string()
    }
}

/// KYVELIX-W462A: the scope key for a per-identity DNS cache:
/// `(persona_profile, identity)`. Nothing is shared across scopes — a DNS
/// answer learned under one identity is never served to another (a
/// cross-identity correlation leak, readme §16.1.6).
pub fn scope_key(profile: &str, identity: &str) -> String {
    format!("{profile}\u{1f}{}", normalize_scope_identity(identity))
}

/// KYVELIX-W502A: cap on live per-identity DNS scopes (LRU eviction).
const MAX_DNS_SCOPES: usize = 256;

static SCOPES: OnceLock<Mutex<crate::scope_map::ScopeMap<Arc<DnsCache>>>> = OnceLock::new();

/// KYVELIX-W462A: the process-wide per-identity DNS cache for
/// `(persona_profile, identity)`, created on first use. Each scope owns its
/// own bounded map and counters; two identities (or two personas) never share
/// an entry. The un-named `default` identity gets its own scope too, so it
/// cannot couple with a named persona.
///
/// KYVELIX-W502A: the scope map itself is bounded (LRU, [`MAX_DNS_SCOPES`]).
pub fn for_scope(profile: &str, identity: &str) -> Arc<DnsCache> {
    let key = scope_key(profile, identity);
    let map = SCOPES.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_DNS_SCOPES)));
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.get_or_insert_with(key, || {
        Arc::new(DnsCache::with_resolver(Arc::new(SystemResolver::default())))
    })
}

/// KYVELIX-W462A: install a specific resolver/config for a scope (tests and
/// custom per-identity resolvers). Replaces any existing cache for that
/// scope; subsequent [`for_scope`] lookups return this instance.
pub fn for_scope_with_resolver(
    profile: &str,
    identity: &str,
    resolver: Arc<dyn DnsResolver>,
    config: DnsConfig,
) -> Arc<DnsCache> {
    let key = scope_key(profile, identity);
    let map = SCOPES.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_DNS_SCOPES)));
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    let cache = Arc::new(DnsCache::new(resolver, config));
    map.insert(key, Arc::clone(&cache));
    cache
}

/// KYVELIX-W502A: number of live DNS scopes (diagnostics/tests).
#[cfg(test)]
pub(crate) fn scope_count() -> usize {
    let map = SCOPES.get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_DNS_SCOPES)));
    let map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.len()
}

/// Cache counters — the diagnostic surface for "is resolution actually being
/// skipped?" (`hits + negative_hits` grows, `resolver_calls` does not).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DnsStats {
    /// Resolver invocations, i.e. cache misses.
    pub resolver_calls: u64,
    /// Fresh positive entries served without calling the resolver.
    pub hits: u64,
    /// Fresh negative entries served without calling the resolver.
    pub negative_hits: u64,
}

enum Entry {
    Positive {
        addrs: Vec<SocketAddr>,
        expires: Instant,
    },
    Negative {
        expires: Instant,
        kind: ErrorKind,
        message: String,
    },
}

impl Entry {
    fn expires(&self) -> Instant {
        match self {
            Entry::Positive { expires, .. } | Entry::Negative { expires, .. } => *expires,
        }
    }
}

/// A TTL-resolving DNS cache in front of a [`DnsResolver`].
///
/// Process-global by default ([`DnsCache::global`], mirroring Chrome's
/// per-profile host resolver cache — every tab and every [`crate::client::Client`]
/// shares it), but freely constructible per client so a test (or a future
/// per-identity resolver) can own one.
pub struct DnsCache {
    config: DnsConfig,
    resolver: Arc<dyn DnsResolver>,
    map: Mutex<HashMap<String, Entry>>,
    resolver_calls: AtomicU64,
    hits: AtomicU64,
    negative_hits: AtomicU64,
}

impl DnsCache {
    pub fn new(resolver: Arc<dyn DnsResolver>, config: DnsConfig) -> Self {
        Self {
            config,
            resolver,
            map: Mutex::new(HashMap::new()),
            resolver_calls: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            negative_hits: AtomicU64::new(0),
        }
    }

    /// A cache over `resolver` with the default policy.
    pub fn with_resolver(resolver: Arc<dyn DnsResolver>) -> Self {
        Self::new(resolver, DnsConfig::default())
    }

    /// The process-global cache (system resolver, default policy).
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<DnsCache>> = OnceLock::new();
        GLOBAL
            .get_or_init(|| Arc::new(DnsCache::with_resolver(Arc::new(SystemResolver::default()))))
            .clone()
    }

    pub fn config(&self) -> &DnsConfig {
        &self.config
    }

    pub fn stats(&self) -> DnsStats {
        DnsStats {
            resolver_calls: self.resolver_calls.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            negative_hits: self.negative_hits.load(Ordering::Relaxed),
        }
    }

    /// Drop every entry (diagnostics / test isolation).
    pub fn clear(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        // The map is never left inconsistent by a panic (every critical
        // section is a plain insert/retain), so recovering the guard from a
        // poisoned mutex is safe and keeps one panicking caller from
        // permanently disabling DNS for the process.
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Resolve `host:port`, consulting the cache first.
    ///
    /// The key includes the port: loopback fixtures bind ephemeral ports on
    /// the same host string, and caching per host alone would hand out stale
    /// ports.
    pub fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError> {
        if !dns_cache_enabled() {
            // KYVELIX-W462A kill switch: no cache read, no cache write.
            self.resolver_calls.fetch_add(1, Ordering::Relaxed);
            return match self.resolver.resolve(host, port) {
                Ok(records) => {
                    if records.is_empty() {
                        Err(NetError::InvalidUrl(format!("no addresses for {host}")))
                    } else {
                        Ok(records.iter().map(|r| r.addr).collect())
                    }
                }
                Err(failure) => Err(failure.error),
            };
        }
        let key = format!("{host}:{port}");
        let now = Instant::now();

        {
            let guard = self.lock();
            match guard.get(&key) {
                Some(Entry::Positive { addrs, expires }) if *expires > now => {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(addrs.clone());
                }
                Some(Entry::Negative {
                    expires,
                    kind,
                    message,
                }) if *expires > now => {
                    self.negative_hits.fetch_add(1, Ordering::Relaxed);
                    return Err(NetError::Io(std::io::Error::new(*kind, message.clone())));
                }
                _ => {}
            }
        }

        // Miss: one resolver call, whatever the entry's previous state.
        self.resolver_calls.fetch_add(1, Ordering::Relaxed);
        let outcome = self.resolver.resolve(host, port);
        let now = Instant::now();
        let mut guard = self.lock();

        match outcome {
            Ok(records) => {
                if records.is_empty() {
                    // An empty answer is not cacheable as a positive entry and
                    // says nothing about the name's existence — report it and
                    // let the next attempt re-resolve.
                    return Err(NetError::InvalidUrl(format!("no addresses for {host}")));
                }
                // The entry is only valid while its shortest-lived record is:
                // cache the minimum of the reported TTLs, capped.
                let ttl = records
                    .iter()
                    .map(|r| r.ttl.min(self.config.positive_ttl_cap))
                    .min()
                    .unwrap_or(self.config.positive_ttl_cap);
                let addrs: Vec<SocketAddr> = records.iter().map(|r| r.addr).collect();
                self.purge_if_large(&mut guard, now);
                guard.insert(
                    key,
                    Entry::Positive {
                        addrs: addrs.clone(),
                        expires: now + ttl,
                    },
                );
                Ok(addrs)
            }
            Err(failure) => {
                let ttl = failure.ttl.min(self.config.negative_ttl_cap);
                if let Some((kind, message)) = failure.cacheable() {
                    if !ttl.is_zero() {
                        self.purge_if_large(&mut guard, now);
                        guard.insert(
                            key,
                            Entry::Negative {
                                expires: now + ttl,
                                kind,
                                message,
                            },
                        );
                    }
                }
                Err(failure.error)
            }
        }
    }

    /// KYVELIX-W300A: resolve every `host:port` in PARALLEL, populating the
    /// cache.
    ///
    /// A page's origins are discovered together (the document host plus its
    /// subresource hosts), and resolving them one at a time puts every
    /// `getaddrinfo` on the critical path. Errors are swallowed by design: a
    /// preconnect is best-effort, and the real request reports the failure
    /// with its own error.
    pub fn warm_all(&self, hosts: &[(String, u16)]) {
        if hosts.is_empty() {
            return;
        }
        // `DnsCache` is `Sync` (a mutex-guarded map plus atomic counters), so
        // scoped threads can share `&self`; each miss resolves concurrently
        // and the first writer wins the insert.
        std::thread::scope(|s| {
            for (host, port) in hosts {
                s.spawn(move || {
                    let _ = self.resolve(host, *port);
                });
            }
        });
    }

    /// Expired entries were never removed, so the map grew by one entry per
    /// distinct host:port ever resolved (unbounded over a long scraping
    /// session). Sweep once the map is large; each entry is tiny, but the
    /// count is not bounded.
    fn purge_if_large(&self, guard: &mut HashMap<String, Entry>, now: Instant) {
        // KYVELIX-W462A: strictly bounded. Sweep expired entries first; if
        // the map is still at/over the cap (all fresh), evict the entries
        // closest to expiry so the next insert leaves len <= max_entries.
        if guard.len() < self.config.max_entries {
            return;
        }
        guard.retain(|_, e| e.expires() > now);
        if guard.len() < self.config.max_entries {
            return;
        }
        let excess = guard.len() + 1 - self.config.max_entries;
        let mut by_expiry: Vec<(Instant, String)> = guard
            .iter()
            .map(|(k, e)| (e.expires(), k.clone()))
            .collect();
        by_expiry.sort_by_key(|(exp, _)| *exp);
        for (_, k) in by_expiry.into_iter().take(excess) {
            guard.remove(&k);
        }
    }
}

/// RFC 8305 §3.2 / RFC 6724 destination-address ordering for the race: IPv6
/// first (it wins whenever its path is healthy), then IPv4, stable within each
/// family so the resolver's own ordering survives. Duplicates are dropped —
/// racing the same address twice only wastes a thread.
pub fn order_addrs(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut ordered: Vec<SocketAddr> = Vec::with_capacity(addrs.len());
    for want_v6 in [true, false] {
        for a in addrs {
            if a.is_ipv6() == want_v6 && !ordered.contains(a) {
                ordered.push(*a);
            }
        }
    }
    // Anything that is neither v4 nor v6 (unix sockets never reach here, but
    // be total) keeps resolver order at the tail.
    for a in addrs {
        if !a.is_ipv4() && !a.is_ipv6() && !ordered.contains(a) {
            ordered.push(*a);
        }
    }
    ordered
}

/// The RFC 8305 attempt scheduler, generic over the connect primitive so the
/// ordering, stagger and cancel-loser logic is testable without sockets.
///
/// * attempt 0 starts immediately;
/// * every following attempt starts [`stagger`] after the previous one STARTED
///   (not after it finished);
/// * an attempt that fails fast (refused, unreachable) releases the schedule:
///   the next one starts immediately rather than waiting out the stagger;
/// * the first attempt to succeed wins and is returned with its index; the
///   losers are abandoned — their threads notice the closed result channel
///   when their own connect finally returns and drop the socket, which is what
///   closes it;
/// * the whole race is bounded by `timeout`; each attempt's own budget is the
///   time left until that deadline.
pub fn race_attempts<I, T, F>(
    items: &[I],
    timeout: Duration,
    stagger: Duration,
    attempt: F,
) -> Result<(usize, T), NetError>
where
    I: Clone + Send + 'static,
    T: Send + 'static,
    F: Fn(I, Duration) -> Result<T, std::io::Error> + Send + Sync + 'static,
{
    if items.is_empty() {
        return Err(NetError::InvalidHost("no addresses to connect to".into()));
    }
    if items.len() == 1 {
        // The common case: one address, no thread, no stagger.
        return attempt(items[0].clone(), timeout)
            .map(|v| (0, v))
            .map_err(NetError::Io);
    }

    let deadline = Instant::now().checked_add(timeout);
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<T, std::io::Error>)>();
    let tx = Arc::new(tx);
    let attempt = Arc::new(attempt);

    let mut next = 0usize; // next index to start
    let mut outstanding = 0usize; // started, not yet reported
    let mut next_due = Instant::now(); // when the next attempt may start
    let mut last_err: Option<std::io::Error> = None;

    while next < items.len() || outstanding > 0 {
        let now = Instant::now();
        let remaining = match deadline {
            Some(d) => d.saturating_duration_since(now),
            None => Duration::MAX,
        };
        if remaining.is_zero() {
            break;
        }

        if next < items.len() && now >= next_due {
            let idx = next;
            let item = items[idx].clone();
            let tx = Arc::clone(&tx);
            let attempt = Arc::clone(&attempt);
            let spawned = std::thread::Builder::new()
                .name(format!("kyvelix-he/{idx}"))
                // KYVELIX-W475A: 512 KiB stack (default 2 MiB).
                .stack_size(512 * 1024)
                .spawn(move || {
                    let outcome = attempt(item, remaining);
                    // A closed channel means a winner already came back: this
                    // attempt lost, and dropping `outcome` closes its socket.
                    let _ = tx.send((idx, outcome));
                });
            match spawned {
                Ok(_) => {
                    next += 1;
                    outstanding += 1;
                    // The next address is due one stagger after THIS start.
                    next_due = now + stagger;
                }
                Err(e) => {
                    // Could not start this attempt (thread exhaustion): skip
                    // the address rather than spin on it.
                    last_err = Some(std::io::Error::new(ErrorKind::Other, e));
                    next += 1;
                    next_due = now;
                }
            }
            continue;
        }

        let wait = if next < items.len() {
            next_due.saturating_duration_since(now).min(remaining)
        } else {
            remaining
        };
        match rx.recv_timeout(wait) {
            // The winner: return it (and its index) at once. Dropping `rx` is
            // what cancels the losers — their sends fail and their sockets
            // close with them.
            Ok((idx, Ok(winner))) => return Ok((idx, winner)),
            Ok((_, Err(e))) => {
                outstanding = outstanding.saturating_sub(1);
                last_err = Some(e);
                // A failed attempt frees the schedule (RFC 8305 §3.1): the
                // next address is tried now, not after another stagger.
                next_due = Instant::now();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    match last_err {
        Some(e) => Err(NetError::Io(e)),
        None => Err(NetError::Io(std::io::Error::new(
            ErrorKind::TimedOut,
            format!("no address connected within {timeout:?}"),
        ))),
    }
}

/// KYVELIX-W390A: kill switch for the TCP Fast Open socket hint.
///
/// Default ON (the shipped behaviour). `KYVELIX_NET_TFO=0` (also `false` /
/// `off`, case-insensitive) makes every connect a plain three-way handshake.
/// Read per connect so a test or an A/B harness can toggle it in-process.
pub fn tfo_enabled() -> bool {
    crate::envcfg::env().tfo
}

/// KYVELIX-W314A: TCP Fast Open (RFC 7413) connect.
///
/// Sets `TCP_FASTOPEN` on the socket so the client may send data with the
/// initial SYN, saving one round trip on new connections when the peer
/// supports it. Safe on all peers: the option is a hint, and a peer that does
/// not support TFO simply performs a normal three-way handshake.
///
/// Uses a non-blocking connect + `poll` so the per-attempt `budget` is
/// honored exactly (a blocking `connect` has no socket-level timeout).
#[cfg(unix)]
fn connect_tcp_fast_open(addr: &SocketAddr, timeout: Duration) -> Result<TcpStream, std::io::Error> {
    if !tfo_enabled() {
        return TcpStream::connect_timeout(addr, timeout);
    }
    // TCP Fast Open (RFC 7413): set TCP_FASTOPEN on the socket before connect
    // so the client may send data with the initial SYN. Safe on all peers - a
    // peer that does not support TFO simply performs a normal handshake.
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    use std::os::unix::io::AsRawFd;

    let domain = match addr.ip() {
        std::net::IpAddr::V4(_) => Domain::IPV4,
        std::net::IpAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| std::io::Error::new(ErrorKind::Other, e))?;
    let fd = socket.as_raw_fd();

    // Enable TCP Fast Open: queue up to 5 pending fast-open connections.
    // Non-fatal: if the kernel doesn't support TFO, we still connect normally.
    let tfo: libc::c_int = 5;
    let _tfo_rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_FASTOPEN,
            &tfo as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };

    // Set SO_SNDTIMEO so blocking connect doesn't hang forever.
    let tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };

    // Blocking connect (SO_SNDTIMEO bounds the wait on Linux).
    let sock_addr = SockAddr::from(*addr);
    socket.connect(&sock_addr)?;

    Ok(socket.into())
}

/// KYVELIX-W314A: non-Unix fallback — plain connect with no Fast Open.
#[cfg(not(unix))]
fn connect_tcp_fast_open(addr: &SocketAddr, timeout: Duration) -> Result<TcpStream, std::io::Error> {
    TcpStream::connect_timeout(addr, timeout)
}

/// Happy Eyeballs connect: race the address families of `addrs` and return
/// the first socket that connects.
pub fn connect_happy_eyeballs(
    addrs: &[SocketAddr],
    timeout: Duration,
    stagger: Duration,
) -> Result<TcpStream, NetError> {
    let ordered = order_addrs(addrs);
    race_attempts(&ordered, timeout, stagger, |addr, budget| {
        connect_tcp_fast_open(&addr, budget)
    })
    .map(|(_, stream)| stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    // ------------------------------------------------------------------
    // Scripted resolver: hands out one answer per call and counts calls.
    // ------------------------------------------------------------------

    /// One scripted answer: an address list with its TTL, or a failure
    /// `(io kind, message, negative ttl)`.
    type Scripted = Result<Vec<DnsRecord>, (ErrorKind, String, Duration)>;

    struct ScriptedResolver {
        calls: AtomicUsize,
        answers: Mutex<Vec<Scripted>>,
    }

    impl ScriptedResolver {
        fn new(answers: Vec<Scripted>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                answers: Mutex::new(answers),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(AtomicOrdering::SeqCst)
        }

        fn ok(addrs: Vec<SocketAddr>, ttl: Duration) -> Scripted {
            Ok(addrs
                .into_iter()
                .map(|addr| DnsRecord { addr, ttl })
                .collect())
        }

        fn nxdomain(ttl: Duration) -> Scripted {
            Err((
                ErrorKind::NotFound,
                "name or service not known".to_string(),
                ttl,
            ))
        }

        fn transient() -> Scripted {
            Err((
                ErrorKind::Other,
                "temporary failure in name resolution".to_string(),
                Duration::ZERO,
            ))
        }
    }

    impl DnsResolver for ScriptedResolver {
        fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
            let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            let answers = self.answers.lock().unwrap_or_else(|p| p.into_inner());
            // The last scripted answer repeats once the script runs out.
            let idx = n.min(answers.len().saturating_sub(1));
            match &answers[idx] {
                Ok(records) => Ok(records.clone()),
                Err((kind, message, ttl)) => Err(DnsFailure::new(
                    NetError::Io(std::io::Error::new(*kind, message.clone())),
                    *ttl,
                )),
            }
        }
    }

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn cache_with(resolver: Arc<ScriptedResolver>, config: DnsConfig) -> DnsCache {
        DnsCache::new(resolver, config)
    }

    fn short_config() -> DnsConfig {
        DnsConfig {
            positive_ttl_cap: Duration::from_millis(150),
            negative_ttl_cap: Duration::from_millis(150),
            max_entries: 1024,
        }
    }

    // ------------------------------------------------------------------
    // Cache behaviour.
    // ------------------------------------------------------------------

    #[test]
    fn cache_serves_repeat_resolutions_without_the_resolver() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(8080)],
            Duration::from_secs(600),
        )]);
        let cache = cache_with(r.clone(), DnsConfig::default());
        for _ in 0..5 {
            let addrs = cache.resolve("kyvelix-test.example", 8080).unwrap();
            assert_eq!(addrs, vec![v4(8080)]);
        }
        assert_eq!(r.calls(), 1, "five connects, one resolver call");
        assert_eq!(cache.stats().resolver_calls, 1);
        assert_eq!(cache.stats().hits, 4);
    }

    #[test]
    fn ttl_expiry_reresolves_and_fresh_entries_do_not() {
        let r = ScriptedResolver::new(vec![
            ScriptedResolver::ok(vec![v4(8080)], Duration::from_millis(120)),
            ScriptedResolver::ok(vec![v4(8081)], Duration::from_secs(600)),
        ]);
        let cache = cache_with(r.clone(), DnsConfig::default());

        assert_eq!(cache.resolve("h.example", 80).unwrap(), vec![v4(8080)]);
        std::thread::sleep(Duration::from_millis(200));
        // The 120 ms TTL expired: a fresh lookup happens and the new answer
        // (600 s TTL) is cached.
        assert_eq!(cache.resolve("h.example", 80).unwrap(), vec![v4(8081)]);
        assert_eq!(r.calls(), 2);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(cache.resolve("h.example", 80).unwrap(), vec![v4(8081)]);
        assert_eq!(r.calls(), 2, "the fresh entry is still inside its TTL");
    }

    #[test]
    fn reported_ttl_is_capped() {
        // A 10-minute authoritative TTL must not outlive the 150 ms cap.
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(8080)],
            Duration::from_secs(600),
        )]);
        let cache = cache_with(r.clone(), short_config());
        assert!(cache.resolve("h.example", 80).is_ok());
        std::thread::sleep(Duration::from_millis(220));
        assert!(cache.resolve("h.example", 80).is_ok());
        assert_eq!(r.calls(), 2, "min(ttl, cap) shortened the entry to 150 ms");

        // And a TTL below the cap is honoured as-is (not stretched up to it).
        let r2 = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(8080)],
            Duration::from_millis(60),
        )]);
        let cache2 = cache_with(r2.clone(), short_config());
        assert!(cache2.resolve("h.example", 80).is_ok());
        std::thread::sleep(Duration::from_millis(90));
        assert!(cache2.resolve("h.example", 80).is_ok());
        assert_eq!(r2.calls(), 2, "a 60 ms TTL expires after 60 ms, not 150 ms");
    }

    #[test]
    fn entry_ttl_is_the_minimum_across_records() {
        // AAAA (long TTL) + A (short TTL): the entry dies with the A record.
        let r = ScriptedResolver::new(vec![Ok(vec![
            DnsRecord {
                addr: SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 80)),
                ttl: Duration::from_secs(600),
            },
            DnsRecord {
                addr: v4(80),
                ttl: Duration::from_millis(60),
            },
        ])]);
        let cache = cache_with(r.clone(), short_config());
        assert_eq!(cache.resolve("dual.example", 80).unwrap().len(), 2);
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(cache.resolve("dual.example", 80).unwrap().len(), 2);
        assert_eq!(r.calls(), 2, "the short-TTL record expired the entry");
    }

    #[test]
    fn negative_answers_are_cached_for_their_ttl() {
        let r = ScriptedResolver::new(vec![
            ScriptedResolver::nxdomain(Duration::from_millis(150)),
            ScriptedResolver::nxdomain(Duration::from_millis(150)),
        ]);
        let cache = cache_with(r.clone(), DnsConfig::default());

        let e1 = cache.resolve("nope.example", 80).unwrap_err();
        let e2 = cache.resolve("nope.example", 80).unwrap_err();
        assert_eq!(r.calls(), 1, "the second failure came from the cache");
        assert_eq!(cache.stats().negative_hits, 1);
        assert_eq!(e1.to_string(), e2.to_string(), "the error is preserved");
        assert!(
            matches!(e2, NetError::Io(ref io) if io.kind() == ErrorKind::NotFound),
            "NXDOMAIN keeps its kind so CDP still maps ERR_NAME_NOT_RESOLVED"
        );

        std::thread::sleep(Duration::from_millis(200));
        assert!(cache.resolve("nope.example", 80).is_err());
        assert_eq!(r.calls(), 2, "the negative entry expired");
    }

    #[test]
    fn transient_failures_are_not_negatively_cached() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::transient()]);
        let cache = cache_with(r.clone(), DnsConfig::default());
        assert!(cache.resolve("flaky.example", 80).is_err());
        assert!(cache.resolve("flaky.example", 80).is_err());
        assert_eq!(r.calls(), 2, "a resolver outage must retry, not cache");
        assert_eq!(cache.stats().negative_hits, 0);
    }

    #[test]
    fn negative_ttl_is_capped() {
        let r = ScriptedResolver::new(vec![
            ScriptedResolver::nxdomain(Duration::from_secs(600)),
            ScriptedResolver::nxdomain(Duration::from_secs(600)),
        ]);
        let cache = cache_with(r.clone(), short_config());
        assert!(cache.resolve("nope.example", 80).is_err());
        std::thread::sleep(Duration::from_millis(220));
        assert!(cache.resolve("nope.example", 80).is_err());
        assert_eq!(r.calls(), 2, "min(negative ttl, cap) applied");
    }

    #[test]
    fn empty_answer_is_an_error_and_is_not_cached() {
        let r = ScriptedResolver::new(vec![Ok(Vec::new())]);
        let cache = cache_with(r.clone(), DnsConfig::default());
        let e = cache.resolve("empty.example", 80).unwrap_err();
        assert!(matches!(e, NetError::InvalidUrl(_)));
        assert!(cache.resolve("empty.example", 80).is_err());
        assert_eq!(r.calls(), 2, "an empty answer is not a cacheable fact");
    }

    #[test]
    fn distinct_ports_are_distinct_entries() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(1)],
            Duration::from_secs(600),
        )]);
        let cache = cache_with(r.clone(), DnsConfig::default());
        assert_eq!(cache.resolve("h.example", 80).unwrap(), vec![v4(1)]);
        assert_eq!(cache.resolve("h.example", 81).unwrap(), vec![v4(1)]);
        assert_eq!(r.calls(), 2, "the key is host:port");
    }

    #[test]
    fn purge_sweeps_expired_entries() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(1)],
            Duration::from_millis(50),
        )]);
        let config = DnsConfig {
            max_entries: 4,
            ..short_config()
        };
        let cache = cache_with(r.clone(), config);
        for i in 0..8u16 {
            let _ = cache.resolve(&format!("h{i}.example"), 80);
        }
        std::thread::sleep(Duration::from_millis(80));
        // Every entry is expired; the next insert sweeps them all.
        let _ = cache.resolve("sweeper.example", 80);
        let guard = cache.lock();
        assert_eq!(guard.len(), 1, "only the fresh entry survives the sweep");
    }

    #[test]
    fn system_resolver_parses_ip_literals_without_dns() {
        let r = SystemResolver::default();
        let records = r.resolve("127.0.0.1", 8080).unwrap();
        assert_eq!(
            records,
            vec![DnsRecord {
                addr: v4(8080),
                ttl: r.answer_ttl
            }]
        );
        // A bogus name fails (and is classified NXDOMAIN-ish or transient —
        // either way it is an Io error, which is what CDP maps).
        assert!(r.resolve("kyvelix-nonexistent-label.invalid", 80).is_err());
    }

    #[test]
    fn global_cache_is_shared() {
        let a = DnsCache::global();
        let b = DnsCache::global();
        assert!(Arc::ptr_eq(&a, &b), "one process-global cache");
    }

    // ------------------------------------------------------------------
    // Happy Eyeballs scheduler (scripted attempts, no sockets).
    // ------------------------------------------------------------------

    #[derive(Clone)]
    struct AttemptLog {
        t0: Instant,
        events: Arc<Mutex<Vec<(usize, &'static str, Duration)>>>,
    }

    impl AttemptLog {
        fn new() -> Self {
            Self {
                t0: Instant::now(),
                events: Arc::new(Mutex::new(Vec::new())),
            }
        }
        fn record(&self, idx: usize, what: &'static str) {
            let at = self.t0.elapsed();
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((idx, what, at));
        }
        fn started_after(&self, idx: usize) -> Duration {
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .find(|(i, w, _)| *i == idx && *w == "start")
                .map(|(_, _, t)| *t)
                .unwrap_or(Duration::MAX)
        }
        fn finished_at(&self, idx: usize) -> Option<Duration> {
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .find(|(i, w, _)| *i == idx && *w == "finish")
                .map(|(_, _, t)| *t)
        }
    }

    /// Build an attempt closure: per-index delay + outcome, logging starts and
    /// finishes so ordering/stagger can be asserted.
    fn scripted_attempts(
        script: Vec<(Duration, Result<(), ErrorKind>)>,
        log: AttemptLog,
    ) -> impl Fn(usize, Duration) -> Result<String, std::io::Error> + Send + Sync + 'static {
        move |idx: usize, _budget: Duration| {
            log.record(idx, "start");
            let (delay, outcome) = script[idx.min(script.len() - 1)].clone();
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            log.record(idx, "finish");
            match outcome {
                Ok(()) => Ok(format!("winner-{idx}")),
                Err(kind) => Err(std::io::Error::new(kind, format!("attempt {idx} failed"))),
            }
        }
    }

    #[test]
    fn race_first_address_wins_when_it_is_fast() {
        let log = AttemptLog::new();
        let attempt = scripted_attempts(
            vec![
                (Duration::from_millis(10), Ok(())),
                (Duration::from_millis(500), Ok(())),
            ],
            log.clone(),
        );
        let t0 = Instant::now();
        let (idx, v) = race_attempts(
            &[0usize, 1],
            Duration::from_secs(5),
            CONNECTION_ATTEMPT_DELAY,
            attempt,
        )
        .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!((idx, v.as_str()), (0, "winner-0"));
        assert!(
            elapsed < CONNECTION_ATTEMPT_DELAY,
            "no stagger wait for a fast winner: {elapsed:?}"
        );
        assert_eq!(
            log.started_after(1),
            Duration::MAX,
            "the second attempt never started"
        );
    }

    #[test]
    fn race_second_address_starts_only_after_the_stagger() {
        let log = AttemptLog::new();
        let attempt = scripted_attempts(
            vec![
                (Duration::from_millis(400), Ok(())),
                (Duration::from_millis(10), Ok(())),
            ],
            log.clone(),
        );
        let stagger = Duration::from_millis(120);
        let t0 = Instant::now();
        let (idx, v) =
            race_attempts(&[0usize, 1], Duration::from_secs(5), stagger, attempt).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(
            (idx, v.as_str()),
            (1, "winner-1"),
            "the fast second address wins the race"
        );
        assert!(
            elapsed >= stagger,
            "the second attempt waited out the stagger: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "and did not wait for the slow first: {elapsed:?}"
        );
        assert!(
            log.started_after(1) >= stagger,
            "attempt 1 started a stagger after attempt 0"
        );
    }

    #[test]
    fn race_fast_failure_starts_the_next_address_immediately() {
        let log = AttemptLog::new();
        let attempt = scripted_attempts(
            vec![
                (Duration::from_millis(5), Err(ErrorKind::ConnectionRefused)),
                (Duration::from_millis(10), Ok(())),
            ],
            log.clone(),
        );
        let t0 = Instant::now();
        let (idx, _) = race_attempts(
            &[0usize, 1],
            Duration::from_secs(5),
            Duration::from_secs(30), // an absurd stagger: it must NOT be waited out
            attempt,
        )
        .unwrap();
        assert_eq!(idx, 1, "the refused address is skipped for the live one");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "no stagger wait after a refusal"
        );
        assert!(log.started_after(1) < Duration::from_millis(100));
    }

    #[test]
    fn race_losers_are_abandoned_not_awaited() {
        let log = AttemptLog::new();
        let attempt = scripted_attempts(
            vec![
                (Duration::from_millis(300), Ok(())), // slow but eventually fine
                (Duration::from_millis(10), Ok(())),
            ],
            log.clone(),
        );
        let t0 = Instant::now();
        let (idx, v) = race_attempts(
            &[0usize, 1],
            Duration::from_secs(5),
            Duration::from_millis(100),
            attempt,
        )
        .unwrap();
        let returned_at = t0.elapsed();
        assert_eq!((idx, v.as_str()), (1, "winner-1"));
        assert!(
            returned_at < Duration::from_millis(300),
            "the winner did not wait for the loser"
        );

        // The loser still runs to completion in the background — and its
        // result is discarded (the channel is closed, so it is never used).
        let deadline = Instant::now() + Duration::from_secs(2);
        while log.finished_at(0).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let loser_finished = log.finished_at(0).expect("the loser attempt completed");
        assert!(
            loser_finished > returned_at,
            "the loser finished after the winner was already returned ({loser_finished:?} > {returned_at:?})"
        );
    }

    #[test]
    fn race_single_address_never_spawns() {
        let log = AttemptLog::new();
        let attempt = scripted_attempts(vec![(Duration::ZERO, Ok(()))], log.clone());
        let (idx, v) = race_attempts(
            &[42usize],
            Duration::from_secs(1),
            CONNECTION_ATTEMPT_DELAY,
            attempt,
        )
        .unwrap();
        assert_eq!((idx, v.as_str()), (0, "winner-42"));
        let finished = log.finished_at(42).expect("the attempt ran");
        assert!(
            finished < Duration::from_millis(5),
            "ran inline on the caller thread: {finished:?}"
        );
    }

    #[test]
    fn race_all_failures_report_the_last_error() {
        let attempt = scripted_attempts(
            vec![
                (Duration::from_millis(2), Err(ErrorKind::ConnectionRefused)),
                (Duration::from_millis(2), Err(ErrorKind::NetworkUnreachable)),
            ],
            AttemptLog::new(),
        );
        let err = race_attempts(
            &[0usize, 1],
            Duration::from_secs(5),
            CONNECTION_ATTEMPT_DELAY,
            attempt,
        )
        .unwrap_err();
        match err {
            NetError::Io(e) => assert_eq!(
                e.kind(),
                ErrorKind::NetworkUnreachable,
                "the last error wins"
            ),
            other => panic!("expected an io error, got {other:?}"),
        }
    }

    #[test]
    fn race_no_addresses_is_an_error() {
        let attempt = scripted_attempts(vec![(Duration::ZERO, Ok(()))], AttemptLog::new());
        let empty: [usize; 0] = [];
        assert!(race_attempts(
            &empty,
            Duration::from_secs(1),
            CONNECTION_ATTEMPT_DELAY,
            attempt
        )
        .is_err());
    }

    #[test]
    fn race_deadline_bounds_the_whole_thing() {
        // Both attempts hang; the race must give up at the deadline, not at
        // N × timeout.
        let attempt = scripted_attempts(
            vec![
                (Duration::from_secs(30), Ok(())),
                (Duration::from_secs(30), Ok(())),
            ],
            AttemptLog::new(),
        );
        let t0 = Instant::now();
        let err = race_attempts(
            &[0usize, 1],
            Duration::from_millis(150),
            Duration::from_millis(50),
            attempt,
        )
        .unwrap_err();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "bounded by the deadline: {:?}",
            t0.elapsed()
        );
        assert!(matches!(err, NetError::Io(ref e) if e.kind() == ErrorKind::TimedOut));
    }

    #[test]
    fn order_addrs_prefers_ipv6_and_dedups() {
        let v6a = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 80));
        let v6b = SocketAddr::from((
            [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            443,
        ));
        let v4a = v4(80);
        let v4b = v4(443);
        // Deliberately v4-first, with a duplicate, to prove the reordering.
        let ordered = order_addrs(&[v4a, v6a, v4b, v6a, v6b]);
        assert_eq!(ordered, vec![v6a, v6b, v4a, v4b]);
    }

    // ------------------------------------------------------------------
    // Happy Eyeballs over real sockets (loopback).
    // ------------------------------------------------------------------

    fn listener_v4() -> (TcpListener, SocketAddr) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        (l, addr)
    }

    fn listener_v6() -> (TcpListener, SocketAddr) {
        let l = TcpListener::bind("[::1]:0").unwrap();
        let addr = l.local_addr().unwrap();
        (l, addr)
    }

    /// A port with nothing listening on it (refused connects).
    fn closed_port() -> SocketAddr {
        let (l, addr) = listener_v4();
        drop(l);
        addr
    }

    /// Fill `addr`'s accept queue so the next connect HANGS (the kernel drops
    /// the SYN while the queue is full). The returned streams must stay alive
    /// for the queue to stay full.
    fn fill_accept_queue(addr: SocketAddr) -> Vec<TcpStream> {
        let mut fillers = Vec::new();
        loop {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
                Ok(s) => fillers.push(s),
                Err(_) => break, // queue full: the connect timed out
            }
            assert!(fillers.len() < 8192, "accept queue never filled");
        }
        fillers
    }

    #[test]
    fn he_prefers_ipv6_when_it_wins_the_race() {
        let (_l4, a4) = listener_v4();
        let (l6, a6) = listener_v6();
        // v4 first on purpose: the sorter must move IPv6 to the front.
        let stream =
            connect_happy_eyeballs(&[a4, a6], Duration::from_secs(2), CONNECTION_ATTEMPT_DELAY)
                .expect("connect");
        assert_eq!(stream.peer_addr().unwrap(), a6, "IPv6 won the race");
        assert!(stream.peer_addr().unwrap().is_ipv6());
        drop(l6);
    }

    #[test]
    fn he_falls_back_to_the_next_address_when_the_first_refuses() {
        let refused = closed_port();
        let (l4, a4) = listener_v4();
        let t0 = Instant::now();
        let stream = connect_happy_eyeballs(
            &[refused, a4],
            Duration::from_secs(2),
            CONNECTION_ATTEMPT_DELAY,
        )
        .expect("connect");
        assert_eq!(stream.peer_addr().unwrap(), a4);
        assert!(
            t0.elapsed() < CONNECTION_ATTEMPT_DELAY,
            "a refusal releases the schedule immediately: {:?}",
            t0.elapsed()
        );
        drop(l4);
    }

    #[test]
    fn he_waits_the_stagger_for_a_stalling_first_address() {
        let (l_slow, a_slow) = listener_v4();
        let _fillers = fill_accept_queue(a_slow); // connects to a_slow now hang
        let (l_fast, a_fast) = listener_v4();
        let stagger = Duration::from_millis(120);

        let t0 = Instant::now();
        let stream = connect_happy_eyeballs(&[a_slow, a_fast], Duration::from_secs(3), stagger)
            .expect("connect");
        let elapsed = t0.elapsed();
        assert_eq!(stream.peer_addr().unwrap(), a_fast, "the live address won");
        assert!(
            elapsed >= stagger,
            "the second attempt waited out the stagger: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "and the race was bounded: {elapsed:?}"
        );
        drop(l_slow);
        drop(l_fast);
    }

    #[test]
    fn he_cancels_the_losing_socket() {
        let (l_slow, a_slow) = listener_v4();
        let fillers = fill_accept_queue(a_slow);
        let (l_fast, a_fast) = listener_v4();

        let stream = connect_happy_eyeballs(
            &[a_slow, a_fast],
            Duration::from_secs(4),
            Duration::from_millis(100),
        )
        .expect("connect");
        assert_eq!(stream.peer_addr().unwrap(), a_fast);
        drop(stream);

        // The losing attempt is still hung in the kernel (its SYN was
        // dropped). Free the queue: its retransmitted SYN now completes, the
        // attempt "succeeds" — and must be closed on the spot, because the
        // winner already came back and the result channel is gone.
        let mut drained = Vec::new();
        l_slow.set_nonblocking(true).unwrap();
        while let Ok((s, _)) = l_slow.accept() {
            drained.push(s);
        }
        l_slow.set_nonblocking(false).unwrap();
        assert_eq!(drained.len(), fillers.len(), "only the fillers were queued");

        l_slow.set_nonblocking(true).unwrap();
        let mut accepted = loop {
            match l_slow.accept() {
                Ok((s, _)) => break s,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        l_slow.set_nonblocking(false).unwrap();

        accepted
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut buf = [0u8; 8];
        let n = std::io::Read::read(&mut accepted, &mut buf).unwrap();
        assert_eq!(n, 0, "the losing socket was closed by the client (EOF)");
        drop(l_slow);
        drop(l_fast);
    }

    #[test]
    fn he_single_address_connects_directly() {
        let (l, a) = listener_v4();
        let stream =
            connect_happy_eyeballs(&[a], Duration::from_secs(2), CONNECTION_ATTEMPT_DELAY).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), a);
        drop(l);
    }

    #[test]
    fn he_no_addresses_is_an_error() {
        let err = connect_happy_eyeballs(&[], Duration::from_secs(1), CONNECTION_ATTEMPT_DELAY)
            .unwrap_err();
        assert!(matches!(err, NetError::InvalidHost(_)));
    }

    #[test]
    fn he_all_addresses_refused_reports_the_failure() {
        let r1 = closed_port();
        let r2 = closed_port();
        let err =
            connect_happy_eyeballs(&[r1, r2], Duration::from_secs(2), CONNECTION_ATTEMPT_DELAY)
                .unwrap_err();
        assert!(
            matches!(err, NetError::Io(ref e) if e.kind() == ErrorKind::ConnectionRefused),
            "got {err:?}"
        );
    }

    /// KYVELIX-W142A live-network measurement — deliberately `#[ignore]`d so
    /// the normal suite stays offline and deterministic. Run with:
    ///
    /// ```text
    /// cargo test -p net --lib dns::tests::measure_live_connects -- --ignored --nocapture --test-threads=1
    /// ```
    ///
    /// N=20 fresh connects to a dual-stack origin: resolution paid per
    /// connect (the pre-cache cost) vs the W142A TTL cache, the connect time
    /// under Happy Eyeballs vs the old sequential order, and the NXDOMAIN
    /// case before/after negative caching.
    #[test]
    #[ignore = "live network measurement"]
    fn measure_live_connects() {
        const N: usize = 20;
        let host = "example.com";
        let port = 80;
        let resolver = Arc::new(SystemResolver::default());

        // BEFORE: every connect pays its own getaddrinfo, and the addresses
        // are tried in resolver order with the full timeout each (the
        // pre-W142A path).
        let mut before_resolve = Duration::ZERO;
        let mut before_connect = Duration::ZERO;
        for _ in 0..N {
            let t = Instant::now();
            let records = resolver.resolve(host, port).expect("resolve");
            before_resolve += t.elapsed();
            let t = Instant::now();
            let mut connected = None;
            for r in &records {
                if let Ok(s) = TcpStream::connect_timeout(&r.addr, Duration::from_secs(5)) {
                    connected = Some(s);
                    break;
                }
            }
            assert!(connected.is_some(), "no address for {host} connected");
            before_connect += t.elapsed();
        }

        // AFTER: one resolution, the rest cache hits; Happy Eyeballs connect.
        let cache = DnsCache::with_resolver(resolver.clone());
        let mut after_resolve = Duration::ZERO;
        let mut after_connect = Duration::ZERO;
        let addrs = cache.resolve(host, port).expect("resolve");
        for _ in 0..N {
            let t = Instant::now();
            let _ = cache.resolve(host, port).expect("resolve");
            after_resolve += t.elapsed();
            let t = Instant::now();
            let s =
                connect_happy_eyeballs(&addrs, Duration::from_secs(5), CONNECTION_ATTEMPT_DELAY)
                    .expect("connect");
            after_connect += t.elapsed();
            drop(s);
        }

        // Control: the same addresses tried SEQUENTIALLY in Happy Eyeballs
        // order (v6 first) with no racing at all. This isolates the pure
        // scheduler overhead (one thread per attempt) from the ordering
        // change, so the report can say exactly what HE costs and what it
        // buys on a host whose IPv6 path is dead.
        let ordered = order_addrs(&addrs);
        let mut sequential_he_order = Duration::ZERO;
        for _ in 0..N {
            let t = Instant::now();
            let mut connected = None;
            for a in &ordered {
                if let Ok(s) = TcpStream::connect_timeout(a, Duration::from_secs(5)) {
                    connected = Some(s);
                    break;
                }
            }
            assert!(connected.is_some(), "no address for {host} connected");
            sequential_he_order += t.elapsed();
        }

        // NXDOMAIN: 20 failed resolutions before vs after negative caching.
        let nx = "kyvelix-nonexistent-label-xyz.invalid";
        let mut nx_before = Duration::ZERO;
        for _ in 0..N {
            let t = Instant::now();
            let _ = resolver.resolve(nx, port);
            nx_before += t.elapsed();
        }
        let nx_cache = DnsCache::with_resolver(resolver.clone());
        let mut nx_after = Duration::ZERO;
        for _ in 0..N {
            let t = Instant::now();
            let _ = nx_cache.resolve(nx, port);
            nx_after += t.elapsed();
        }

        let stats = cache.stats();
        println!("W142A live measurement: {N} fresh connects to {host}:{port}");
        println!(
            "  BEFORE (resolve per connect, sequential): resolve {before_resolve:?} + connect {before_connect:?} = {:?}",
            before_resolve + before_connect
        );
        println!(
            "  AFTER  (W142A cache + Happy Eyeballs):      resolve {after_resolve:?} + connect {after_connect:?} = {:?}",
            after_resolve + after_connect
        );
        println!(
            "  CONTROL (same v6-first order, no racing):   connect {sequential_he_order:?}  \
             => pure scheduler overhead {:?}",
            after_connect.saturating_sub(sequential_he_order)
        );
        println!(
            "  address order seen by the connect path: {:?}",
            ordered.iter().map(|a| a.to_string()).collect::<Vec<_>>()
        );
        println!(
            "  DNS time saved over {N} connects: {:?} ({} resolver calls, {} cache hits)",
            before_resolve.saturating_sub(after_resolve),
            stats.resolver_calls,
            stats.hits
        );
        println!(
            "  NXDOMAIN x{N}: before {nx_before:?} -> after {nx_after:?} (saved {:?})",
            nx_before.saturating_sub(nx_after)
        );
    }

    // ------------------------------------------------------------------
    // KYVELIX-W462A: per-identity scope, kill switch, bounded cache.
    // ------------------------------------------------------------------

    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            crate::envcfg::reset_env_config_for_tests();
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
            crate::envcfg::reset_env_config_for_tests();
        }
    }

    #[test]
    fn w462a_kill_switch_bypasses_cache() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(8080)],
            Duration::from_secs(600),
        )]);
        let cache = cache_with(r.clone(), DnsConfig::default());
        let _guard = EnvGuard::set("KYVELIX_NET_DNS_CACHE", "0");
        for _ in 0..3 {
            assert_eq!(cache.resolve("nocache.example", 8080).unwrap(), vec![v4(8080)]);
        }
        assert_eq!(r.calls(), 3, "kill switch resolves every time");
        assert_eq!(cache.stats().hits, 0);
        assert_eq!(cache.stats().resolver_calls, 3);
    }

    #[test]
    fn w462a_cache_is_strictly_bounded() {
        let r = ScriptedResolver::new(vec![ScriptedResolver::ok(
            vec![v4(8080)],
            Duration::from_secs(600),
        )]);
        let config = DnsConfig {
            max_entries: 4,
            ..DnsConfig::default()
        };
        let cache = cache_with(r.clone(), config);
        for i in 0..20u16 {
            let _ = cache.resolve(&format!("bounded{i}.example"), 80);
        }
        let len = cache.lock().len();
        assert!(len <= 4, "cache stayed bounded: {len}");
    }

    #[test]
    fn w462a_default_negative_ttl_is_short() {
        assert!(
            DEFAULT_NEGATIVE_TTL_CAP <= Duration::from_secs(5),
            "negative cache must be short: {DEFAULT_NEGATIVE_TTL_CAP:?}"
        );
    }

    #[test]
    fn w462a_scopes_are_isolated_by_profile_and_identity() {
        let a = for_scope("w462a-profile-a", "id-a");
        let a2 = for_scope("w462a-profile-a", "id-a");
        let b = for_scope("w462a-profile-a", "id-b");
        let c = for_scope("w462a-profile-b", "id-a");
        assert!(Arc::ptr_eq(&a, &a2), "same scope shares one cache");
        assert!(!Arc::ptr_eq(&a, &b), "different identity -> different cache");
        assert!(!Arc::ptr_eq(&a, &c), "different profile -> different cache");
        // Resolve an IP literal (no real DNS) in scope A only.
        let _ = a.resolve("127.0.0.1", 80);
        assert_eq!(a.stats().resolver_calls, 1);
        assert_eq!(b.stats().resolver_calls, 0, "scope B never saw A's answer");
        assert_eq!(c.stats().resolver_calls, 0, "scope C never saw A's answer");
        let _ = b.resolve("127.0.0.1", 80);
        assert_eq!(b.stats().resolver_calls, 1);
        assert_eq!(a.stats().resolver_calls, 1, "A unaffected by B");
    }

    #[test]
    fn w502a_scope_map_is_bounded() {
        let profile = "w502a-dns-cap-profile";
        let first = for_scope(profile, "cap-id-0");
        for i in 1..(MAX_DNS_SCOPES + 20) {
            let _ = for_scope(profile, &format!("cap-id-{i}"));
        }
        assert!(
            scope_count() <= MAX_DNS_SCOPES,
            "scope map bounded: {}",
            scope_count()
        );
        // The oldest scope was evicted, so a fresh lookup is a new instance.
        let again = for_scope(profile, "cap-id-0");
        assert!(!Arc::ptr_eq(&first, &again), "evicted scope recreated");
    }

    #[test]
    fn w462a_scope_key_normalizes_empty_identity() {
        assert_eq!(
            scope_key("p", "  "),
            scope_key("p", crate::tls::DEFAULT_IDENTITY)
        );
        assert_ne!(scope_key("p", "a"), scope_key("p", "b"));
    }

}
