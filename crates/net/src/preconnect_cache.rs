//! KYVELIX-W552A: bounded, TTL/LRU-pruned per-identity preconnect client
//! cache for navigation-time auto-preconnect.
//!
//! cdp keeps its own `PRECONNECT_CLIENTS` map (one `Client` per
//! `(persona_profile, identity)`) that is never pruned at target close; a long
//! scraping run that rotates identities leaks one `Client` (and its caches,
//! cookie jar, timing ring, etc.) per identity forever. This module is the
//! net-side bounded replacement: the same `(profile, identity)` partition
//! (no cross-identity reuse — the key is the single scope key the shared pool,
//! DNS cache, Alt-Svc cache, TLS session cache and H3 pool all use), capped
//! per process (default 16, env `KYVELIX_NET_PRECONNECT_CACHE_MAX` clamped
//! 1..=64) with least-recently-used eviction and an idle TTL (default 120 s,
//! env `KYVELIX_NET_PRECONNECT_CACHE_TTL_MS` clamped 50..=600000).
//!
//! `spawn_preconnect_cached` is a drop-in replacement for cdp's
//! `spawn_preconnect_from_html` body (minus the unbounded map): it scans the
//! document through the memoized `scan_origin_hints`, skips single-origin
//! documents before creating any client, and spawns the preconnect on the
//! bounded shared worker pool via the cached per-identity sibling.
//!
//! Evicted clients are dropped after trimming this tab's own idle
//! connections; per-identity shared scopes are already bounded by their own
//! `ScopeMap` caps, and no identity's state is ever handed to another.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use kyvelix_fp::persona::PersonaProfile;
use url::Url;

use crate::client::{Client, ClientConfig};
use crate::preconnect_pool::PreconnectTask;
use crate::preload::{auto_preconnect_enabled, scan_origin_hints};

#[cfg(test)]
const ENV_MAX_CLIENTS: &str = "KYVELIX_NET_PRECONNECT_CACHE_MAX";
#[cfg(test)]
const ENV_TTL_MS: &str = "KYVELIX_NET_PRECONNECT_CACHE_TTL_MS";

fn cache_max_clients() -> usize {
    crate::envcfg::env().preconnect_cache_max
}

fn cache_ttl() -> Duration {
    Duration::from_millis(crate::envcfg::env().preconnect_cache_ttl_ms)
}

struct Entry {
    key: String,
    client: Arc<Mutex<Client>>,
    last_used: Instant,
}

struct CacheState {
    /// Kept in insertion/touch order only for clarity; eviction picks the
    /// entry with the oldest `last_used`.
    entries: Vec<Entry>,
    hits: u64,
    created: u64,
    evicted: u64,
    expired: u64,
}

static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();

fn cache() -> &'static Mutex<CacheState> {
    CACHE.get_or_init(|| {
        Mutex::new(CacheState {
            entries: Vec::new(),
            hits: 0,
            created: 0,
            evicted: 0,
            expired: 0,
        })
    })
}

fn key_for(profile_name: &str, identity: &str) -> String {
    format!("{profile_name}\u{1f}{identity}")
}

fn prune_locked(st: &mut CacheState, now: Instant, ttl: Duration) {
    let before = st.entries.len();
    st.entries
        .retain(|e| now.saturating_duration_since(e.last_used) < ttl);
    st.expired += (before - st.entries.len()) as u64;
}

/// Trim this client's own idle connections then drop the handle. The shared
/// per-identity pools keep their own bounded scope maps; dropping the Client
/// frees its cache/cookies/timing ring and releases its Arc to those scopes.
fn drop_client(c: Arc<Mutex<Client>>) {
    if let Ok(g) = c.lock() {
        g.trim_idle();
    }
    drop(c);
}

/// Look up (or lazily create) the cached per-identity preconnect client.
/// Returns a fresh `Arc` only for the exact `(profile_name, identity)` key;
/// LRU eviction and idle-TTL pruning bound the map. Public so callers that
/// need the same bounded partition (e.g. cdp's navigation hook) can reuse it;
/// the map itself is net-owned and never exposes cross-identity clients.
pub fn cached_preconnect_client(
    profile_name: &str,
    profile: PersonaProfile,
    identity: &str,
) -> Option<Arc<Mutex<Client>>> {
    let key = key_for(profile_name, identity);
    let ttl = cache_ttl();
    let now = Instant::now();
    {
        let mut st = cache().lock().unwrap_or_else(|p| p.into_inner());
        prune_locked(&mut st, now, ttl);
        if let Some(pos) = st.entries.iter().position(|e| e.key == key) {
            st.entries[pos].last_used = now;
            st.hits += 1;
            return Some(Arc::clone(&st.entries[pos].client));
        }
    }
    // Create the Client outside the cache lock (TlsConnector setup). Two
    // concurrent misses for the same key may create twice; the loser is
    // dropped and the cached instance returned.
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = identity.to_string();
    cfg.tls.persona_profile = profile;
    let client = Client::new(cfg).ok()?;
    let fresh = Arc::new(Mutex::new(client));
    let mut to_drop: Vec<Arc<Mutex<Client>>> = Vec::new();
    {
        let mut st = cache().lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        prune_locked(&mut st, now, ttl);
        if let Some(pos) = st.entries.iter().position(|e| e.key == key) {
            st.entries[pos].last_used = now;
            st.hits += 1;
            let existing = Arc::clone(&st.entries[pos].client);
            drop(st);
            drop_client(fresh);
            return Some(existing);
        }
        let cap = cache_max_clients();
        while st.entries.len() >= cap {
            let Some((idx, _)) = st
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
            else {
                break;
            };
            let gone = st.entries.remove(idx);
            st.evicted += 1;
            to_drop.push(gone.client);
        }
        st.entries.push(Entry {
            key,
            client: Arc::clone(&fresh),
            last_used: now,
        });
        st.created += 1;
    }
    for c in to_drop {
        drop_client(c);
    }
    Some(fresh)
}

/// KYVELIX-W552A: drop-in bounded replacement for cdp's unbounded
/// `PRECONNECT_CLIENTS` + `spawn_preconnect_from_html`: scan the committed
/// document once (memoized), skip single-origin documents without creating a
/// client, then spawn the auto-preconnect on the shared bounded worker pool
/// using the cached per-identity client. Returns `None` when the kill switch
/// is off, the base is not http(s), the document names no other origin, or
/// the bounded work queue is full.
pub fn spawn_preconnect_cached(
    profile_name: &str,
    profile: PersonaProfile,
    identity: &str,
    base: &Url,
    html: &str,
) -> Option<PreconnectTask> {
    if !auto_preconnect_enabled() {
        return None;
    }
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    let hints = scan_origin_hints(base, html);
    let base_origin = base.origin().ascii_serialization();
    if !hints
        .iter()
        .any(|h| h.origin.origin().ascii_serialization() != base_origin)
    {
        return None;
    }
    let client = cached_preconnect_client(profile_name, profile, identity)?;
    let guard = client.lock().ok()?;
    guard.spawn_preconnect_origins_from_hints(base, &hints)
}

/// KYVELIX-W552A: remove every cached client whose idle age exceeds the TTL.
/// Returns how many entries were dropped (and trims their idle connections).
pub fn prune_preconnect_cache() -> usize {
    let ttl = cache_ttl();
    let now = Instant::now();
    let mut gone: Vec<Arc<Mutex<Client>>> = Vec::new();
    let removed;
    {
        let mut st = cache().lock().unwrap_or_else(|p| p.into_inner());
        let before = st.entries.len();
        let mut idx = 0;
        while idx < st.entries.len() {
            if now.saturating_duration_since(st.entries[idx].last_used) >= ttl {
                let e = st.entries.remove(idx);
                st.expired += 1;
                gone.push(e.client);
            } else {
                idx += 1;
            }
        }
        removed = before - st.entries.len();
    }
    for c in gone {
        drop_client(c);
    }
    removed
}

/// KYVELIX-W552A: evict one exact `(profile, identity)` entry (e.g. when a
/// target closes or a persona rotates). Returns true if an entry was removed.
pub fn evict_preconnect_client(profile_name: &str, identity: &str) -> bool {
    let key = key_for(profile_name, identity);
    let evicted = {
        let mut st = cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = st.entries.iter().position(|e| e.key == key) {
            let e = st.entries.remove(pos);
            st.evicted += 1;
            Some(e.client)
        } else {
            None
        }
    };
    match evicted {
        Some(c) => {
            drop_client(c);
            true
        }
        None => false,
    }
}

/// KYVELIX-W552A: drop every cached preconnect client (tests/benchmarks).
pub fn clear_preconnect_cache() {
    let gone: Vec<Arc<Mutex<Client>>> = {
        let mut st = cache().lock().unwrap_or_else(|p| p.into_inner());
        let mut gone = Vec::new();
        for e in st.entries.drain(..) {
            gone.push(e.client);
        }
        st.hits = 0;
        st.created = 0;
        st.evicted = 0;
        st.expired = 0;
        gone
    };
    for c in gone {
        drop_client(c);
    }
}

/// KYVELIX-W552A: number of live cached per-identity preconnect clients.
pub fn preconnect_cache_len() -> usize {
    let st = cache().lock().unwrap_or_else(|p| p.into_inner());
    st.entries.len()
}

/// KYVELIX-W552A: cache diagnostics for tests/measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreconnectCacheStats {
    pub entries: usize,
    pub max_entries: usize,
    pub hits: u64,
    pub created: u64,
    pub evicted: u64,
    pub expired: u64,
}

/// KYVELIX-W552A: snapshot the bounded cache counters.
pub fn preconnect_cache_stats() -> PreconnectCacheStats {
    let st = cache().lock().unwrap_or_else(|p| p.into_inner());
    PreconnectCacheStats {
        entries: st.entries.len(),
        max_entries: cache_max_clients(),
        hits: st.hits,
        created: st.created,
        evicted: st.evicted,
        expired: st.expired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const PROFILE_NAME: &str = "chrome131-win11";

    #[test]
    fn w552a_cache_bounds_entries_lru_and_isolates_identities() {
        clear_preconnect_cache();
        std::env::set_var(ENV_MAX_CLIENTS, "3");
        crate::envcfg::reset_env_config_for_tests();
        let profile = PersonaProfile::Chrome131Win11;

        let a1 = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-a").expect("client");
        let b1 = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-b").expect("client");
        assert!(
            !Arc::ptr_eq(&a1, &b1),
            "different identities must not share a Client"
        );
        let a2 = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-a").expect("client");
        assert!(Arc::ptr_eq(&a1, &a2), "same identity hits cache");

        // Touch b so a is now LRU, then insert c and d to force eviction.
        let _ = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-b").expect("client");
        let _c = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-c").expect("client");
        let _d = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-d").expect("client");
        let st = preconnect_cache_stats();
        assert_eq!(st.entries, 3, "cap enforced: {st:?}");
        assert_eq!(st.max_entries, 3);
        assert_eq!(st.created, 4);
        assert_eq!(st.evicted, 1);
        assert_eq!(st.hits, 2);

        // "a" was evicted: a fresh lookup returns a NEW Client (no reuse).
        let a3 = cached_preconnect_client(PROFILE_NAME, profile, "w552a-iso-a").expect("client");
        assert!(!Arc::ptr_eq(&a1, &a3), "evicted client recreated");
        assert!(preconnect_cache_len() <= 3);

        // Exact-key eviction drops one entry, not the others.
        assert!(evict_preconnect_client(PROFILE_NAME, "w552a-iso-a"));
        assert!(!evict_preconnect_client(PROFILE_NAME, "w552a-iso-a"));
        assert_eq!(preconnect_cache_len(), 2);

        std::env::remove_var(ENV_MAX_CLIENTS);
        crate::envcfg::reset_env_config_for_tests();
        clear_preconnect_cache();
        assert_eq!(preconnect_cache_len(), 0);
    }

    #[test]
    fn w552a_cache_ttl_prunes_idle_entries() {
        clear_preconnect_cache();
        std::env::set_var(ENV_TTL_MS, "50");
        crate::envcfg::reset_env_config_for_tests();
        let profile = PersonaProfile::Chrome131Win11;
        let first = cached_preconnect_client(PROFILE_NAME, profile, "w552a-ttl").expect("client");
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(prune_preconnect_cache(), 1);
        assert_eq!(preconnect_cache_len(), 0);
        let second = cached_preconnect_client(PROFILE_NAME, profile, "w552a-ttl").expect("client");
        assert!(!Arc::ptr_eq(&first, &second), "expired client recreated");
        // TTL also prunes lazily on lookup.
        std::thread::sleep(Duration::from_millis(80));
        let third = cached_preconnect_client(PROFILE_NAME, profile, "w552a-ttl").expect("client");
        assert!(!Arc::ptr_eq(&second, &third));
        assert!(preconnect_cache_stats().expired >= 2);
        std::env::remove_var(ENV_TTL_MS);
        crate::envcfg::reset_env_config_for_tests();
        clear_preconnect_cache();
    }

    #[test]
    fn w552a_cached_spawn_skips_single_origin_without_creating_client() {
        clear_preconnect_cache();
        let profile = PersonaProfile::Chrome131Win11;
        let base = Url::parse("http://doc.invalid/").unwrap();
        assert!(
            spawn_preconnect_cached(
                PROFILE_NAME,
                profile,
                "w552a-single",
                &base,
                "<html><body><p>hello</p></body></html>"
            )
            .is_none(),
            "single-origin document spawns nothing"
        );
        assert_eq!(preconnect_cache_len(), 0, "no client created for no-op");

        // A document naming another origin creates/caches one client; the
        // loopback port refuses fast so the pooled worker finishes quickly.
        let html = r#"<html><head><link rel="preconnect" href="http://127.0.0.1:9/"></head></html>"#;
        let task = spawn_preconnect_cached(
            PROFILE_NAME,
            profile,
            "w552a-multi",
            &base,
            html,
        )
        .expect("spawned");
        let _ = task.join_timeout(Duration::from_millis(1000));
        assert_eq!(preconnect_cache_len(), 1);
        clear_preconnect_cache();
    }

    #[test]
    fn w552a_cache_env_defaults_are_bounded() {
        std::env::remove_var(ENV_MAX_CLIENTS);
        crate::envcfg::reset_env_config_for_tests();
        std::env::remove_var(ENV_TTL_MS);
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(cache_max_clients(), 16);
        assert_eq!(cache_ttl(), Duration::from_millis(120_000));
        std::env::set_var(ENV_MAX_CLIENTS, "9999");
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(cache_max_clients(), 64, "clamped");
        std::env::set_var(ENV_MAX_CLIENTS, "0");
        crate::envcfg::reset_env_config_for_tests();
        assert_eq!(cache_max_clients(), 1, "clamped");
        std::env::remove_var(ENV_MAX_CLIENTS);
        crate::envcfg::reset_env_config_for_tests();
    }
}
