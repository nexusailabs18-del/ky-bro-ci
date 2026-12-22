//! TLS session-resumption cache (KYVELIX-W138A, identity-partitioned W139A).
//!
//! Chrome resumes: a second connection to an origin it has already talked to
//! skips the certificate exchange and the key exchange entirely (an
//! *abbreviated* handshake — one round trip instead of two, and a few hundred
//! bytes instead of a few kilobytes). W137A found that this engine never
//! resumed: every reconnect paid a full handshake.
//!
//! BoringSSL gives a client **no** internal session cache — `ssl_update_cache`
//! skips the internal path entirely for clients and only fires the
//! `new_session_cb`. So resumption is caller-driven, and this module is the
//! caller:
//!
//!  * **harvest** — [`tls::harvest_new_session`] is installed as the
//!    `SSL_CTX` new-session callback. It fires when the peer's
//!    `NewSessionTicket` is processed (TLS 1.3: during the first `SSL_read`
//!    after the handshake; TLS 1.2: at handshake completion) and parks the
//!    session in this store, keyed by origin **and identity**.
//!  * **offer** — [`tls::TlsConnector::wrap_with_alpn_on`] looks the key up
//!    and hands the session to `SSL_set_session` *before* `SSL_connect`.
//!
//! Keys are `(origin, identity)`:
//!
//!  * **origin** is `host[:port]`, lowercased with any trailing root dot
//!    stripped, so `Example.COM.`, `example.com` and `example.com:443` all
//!    share one entry while `example.com:8443` gets its own (a session is bound
//!    to the server's identity, and a different port is a different server as
//!    far as the cache is concerned).
//!  * **identity** is the persona/identity the connection runs under
//!    ([`tls::TlsConfig::identity`], KYVELIX-W139A). The cache is
//!    process-global, so without this half of the key a session harvested by
//!    one identity would be offered to every other identity talking to the
//!    same origin — a cross-identity correlation leak (readme §16.1.6:
//!    "cross-identity reuse = correlation leak"). Two identities therefore
//!    never share a session, even to the same origin, while the same identity
//!    resumes no matter which connector instance it arrives on.
//!
//! Refcounting: [`boringssl::Session`] owns exactly one `SSL_SESSION` reference
//! and releases it on drop, so replacing or evicting an entry is a plain
//! `HashMap` insert — no manual `SSL_SESSION_free` bookkeeping.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use boringssl::Session;

/// Re-exported from [`crate::tls`] so the cache-side API names the same
/// constant the config does (one spelling, two import paths).
pub use crate::tls::DEFAULT_IDENTITY;

/// What to do with a session once it has been offered on a reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionReusePolicy {
    /// Keep offering the same session on every reconnect. Maximum throughput;
    /// the trade-off is that a passive observer can correlate the engine's
    /// connections to an origin across reconnects.
    Reuse,
    /// Retire a session after it has been offered once. This is what
    /// BoringSSL's `include/openssl/ssl.h` recommends for TLS 1.3 ("clients use
    /// sessions at most once") and what Chrome effectively does — it just gets
    /// several tickets per connection so it can still resume repeatedly.
    SingleUse,
}

impl Default for SessionReusePolicy {
    fn default() -> Self {
        // One ticket per connection is what this engine harvests, so `SingleUse`
        // would turn every second reconnect into a full handshake. `Reuse` is
        // the throughput-first default; `SingleUse` is one call away.
        Self::Reuse
    }
}

/// One cached session plus the bookkeeping the policy needs.
struct Entry {
    session: Session,
    /// Unix seconds at which the session was parked here.
    stored_at: u64,
    /// How many times a session for this key has been offered on a
    /// reconnect. Counted **per key**, not per session object: a server that
    /// renews its ticket on every connection refreshes the entry, and the
    /// useful diagnostic is "this origin+identity has resumed N times", not
    /// "this particular `SSL_SESSION` was offered N times".
    offers: u32,
}

/// The cache key: which **origin** (host[:port], normalized) under which
/// **identity** (persona, normalized).
///
/// Both halves are required. A session is bound to a server's identity *and*
/// to the identity that harvested it, so the pair is the smallest sound key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// Normalized origin: `host` or `host:port`, lowercased, no trailing root
    /// dot. Already normalized by [`cache_key`] — never re-normalized here, so
    /// an origin string round-trips exactly through the harvest callback.
    pub origin: String,
    /// Normalized identity (persona id). Empty/whitespace collapses to
    /// [`DEFAULT_IDENTITY`]; case is preserved (ids are opaque).
    pub identity: String,
}

impl CacheKey {
    /// Builds a key from an already-normalized origin and a raw identity.
    pub fn new(origin: impl Into<String>, identity: impl Into<String>) -> Self {
        let identity = normalize_identity(&identity.into());
        Self {
            origin: origin.into(),
            identity,
        }
    }

    /// The origin half (`host[:port]`).
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The identity half (persona id).
    pub fn identity(&self) -> &str {
        &self.identity
    }
}

impl fmt::Display for CacheKey {
    /// `origin@identity` — the diagnostic spelling (logs, panic messages).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.origin, self.identity)
    }
}

/// Normalizes an identity into a cache-key component.
///
/// Trims surrounding whitespace and collapses empty to [`DEFAULT_IDENTITY`] so
/// a config that never named an identity and one that named `"default"` land
/// in the same partition.
///
/// Public so [`tls::TlsConnector`] can normalize once at construction and
/// stamp the same spelling onto every `SSL` it opens (the harvest callback
/// reads the tag back verbatim).
pub fn normalize_identity(identity: &str) -> String {
    let trimmed = identity.trim();
    if trimmed.is_empty() {
        DEFAULT_IDENTITY.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Process-wide per-(origin, identity) session cache.
pub struct SessionStore {
    inner: Mutex<HashMap<CacheKey, Entry>>,
    /// Upper bound on distinct keys held at once (LRU-by-insertion eviction).
    max_entries: usize,
    policy: Mutex<SessionReusePolicy>,
    /// KYVELIX-W414A: `(key, instant)` for keys whose ticket was offered as
    /// TLS 1.3 early data and rejected by the server. Early data is
    /// suppressed for [`EARLY_REJECT_COOLDOWN`] after the rejection, so a peer
    /// that grants 0-RTT-capable tickets but declines 0-RTT costs one rejected
    /// attempt per cooldown instead of one per request (a fresh ticket would
    /// otherwise clear the mark immediately, since the retry harvests one).
    early_rejected: Mutex<HashMap<CacheKey, Instant>>,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            // 256 keys is well past a tab's working set and keeps the cache
            // itself off the allocation path after warmup.
            max_entries: 256,
            policy: Mutex::new(SessionReusePolicy::default()),
            early_rejected: Mutex::new(HashMap::new()),
        }
    }
}

/// The process-wide session store (lazily created on first use).
pub fn session_store() -> &'static SessionStore {
    static STORE: OnceLock<SessionStore> = OnceLock::new();
    STORE.get_or_init(SessionStore::default)
}

/// KYVELIX-W390A: kill switch for per-profile TLS session-ticket reuse.
///
/// Default ON. `KYVELIX_NET_TLS_TICKETS=0` (also `false` / `off` / `no`,
/// case-insensitive) makes every lookup a miss and every harvest a no-op, so
/// the next connect does a full handshake — the pre-W138A behaviour, available
/// for diagnosis and fingerprint A/B without a rebuild. Read on every
/// acquire/store so a harness can toggle it in-process.
pub fn tickets_enabled() -> bool {
    crate::envcfg::env().tls_tickets
}

/// KYVELIX-W414A: kill switch for TLS 1.3 0-RTT early data.
///
/// Default ON. `KYVELIX_NET_TLS_0RTT=0` (also `false` / `off` / `no`,
/// case-insensitive) disables early data while leaving 1-RTT session
/// resumption untouched. Read on every connect so a harness can toggle it
/// in-process.
/// KYVELIX-W414A: how long a 0-RTT rejection suppresses further early-data
/// offers for the same `(profile, identity, origin)` partition. A transient
/// rejection (replay/age skew) recovers; a peer that always declines costs at
/// most one rejected attempt per window.
pub const EARLY_REJECT_COOLDOWN: Duration = Duration::from_secs(60);

pub fn early_data_enabled() -> bool {
    crate::envcfg::env().tls_0rtt
}

/// KYVELIX-W390A: separator between a profile name and an identity in the
/// cache partition. ASCII unit separator cannot appear in a `PersonaProfile`
/// name or a persona id, so the two components never alias.
pub const PROFILE_IDENTITY_SEPARATOR: char = '\u{1f}';

/// Composes the cache partition from the TLS profile (e.g.
/// `chrome131-win11`) and the caller's identity.
///
/// W139A made the cache `(origin, identity)`; W390A makes the profile a
/// mandatory component too, so two `TlsConfig`s that differ ONLY in
/// `persona_profile` can never offer each other's tickets even when both
/// leave `identity` at its default. An empty profile degrades to the bare
/// identity (keeps `cache_key`'s historical spelling for direct callers).
pub fn partition_identity(identity: &str, profile: &str) -> String {
    let id = normalize_identity(identity);
    let profile = profile.trim();
    if profile.is_empty() {
        id
    } else {
        format!("{profile}{PROFILE_IDENTITY_SEPARATOR}{id}")
    }
}

/// Like [`cache_key`] but with the W390A profile component included.
pub fn cache_key_for(
    host: &str,
    port: Option<u16>,
    identity: &str,
    profile: &str,
) -> CacheKey {
    cache_key(host, port, &partition_identity(identity, profile))
}

/// Builds a cache key for `host`/`port` under `identity`.
///
/// `port` is `None` when the caller only knows the host (the plain
/// `wrap_with_alpn` entry point); the port-aware path always passes it so two
/// different services on one host never share a session.
///
/// The `identity` argument is what keeps identities apart (W139A): the store
/// is process-global, so the identity is the only thing distinguishing two
/// personas' sessions for the very same origin. `TlsConnector` passes the
/// profile-composed identity (W390A); this function keeps accepting a raw
/// identity for direct callers/tests.
pub fn cache_key(host: &str, port: Option<u16>, identity: &str) -> CacheKey {
    // Trim the trailing root label: `example.com.` and `example.com` are the
    // same name and the same server.
    let host = host.trim_end_matches('.');
    let host = host.trim();
    let origin = match port {
        Some(p) => format!("{}:{}", host.to_ascii_lowercase(), p),
        None => host.to_ascii_lowercase(),
    };
    CacheKey::new(origin, identity)
}

impl SessionStore {
    /// Takes a NEW reference to the cached session for `key`, if any.
    ///
    /// This is the offer-side entry point. The returned [`Session`] owns its
    /// own `SSL_SESSION` reference, so the pointer stays valid for as long as
    /// the caller holds it — no matter what other threads do to the cache —
    /// which is what makes handing it to `SSL_set_session` sound.
    ///
    /// The key carries the identity, so a connector only ever offers sessions
    /// harvested under its own identity: a lookup miss (not a hit) is what
    /// forces the full handshake for a different identity.
    ///
    /// Applies the [`SessionReusePolicy`] before returning: under `SingleUse` a
    /// TLS 1.3 session is retired from the cache the moment it is offered.
    pub fn acquire(&self, key: &CacheKey) -> Option<Session> {
        if !tickets_enabled() {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(key)?;
        entry.offers = entry.offers.saturating_add(1);
        let session = Session::from_raw_ref(entry.session.as_ptr())?;
        let retire = *self.policy.lock().unwrap_or_else(|e| e.into_inner())
            == SessionReusePolicy::SingleUse
            && entry.session.should_be_single_use();
        if retire {
            guard.remove(key);
        }
        Some(session)
    }

    /// Parks `session` under `key`, replacing (and freeing) any older one.
    ///
    /// A server that renews a ticket on every connection simply overwrites the
    /// entry, which is exactly the desired refresh behaviour — the newest
    /// ticket is the best one to offer. The per-key offer counter survives the
    /// refresh so it keeps counting reconnects for the origin+identity.
    pub fn store(&self, key: &CacheKey, session: Session) {
        if !tickets_enabled() {
            return;
        }
        let now = unix_now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(key) && guard.len() >= self.max_entries {
            self.evict_oldest(&mut guard);
        }
        let offers = guard.get(key).map_or(0, |e| e.offers);
        guard.insert(
            key.clone(),
            Entry {
                session,
                stored_at: now,
                offers,
            },
        );
        }

    /// KYVELIX-W414A: mark `key` as having had early data rejected, starting
    /// the cooldown during which further 0-RTT offers are suppressed.
    pub fn mark_early_data_rejected(&self, key: &CacheKey) {
        let mut guard = self.early_rejected.lock().unwrap_or_else(|e| e.into_inner());
        // KYVELIX-W475A: drop expired cooldown marks so a long-lived process
        // visiting many origins does not accumulate them forever.
        if guard.len() > 64 {
            guard.retain(|_, at| at.elapsed() < EARLY_REJECT_COOLDOWN);
        }
        guard.insert(key.clone(), Instant::now());
    }

    /// KYVELIX-W414A: whether `key` is inside a 0-RTT rejection cooldown (so
    /// early data must be skipped for it). Expired marks are dropped here.
    pub fn early_data_rejected(&self, key: &CacheKey) -> bool {
        let mut guard = self.early_rejected.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(key) {
            Some(at) if at.elapsed() < EARLY_REJECT_COOLDOWN => true,
            Some(_) => {
                guard.remove(key);
                false
            }
            None => false,
        }
    }

    /// Drops the cached session for `key`, if any.
    pub fn remove(&self, key: &CacheKey) -> bool {
        self.early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
            .is_some()
    }

    /// Empties the cache (every parked `SSL_SESSION` is released).
    pub fn clear(&self) -> usize {
        self.early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = guard.len();
        guard.clear();
        n
    }

    /// Number of (origin, identity) pairs with a cached session.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// True when no session is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The keys currently holding a session.
    pub fn keys(&self) -> Vec<CacheKey> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// How many times a session for `key` has been offered on a reconnect.
    pub fn offers(&self, key: &CacheKey) -> u32 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map_or(0, |e| e.offers)
    }

    /// The id (TLS 1.2) / ticket (TLS 1.3) bytes cached for `key`.
    ///
    /// Diagnostics and tests: a changed id proves the entry was retired and
    /// re-harvested rather than reused.
    pub fn session_id(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|e| e.session.id())
    }

    /// Drops every session whose peer-granted lifetime has elapsed.
    /// Returns the number dropped.
    pub fn prune_expired(&self) -> usize {
        let now = unix_now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|_, e| !e.session.is_expired(now));
        before - guard.len()
    }

    /// Upper bound on distinct keys held at once.
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Current reuse policy.
    pub fn policy(&self) -> SessionReusePolicy {
        *self.policy.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets the reuse policy.
    pub fn set_policy(&self, policy: SessionReusePolicy) {
        *self.policy.lock().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Evicts the oldest entry. Caller holds the lock.
    fn evict_oldest(&self, guard: &mut HashMap<CacheKey, Entry>) {
        if let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, e)| e.stored_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
    }
}

/// Current wall-clock time as unix seconds (0 if the clock predates the epoch).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_normalizes_host_case_and_root_dot() {
        assert_eq!(
            cache_key("Example.COM", Some(443), "default"),
            cache_key("example.com.", Some(443), "default")
        );
        assert_eq!(
            cache_key("  example.com  ", Some(443), "default"),
            cache_key("example.com", Some(443), "default")
        );
    }

    #[test]
    fn cache_key_separates_ports() {
        // Two services on one host are two servers as far as the cache is
        // concerned — they must never share a session.
        assert_ne!(
            cache_key("example.com", Some(443), "default"),
            cache_key("example.com", Some(8443), "default")
        );
        assert_ne!(
            cache_key("example.com", Some(443), "default"),
            cache_key("example.com", None, "default")
        );
    }

    #[test]
    fn cache_key_is_stable_for_the_same_origin() {
        // The whole point: a reconnect must compute the SAME key.
        let a = cache_key("example.com", Some(443), "default");
        let b = cache_key("EXAMPLE.com.", Some(443), "default");
        assert_eq!(a, b);
    }

    #[test]
    fn cache_key_separates_identities() {
        // W139A: the process-global cache must never hand one identity's
        // session to another. Same origin, different identity → different key.
        let a = cache_key("example.com", Some(443), "persona-a");
        let b = cache_key("example.com", Some(443), "persona-b");
        assert_ne!(a, b, "two identities must not share a cache entry");
        assert_eq!(a.origin(), b.origin());
        assert_ne!(a.identity(), b.identity());
        // Same identity spelled the same way → same key (that is the resume
        // path, and it must survive connector instances).
        assert_eq!(a, cache_key("example.com", Some(443), "persona-a"));
    }

    #[test]
    fn identity_normalizes_to_the_default_partition() {
        // An unnamed identity and the literal default are ONE partition, not
        // two — otherwise a connector that never set an identity would stop
        // resuming sessions harvested by the default connector.
        assert_eq!(
            cache_key("example.com", Some(443), ""),
            cache_key("example.com", Some(443), DEFAULT_IDENTITY)
        );
        assert_eq!(
            cache_key("example.com", Some(443), "   "),
            cache_key("example.com", Some(443), DEFAULT_IDENTITY)
        );
        // Surrounding whitespace never makes a new partition either.
        assert_eq!(
            cache_key("example.com", Some(443), " persona-a "),
            cache_key("example.com", Some(443), "persona-a")
        );
        // Case is preserved: persona ids are opaque, not hostnames.
        assert_ne!(
            cache_key("example.com", Some(443), "Persona-A"),
            cache_key("example.com", Some(443), "persona-a")
        );
    }

    #[test]
    fn cache_key_display_names_both_halves() {
        let key = cache_key("Example.com", Some(443), "persona-a");
        assert_eq!(key.to_string(), "example.com:443@persona-a");
    }

    #[test]
    fn empty_store_acquires_nothing() {
        let store = SessionStore::default();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        // `acquire` cannot be exercised without a live handshake (it needs a
        // real `SSL_SESSION`); the map paths around it are covered below.
        let key = cache_key("example.com", Some(443), "default");
        assert!(!store.remove(&key));
        assert_eq!(store.prune_expired(), 0);
        assert_eq!(store.offers(&key), 0);
        assert!(store.session_id(&key).is_none());
    }

    #[test]
    fn clear_empties_the_cache() {
        let store = SessionStore::default();
        // No sessions to park without a live handshake; exercise the map paths
        // through the key API instead.
        assert_eq!(store.clear(), 0);
        assert!(store.keys().is_empty());
        let key = cache_key("nope", None, "default");
        assert_eq!(store.offers(&key), 0);
    }

    #[test]
    fn default_policy_is_reuse() {
        assert_eq!(SessionStore::default().policy(), SessionReusePolicy::Reuse);
        assert_eq!(SessionReusePolicy::default(), SessionReusePolicy::Reuse);
    }

    #[test]
    fn policy_round_trips() {
        let store = SessionStore::default();
        store.set_policy(SessionReusePolicy::SingleUse);
        assert_eq!(store.policy(), SessionReusePolicy::SingleUse);
        store.set_policy(SessionReusePolicy::Reuse);
        assert_eq!(store.policy(), SessionReusePolicy::Reuse);
    }

    #[test]
    fn default_bounds_are_sane() {
        let store = SessionStore::default();
        assert_eq!(store.max_entries(), 256);
    }

    #[test]
    fn profile_is_part_of_the_partition() {
        // W390A: same origin, same identity, DIFFERENT profile → different
        // key. Without this, two profiles that leave `identity` at its
        // default would offer each other's tickets.
        let win = cache_key_for("example.com", Some(443), "default", "chrome131-win11");
        let ff = cache_key_for("example.com", Some(443), "default", "firefox-linux");
        assert_ne!(win, ff, "profiles must never share a ticket partition");
        assert_eq!(win.origin(), ff.origin());
        assert_eq!(
            win,
            cache_key_for("EXAMPLE.com.", Some(443), "default", "chrome131-win11"),
            "origin normalization still applies"
        );
    }

    #[test]
    fn empty_profile_degrades_to_the_bare_identity() {
        let bare = cache_key("example.com", Some(443), "persona-a");
        assert_eq!(bare, cache_key_for("example.com", Some(443), "persona-a", ""));
        assert_eq!(
            partition_identity(" persona-a ", ""),
            "persona-a",
            "identity normalization still applies"
        );
        assert_eq!(
            partition_identity("", "firefox-linux"),
            format!("firefox-linux{}default", PROFILE_IDENTITY_SEPARATOR)
        );
    }
}
