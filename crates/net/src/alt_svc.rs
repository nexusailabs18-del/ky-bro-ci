//! `Alt-Svc` (RFC 7838) parsing and the per-origin alternative-service cache
//! that drives the HTTP/3 upgrade in [`crate::client`].
//!
//! `Alt-Svc` is **advisory**: a server that advertises `h3=":443"` may still
//! refuse (or black-hole) the QUIC connection, so the client treats every H3
//! attempt as best-effort and silently falls back to the unchanged TCP
//! (h2/h1) path on any failure. A broken alternative is put on a cooldown so a
//! dead QUIC path cannot turn into a per-request timeout loop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// RFC 7838 §3 default max-age when the `ma` parameter is absent.
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(86_400);

/// One advertised alternative service: protocol id + where to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltService {
    /// Protocol id, lowercased — `h3`, `h3-29`, `h2`, …
    pub protocol: String,
    /// Host from the alt-authority when the advertisement names one.
    /// `None` means "same host as the origin" (the `h3=":443"` form).
    pub host: Option<String>,
    /// Port from the alt-authority. `None` means "the origin's port".
    pub port: Option<u16>,
}

/// A parsed `Alt-Svc` field value (which may carry several comma-separated
/// alternatives, e.g. `h3=":443"; ma=86400, h3-29=":443"; ma=86400`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AltSvc {
    pub services: Vec<AltService>,
    pub max_age: Duration,
}

impl AltSvc {
    /// Parse an `Alt-Svc` field value. Never fails: malformed alternatives are
    /// skipped, and an unparseable `ma` falls back to [`DEFAULT_MAX_AGE`].
    pub fn parse(value: &str) -> Self {
        let mut out = Self {
            services: Vec::new(),
            max_age: DEFAULT_MAX_AGE,
        };
        for alternative in value.split(',') {
            let mut parts = alternative.split(';');
            let Some(proto_part) = parts.next() else {
                continue;
            };
            let proto_part = proto_part.trim();
            if proto_part.is_empty() {
                continue;
            }
            let Some((proto, authority)) = proto_part.split_once('=') else {
                continue;
            };
            let protocol = proto.trim().to_ascii_lowercase();
            if protocol.is_empty() {
                continue;
            }
            let (host, port) = parse_authority(unquote(authority.trim()));
            out.services.push(AltService {
                protocol,
                host,
                port,
            });
            for param in parts {
                let param = param.trim();
                let (name, raw) = match param.split_once('=') {
                    Some((n, v)) => (n.trim(), unquote(v.trim())),
                    None => (param, ""),
                };
                if name.eq_ignore_ascii_case("ma") {
                    if let Ok(secs) = raw.trim().parse::<u64>() {
                        out.max_age = Duration::from_secs(secs);
                    }
                }
            }
        }
        out
    }

    /// The `h3`/`h3-29` alternative that covers `origin_host`, if any.
    ///
    /// Only host-less (`h3=":443"`) and same-host advertisements qualify: a
    /// cross-host alternative would silently move the connection (and the
    /// certificate validation) to a third party, which is out of scope for the
    /// advisory upgrade. Such entries are still parsed and retained so the
    /// cache stays faithful to what the server said.
    pub fn h3_for(&self, origin_host: &str) -> Option<&AltService> {
        self.services.iter().find(|s| {
            matches!(s.protocol.as_str(), "h3" | "h3-29")
                && s.host
                    .as_deref()
                    .map(|h| h.eq_ignore_ascii_case(origin_host))
                    .unwrap_or(true)
        })
    }
}

/// Strip one layer of surrounding double quotes (RFC 7838 quoted-string).
fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Parse an alt-authority into `(host, port)`. Accepts `:443`,
/// `alt.example.com:443`, `alt.example.com` and `[::1]:443`.
fn parse_authority(authority: &str) -> (Option<String>, Option<u16>) {
    let authority = authority.trim();
    if authority.is_empty() {
        return (None, None);
    }
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let port = rest[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.trim().parse::<u16>().ok());
            return (Some(rest[..end].to_ascii_lowercase()), port);
        }
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => (
            if host.is_empty() {
                None
            } else {
                Some(host.to_ascii_lowercase())
            },
            port.parse::<u16>().ok(),
        ),
        // Bare host, or a host with a non-numeric "port" (malformed): treat the
        // whole token as the host rather than dropping the advertisement.
        _ => (Some(authority.to_ascii_lowercase()), None),
    }
}

/// Cache key for an origin: `host:port`, host lowercased.
pub fn origin_key(host: &str, port: u16) -> String {
    format!("{}:{}", host.to_ascii_lowercase(), port)
}

#[derive(Debug, Clone)]
struct AltSvcEntry {
    services: Vec<AltService>,
    expires_at: Instant,
    /// Set when an H3 attempt failed: skip H3 for this origin until then
    /// (RFC 7838 §5 — a broken alternative must not be retried in a tight loop).
    h3_broken_until: Option<Instant>,
}

/// Per-origin alternative-service cache (Chrome's `AlternativeServiceMap`).
#[derive(Debug, Default)]
pub struct AltSvcCache {
    entries: HashMap<String, AltSvcEntry>,
    /// KYVELIX-W475A: the known-H3 preload is applied once per cache instead
    /// of on every `Client::new` (20 subresource clients each re-locked the
    /// shared cache and re-checked the two seeded origins).
    seeded: bool,
}

impl AltSvcCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn from one `Alt-Svc` field value seen on a response from `origin`.
    ///
    /// `Alt-Svc: clear` (RFC 7838 §4) flushes the origin's entry. A fresh
    /// advertisement inherits any live H3 cooldown, so a server that keeps
    /// advertising a QUIC path we cannot use does not re-arm it.
    pub fn learn(&mut self, origin: &str, value: &str) {
        self.learn_at(origin, value, Instant::now());
    }

    /// [`AltSvcCache::learn`] with an injectable clock (tests).
    pub fn learn_at(&mut self, origin: &str, value: &str, now: Instant) {
        if value.trim().eq_ignore_ascii_case("clear") {
            self.entries.remove(origin);
            return;
        }
        let parsed = AltSvc::parse(value);
        if parsed.services.is_empty() {
            return;
        }
        // KYVELIX-W475A: bound the per-identity cache — drop expired entries
        // once it grows past a page's working set.
        if self.entries.len() > 256 {
            self.entries.retain(|_, e| e.expires_at > now);
        }
        let broken = self
            .entries
            .get(origin)
            .and_then(|e| e.h3_broken_until)
            .filter(|until| *until > now);
        self.entries.insert(
            origin.to_string(),
            AltSvcEntry {
                services: parsed.services,
                expires_at: now + parsed.max_age,
                h3_broken_until: broken,
            },
        );
    }

    /// The H3 target `(connect_host, port)` for `origin`, if a live,
    /// non-cooled-down advertisement covers it.
    pub fn h3_target(&self, origin_host: &str, origin_port: u16) -> Option<(String, u16)> {
        self.h3_target_at(origin_host, origin_port, Instant::now())
    }

    /// [`AltSvcCache::h3_target`] with an injectable clock (tests).
    pub fn h3_target_at(
        &self,
        origin_host: &str,
        origin_port: u16,
        now: Instant,
    ) -> Option<(String, u16)> {
        let entry = self.entries.get(&origin_key(origin_host, origin_port))?;
        if entry.expires_at <= now {
            return None;
        }
        if entry.h3_broken_until.is_some_and(|until| until > now) {
            return None;
        }
        let svc = entry.services.iter().find(|s| {
            matches!(s.protocol.as_str(), "h3" | "h3-29")
                && s.host
                    .as_deref()
                    .map(|h| h.eq_ignore_ascii_case(origin_host))
                    .unwrap_or(true)
        })?;
        Some((
            svc.host
                .clone()
                .unwrap_or_else(|| origin_host.to_ascii_lowercase()),
            svc.port.unwrap_or(origin_port),
        ))
    }

    /// Put `origin`'s H3 alternative on cooldown after a failed attempt.
    pub fn mark_h3_broken(&mut self, origin_host: &str, origin_port: u16, cooldown: Duration) {
        self.mark_h3_broken_at(origin_host, origin_port, cooldown, Instant::now());
    }

    /// [`AltSvcCache::mark_h3_broken`] with an injectable clock (tests).
    pub fn mark_h3_broken_at(
        &mut self,
        origin_host: &str,
        origin_port: u16,
        cooldown: Duration,
        now: Instant,
    ) {
        let key = origin_key(origin_host, origin_port);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.h3_broken_until = Some(now + cooldown);
        }
    }

    /// KYVELIX-W418A: seed the origins Chrome ships in its preloaded QUIC
    /// server list (`google.com`). This lets a cold navigation to a known-H3
    /// origin take the QUIC path immediately instead of paying an h2
    /// handshake first and only upgrading on the next request. Existing
    /// entries (including a live H3 cooldown) are left untouched.
    pub fn seed_known_h3(&mut self) {
        if self.seeded {
            return;
        }
        self.seeded = true;
        let now = Instant::now();
        for host in ["google.com", "www.google.com"] {
            let key = origin_key(host, 443);
            self.entries.entry(key).or_insert_with(|| AltSvcEntry {
                services: vec![AltService {
                    protocol: "h3".into(),
                    host: None,
                    port: Some(443),
                }],
                expires_at: now + Duration::from_secs(30 * 86_400),
                h3_broken_until: None,
            });
        }
    }

    /// Drop every entry (used when a tab/client is torn down).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.seeded = false;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// KYVELIX-W418A: process-wide Alt-Svc caches partitioned by
/// `(persona_profile, identity)` — the W390A/W401A TLS/pool partition. Two
/// tabs of one identity share what they learned; different identities or
/// personas never do.
/// KYVELIX-W502A: cap on live per-identity Alt-Svc caches (LRU eviction).
const MAX_ALT_SVC_SCOPES: usize = 256;

static SHARED_CACHES: OnceLock<Mutex<crate::scope_map::ScopeMap<Arc<Mutex<AltSvcCache>>>>> =
    OnceLock::new();

pub(crate) fn shared_cache(profile: &str, identity: &str) -> Arc<Mutex<AltSvcCache>> {
    let key = format!("{profile}\u{1f}{identity}");
    let map = SHARED_CACHES
        .get_or_init(|| Mutex::new(crate::scope_map::ScopeMap::new(MAX_ALT_SVC_SCOPES)));
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    map.get_or_insert_with(key, || Arc::new(Mutex::new(AltSvcCache::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cloudflare_style() {
        let a = AltSvc::parse(r#"h3=":443"; ma=86400, h3-29=":443"; ma=86400"#);
        assert_eq!(a.max_age, Duration::from_secs(86_400));
        assert_eq!(a.services.len(), 2);
        assert_eq!(a.services[0].protocol, "h3");
        assert_eq!(a.services[0].host, None);
        assert_eq!(a.services[0].port, Some(443));
        assert_eq!(a.services[1].protocol, "h3-29");
        assert!(a.h3_for("example.com").is_some());
    }

    #[test]
    fn parse_bare_and_quoted_forms() {
        let a = AltSvc::parse("h3=:443");
        assert_eq!(a.services[0].port, Some(443));
        assert_eq!(a.services[0].host, None);
        assert_eq!(a.max_age, DEFAULT_MAX_AGE);

        let b = AltSvc::parse("h2=\"alt.example.com:8443\"; ma=60");
        assert_eq!(b.services[0].protocol, "h2");
        assert_eq!(b.services[0].host.as_deref(), Some("alt.example.com"));
        assert_eq!(b.services[0].port, Some(8443));
        assert_eq!(b.max_age, Duration::from_secs(60));
        // Cross-host alternative is not used for the upgrade.
        assert!(b.h3_for("example.com").is_none());
    }

    #[test]
    fn parse_survives_garbage() {
        assert!(AltSvc::parse("").services.is_empty());
        assert!(AltSvc::parse("garbage").services.is_empty());
        assert!(AltSvc::parse("h3").services.is_empty());
        assert!(AltSvc::parse(", , ,").services.is_empty());
        // A malformed `ma` falls back to the default, the service still lands.
        let a = AltSvc::parse("h3=\":443\"; ma=abc");
        assert_eq!(a.services.len(), 1);
        assert_eq!(a.max_age, DEFAULT_MAX_AGE);
    }

    #[test]
    fn parse_ipv6_authority() {
        let a = AltSvc::parse("h3=\"[::1]:8443\"");
        assert_eq!(a.services[0].host.as_deref(), Some("::1"));
        assert_eq!(a.services[0].port, Some(8443));
    }

    #[test]
    fn learn_target_and_expiry() {
        let mut cache = AltSvcCache::new();
        let t0 = Instant::now();
        cache.learn_at("example.com:443", "h3=\":443\"; ma=60", t0);
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0),
            Some(("example.com".into(), 443))
        );
        assert_eq!(
            cache.h3_target_at("EXAMPLE.com", 443, t0 + Duration::from_secs(59)),
            Some(("example.com".into(), 443))
        );
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0 + Duration::from_secs(61)),
            None
        );
        // A different origin is untouched.
        assert_eq!(cache.h3_target_at("other.com", 443, t0), None);
    }

    #[test]
    fn clear_flushes_the_origin() {
        let mut cache = AltSvcCache::new();
        let t0 = Instant::now();
        cache.learn_at("example.com:443", "h3=\":443\"", t0);
        assert_eq!(cache.len(), 1);
        cache.learn_at("example.com:443", "clear", t0);
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.h3_target_at("example.com", 443, t0), None);
    }

    #[test]
    fn broken_cooldown_survives_relearning() {
        let mut cache = AltSvcCache::new();
        let t0 = Instant::now();
        cache.learn_at("example.com:443", "h3=\":443\"; ma=600", t0);
        cache.mark_h3_broken_at("example.com", 443, Duration::from_secs(300), t0);
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0 + Duration::from_secs(1)),
            None
        );
        // The server keeps advertising; the cooldown must not be re-armed.
        cache.learn_at(
            "example.com:443",
            "h3=\":443\"; ma=600",
            t0 + Duration::from_secs(1),
        );
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0 + Duration::from_secs(299)),
            None
        );
        // …and it expires on its own.
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0 + Duration::from_secs(301)),
            Some(("example.com".into(), 443))
        );
    }

    #[test]
    fn known_h3_origins_are_seeded_without_overwriting_state() {
        let mut cache = AltSvcCache::new();
        let now = Instant::now();
        assert!(cache.h3_target_at("google.com", 443, now).is_none());
        cache.seed_known_h3();
        assert_eq!(
            cache.h3_target_at("google.com", 443, now),
            Some(("google.com".into(), 443))
        );
        assert_eq!(
            cache.h3_target_at("www.google.com", 443, now),
            Some(("www.google.com".into(), 443))
        );
        assert!(cache.h3_target_at("example.com", 443, now).is_none());
        // A cooldown on a seeded origin survives a re-seed.
        cache.mark_h3_broken_at("google.com", 443, Duration::from_secs(60), now);
        cache.seed_known_h3();
        assert!(cache.h3_target_at("google.com", 443, now).is_none());
        // Different profiles/identities get distinct shared caches.
        let a = shared_cache("Chrome131Win11", "w418a-profile-a");
        let b = shared_cache("Chrome131Win11", "w418a-profile-b");
        let c = shared_cache("Firefox", "w418a-profile-a");
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[test]
    fn w502a_scope_map_is_bounded() {
        let profile = "w502a-altsvc-cap-profile";
        let first = shared_cache(profile, "cap-id-0");
        for i in 1..(MAX_ALT_SVC_SCOPES + 20) {
            let _ = shared_cache(profile, &format!("cap-id-{i}"));
        }
        let map = SHARED_CACHES.get().expect("caches");
        let map = map.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            map.len() <= MAX_ALT_SVC_SCOPES,
            "alt-svc scope map bounded: {}",
            map.len()
        );
        drop(map);
        let again = shared_cache(profile, "cap-id-0");
        assert!(!Arc::ptr_eq(&first, &again), "evicted alt-svc scope recreated");
    }

    #[test]
    fn only_h3_family_is_an_upgrade() {
        let mut cache = AltSvcCache::new();
        let t0 = Instant::now();
        cache.learn_at("example.com:443", "h2=\":443\"", t0);
        assert_eq!(cache.h3_target_at("example.com", 443, t0), None);
        cache.learn_at("example.com:443", "h3-29=\":443\"", t0);
        assert_eq!(
            cache.h3_target_at("example.com", 443, t0),
            Some(("example.com".into(), 443))
        );
    }
}
