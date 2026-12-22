//! KYVELIX-W497A: per-identity QUIC session resumption + 0-RTT store.
//!
//! The BoringSSL QUIC glue ([`super::bsl_session`]) harvests TLS 1.3
//! `NewSessionTicket`s through the `SSL_CTX` new-session callback and offers
//! them back with `SSL_set_session` on the next connection to the same
//! `(profile, identity, host:port)` partition. The partition is the same
//! W390A/W401A key the TCP ticket cache and the shared pools use, so two
//! identities (or two profiles) never resume each other's QUIC sessions.
//!
//! The store also keeps the peer's QUIC transport parameters from the
//! connection that harvested the ticket: quinn-proto needs them to send 0-RTT
//! packets before the ServerHello arrives (RFC 9000 §7.4.1). A 60 s
//! per-key rejection cooldown mirrors W414A's TCP 0-RTT behaviour: a server
//! that grants 0-RTT-capable tickets but declines early data costs one
//! rejected attempt per window, not one per request.
//!
//! Kill switches (read live on every lookup/store):
//! * `KYVELIX_NET_H3_RESUME=0` — disable QUIC session resumption entirely
//!   (full handshake every time, pre-W497A behaviour).
//! * `KYVELIX_NET_H3_0RTT=0` — keep 1-RTT resumption, disable 0-RTT offers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use boringssl::Session;

use crate::tls::session::{cache_key_for, CacheKey};

/// How long a 0-RTT rejection suppresses further early-data offers for the
/// same `(profile, identity, host:port)` partition (same as W414A TCP).
pub const EARLY_REJECT_COOLDOWN: Duration = Duration::from_secs(60);

/// Upper bound on distinct cached QUIC sessions (LRU-by-insertion eviction).
const MAX_ENTRIES: usize = 256;

/// `KYVELIX_NET_H3_RESUME=0` disables QUIC session resumption (and 0-RTT).
pub fn resume_enabled() -> bool {
    crate::envcfg::env().h3_resume
}

/// `KYVELIX_NET_H3_0RTT=0` disables 0-RTT early data only.
pub fn early_data_enabled() -> bool {
    crate::envcfg::env().h3_0rtt
}

/// The cache key for a QUIC origin under `(profile, identity)`.
pub fn key_for(host: &str, port: u16, identity: &str, profile: &str) -> CacheKey {
    cache_key_for(host, Some(port), identity, profile)
}

// KYVELIX-W497A diagnostics counters (process-wide, monotonic).
static OFFERS: AtomicU64 = AtomicU64::new(0);
static ACCEPTED: AtomicU64 = AtomicU64::new(0);
static REJECTED: AtomicU64 = AtomicU64::new(0);
static RESUMED: AtomicU64 = AtomicU64::new(0);

pub fn note_offer() {
    OFFERS.fetch_add(1, Ordering::Relaxed);
}
pub fn note_accepted() {
    ACCEPTED.fetch_add(1, Ordering::Relaxed);
}
pub fn note_rejected() {
    REJECTED.fetch_add(1, Ordering::Relaxed);
}
pub fn note_resumed() {
    RESUMED.fetch_add(1, Ordering::Relaxed);
}
/// `(0-RTT offers, 0-RTT accepted, 0-RTT rejected, resumed handshakes)`.
pub fn counters() -> (u64, u64, u64, u64) {
    (
        OFFERS.load(Ordering::Relaxed),
        ACCEPTED.load(Ordering::Relaxed),
        REJECTED.load(Ordering::Relaxed),
        RESUMED.load(Ordering::Relaxed),
    )
}

struct Entry {
    session: Session,
    /// Peer QUIC transport parameters from the connection that harvested the
    /// ticket (needed by quinn-proto to send 0-RTT before ServerHello).
    peer_params: Vec<u8>,
    stored_at: Instant,
}

/// Process-wide per-(profile, identity, host:port) QUIC session cache.
pub struct QuicSessionStore {
    inner: Mutex<HashMap<CacheKey, Entry>>,
    /// `(key, instant)` for keys whose 0-RTT offer was rejected. Kept apart
    /// from `inner` so a fresh ticket harvested by the retry does not clear
    /// the cooldown.
    early_rejected: Mutex<HashMap<CacheKey, Instant>>,
}

impl Default for QuicSessionStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            early_rejected: Mutex::new(HashMap::new()),
        }
    }
}

/// The process-wide QUIC session store.
pub fn store() -> &'static QuicSessionStore {
    static STORE: OnceLock<QuicSessionStore> = OnceLock::new();
    STORE.get_or_init(QuicSessionStore::default)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl QuicSessionStore {
    /// Take a new reference to the cached session + its peer transport
    /// parameters for `key`, if any and not expired.
    pub fn acquire(&self, key: &CacheKey) -> Option<(Session, Vec<u8>)> {
        if !resume_enabled() {
            return None;
        }
        let now = now_unix();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .get(key)
            .map(|e| e.session.is_expired(now))
            .unwrap_or(false);
        if expired {
            guard.remove(key);
            return None;
        }
        let entry = guard.get(key)?;
        let session = Session::from_raw_ref(entry.session.as_ptr())?;
        Some((session, entry.peer_params.clone()))
    }

    /// Park a harvested session under `key`, replacing any older one.
    pub fn store(&self, key: &CacheKey, session: Session, peer_params: Vec<u8>) {
        if !resume_enabled() {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_ENTRIES && !guard.contains_key(key) {
            // Evict the oldest insertion (bounded, no allocation in the
            // common case).
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, e)| e.stored_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(
            key.clone(),
            Entry {
                session,
                peer_params,
                stored_at: Instant::now(),
            },
        );
    }

    /// Whether `key` is inside a post-rejection 0-RTT cooldown.
    pub fn early_rejected(&self, key: &CacheKey) -> bool {
        let mut guard = self
            .early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get(key) {
            Some(t) if t.elapsed() < EARLY_REJECT_COOLDOWN => true,
            Some(_) => {
                guard.remove(key);
                false
            }
            None => false,
        }
    }

    /// Record a 0-RTT rejection for `key` (suppresses early data for 60 s).
    pub fn mark_early_rejected(&self, key: &CacheKey) {
        let mut guard = self
            .early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() > 64 {
            guard.retain(|_, t| t.elapsed() < EARLY_REJECT_COOLDOWN);
        }
        guard.insert(key.clone(), Instant::now());
    }

    /// Drop every cached session (tests / diagnostics).
    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// `(cached sessions, keys in 0-RTT cooldown)` — diagnostics.
    pub fn stats(&self) -> (usize, usize) {
        let sessions = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let rejected = self
            .early_rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        (sessions, rejected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_partitioned_by_profile_identity_and_port() {
        let a = key_for("Example.COM.", 443, "id-a", "Chrome131Win11");
        let a2 = key_for("example.com", 443, "id-a", "Chrome131Win11");
        let b = key_for("example.com", 443, "id-b", "Chrome131Win11");
        let c = key_for("example.com", 443, "id-a", "FirefoxLinux");
        let d = key_for("example.com", 8443, "id-a", "Chrome131Win11");
        assert_eq!(a, a2);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    #[test]
    fn early_reject_cooldown_is_per_key() {
        let s = QuicSessionStore::default();
        let k = key_for("example.com", 443, "id-a", "Chrome131Win11");
        let other = key_for("example.com", 443, "id-b", "Chrome131Win11");
        assert!(!s.early_rejected(&k));
        s.mark_early_rejected(&k);
        assert!(s.early_rejected(&k));
        assert!(!s.early_rejected(&other));
        s.clear();
        assert!(!s.early_rejected(&k));
    }
}
