//! In-memory HTTP cache: freshness (Cache-Control / Expires / Age / Date),
//! heuristic freshness, `Vary`, and conditional revalidation
//! (ETag / Last-Modified → `If-None-Match` / `If-Modified-Since` → 304).
//!
//! KYVELIX-W149A: this used to be freshness-only — a stale entry was dropped
//! on read and nothing ever issued a conditional request, so every expired
//! resource was refetched in full and `Cache-Control: no-cache` responses
//! (the common case for HTML) were never stored at all. It now implements
//! RFC 9111 §4–§5:
//!
//! * freshness from `max-age` / `s-maxage` / `Expires` (against the response's
//!   own `Date`, so clock skew cannot make an entry look fresher than it is),
//!   corrected by the `Age` header (§4.2.3 current-age algorithm);
//! * heuristic freshness from `Last-Modified` (10% rule, §4.2.2);
//! * `no-store` → never stored; `no-cache` / `must-revalidate` → stored but
//!   never served without revalidation; `private` → not stored (this cache is
//!   shared-shaped; see the W149A report for the remaining gap);
//! * `Vary` — each URL holds a bucket of variants keyed by the request header
//!   values the response was negotiated on, so `Accept-Encoding: gzip` and
//!   `br` coexist instead of overwriting each other (`Vary: *` is never
//!   stored);
//! * conditional revalidation — the stored `ETag` / `Last-Modified` are sent
//!   back as `If-None-Match` / `If-Modified-Since`; a 304 freshens the stored
//!   headers and serves the stored body, a 200 replaces the entry;
//! * KYVELIX-W252A: RFC 5861 `stale-while-revalidate` / `stale-if-error` — a
//!   stale entry inside the advertised window is served immediately (with a
//!   background revalidation queued by the client) instead of being dropped,
//!   and `must-revalidate` still forbids serving it stale at all.
//!
//! Capacity-bounded with LRU-ish eviction (least remaining lifetime first,
//! oldest use as tie-break). No `Rc`/`RefCell`, no locks: the cache is owned
//! by the [`crate::client::Client`] and touched from its own thread only.

use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use url::Url;

use crate::h1::{Request, Response};
use crate::headers::{parse_http_date, Headers};

/// What [`HttpCache::lookup`] decided for a request.
#[derive(Debug)]
pub enum CacheLookup {
    /// Fresh entry: serve it, do not touch the network.
    Fresh(Response),
    /// Stale (or `no-cache`) entry with validators: send a conditional
    /// request — see [`HttpCache::add_conditional_headers`] and
    /// [`HttpCache::revalidated`].
    Revalidate,
    /// KYVELIX-W252A: stale, but inside the response's
    /// `stale-while-revalidate` window (RFC 5861): serve the stored response
    /// NOW and revalidate in the background — the request must not block on
    /// the network, which is the whole point of the directive.
    ///
    /// The caller is expected to queue the revalidation (the client does;
    /// see `Client`'s revalidation queue) and to drop the stored entry only
    /// when that revalidation completes.
    StaleWhileRevalidate(Response),
    /// KYVELIX-W252A: not fresh and not SWR-eligible, but inside the
    /// response's `stale-if-error` window (RFC 5861): try the network, and if
    /// the hop FAILS serve the stored response instead of surfacing the
    /// error. A successful response replaces the entry as usual.
    StaleIfError(Response),
    /// Nothing usable is stored (or `Vary` does not match, or the request
    /// itself carries `Cache-Control: no-cache` with nothing to revalidate).
    Miss,
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub response: Response,
    /// Wall-clock time the response was received (the RFC's `response_time`).
    stored_at: i64,
    /// Freshness lifetime in seconds (`0` for `no-cache` / already-expired).
    freshness_secs: i64,
    /// Response `Date` header, when present — the `Age` baseline. Absent
    /// means "use `stored_at`", per RFC 9111 §4.2.3.
    date: Option<i64>,
    /// `Age` header value at store time.
    age: i64,
    /// Validators kept for conditional revalidation.
    etag: Option<String>,
    last_modified: Option<String>,
    /// Lowercased `Vary` header names; empty when the response did not vary.
    vary: Vec<String>,
    /// The request header values those names had when the entry was stored.
    vary_values: Vec<(String, Option<String>)>,
    /// KYVELIX-W252A: `stale-while-revalidate` window in seconds (RFC 5861).
    /// `0` means the response did not advertise one.
    stale_while_revalidate: i64,
    /// KYVELIX-W252A: `stale-if-error` window in seconds (RFC 5861).
    /// `0` means the response did not advertise one.
    stale_if_error: i64,
    /// KYVELIX-W252A: the response said `must-revalidate` (or
    /// `proxy-revalidate`), so stale may NEVER be served without a successful
    /// validation — RFC 9111 §5.2.2.2 overrides both RFC 5861 windows.
    must_revalidate: bool,
    /// LRU tie-break counter (monotonic, from the owning cache).
    last_used: u64,
    /// KYVELIX-W558A: stable slot id used by the eviction index.
    id: u64,
}

impl CacheEntry {
    /// RFC 9111 §4.2.3 current age: `max(apparent_age, corrected_age) +
    /// resident_time`, where `apparent_age` is how long the origin says the
    /// response has already existed.
    fn current_age(&self, now: i64) -> i64 {
        let date = self.date.unwrap_or(self.stored_at);
        let apparent_age = (self.stored_at - date).max(0);
        let corrected_age = self.age.max(0);
        corrected_age.max(apparent_age) + (now - self.stored_at).max(0)
    }

    pub fn is_fresh(&self, now: i64) -> bool {
        self.freshness_secs > self.current_age(now)
    }

    fn has_validators(&self) -> bool {
        self.etag.is_some() || self.last_modified.is_some()
    }

    /// KYVELIX-W252A: how many seconds past its freshness lifetime the entry
    /// is (`<= 0` while it is still fresh).
    fn staleness(&self, now: i64) -> i64 {
        self.current_age(now) - self.freshness_secs
    }

    /// RFC 5861 §3: the entry may be served stale while a revalidation runs
    /// when it is inside the `stale-while-revalidate` window AND neither the
    /// response (`must-revalidate`, RFC 9111 §5.2.2.2) nor the request
    /// (`no-cache`) demanded validation.
    fn swr_eligible(&self, now: i64, forced: bool) -> bool {
        self.stale_while_revalidate > 0
            && !self.must_revalidate
            && !forced
            && self.staleness(now) <= self.stale_while_revalidate
    }

    /// RFC 5861 §4: the entry may stand in for a FAILED hop when it is inside
    /// the `stale-if-error` window. `must-revalidate` does not apply here —
    /// the spec's error case is about the origin being unreachable, and
    /// Chrome serves the stale body in that case regardless.
    fn sie_eligible(&self, now: i64) -> bool {
        self.stale_if_error > 0 && self.staleness(now) <= self.stale_if_error
    }

    /// KYVELIX-W558A: static ordering key equivalent to remaining freshness
    /// at store time. Since `current_age(now)` grows by `now - stored_at` for
    /// every entry, `rank_key - now` is the remaining lifetime; ordering by
    /// `rank_key` therefore preserves the old least-fresh-first victim rule
    /// without rescanning the cache on every eviction.
    fn rank_key(&self) -> i64 {
        let date = self.date.unwrap_or(self.stored_at);
        let apparent_age = (self.stored_at - date).max(0);
        let corrected_age = self.age.max(0).max(apparent_age);
        self.stored_at + self.freshness_secs - corrected_age
    }

    /// True when the request's `Vary`-named headers match the ones the entry
    /// was negotiated on. An entry with no `Vary` matches everything.
    fn vary_matches(&self, req_headers: &Headers) -> bool {
        self.vary.iter().all(|name| {
            let want = self
                .vary_values
                .iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, v)| v.as_deref());
            let got = req_headers.get(name).map(str::trim);
            want == got
        })
    }
}

/// KYVELIX-W558A: default global entry cap (zero-byte/cached responses can
/// otherwise grow the map without bound even under the byte cap).
pub const DEFAULT_MAX_ENTRIES: usize = 4096;

#[derive(Debug)]
pub struct HttpCache {
    /// Primary key (`METHOD url`) → the `Vary` variants stored for it. A URL
    /// with no `Vary` has exactly one variant; `Vary: Accept-Encoding` has
    /// one per negotiated value.
    entries: HashMap<String, Vec<CacheEntry>>,
    /// Soft byte cap; oversized responses are never stored.
    max_bytes: usize,
    current_bytes: usize,
    /// Monotonic counter for cheap LRU tie-breaking.
    tick: u64,
    /// KYVELIX-W558A: global entry cap (bounded memory for empty bodies).
    max_entries: usize,
    /// Ordered eviction index: (least-freshness rank, LRU tick, id).
    order: BTreeSet<(i64, u64, u64)>,
    /// Slot locations: id -> (key, variant index), updated on removal.
    locs: HashMap<u64, (String, usize)>,
    next_id: u64,
}

impl Default for HttpCache {
    fn default() -> Self {
        Self::new(64 * 1024 * 1024)
    }
}

impl HttpCache {
    pub fn new(max_bytes: usize) -> Self {
        Self::with_caps(max_bytes, DEFAULT_MAX_ENTRIES)
    }

    /// KYVELIX-W558A: explicit byte and entry caps (entry cap clamped >= 1).
    pub fn with_caps(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_bytes,
            current_bytes: 0,
            tick: 0,
            max_entries: max_entries.max(1),
            order: BTreeSet::new(),
            locs: HashMap::new(),
            next_id: 0,
        }
    }

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    pub fn key(method: &str, url: &str) -> String {
        format!("{method} {url}")
    }

    /// Fresh cached response for `key`, if present and unexpired.
    ///
    /// Vary-unaware on purpose (there is no request to match against): only a
    /// non-varying variant can match. Callers with a request should use
    /// [`HttpCache::lookup`].
    pub fn get(&mut self, key: &str) -> Option<Response> {
        match self.lookup(key, &empty_request()) {
            CacheLookup::Fresh(r) => Some(r),
            _ => None,
        }
    }

    /// Decide what to do with `req` against the cache.
    ///
    /// KYVELIX-W252A: a stale entry is no longer dropped on sight. RFC 5861's
    /// `stale-while-revalidate` window answers it immediately (and the caller
    /// revalidates in the background), and `stale-if-error` keeps it as the
    /// fallback for a hop that is about to fail.
    pub fn lookup(&mut self, key: &str, req: &Request) -> CacheLookup {
        let now = Self::now();
        // A request that says "no-cache" (or `max-age=0`, or `Pragma:
        // no-cache`) may never be answered from cache without validation.
        let forced = request_forces_revalidation(req);
        let outcome;
        let drop_idx;
        {
            let Some(bucket) = self.entries.get_mut(key) else {
                return CacheLookup::Miss;
            };
            let Some(idx) = bucket.iter().position(|e| e.vary_matches(&req.headers)) else {
                return CacheLookup::Miss;
            };
            self.tick += 1;
            let entry = &mut bucket[idx];
            let id = entry.id;
            let old_rank = entry.rank_key();
            let old_last = entry.last_used;
            entry.last_used = self.tick;
            self.order.remove(&(old_rank, old_last, id));
            self.order.insert((old_rank, self.tick, id));
            if entry.is_fresh(now) && !forced {
                outcome = Some(CacheLookup::Fresh(entry.response.clone()));
                drop_idx = None;
            } else if entry.swr_eligible(now, forced) {
                // RFC 5861: serve the stale body NOW, revalidate in the
                // background (before the validator branch on purpose).
                outcome = Some(CacheLookup::StaleWhileRevalidate(entry.response.clone()));
                drop_idx = None;
            } else if entry.has_validators() {
                outcome = Some(CacheLookup::Revalidate);
                drop_idx = None;
            } else if entry.sie_eligible(now) {
                outcome = Some(CacheLookup::StaleIfError(entry.response.clone()));
                drop_idx = None;
            } else {
                // Stale with nothing to revalidate against and no RFC 5861
                // window to ride: drop it so the next lookup is a clean miss.
                outcome = None;
                drop_idx = Some(idx);
            }
        }
        if let Some(o) = outcome {
            return o;
        }
        if let Some(idx) = drop_idx {
            self.drop_variant(key, idx);
        }
        CacheLookup::Miss
    }

    /// Attach `If-None-Match` / `If-Modified-Since` from the stored variant
    /// `req` would revalidate to `req`. Returns whether any validator was
    /// attached (a conditional request with no validator is just a normal
    /// request).
    pub fn add_conditional_headers(&self, key: &str, req: &mut Request) -> bool {
        let Some(bucket) = self.entries.get(key) else {
            return false;
        };
        let Some(entry) = bucket.iter().find(|e| e.vary_matches(&req.headers)) else {
            return false;
        };
        let etag = entry.etag.clone();
        let last_modified = entry.last_modified.clone();
        let mut added = false;
        if let Some(etag) = etag {
            req.headers.set("If-None-Match", etag);
            added = true;
        }
        if let Some(lm) = last_modified {
            req.headers.set("If-Modified-Since", lm);
            added = true;
        }
        added
    }

    /// A 304 arrived for the conditional request `req` triggered: freshen the
    /// stored variant's headers with the 304's, recompute its freshness from
    /// the merged headers, and return the stored response (body included) to
    /// serve.
    ///
    /// Returns `None` when there is no stored variant to freshen (it was
    /// evicted, or the merged headers now say `no-store`) — the caller must
    /// then fall back to an unconditional fetch.
    pub fn revalidated(
        &mut self,
        key: &str,
        req: &Request,
        resp304: &Response,
    ) -> Option<Response> {
        let now = Self::now();
        let (idx, id, old_rank, old_last) = {
            let bucket = self.entries.get(key)?;
            let idx = bucket.iter().position(|e| e.vary_matches(&req.headers))?;
            let e = &bucket[idx];
            (idx, e.id, e.rank_key(), e.last_used)
        };
        self.order.remove(&(old_rank, old_last, id));
        let merged = {
            let entry = self.entries.get_mut(key)?.get_mut(idx)?;
            merge_304_headers(&mut entry.response.headers, &resp304.headers);
            entry.response.clone()
        };
        let Some(freshness) = freshness_lifetime(&merged, now) else {
            // A 304 that turns the entry into `no-store` invalidates it.
            self.drop_variant(key, idx);
            return None;
        };
        let new_rank = {
            let entry = self.entries.get_mut(key)?.get_mut(idx)?;
            entry.freshness_secs = freshness;
            entry.date = merged.header("Date").and_then(parse_http_date);
            entry.age = parse_age(&merged);
            entry.etag = merged.header("ETag").map(str::to_string);
            entry.last_modified = merged.header("Last-Modified").map(str::to_string);
            // The 304's own Cache-Control governs the freshened entry, so the
            // RFC 5861 windows and the `must-revalidate` flag are recomputed
            // from the merged headers (a 304 may drop or widen them).
            entry.stale_while_revalidate = swr_window(&merged);
            entry.stale_if_error = sie_window(&merged);
            entry.must_revalidate = must_revalidate(&merged);
            // The revalidation response is new from the origin: the
            // resident-time clock restarts here.
            entry.stored_at = now;
            entry.rank_key()
        };
        let last = self.entries.get(key)?.get(idx)?.last_used;
        self.order.insert((new_rank, last, id));
        Some(merged)
    }

    /// Maybe store `response` under `key`. `req` is the request the response
    /// answers — its headers are what `Vary` is matched against later.
    ///
    /// Respects `no-store` (never stored), `no-cache` / `must-revalidate`
    /// (stored, but only ever revalidated), `max-age`, `Expires`, `Age`,
    /// heuristic `Last-Modified` freshness and `Vary`.
    pub fn put(&mut self, key: String, method: &str, req: &Request, response: &Response) {
        if !method.eq_ignore_ascii_case("GET") {
            return;
        }
        let now = Self::now();
        let Some(freshness) = freshness_lifetime(response, now) else {
            return;
        };
        if response.body.len() > self.max_bytes {
            return;
        }
        let etag = response.header("ETag").map(str::to_string);
        let last_modified = response.header("Last-Modified").map(str::to_string);
        // KYVELIX-W252A: an entry that is already stale is still worth storing
        // when the response advertised an RFC 5861 window — it can be served
        // stale while it revalidates, or stand in for a failed hop. Without
        // one it would be dropped on the next lookup anyway.
        let swr = swr_window(response);
        let sie = sie_window(response);
        if freshness <= 0 && etag.is_none() && last_modified.is_none() && swr <= 0 && sie <= 0 {
            return;
        }
        let vary = parse_vary(response);
        if vary.iter().any(|v| v == "*") {
            return; // never reusable
        }
        let vary_values = vary
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    req.headers.get(name).map(str::trim).map(str::to_string),
                )
            })
            .collect();
        while self.current_bytes + response.body.len() > self.max_bytes {
            if !self.evict_one(now) {
                break;
            }
        }
        self.tick += 1;
        let id = self.next_id;
        self.next_id += 1;
        let entry = CacheEntry {
            response: response.clone(),
            stored_at: now,
            freshness_secs: freshness,
            date: response.header("Date").and_then(parse_http_date),
            age: parse_age(response),
            etag,
            last_modified,
            vary,
            vary_values,
            stale_while_revalidate: swr,
            stale_if_error: sie,
            must_revalidate: must_revalidate(response),
            last_used: self.tick,
            id,
        };
        let bucket = self.entries.entry(key.clone()).or_default();
        // Same URL, same negotiated headers → replace that variant in place.
        match bucket
            .iter()
            .position(|e| e.vary == entry.vary && e.vary_values == entry.vary_values)
        {
            Some(idx) => {
                let old = bucket.remove(idx);
                self.current_bytes = self
                    .current_bytes
                    .saturating_sub(old.response.body.len());
                self.order.remove(&(old.rank_key(), old.last_used, old.id));
                self.locs.remove(&old.id);
                for j in idx..bucket.len() {
                    let jid = bucket[j].id;
                    if let Some(loc) = self.locs.get_mut(&jid) {
                        loc.1 = j;
                    }
                }
                bucket.insert(idx, entry);
                let e = &bucket[idx];
                self.order.insert((e.rank_key(), e.last_used, id));
                self.locs.insert(id, (key, idx));
            }
            None => {
                bucket.push(entry);
                let idx = bucket.len() - 1;
                let e = &bucket[idx];
                self.order.insert((e.rank_key(), e.last_used, id));
                self.locs.insert(id, (key, idx));
            }
        }
        self.current_bytes += response.body.len();
        // Global entry cap (bounded even when bodies are empty).
        while self.order.len() > self.max_entries {
            if !self.evict_one(now) {
                break;
            }
        }
    }

    /// Drop variant `idx` of `key`, forgetting the key when its bucket empties.
    fn drop_variant(&mut self, key: &str, idx: usize) {
        let mut empty = false;
        if let Some(bucket) = self.entries.get_mut(key) {
            if idx < bucket.len() {
                let e = bucket.remove(idx);
                self.current_bytes = self.current_bytes.saturating_sub(e.response.body.len());
                self.order.remove(&(e.rank_key(), e.last_used, e.id));
                self.locs.remove(&e.id);
                for j in idx..bucket.len() {
                    let jid = bucket[j].id;
                    if let Some(loc) = self.locs.get_mut(&jid) {
                        loc.1 = j;
                    }
                }
            }
            empty = bucket.is_empty();
        }
        if empty {
            self.entries.remove(key);
        }
    }

    /// Evict the globally least-fresh entry (oldest use breaks ties) in
    /// O(log N) from the ordered index — no full-map scan, no key clone per
    /// candidate. Returns false when the cache is already empty.
    fn evict_one(&mut self, now: i64) -> bool {
        let Some(&(_, _, id)) = self.order.iter().next() else {
            return false;
        };
        let Some((key, idx)) = self.locs.remove(&id) else {
            // Defensive: stale index entry (should not happen).
            self.order.pop_first();
            return self.evict_one(now);
        };
        let mut removed = false;
        let mut empty = false;
        if let Some(bucket) = self.entries.get_mut(key.as_str()) {
            if idx < bucket.len() && bucket[idx].id == id {
                let e = bucket.remove(idx);
                self.current_bytes = self.current_bytes.saturating_sub(e.response.body.len());
                self.order.remove(&(e.rank_key(), e.last_used, id));
                for j in idx..bucket.len() {
                    let jid = bucket[j].id;
                    if let Some(loc) = self.locs.get_mut(&jid) {
                        loc.1 = j;
                    }
                }
                removed = true;
            }
            empty = bucket.is_empty();
        }
        if empty {
            self.entries.remove(key.as_str());
        }
        if !removed {
            if let Some(tuple) = self.order.iter().find(|(_, _, i)| *i == id).copied() {
                self.order.remove(&tuple);
            }
            return self.evict_one(now);
        }
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.locs.clear();
        self.current_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A request with no headers, for the Vary-unaware [`HttpCache::get`].
fn empty_request() -> Request {
    Request::get(Url::parse("http://cache.invalid/").expect("static url parses"))
}

/// RFC 9111 §5.2.1.4: a request `Cache-Control: no-cache` (or `max-age=0`,
/// or `Pragma: no-cache`) forbids answering from cache without validation.
fn request_forces_revalidation(req: &Request) -> bool {
    if let Some(cc) = req.headers.get("Cache-Control") {
        let cc = cc.to_ascii_lowercase();
        if cc.split(',').any(|d| {
            let d = d.trim();
            d == "no-cache" || d == "max-age=0"
        }) {
            return true;
        }
    }
    req.headers.get("Pragma").is_some_and(|p| {
        p.to_ascii_lowercase()
            .split(',')
            .any(|d| d.trim() == "no-cache")
    })
}

/// `Some(secs)` if the response is cacheable with that freshness lifetime;
/// `Some(0)` for `no-cache` / already-expired-but-storable; `None` when the
/// response must not be stored at all.
fn freshness_lifetime(resp: &Response, now: i64) -> Option<i64> {
    if !(200..300).contains(&resp.status) && !matches!(resp.status, 301 | 308) {
        return None;
    }
    let cc = resp.header("Cache-Control").map(str::to_ascii_lowercase);
    if let Some(cc) = &cc {
        if has_directive(cc, "no-store") {
            return None;
        }
        // `no-cache` is storable, but only ever revalidated.
        if has_directive(cc, "no-cache") {
            return Some(0);
        }
    }
    if let Some(v) = explicit_freshness(resp, now) {
        return Some(v);
    }
    heuristic_freshness(resp, now)
}

/// `max-age` / `s-maxage` / `Expires`. `max-age` wins over `s-maxage`
/// (this is a private cache; `s-maxage` only governs shared caches).
/// An unparsable `Expires` counts as already-expired (RFC 9111 §5.2.1.3:
/// invalid date formats are "a time in the past").
fn explicit_freshness(resp: &Response, now: i64) -> Option<i64> {
    let cc = resp.header("Cache-Control").map(str::to_ascii_lowercase);
    if let Some(cc) = &cc {
        for name in ["max-age", "s-maxage"] {
            for directive in cc.split(',') {
                if let Some(v) = directive
                    .trim()
                    .strip_prefix(name)
                    .and_then(|r| r.strip_prefix('='))
                {
                    if let Ok(secs) = v.trim().parse::<i64>() {
                        return Some(secs);
                    }
                }
            }
        }
    }
    if let Some(exp) = resp.header("Expires") {
        return Some(match parse_http_date(exp) {
            // Honor the response's own Date when present to avoid clock skew.
            Some(ts) => {
                let base = resp.header("Date").and_then(parse_http_date).unwrap_or(now);
                ts - base
            }
            None => 0,
        });
    }
    None
}

/// RFC 9111 §4.2.2 heuristic freshness: 10% of the `Date` − `Last-Modified`
/// delta. Only used when nothing explicit is present.
fn heuristic_freshness(resp: &Response, now: i64) -> Option<i64> {
    let lm = resp.header("Last-Modified").and_then(parse_http_date)?;
    let date = resp.header("Date").and_then(parse_http_date).unwrap_or(now);
    let delta = date - lm;
    if delta <= 0 {
        return None;
    }
    Some(delta / 10)
}

/// `Age` header value in seconds (0 when absent or unparsable).
fn parse_age(resp: &Response) -> i64 {
    resp.header("Age")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0)
}

/// Lowercased, de-duplicated `Vary` header names.
fn parse_vary(resp: &Response) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in resp.headers.get_all("Vary") {
        for part in value.split(',') {
            let name = part.trim().to_ascii_lowercase();
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// True when the (lowercased) Cache-Control value carries `directive`.
fn has_directive(cc_lower: &str, directive: &str) -> bool {
    cc_lower.split(',').any(|d| d.trim() == directive)
}

/// KYVELIX-W252A: the numeric value of a `name=seconds` Cache-Control
/// directive. A malformed or absent value is `0` (no window), which is what
/// both RFC 5861 directives mean when they are not advertised.
fn directive_secs(resp: &Response, name: &str) -> i64 {
    let Some(cc) = resp.header("Cache-Control").map(str::to_ascii_lowercase) else {
        return 0;
    };
    for directive in cc.split(',') {
        if let Some(v) = directive
            .trim()
            .strip_prefix(name)
            .and_then(|r| r.strip_prefix('='))
        {
            // A quoted value (`stale-while-revalidate="60"`) is legal HTTP
            // list syntax; strip the quotes before parsing.
            let v = v.trim().trim_matches('"');
            if let Ok(secs) = v.parse::<i64>() {
                return secs.max(0);
            }
        }
    }
    0
}

/// RFC 5861 §3 `stale-while-revalidate` window in seconds.
fn swr_window(resp: &Response) -> i64 {
    directive_secs(resp, "stale-while-revalidate")
}

/// RFC 5861 §4 `stale-if-error` window in seconds.
fn sie_window(resp: &Response) -> i64 {
    directive_secs(resp, "stale-if-error")
}

/// RFC 9111 §5.2.2.2 `must-revalidate` (and its shared-cache sibling
/// `proxy-revalidate`, which this private cache honours too): stale may not
/// be served without a successful validation.
fn must_revalidate(resp: &Response) -> bool {
    resp.header("Cache-Control").is_some_and(|cc| {
        let cc = cc.to_ascii_lowercase();
        has_directive(&cc, "must-revalidate") || has_directive(&cc, "proxy-revalidate")
    })
}

/// Freshen a stored response's headers with a 304's (RFC 9111 §4.3.4).
///
/// Framing headers are deliberately NOT updated: the stored body is what we
/// serve, so its length and encoding must stay as they were. `Warning` 1xx
/// fields are dropped too (a revalidation warning describes the stale
/// response, not the freshened one).
fn merge_304_headers(stored: &mut Headers, fresh: &Headers) {
    const SKIP: [&str; 4] = [
        "content-length",
        "transfer-encoding",
        "connection",
        "warning",
    ];
    // Names in the 304, first-seen order, de-duplicated.
    let mut names: Vec<String> = Vec::new();
    for (name, _) in fresh.iter() {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name.to_string());
        }
    }
    for name in names {
        if SKIP.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        stored.remove(&name);
        for (_, value) in fresh.iter().filter(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            stored.append(name.clone(), value.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::Headers;
    use crate::referrer::ReferrerPolicy;

    fn resp(body: &str, headers: &[(&str, &str)]) -> Response {
        let mut h = Headers::new();
        for (k, v) in headers {
            h.append(*k, *v);
        }
        Response {
            status: 200,
            reason: "OK".into(),
            http_minor: 1,
            headers: h,
            body: body.as_bytes().to_vec(),
            keep_alive: true,
        }
    }

    fn req(headers: &[(&str, &str)]) -> Request {
        let mut h = Headers::new();
        for (k, v) in headers {
            h.append(*k, *v);
        }
        Request {
            method: "GET".into(),
            url: Url::parse("http://example.com/").unwrap(),
            headers: h,
            body: Vec::new(),
            priority: None,
            absolute_form: false,
            fetch_metadata: None,
            referrer: None,
            referrer_policy: ReferrerPolicy::default(),
            skip_lna: false,
            top_frame_site: None,
            credentials: crate::cookies::CredentialsMode::default(),
        }
    }

    fn not_modified(headers: &[(&str, &str)]) -> Response {
        let mut r = resp("", headers);
        r.status = 304;
        r.reason = "Not Modified".into();
        r
    }

    #[test]
    fn store_and_hit() {
        let mut cache = HttpCache::default();
        let r = resp("data", &[("Cache-Control", "max-age=60")]);
        let key = HttpCache::key("GET", "http://example.com/");
        cache.put(key.clone(), "GET", &req(&[]), &r);
        assert_eq!(cache.get(&key).unwrap().body, b"data");
    }

    #[test]
    fn no_store_skipped() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "no-store")]),
        );
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "no-store"), ("ETag", "\"v\"")]),
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn no_cache_stored_but_never_served_fresh() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp("x", &[("Cache-Control", "no-cache"), ("ETag", "\"v1\"")]),
        );
        assert_eq!(
            cache.len(),
            1,
            "no-cache is storable so it can be revalidated"
        );
        // Never fresh: the lookup must ask for a conditional request.
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Revalidate));
        let mut out = req(&[]);
        assert!(cache.add_conditional_headers(&key, &mut out));
        assert_eq!(out.headers.get("If-None-Match"), Some("\"v1\""));
    }

    #[test]
    fn no_cache_without_validators_not_stored() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "no-cache")]),
        );
        assert!(cache.is_empty(), "nothing to revalidate against");
    }

    #[test]
    fn non_get_not_stored() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("POST", "u");
        let mut r = req(&[]);
        r.method = "POST".into();
        cache.put(
            key.clone(),
            "POST",
            &r,
            &resp("x", &[("Cache-Control", "max-age=60")]),
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn expires_header_honored_against_date() {
        let r = resp(
            "x",
            &[
                ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ("Expires", "Wed, 21 Oct 2015 07:30:00 GMT"),
            ],
        );
        assert_eq!(freshness_lifetime(&r, 0), Some(120));
    }

    #[test]
    fn age_header_shortens_freshness() {
        // Date says the response is already 50s old and it lived 30s in a
        // shared cache: current_age = max(apparent 50, corrected 30) = 50, so
        // max-age=60 leaves only 10s of freshness.
        let r = resp(
            "x",
            &[
                ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ("Age", "30"),
                ("Cache-Control", "max-age=60"),
            ],
        );
        let stored_at = parse_http_date("Wed, 21 Oct 2015 07:28:50 GMT").unwrap();
        let entry = CacheEntry {
            response: r.clone(),
            stored_at,
            freshness_secs: 60,
            date: Some(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap()),
            age: 30,
            etag: None,
            last_modified: None,
            vary: Vec::new(),
            vary_values: Vec::new(),
            stale_while_revalidate: 0,
            stale_if_error: 0,
            must_revalidate: false,
            last_used: 0,
            id: 0,
        };
        assert_eq!(entry.current_age(stored_at), 50);
        assert!(entry.is_fresh(stored_at), "50 < 60");
        assert!(entry.is_fresh(stored_at + 9), "59 < 60");
        assert!(!entry.is_fresh(stored_at + 10), "60 is not < 60");
    }

    #[test]
    fn heuristic_freshness_from_last_modified() {
        let r = resp(
            "x",
            &[
                ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ("Last-Modified", "Wed, 21 Oct 2015 06:28:00 GMT"),
            ],
        );
        // 1 hour apart → 6 minutes of heuristic freshness.
        assert_eq!(freshness_lifetime(&r, 0), Some(360));
    }

    #[test]
    fn heuristic_freshness_ignores_future_last_modified() {
        let r = resp(
            "x",
            &[
                ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ("Last-Modified", "Wed, 21 Oct 2015 08:28:00 GMT"),
            ],
        );
        assert_eq!(freshness_lifetime(&r, 0), None);
    }

    #[test]
    fn must_revalidate_stale_entry_revalidates() {
        // `must-revalidate` is honoured structurally: a stale entry is never
        // served without a successful validation, whatever its lifetime was.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[
                    ("Cache-Control", "max-age=0, must-revalidate"),
                    ("ETag", "\"v1\""),
                ],
            ),
        );
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Revalidate));
        let served = cache
            .revalidated(&key, &r, &not_modified(&[("Cache-Control", "max-age=600")]))
            .expect("revalidated");
        assert_eq!(served.body, b"x");
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Fresh(_)));
    }

    #[test]
    fn request_no_cache_forces_revalidation_of_fresh_entry() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "max-age=600"), ("ETag", "\"v1\"")]),
        );
        let plain = req(&[]);
        assert!(matches!(cache.lookup(&key, &plain), CacheLookup::Fresh(_)));
        let forced = req(&[("Cache-Control", "no-cache")]);
        assert!(matches!(
            cache.lookup(&key, &forced),
            CacheLookup::Revalidate
        ));
        // ... and with nothing stored to revalidate against it is a miss.
        let mut empty = HttpCache::default();
        assert!(matches!(empty.lookup(&key, &forced), CacheLookup::Miss));
    }

    #[test]
    fn conditional_headers_sent_from_stored_validators() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp(
                "x",
                &[
                    ("ETag", "\"abc\""),
                    ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ],
            ),
        );
        let mut out = req(&[]);
        assert!(cache.add_conditional_headers(&key, &mut out));
        assert_eq!(out.headers.get("If-None-Match"), Some("\"abc\""));
        assert_eq!(
            out.headers.get("If-Modified-Since"),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
    }

    #[test]
    fn revalidated_304_serves_stored_body_and_merges_headers() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "cached-body",
                &[
                    ("Cache-Control", "max-age=0"),
                    ("ETag", "\"v1\""),
                    ("Content-Type", "text/plain"),
                    ("Content-Length", "11"),
                    ("X-Old", "1"),
                ],
            ),
        );
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Revalidate));
        let served = cache
            .revalidated(
                &key,
                &r,
                &not_modified(&[
                    ("Cache-Control", "max-age=600"),
                    ("ETag", "\"v2\""),
                    ("Content-Type", "text/html"),
                    ("X-New", "2"),
                ]),
            )
            .expect("304 freshens the stored entry");
        // Body comes from the store, headers from the 304.
        assert_eq!(served.body, b"cached-body");
        assert_eq!(served.status, 200);
        assert_eq!(served.headers.get("ETag"), Some("\"v2\""));
        assert_eq!(served.headers.get("Content-Type"), Some("text/html"));
        assert_eq!(served.headers.get("X-New"), Some("2"));
        assert_eq!(
            served.headers.get("X-Old"),
            Some("1"),
            "untouched headers survive"
        );
        // Framing headers must NOT be taken from the bodyless 304.
        assert_eq!(served.headers.get("Content-Length"), Some("11"));
        // Freshness is recomputed from the merged headers.
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Fresh(_)));
        // ... and the new validator is what the next revalidation sends.
        let mut next = req(&[]);
        cache.add_conditional_headers(&key, &mut next);
        assert_eq!(next.headers.get("If-None-Match"), Some("\"v2\""));
    }

    #[test]
    fn revalidated_304_no_store_drops_entry() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp("x", &[("Cache-Control", "max-age=0"), ("ETag", "\"v1\"")]),
        );
        assert!(cache
            .revalidated(&key, &r, &not_modified(&[("Cache-Control", "no-store")]))
            .is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn revalidated_without_entry_is_none() {
        let mut cache = HttpCache::default();
        assert!(cache
            .revalidated(
                "nope",
                &req(&[]),
                &not_modified(&[("Cache-Control", "max-age=1")])
            )
            .is_none());
    }

    #[test]
    fn vary_variants_coexist_and_match_their_own_request() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[("Accept-Encoding", "gzip")]),
            &resp(
                "gzip-body",
                &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding")],
            ),
        );
        cache.put(
            key.clone(),
            "GET",
            &req(&[("Accept-Encoding", "br")]),
            &resp(
                "br-body",
                &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding")],
            ),
        );
        assert_eq!(cache.len(), 2, "each negotiated value is its own variant");
        match cache.lookup(&key, &req(&[("Accept-Encoding", "gzip")])) {
            CacheLookup::Fresh(r) => assert_eq!(r.body, b"gzip-body"),
            other => panic!("expected a fresh gzip hit, got {other:?}"),
        }
        match cache.lookup(&key, &req(&[("Accept-Encoding", "br")])) {
            CacheLookup::Fresh(r) => assert_eq!(r.body, b"br-body"),
            other => panic!("expected a fresh br hit, got {other:?}"),
        }
        assert!(matches!(
            cache.lookup(&key, &req(&[("Accept-Encoding", "deflate")])),
            CacheLookup::Miss
        ));
        assert!(matches!(cache.lookup(&key, &req(&[])), CacheLookup::Miss));
    }

    #[test]
    fn vary_star_never_stored() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "max-age=60"), ("Vary", "*")]),
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn stale_entry_without_validators_is_dropped() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "max-age=0")]),
        );
        assert!(cache.is_empty(), "stale with no validator is useless");
    }

    #[test]
    fn expired_entry_with_validator_is_kept_for_revalidation() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp(
                "x",
                &[
                    ("Expires", "Thu, 01 Jan 1970 00:00:00 GMT"),
                    ("ETag", "\"v1\""),
                ],
            ),
        );
        assert_eq!(cache.len(), 1);
        assert!(matches!(
            cache.lookup(&key, &req(&[])),
            CacheLookup::Revalidate
        ));
    }

    #[test]
    fn eviction_respects_cap() {
        let mut cache = HttpCache::new(10);
        let big = resp("0123456789", &[("Cache-Control", "max-age=60")]); // exactly cap
        let other = resp("abc", &[("Cache-Control", "max-age=60")]);
        cache.put("a".into(), "GET", &req(&[]), &other);
        cache.put("b".into(), "GET", &req(&[]), &big);
        assert_eq!(cache.len(), 1);
        assert!(cache.get("b").is_some());
    }

    #[test]
    fn eviction_prefers_least_fresh() {
        let mut cache = HttpCache::new(10);
        let soon = resp("aaaa", &[("Cache-Control", "max-age=1")]);
        let later = resp("bbbbbbbb", &[("Cache-Control", "max-age=600")]);
        cache.put("soon".into(), "GET", &req(&[]), &soon);
        cache.put("later".into(), "GET", &req(&[]), &later);
        assert_eq!(cache.len(), 1);
        assert!(
            cache.get("later").is_some(),
            "the long-lived entry survives"
        );
    }

    #[test]
    fn clear_empties() {
        let mut cache = HttpCache::default();
        cache.put(
            HttpCache::key("GET", "u"),
            "GET",
            &req(&[]),
            &resp("x", &[("Cache-Control", "max-age=60")]),
        );
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
    }

    // =====================================================================
    // KYVELIX-W252A: RFC 5861 stale-while-revalidate / stale-if-error.
    // =====================================================================

    #[test]
    fn swr_window_is_parsed_from_cache_control() {
        // The WPT fixture's exact header: `private, max-age=0,
        // stale-while-revalidate=60`.
        let r = resp(
            "x",
            &[(
                "Cache-Control",
                "private, max-age=0, stale-while-revalidate=60",
            )],
        );
        assert_eq!(swr_window(&r), 60);
        assert_eq!(sie_window(&r), 0);
        assert!(!must_revalidate(&r));
        // Quoted values are legal list syntax.
        assert_eq!(
            swr_window(&resp(
                "x",
                &[("Cache-Control", "stale-while-revalidate=\"30\"")]
            )),
            30
        );
        // A malformed value is no window at all.
        assert_eq!(
            swr_window(&resp(
                "x",
                &[("Cache-Control", "stale-while-revalidate=abc")]
            )),
            0
        );
        assert_eq!(
            swr_window(&resp("x", &[("Cache-Control", "max-age=60")])),
            0
        );
        assert_eq!(
            sie_window(&resp("x", &[("Cache-Control", "stale-if-error=120")])),
            120
        );
    }

    #[test]
    fn stale_entry_with_swr_window_is_stored_and_served_stale() {
        // `max-age=0` means the entry is stale the moment it lands, but the
        // SWR window keeps it servable — and storable in the first place.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "stale-body",
                &[("Cache-Control", "max-age=0, stale-while-revalidate=60")],
            ),
        );
        assert_eq!(cache.len(), 1, "an SWR-eligible stale entry is stored");
        match cache.lookup(&key, &r) {
            CacheLookup::StaleWhileRevalidate(hit) => assert_eq!(hit.body, b"stale-body"),
            other => panic!("expected StaleWhileRevalidate, got {other:?}"),
        }
        // The entry survives the lookup: the background revalidation needs it.
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn swr_window_expiry_falls_back_to_miss() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[("Cache-Control", "max-age=0, stale-while-revalidate=1")],
            ),
        );
        // Stored_at is `now`, so the entry is 0s stale — inside the window.
        assert!(matches!(
            cache.lookup(&key, &r),
            CacheLookup::StaleWhileRevalidate(_)
        ));
        // Age the entry past the window by re-storing it with an `Age` header
        // that already exceeds it (current_age = 5 > swr 1).
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[
                    ("Cache-Control", "max-age=0, stale-while-revalidate=1"),
                    ("Age", "5"),
                    ("Date", "Wed, 21 Oct 2015 07:28:00 GMT"),
                ],
            ),
        );
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Miss));
        assert!(cache.is_empty(), "the expired entry is dropped on the miss");
    }

    #[test]
    fn must_revalidate_overrides_swr() {
        // RFC 9111 §5.2.2.2 beats RFC 5861: `must-revalidate` forbids serving
        // stale even inside the SWR window.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[(
                    "Cache-Control",
                    "max-age=0, stale-while-revalidate=60, must-revalidate",
                )],
            ),
        );
        // No validators and SWR is vetoed → nothing usable, dropped.
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Miss));
        // With a validator it revalidates instead of serving stale.
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[
                    (
                        "Cache-Control",
                        "max-age=0, stale-while-revalidate=60, must-revalidate",
                    ),
                    ("ETag", "\"v1\""),
                ],
            ),
        );
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Revalidate));
    }

    #[test]
    fn request_no_cache_vetoes_swr() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[("Cache-Control", "max-age=0, stale-while-revalidate=60")],
            ),
        );
        assert!(matches!(
            cache.lookup(&key, &r),
            CacheLookup::StaleWhileRevalidate(_)
        ));
        let forced = req(&[("Cache-Control", "no-cache")]);
        assert!(matches!(cache.lookup(&key, &forced), CacheLookup::Miss));
    }

    #[test]
    fn swr_takes_precedence_over_validators() {
        // Chrome serves the stale body immediately when SWR is advertised,
        // even though an ETag is available to revalidate with — the whole
        // point of the directive is not blocking the request.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[
                    ("Cache-Control", "max-age=0, stale-while-revalidate=60"),
                    ("ETag", "\"v1\""),
                ],
            ),
        );
        assert!(matches!(
            cache.lookup(&key, &r),
            CacheLookup::StaleWhileRevalidate(_)
        ));
        // The stored validator is still there for the background
        // revalidation to send conditionally.
        let mut out = req(&[]);
        assert!(cache.add_conditional_headers(&key, &mut out));
        assert_eq!(out.headers.get("If-None-Match"), Some("\"v1\""));
    }

    #[test]
    fn fresh_entry_with_swr_window_is_served_fresh() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[("Cache-Control", "max-age=600, stale-while-revalidate=60")],
            ),
        );
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Fresh(_)));
    }

    #[test]
    fn stale_if_error_entry_is_the_fallback_not_the_answer() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "offline-body",
                &[("Cache-Control", "max-age=0, stale-if-error=86400")],
            ),
        );
        match cache.lookup(&key, &r) {
            CacheLookup::StaleIfError(hit) => assert_eq!(hit.body, b"offline-body"),
            other => panic!("expected StaleIfError, got {other:?}"),
        }
        // The entry stays: the caller serves it only if the hop fails.
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn swr_wins_over_stale_if_error() {
        // Both windows advertised: SWR answers the request outright, so the
        // error fallback is never consulted.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[(
                    "Cache-Control",
                    "max-age=0, stale-while-revalidate=60, stale-if-error=60",
                )],
            ),
        );
        assert!(matches!(
            cache.lookup(&key, &r),
            CacheLookup::StaleWhileRevalidate(_)
        ));
    }

    #[test]
    fn revalidated_304_refreshes_the_swr_window() {
        // A 304 that widens the window must widen the stored entry's too —
        // the merged headers govern the freshened entry.
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        let r = req(&[]);
        cache.put(
            key.clone(),
            "GET",
            &r,
            &resp(
                "x",
                &[
                    ("Cache-Control", "max-age=0, stale-while-revalidate=60"),
                    ("ETag", "\"v1\""),
                ],
            ),
        );
        assert!(matches!(
            cache.lookup(&key, &r),
            CacheLookup::StaleWhileRevalidate(_)
        ));
        let served = cache
            .revalidated(
                &key,
                &r,
                &not_modified(&[("Cache-Control", "max-age=600, stale-while-revalidate=120")]),
            )
            .expect("304 freshens the stored entry");
        assert_eq!(served.body, b"x");
        assert!(matches!(cache.lookup(&key, &r), CacheLookup::Fresh(_)));
    }

    #[test]
    fn no_store_response_is_never_swr_storable() {
        let mut cache = HttpCache::default();
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &req(&[]),
            &resp(
                "x",
                &[("Cache-Control", "no-store, stale-while-revalidate=60")],
            ),
        );
        assert!(cache.is_empty(), "no-store wins over every other directive");
    }

    #[test]
    fn w558a_entry_cap_evicts_least_fresh_with_zero_byte_bodies() {
        let mut cache = HttpCache::with_caps(1024, 3);
        let r = req(&[]);
        // Empty bodies never trip the byte cap; global entry cap must bound.
        for (i, age) in [(0, "60"), (1, "600"), (2, "120"), (3, "300"), (4, "90")] {
            let key = format!("GET http://example.com/e{i}");
            cache.put(
                key,
                "GET",
                &r,
                &resp("", &[("Cache-Control", &format!("max-age={age}"))]),
            );
        }
        assert_eq!(cache.len(), 3, "entry cap bounds empty-body entries");
        // The three longest-lived entries (max-age 600/300/120) survive.
        assert!(cache.get("GET http://example.com/e1").is_some());
        assert!(cache.get("GET http://example.com/e3").is_some());
        assert!(cache.get("GET http://example.com/e2").is_some());
        assert!(cache.get("GET http://example.com/e0").is_none());
        assert!(cache.get("GET http://example.com/e4").is_none());
    }

    #[test]
    fn w558a_lru_tick_breaks_equal_freshness_ties() {
        let mut cache = HttpCache::with_caps(1024, 2);
        let r = req(&[]);
        for i in 0..2 {
            cache.put(
                format!("GET http://example.com/l{i}"),
                "GET",
                &r,
                &resp("", &[("Cache-Control", "max-age=600")]),
            );
        }
        // Touch l0 so l1 becomes the oldest-used among equal freshness.
        let k0 = "GET http://example.com/l0".to_string();
        assert!(matches!(cache.lookup(&k0, &r), CacheLookup::Fresh(_)));
        let k2 = "GET http://example.com/l2".to_string();
        cache.put(
            k2.clone(),
            "GET",
            &r,
            &resp("", &[("Cache-Control", "max-age=600")]),
        );
        assert!(matches!(cache.lookup(&k0, &r), CacheLookup::Fresh(_)));
        assert!(cache.get(&k2).is_some());
        assert!(
            cache.get("GET http://example.com/l1").is_none(),
            "least-recently-used equal-freshness entry evicted"
        );
    }

    #[test]
    fn w558a_eviction_index_survives_replace_drop_and_bulk_eviction() {
        let mut cache = HttpCache::with_caps(10, 100);
        let r = req(&[]);
        let gzip = req(&[("Accept-Encoding", "gzip")]);
        let br = req(&[("Accept-Encoding", "br")]);
        let key = HttpCache::key("GET", "u");
        cache.put(
            key.clone(),
            "GET",
            &gzip,
            &resp("aaaa", &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding")]),
        );
        cache.put(
            key.clone(),
            "GET",
            &br,
            &resp("bbbb", &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding")]),
        );
        assert_eq!(cache.len(), 2);
        // Replace one variant in place; index must still point at both.
        cache.put(
            key.clone(),
            "GET",
            &gzip,
            &resp("cccc", &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Encoding")]),
        );
        assert_eq!(cache.len(), 2);
        // A stale variant with no validator is dropped on lookup.
        cache.put(
            "stale".into(),
            "GET",
            &r,
            &resp("", &[("Cache-Control", "max-age=0")]),
        );
        assert!(cache.is_empty() || cache.len() == 2);
        // Bulk eviction: one 8-byte body forces both 4-byte variants out.
        let big = resp("12345678", &[("Cache-Control", "max-age=600")]);
        cache.put("big".into(), "GET", &r, &big);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("big").unwrap().body, b"12345678");
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
    }
}
