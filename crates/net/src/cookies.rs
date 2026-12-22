//! Cookie jar: RFC 6265 subset — Domain/Path/Secure/HttpOnly/Expires/Max-Age/SameSite parsing,
//! domain & path matching, session vs persistent expiry, plus the credentialed-CORS
//! attachment rules a Chrome-131 browser actually ships: the Fetch credentials-mode
//! gate, SameSite cross-site gating, cookie prefixes and RFC 6265 §5.4 send ordering.
//! Third-party blocking policy and partitioning live in `stor`/policy, not here.

use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use url::Url;

use crate::fetch_metadata::Origin;
use crate::headers::parse_http_date;

/// Fetch's credentials mode (Fetch §2.2.2).
///
/// This is the gate that runs BEFORE any SameSite consideration: it decides
/// whether the jar may attach anything at all to this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CredentialsMode {
    /// Never attach cookies (`credentials: "omit"`).
    Omit,
    /// Attach only when the request is same-origin with its initiator
    /// (`credentials: "same-origin"` — Fetch's default).
    #[default]
    SameOrigin,
    /// Attach whenever SameSite allows it (`credentials: "include"`).
    Include,
}

/// One request a cookie might ride on: the URL plus the context the jar needs
/// to run RFC 6265 §5.4 (attachment) together with the credentialed-CORS rules.
#[derive(Debug, Clone, Copy)]
pub struct CookieRequest<'a> {
    /// The URL being requested.
    pub url: &'a Url,
    /// The origin that caused the request — the document/client Fetch calls the
    /// "initiator". `None` means browser-initiated (address bar, download, a
    /// CDP raw request): there is no other site to be cross-site WITH, so the
    /// request counts as same-site AND same-origin (it is its own client).
    pub initiator: Option<&'a Origin>,
    /// True when this hop is a top-level navigation using a safe method
    /// (GET/HEAD/…) — the one case where a `SameSite=Lax` cookie may cross a
    /// site boundary (RFC 6265bis §5.5.3).
    pub top_level_navigation: bool,
    /// Fetch's credentials mode for this request.
    pub credentials: CredentialsMode,
}

impl<'a> CookieRequest<'a> {
    /// A request with no initiator and `Include` credentials — the historical
    /// [`CookieJar::header_for`] semantics, kept as the default so every
    /// existing caller (including `stor`'s persistent store) behaves exactly
    /// as before.
    pub fn new(url: &'a Url) -> Self {
        Self {
            url,
            initiator: None,
            top_level_navigation: false,
            credentials: CredentialsMode::Include,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// Lowercase, no leading dot. `host_only` restricts to exact host.
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    /// Epoch seconds; `None` = session cookie.
    pub expires: Option<i64>,
    pub same_site: Option<SameSite>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Lax,
    Strict,
    None,
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// RFC 6265 recommended per-domain limit (Chrome uses 180 cookies/domain).
pub const MAX_COOKIES_PER_DOMAIN: usize = 180;
/// Global cookie cap (Chrome's jar is capped in the low thousands).
pub const MAX_TOTAL_COOKIES: usize = 3000;

#[derive(Debug, Clone)]
struct CookieEntry {
    cookie: Cookie,
    /// Monotonic insertion sequence: matches the old Vec order (an overwrite
    /// removes and re-pushes, so it gets a fresh sequence).
    seq: u64,
}

#[derive(Debug)]
pub struct CookieJar {
    /// Domain -> cookies for that domain, in insertion (`seq`) order.
    /// Host-only vs domain cookies both live under `cookie.domain`; a request
    /// only visits its own host and parent-domain suffixes.
    buckets: HashMap<String, Vec<CookieEntry>>,
    /// Global insertion-order index: seq -> domain. Bounded by `max_total`;
    /// `pop_first` gives the oldest cookie for cap eviction.
    order: BTreeMap<u64, String>,
    next_seq: u64,
    max_total: usize,
    max_per_domain: usize,
}

impl Default for CookieJar {
    fn default() -> Self {
        Self::with_limits(MAX_TOTAL_COOKIES, MAX_COOKIES_PER_DOMAIN)
    }
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Jar with explicit caps (clamped to at least 1). Eviction drops the
    /// oldest-inserted cookie (per-domain first, then global oldest).
    pub fn with_limits(max_total: usize, max_per_domain: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            order: BTreeMap::new(),
            next_seq: 0,
            max_total: max_total.max(1),
            max_per_domain: max_per_domain.max(1),
        }
    }

    /// Parse and store a `Set-Cookie` value received from `url`.
    /// Rejects invalid pairs, public-suffix-less foreign domains, expired sets,
    /// `SameSite=None` without `Secure`, and cookie prefixes whose requirements
    /// are not met.
    pub fn set_from_header(&mut self, url: &Url, set_cookie: &str) {
        let now = now_epoch();
        if let Some(c) = parse_set_cookie(url, set_cookie, now) {
            if c.expires.is_some_and(|e| e <= now) {
                // Expired cookie = delete any matching one.
                self.remove(&c.name, &c.domain, &c.path);
                return;
            }
            self.remove(&c.name, &c.domain, &c.path);
            // Drop expired cookies in the target domain bucket before the
            // cap check so live space is not wasted on dead entries.
            let mut dead: Vec<u64> = Vec::new();
            if let Some(bucket) = self.buckets.get_mut(&c.domain) {
                bucket.retain(|e| {
                    let expired = e.cookie.expires.is_some_and(|x| x <= now);
                    if expired {
                        dead.push(e.seq);
                    }
                    !expired
                });
            }
            for seq in dead {
                self.order.remove(&seq);
            }
            if self.buckets.get(&c.domain).is_some_and(Vec::is_empty) {
                self.buckets.remove(&c.domain);
            }
            while self.buckets.get(&c.domain).map_or(0, Vec::len) >= self.max_per_domain {
                if !self.evict_oldest_in_domain(&c.domain) {
                    break;
                }
            }
            while self.order.len() >= self.max_total {
                if !self.evict_global_oldest() {
                    break;
                }
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            self.order.insert(seq, c.domain.clone());
            self.buckets.entry(c.domain.clone()).or_default().push(CookieEntry { cookie: c, seq });
        }
    }

    fn remove(&mut self, name: &str, domain: &str, path: &str) -> bool {
        let mut removed_seq = None;
        let mut empty = false;
        if let Some(bucket) = self.buckets.get_mut(domain) {
            if let Some(pos) = bucket
                .iter()
                .position(|e| e.cookie.name == name && e.cookie.path == path)
            {
                removed_seq = Some(bucket.remove(pos).seq);
            }
            empty = bucket.is_empty();
        }
        if empty {
            self.buckets.remove(domain);
        }
        if let Some(seq) = removed_seq {
            self.order.remove(&seq);
            true
        } else {
            false
        }
    }

    fn evict_oldest_in_domain(&mut self, domain: &str) -> bool {
        let mut removed_seq = None;
        let mut empty = false;
        if let Some(bucket) = self.buckets.get_mut(domain) {
            if !bucket.is_empty() {
                // Entries in a bucket are appended with increasing seq.
                removed_seq = Some(bucket.remove(0).seq);
            }
            empty = bucket.is_empty();
        }
        if empty {
            self.buckets.remove(domain);
        }
        if let Some(seq) = removed_seq {
            self.order.remove(&seq);
            true
        } else {
            false
        }
    }

    fn evict_global_oldest(&mut self) -> bool {
        let Some((seq, domain)) = self.order.pop_first() else {
            return false;
        };
        let mut empty = false;
        if let Some(bucket) = self.buckets.get_mut(&domain) {
            if let Some(pos) = bucket.iter().position(|e| e.seq == seq) {
                bucket.remove(pos);
            }
            empty = bucket.is_empty();
        }
        if empty {
            self.buckets.remove(&domain);
        }
        true
    }

    /// `Cookie` header value for `url`, or None when no cookies match.
    /// Secure cookies only on secure schemes; HttpOnly visible here (CDP-level;
    /// the JS `document.cookie` filter happens in the JS engine).
    ///
    /// Equivalent to [`CookieJar::header_for_request`] with a browser-initiated
    /// request: no initiator (so same-site AND same-origin — the request is its
    /// own client) and `CredentialsMode::Include`.
    pub fn header_for(&self, url: &Url) -> Option<String> {
        self.header_for_request(&CookieRequest::new(url))
    }

    /// `Cookie` header value for `req`, or None when no cookie applies.
    ///
    /// KYVELIX-W261A: the credentialed-CORS attachment path. Three gates run in
    /// order, exactly as Chrome 131 does:
    ///
    /// 1. **credentials mode** — `omit` attaches nothing; `same-origin` attaches
    ///    only when the request is same-origin with its initiator;
    /// 2. **SameSite** — a cross-site request drops `Strict` cookies outright and
    ///    drops `Lax` cookies unless it is a top-level navigation with a safe
    ///    method (an ABSENT attribute is `Lax` in every browser we emulate);
    /// 3. **RFC 6265 §5.4** — domain match, path match, Secure-scheme match, then
    ///    longest-path-first / oldest-first send ordering.
    ///
    /// KYVELIX-W558A: candidate lookup only walks the host's own domain bucket
    /// and its parent-domain suffixes (`a.b.example.com` -> `b.example.com` ->
    /// `example.com` -> `com`), never the whole jar; send order uses the
    /// entry's insertion sequence instead of a full-jar scan.
    pub fn header_for_request(&self, req: &CookieRequest<'_>) -> Option<String> {
        let url = req.url;
        let host = url.host_str()?.to_ascii_lowercase();
        let secure_scheme = matches!(url.scheme(), "https" | "wss");
        let target = Origin::from_url(url);

        // --- cross-site / cross-origin determination ------------------------
        let same_site = match (req.initiator, target.as_ref()) {
            (Some(init), Some(t)) => init.same_site(t),
            _ => true,
        };
        let same_origin = match (req.initiator, target.as_ref()) {
            (Some(init), Some(t)) => init.same_origin(t),
            (None, _) => true,
            (Some(_), None) => false,
        };

        // --- gate 1: credentials mode (Fetch §2.2.2) ------------------------
        match req.credentials {
            CredentialsMode::Omit => return None,
            CredentialsMode::SameOrigin if !same_origin => return None,
            CredentialsMode::SameOrigin | CredentialsMode::Include => {}
        }

        let now = now_epoch();
        let req_path = url.path();
        let mut eligible: Vec<&CookieEntry> = Vec::new();
        let mut candidate: &str = host.as_str();
        loop {
            if let Some(bucket) = self.buckets.get(candidate) {
                let exact_host = candidate.len() == host.len();
                for entry in bucket {
                    let c = &entry.cookie;
                    if c.expires.is_some_and(|e| e <= now) {
                        continue;
                    }
                    // Parent-domain buckets only contribute domain cookies.
                    if !exact_host && c.host_only {
                        continue;
                    }
                    if !path_match(req_path, &c.path) {
                        continue;
                    }
                    if c.secure && !secure_scheme {
                        continue;
                    }
                    if !same_site_allows(c, same_site, req.top_level_navigation) {
                        continue;
                    }
                    eligible.push(entry);
                }
            }
            match candidate.find('.') {
                Some(i) => candidate = &candidate[i + 1..],
                None => break,
            }
        }
        if eligible.is_empty() {
            return None;
        }
        // --- gate 3: RFC 6265 §5.4 send ordering ----------------------------
        // Longer paths first, then oldest first (insertion sequence).
        eligible.sort_by(|a, b| {
            b.cookie
                .path
                .len()
                .cmp(&a.cookie.path.len())
                .then_with(|| a.seq.cmp(&b.seq))
        });
        let mut out = String::new();
        for (i, entry) in eligible.iter().enumerate() {
            if i > 0 {
                out.push_str("; ");
            }
            out.push_str(&entry.cookie.name);
            out.push('=');
            out.push_str(&entry.cookie.value);
        }
        Some(out)
    }

    /// Delete cookies by name, optionally constrained to a domain or URL
    /// (CDP `Network.deleteCookies` semantics: either `domain` or `url` is given).
    pub fn delete_matching(&mut self, name: &str, domain: Option<&str>, url: Option<&Url>) {
        let domain = domain.map(|d| d.trim_start_matches('.').to_ascii_lowercase());
        let url_host = url
            .and_then(|u| u.host_str())
            .map(|h| h.to_ascii_lowercase());
        let mut keys: Vec<String> = Vec::new();
        if let Some(d) = &domain {
            if self.buckets.contains_key(d) {
                keys.push(d.clone());
            }
        } else if let Some(host) = &url_host {
            let mut candidate: &str = host.as_str();
            loop {
                if self.buckets.contains_key(candidate) {
                    keys.push(candidate.to_string());
                }
                match candidate.find('.') {
                    Some(i) => candidate = &candidate[i + 1..],
                    None => break,
                }
            }
        } else {
            keys.extend(self.buckets.keys().cloned());
        }
        for key in keys {
            let mut removed: Vec<u64> = Vec::new();
            let mut empty = false;
            if let Some(bucket) = self.buckets.get_mut(&key) {
                bucket.retain(|e| {
                    let c = &e.cookie;
                    let hit = c.name.eq_ignore_ascii_case(name)
                        && domain.as_ref().is_none_or(|d| &c.domain == d)
                        && url_host
                            .as_ref()
                            .is_none_or(|h| domain_match(h, &c.domain, c.host_only));
                    if hit {
                        removed.push(e.seq);
                    }
                    !hit
                });
                empty = bucket.is_empty();
            }
            if empty {
                self.buckets.remove(&key);
            }
            for seq in removed {
                self.order.remove(&seq);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Cookie> {
        self.buckets
            .values()
            .flat_map(|bucket| bucket.iter().map(|e| &e.cookie))
    }
}

/// RFC 6265 §5.1.2 domain match: exact, or `host` is a subdomain of `domain`
/// (host-only cookies never match subdomains).
pub fn domain_match(host: &str, domain: &str, host_only: bool) -> bool {
    if host == domain {
        return true;
    }
    // Allocation-free suffix check: `host` ends with `domain` at a label
    // boundary ('.'), never a partial label like `badexample.com`.
    !host_only
        && host.len() > domain.len()
        && host.ends_with(domain)
        && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

/// SameSite attachment rule (RFC 6265bis §5.5 / Chrome 131).
///
/// An ABSENT `SameSite` attribute is `Lax` in every browser we emulate (Chrome
/// 80+ shipped Lax-by-default), so `None` maps to Lax here. Cross-site,
/// `Strict` never travels and `Lax` travels only on a top-level navigation with
/// a safe method; `SameSite=None` travels everywhere — it can only have been
/// stored with `Secure`, which [`parse_set_cookie`] enforces at set time.
fn same_site_allows(c: &Cookie, same_site: bool, top_level_navigation: bool) -> bool {
    if same_site {
        return true;
    }
    match c.same_site.unwrap_or(SameSite::Lax) {
        SameSite::None => true,
        SameSite::Lax => top_level_navigation,
        SameSite::Strict => false,
    }
}

/// Chrome's cookie prefixes (RFC 6265bis §5.5 "cookie prefixes").
///
/// `__Secure-<name>` requires the `Secure` attribute; `__Host-<name>` requires
/// `Secure`, `Path=/` and NO `Domain` attribute. A prefix whose requirements are
/// not met makes the whole `Set-Cookie` be ignored — the browser never stores it.
/// The prefix match is case-insensitive, as in Chrome.
fn prefix_requirements_met(name: &str, secure: bool, path: &str, domain_attr: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("__secure-") {
        if rest.is_empty() || !secure {
            return false;
        }
    }
    if let Some(rest) = lower.strip_prefix("__host-") {
        if rest.is_empty() || !secure || path != "/" || domain_attr {
            return false;
        }
    }
    true
}

/// RFC 6265 §5.1.4 path match.
pub fn path_match(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if let Some(rest) = request_path.strip_prefix(cookie_path) {
        return cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

fn parse_set_cookie(url: &Url, raw: &str, now: i64) -> Option<Cookie> {
    let host = url.host_str()?.to_ascii_lowercase();
    // An IP-literal origin host has no registrable domain, so a `Domain`
    // attribute on it is meaningless — Chrome ignores it and keeps the cookie
    // host-only (RFC 6265bis §5.3 step 6).
    let host_is_ip = host.parse::<std::net::IpAddr>().is_ok();
    let mut parts = raw.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut c = Cookie {
        name: name.to_string(),
        value: value.trim().to_string(),
        domain: host.clone(),
        host_only: true,
        path: default_path(url.path()),
        secure: false,
        http_only: false,
        expires: None,
        same_site: None,
    };
    let mut max_age: Option<i64> = None;
    // Whether a `Domain` attribute was seen (and accepted) — `__Host-` forbids it.
    let mut domain_attr = false;
    for attr in parts {
        let (k, v) = match attr.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (attr.trim(), ""),
        };
        if k.eq_ignore_ascii_case("domain") && !host_is_ip {
            // Strip the optional leading dot AND a trailing FQDN dot, then
            // lowercase: `Domain=.Example.COM.` is `example.com`.
            let d = v
                .trim_matches('.')
                .to_ascii_lowercase();
            // Only allow the origin host itself or a parent domain of it.
            if !d.is_empty() && domain_match(&host, &d, false) {
                c.domain = d;
                c.host_only = false;
                domain_attr = true;
            }
        } else if k.eq_ignore_ascii_case("path") && v.starts_with('/') {
            c.path = v.to_string();
        } else if k.eq_ignore_ascii_case("secure") {
            c.secure = true;
        } else if k.eq_ignore_ascii_case("httponly") {
            c.http_only = true;
        } else if k.eq_ignore_ascii_case("max-age") {
            max_age = v.parse::<i64>().ok();
        } else if k.eq_ignore_ascii_case("expires") && max_age.is_none() {
            // Note: expires date may contain a comma but not ';', so split(';') is safe.
            if let Some(ts) = parse_http_date(v) {
                c.expires = Some(ts);
            }
        } else if k.eq_ignore_ascii_case("samesite") {
            c.same_site = match v.to_ascii_lowercase().as_str() {
                "lax" => Some(SameSite::Lax),
                "strict" => Some(SameSite::Strict),
                "none" => Some(SameSite::None),
                _ => None,
            };
        }
    }
    // `SameSite=None` without `Secure` is rejected outright (RFC 6265bis §5.3
    // step 12 / Chrome): the browser stores nothing, so nothing can leak.
    if c.same_site == Some(SameSite::None) && !c.secure {
        return None;
    }
    // Cookie prefixes: a `__Secure-`/`__Host-` name whose requirements are not
    // met makes the whole Set-Cookie be ignored.
    if !prefix_requirements_met(&c.name, c.secure, &c.path, domain_attr) {
        return None;
    }
    if let Some(delta) = max_age {
        c.expires = Some(now.saturating_add(delta));
        if delta <= 0 {
            c.expires = Some(0); // force deletion semantics
        }
    }
    Some(c)
}

/// RFC 6265 §5.1.4 default-path: path up to but excluding the last `/`.
fn default_path(path: &str) -> String {
    if !path.starts_with('/') || path.matches('/').count() == 1 {
        return "/".into();
    }
    path[..path.rfind('/').unwrap()].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jar_with(url: &str, set: &str) -> CookieJar {
        let mut j = CookieJar::new();
        j.set_from_header(&Url::parse(url).unwrap(), set);
        j
    }

    /// A credentialed request from `initiator` to `url`.
    fn ctx<'a>(
        url: &'a Url,
        initiator: Option<&'a Origin>,
        credentials: CredentialsMode,
        top_level_navigation: bool,
    ) -> CookieRequest<'a> {
        CookieRequest {
            url,
            initiator,
            top_level_navigation,
            credentials,
        }
    }

    /// The `Cookie` header for a credentialed cross-origin subresource fetch.
    fn cross_site(jar: &CookieJar, set_url: &str, fetch_url: &str) -> Option<String> {
        let set = Url::parse(set_url).unwrap();
        let fetch = Url::parse(fetch_url).unwrap();
        let init = Origin::from_url(&set);
        jar.header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
    }

    #[test]
    fn basic_set_and_match() {
        let j = jar_with("http://example.com/app/x", "id=42; Path=/app");
        assert_eq!(
            j.header_for(&Url::parse("http://example.com/app/y").unwrap())
                .as_deref(),
            Some("id=42")
        );
        assert!(j
            .header_for(&Url::parse("http://example.com/other").unwrap())
            .is_none());
    }

    #[test]
    fn domain_attr_matches_subdomain() {
        let j = jar_with("http://sub.example.com/", "a=1; Domain=example.com");
        assert!(j
            .header_for(&Url::parse("http://example.com/").unwrap())
            .is_some());
        assert!(j
            .header_for(&Url::parse("http://other.example.com/").unwrap())
            .is_some());
        // Host-only cookie must NOT leak to subdomains.
        let j2 = jar_with("http://sub.example.com/", "b=2");
        assert!(j2
            .header_for(&Url::parse("http://other.sub.example.com/").unwrap())
            .is_none());
    }

    #[test]
    fn foreign_domain_attr_ignored_cookie_stays_host_only() {
        // RFC 6265 §5.3: a Domain attr that doesn't domain-match the origin host
        // is ignored — the cookie is still stored as host-only, never for the
        // foreign domain.
        let j = jar_with("http://example.com/", "a=1; Domain=evil.com");
        assert!(j
            .header_for(&Url::parse("http://evil.com/").unwrap())
            .is_none());
        assert!(j
            .header_for(&Url::parse("http://example.com/").unwrap())
            .is_some());
    }

    #[test]
    fn secure_only_on_https() {
        let j = jar_with("https://example.com/", "s=1; Secure");
        assert!(j
            .header_for(&Url::parse("http://example.com/").unwrap())
            .is_none());
        assert!(j
            .header_for(&Url::parse("https://example.com/").unwrap())
            .is_some());
    }

    #[test]
    fn expiry_max_age_and_delete() {
        let mut j = CookieJar::new();
        let u = Url::parse("http://example.com/").unwrap();
        j.set_from_header(&u, "gone=1; Max-Age=0");
        assert!(j.is_empty());
        j.set_from_header(&u, "stay=1; Max-Age=3600");
        assert_eq!(j.header_for(&u).as_deref(), Some("stay=1"));
        // Overwrite with delete.
        j.set_from_header(&u, "stay=; Max-Age=0");
        assert!(j.is_empty());
    }

    #[test]
    fn path_and_default_path() {
        assert_eq!(default_path("/a/b/c"), "/a/b");
        assert_eq!(default_path("/a"), "/");
        assert!(path_match("/app/x", "/app"));
        assert!(!path_match("/application", "/app"));
        assert!(path_match("/app", "/app"));
    }

    #[test]
    fn delete_matching_by_name_and_domain() {
        let mut j = CookieJar::new();
        let u = Url::parse("http://example.com/").unwrap();
        j.set_from_header(&u, "a=1");
        j.set_from_header(&u, "b=2");
        j.set_from_header(&Url::parse("http://other.com/").unwrap(), "a=9");
        // Delete by name+domain: only example.com's `a` goes away.
        j.delete_matching("a", Some("example.com"), None);
        assert_eq!(j.len(), 2);
        assert_eq!(j.header_for(&u).as_deref(), Some("b=2"));
        // Delete by name+url: only cookies matching that URL's host.
        j.delete_matching("a", None, Some(&Url::parse("http://other.com/").unwrap()));
        assert_eq!(j.len(), 1);
    }

    // -------------------------------------------------------------------
    // KYVELIX-W261A: credentialed CORS — credentials mode + SameSite.
    //
    // Two fixtures give the two relations the rules need:
    //
    // * SAME-SITE / cross-ORIGIN — `a.example.com` and `b.example.com` share
    //   the eTLD+1 `example.com`, so a `Domain=example.com` cookie reaches
    //   both. The credentials mode gates on origin; SameSite does not bite.
    // * CROSS-SITE — `localhost` is not a public suffix, so (Chromium's own
    //   rule, `etld1_localhost_matches_chromium`) `localhost` and
    //   `www1.localhost` are DIFFERENT sites, and a `Domain=localhost` cookie
    //   still reaches both. This is the shape of the WPT
    //   `cors-cookies.any.js` "other remote" case.
    // -------------------------------------------------------------------

    const SAME_SITE_SET: &str = "https://a.example.com/";
    const SAME_SITE_FETCH: &str = "https://b.example.com/";
    const CROSS_SITE_SET: &str = "http://localhost/";
    const CROSS_SITE_FETCH: &str = "http://www1.localhost/";

    #[test]
    fn same_site_credentialed_request_always_sends() {
        let j = jar_with(SAME_SITE_SET, "s=1; Domain=example.com");
        assert_eq!(
            cross_site(&j, SAME_SITE_SET, SAME_SITE_FETCH).as_deref(),
            Some("s=1")
        );
        // A plain (attribute-less) cookie is Lax-by-default, but Lax only
        // restricts CROSS-site requests.
        assert_eq!(
            cross_site(&j, SAME_SITE_SET, CROSS_SITE_FETCH).as_deref(),
            None
        );
    }

    #[test]
    fn samesite_strict_never_crosses_a_site_boundary() {
        let j = jar_with(SAME_SITE_SET, "s=1; SameSite=Strict; Domain=example.com");
        assert_eq!(
            cross_site(&j, SAME_SITE_SET, SAME_SITE_FETCH).as_deref(),
            Some("s=1")
        );
        // Cross-site: dropped.
        let set = Url::parse(CROSS_SITE_SET).unwrap();
        let init = Origin::from_url(&set);
        let fetch = Url::parse(CROSS_SITE_FETCH).unwrap();
        let mut j2 = CookieJar::new();
        j2.set_from_header(&set, "s=1; SameSite=Strict; Domain=localhost");
        assert!(j2
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
            .is_none());
        // Not even a top-level navigation.
        assert!(j2
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, true))
            .is_none());
    }

    #[test]
    fn samesite_lax_crosses_only_on_a_top_level_navigation() {
        let set = Url::parse(CROSS_SITE_SET).unwrap();
        let init = Origin::from_url(&set);
        let fetch = Url::parse(CROSS_SITE_FETCH).unwrap();
        let mut j = CookieJar::new();
        j.set_from_header(&set, "l=1; SameSite=Lax; Domain=localhost");
        // Cross-site subresource: dropped.
        assert!(j
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
            .is_none());
        // Cross-site top-level navigation with a safe method: sent.
        assert_eq!(
            j.header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, true))
                .as_deref(),
            Some("l=1")
        );
    }

    #[test]
    fn absent_samesite_is_lax() {
        // Chrome 80+ ships Lax-by-default, so an attribute-less cookie behaves
        // exactly like `SameSite=Lax`.
        let set = Url::parse(CROSS_SITE_SET).unwrap();
        let init = Origin::from_url(&set);
        let fetch = Url::parse(CROSS_SITE_FETCH).unwrap();
        let mut j = CookieJar::new();
        j.set_from_header(&set, "n=1; Domain=localhost");
        assert!(j
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
            .is_none());
        assert_eq!(
            j.header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, true))
                .as_deref(),
            Some("n=1")
        );
    }

    #[test]
    fn samesite_none_crosses_everywhere_but_needs_secure() {
        // `SameSite=None` without `Secure` is rejected at set time.
        assert!(jar_with(CROSS_SITE_SET, "x=1; SameSite=None").is_empty());
        let set = Url::parse("https://localhost/").unwrap();
        let init = Origin::from_url(&set);
        let fetch = Url::parse("https://www1.localhost/").unwrap();
        let mut j = CookieJar::new();
        j.set_from_header(&set, "x=1; SameSite=None; Secure; Domain=localhost");
        assert_eq!(j.len(), 1);
        // Cross-site AND cross-origin: still sent.
        assert_eq!(
            j.header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
                .as_deref(),
            Some("x=1")
        );
        // ... but only over a secure scheme.
        let mut j2 = CookieJar::new();
        j2.set_from_header(&Url::parse(CROSS_SITE_SET).unwrap(), "y=1; SameSite=None; Secure");
        assert!(j2
            .header_for(&Url::parse(CROSS_SITE_FETCH).unwrap())
            .is_none());
    }

    #[test]
    fn credentials_mode_gates_before_samesite() {
        let set = Url::parse(SAME_SITE_SET).unwrap();
        let init = Origin::from_url(&set);
        let mut j = CookieJar::new();
        j.set_from_header(&set, "s=1; SameSite=None; Secure; Domain=example.com");
        let fetch = Url::parse(SAME_SITE_FETCH).unwrap();
        // `omit` attaches nothing, even for a cookie that SameSite allows.
        assert!(j
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Omit, false))
            .is_none());
        // `same-origin` attaches nothing cross-origin (even same-site).
        assert!(j
            .header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::SameOrigin, false))
            .is_none());
        // ... and everything when the request IS same-origin.
        assert_eq!(
            j.header_for_request(&ctx(&set, init.as_ref(), CredentialsMode::SameOrigin, false))
                .as_deref(),
            Some("s=1")
        );
        // `include` attaches cross-origin (subject to SameSite).
        assert_eq!(
            j.header_for_request(&ctx(&fetch, init.as_ref(), CredentialsMode::Include, false))
                .as_deref(),
            Some("s=1")
        );
    }

    #[test]
    fn no_initiator_is_browser_initiated_and_sends_everything() {
        // A browser-initiated request (address bar, download, a CDP raw
        // request) has no initiator: it is same-site AND same-origin with
        // itself, so even a Strict cookie rides along. This is what keeps
        // `header_for` — and every existing caller — unchanged.
        let j = jar_with("https://a.example.com/", "s=1; SameSite=Strict");
        assert_eq!(
            j.header_for(&Url::parse("https://a.example.com/").unwrap()).as_deref(),
            Some("s=1")
        );
        // The default `CookieRequest::new` keeps that semantics.
        let u = Url::parse("https://a.example.com/").unwrap();
        assert_eq!(
            j.header_for_request(&CookieRequest::new(&u)).as_deref(),
            Some("s=1")
        );
    }

    #[test]
    fn secure_cookie_prefix_requirements() {
        // `__Secure-` requires Secure.
        assert!(jar_with("https://a.example.com/", "__Secure-a=1").is_empty());
        assert_eq!(
            jar_with("https://a.example.com/", "__Secure-a=1; Secure").len(),
            1
        );
        // Case-insensitive, as in Chrome.
        assert!(jar_with("https://a.example.com/", "__SECURE-a=1").is_empty());
        // `__Host-` requires Secure + Path=/ + no Domain. A root URL's default
        // path already IS `/`, so a bare `Secure` is enough there.
        assert_eq!(
            jar_with("https://a.example.com/", "__Host-a=1; Secure").len(),
            1
        );
        // ... but a non-root path (explicit or defaulted) is rejected.
        assert!(
            jar_with("https://a.example.com/app/x", "__Host-a=1; Secure").is_empty()
        );
        assert!(
            jar_with("https://a.example.com/", "__Host-a=1; Secure; Path=/foo").is_empty()
        );
        assert!(
            jar_with("https://a.example.com/", "__Host-a=1; Secure; Path=/; Domain=example.com")
                .is_empty()
        );
        assert_eq!(
            jar_with("https://a.example.com/", "__Host-a=1; Secure; Path=/").len(),
            1
        );
        // A non-prefixed name is unaffected.
        assert_eq!(jar_with("https://a.example.com/", "a=1").len(), 1);
    }

    #[test]
    fn domain_attribute_on_an_ip_host_is_ignored() {
        // An IP-literal origin has no registrable domain, so the Domain
        // attribute is ignored and the cookie stays host-only.
        let j = jar_with("http://127.0.0.1/", "a=1; Domain=127.0.0.1");
        assert!(j.iter().all(|c| c.host_only));
        let j2 = jar_with("http://127.0.0.1/", "a=1; Domain=0.0.0.0");
        assert!(j2.is_empty() || j2.iter().all(|c| c.host_only));
    }

    #[test]
    fn domain_attribute_trailing_dot_is_normalized() {
        let j = jar_with("http://sub.example.com/", "a=1; Domain=.Example.COM.");
        assert!(j
            .header_for(&Url::parse("http://example.com/").unwrap())
            .is_some());
        assert!(j
            .header_for(&Url::parse("http://deep.sub.example.com/").unwrap())
            .is_some());
        assert!(j
            .header_for(&Url::parse("http://notexample.com/").unwrap())
            .is_none());
    }

    #[test]
    fn send_order_is_longest_path_first() {
        // RFC 6265 §5.4: longer paths first, then oldest first.
        let mut j = CookieJar::new();
        let u = Url::parse("http://example.com/a/b/c").unwrap();
        j.set_from_header(&u, "root=1; Path=/");
        j.set_from_header(&u, "deep=2; Path=/a/b");
        j.set_from_header(&u, "mid=3; Path=/a");
        assert_eq!(
            j.header_for(&u).as_deref(),
            Some("deep=2; mid=3; root=1")
        );
    }

    #[test]
    fn path_match_never_panics_on_a_short_request_path() {
        assert!(path_match("/", "/"));
        assert!(path_match("/a", "/"));
        assert!(!path_match("/a", "/b"));
        assert!(!path_match("", "/a"));
        // A byte-boundary-safe prefix comparison.
        assert!(path_match("/app/x", "/app"));
        assert!(!path_match("/application", "/app"));
    }

    #[test]
    fn w558a_cookie_caps_evict_oldest_per_domain_and_globally() {
        // Per-domain cap: oldest inserted cookie evicted, newest kept.
        let mut j = CookieJar::with_limits(100, 2);
        let u = Url::parse("http://example.com/").unwrap();
        j.set_from_header(&u, "a=1");
        j.set_from_header(&u, "b=2");
        j.set_from_header(&u, "c=3");
        assert_eq!(j.len(), 2);
        assert_eq!(j.header_for(&u).as_deref(), Some("b=2; c=3"));
        // Re-set of an existing cookie replaces, not appends.
        j.set_from_header(&u, "b=22");
        assert_eq!(j.len(), 2);
        assert_eq!(j.header_for(&u).as_deref(), Some("c=3; b=22"));
        // Global cap across domains: oldest cookie goes first.
        let mut g = CookieJar::with_limits(2, 5);
        let u2 = Url::parse("http://other.com/").unwrap();
        g.set_from_header(&u, "a=1");
        g.set_from_header(&u, "b=2");
        g.set_from_header(&u2, "d=4");
        assert_eq!(g.len(), 2);
        assert_eq!(g.header_for(&u).as_deref(), Some("b=2"));
        assert_eq!(g.header_for(&u2).as_deref(), Some("d=4"));
        g.set_from_header(&u2, "e=5");
        assert_eq!(g.len(), 2);
        assert_eq!(g.header_for(&u2).as_deref(), Some("d=4; e=5"));
        assert!(g.header_for(&u).is_none(), "oldest global cookie evicted");
    }

    #[test]
    fn w558a_domain_suffix_lookup_respects_label_boundaries_and_host_only() {
        let mut j = CookieJar::new();
        j.set_from_header(
            &Url::parse("http://sub.example.com/").unwrap(),
            "dom=1; Domain=example.com; Path=/",
        );
        j.set_from_header(
            &Url::parse("http://sub.example.com/").unwrap(),
            "hostonly=2; Path=/",
        );
        // Domain cookie reaches other subdomains, never a suffix-lookalike.
        assert_eq!(
            j.header_for(&Url::parse("http://other.example.com/").unwrap())
                .as_deref(),
            Some("dom=1")
        );
        assert!(
            j.header_for(&Url::parse("http://badexample.com/").unwrap())
                .is_none(),
            "partial-label suffix must not match"
        );
        // Host-only cookie only on the exact host.
        assert_eq!(
            j.header_for(&Url::parse("http://sub.example.com/").unwrap())
                .as_deref(),
            Some("dom=1; hostonly=2")
        );
        assert_eq!(
            j.header_for(&Url::parse("http://deep.sub.example.com/").unwrap())
                .as_deref(),
            Some("dom=1")
        );
    }

    #[test]
    fn w558a_many_domains_keep_latest_and_delete_by_url_prunes_buckets() {
        let mut j = CookieJar::with_limits(5, 5);
        for i in 0..9 {
            let u = Url::parse(&format!("http://d{i}.example.com/")).unwrap();
            j.set_from_header(&u, &format!("k{i}=v{i}"));
        }
        assert_eq!(j.len(), 5, "global cap enforced across 9 domains");
        assert!(j.header_for(&Url::parse("http://d0.example.com/").unwrap()).is_none());
        let last = Url::parse("http://d8.example.com/").unwrap();
        assert_eq!(j.header_for(&last).as_deref(), Some("k8=v8"));
        j.delete_matching("k8", None, Some(&last));
        assert_eq!(j.len(), 4);
        assert!(j.header_for(&last).is_none());
    }
}
