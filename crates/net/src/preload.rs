//! KYVELIX-W354A: the streaming document reader — Chrome's *preload scanner*,
//! net-side.
//!
//! W343A found the HN subresource chain starting only after the document
//! finished, and W351A made those starts concurrent with each other. Neither
//! changes the shape of the critical path the page actually pays:
//!
//! ```text
//!   document ████████████████████████│ icon+css+img+script ████
//!   ^^^^^^^ nothing else can start   ^^^^^ the whole chain still waits
//!            until the document is COMPLETE            for the document
//! ```
//!
//! Chrome does not work that way. Its preload scanner runs *inside* the
//! document download: as body bytes arrive, the scanner recognizes the
//! `<link href>` / `<script src>` / `<img src>` tags it can already see and
//! asks the loader to start them immediately. By the time the document
//! completes, the head's subresources have been in flight for most of the
//! document's own transfer — the tail's discoveries still start at completion,
//! which is the irreducible part.
//!
//! This module is that scanner, plus the loader half that issues what it
//! finds:
//!
//!  * [`PreloadScanner`] is fed the document **as it arrives** — chunk by
//!    chunk, in wire order — and reports each newly discovered subresource at
//!    the instant it becomes visible, never waiting for the document to end.
//!    It is the same recognizer [`hn_timeline::discover_subresources`] runs
//!    over a complete document (same tags, same roles, same URL resolution),
//!    so a speculative discovery and a post-hoc one are the same request.
//!  * [`SpeculativePrefetch`] is the loader half: a worker thread holding a
//!    *sibling* [`Client`] ([`Client::sibling`]) that issues each wave of
//!    discoveries as one concurrent group — W351A's multiplexed shape — while
//!    the document is still being read on the caller's thread. Low priority by
//!    construction: a prefetch never blocks the document, and its result is
//!    recorded as an annotation on the subresource's real record, never as a
//!    substitute for it.
//!
//! ## Why the carry buffer is needed
//!
//! A chunk boundary falls wherever the wire puts it: `<link rel="styles` may
//! be the end of one TCP segment and `heet" href="news.css">` the start of the
//! next. The scanner therefore keeps the unterminated tail of the previous
//! chunk (bounded by [`MAX_TAG_BYTES`]) and rescans it with the next chunk, so
//! a tag split across N chunks is still recognized exactly once.
//!
//! `net` owns the wire, and the parser lives in `dom`; this is deliberately
//! the same shallow tag scan [`hn_timeline`] uses — not an HTML parser. The
//! consequences are the documented ones there: no `<script>`/`<style>` inline
//! content model, no entity decoding, no base-URL rewriting from a `<base>`
//! element. Everything the shallow scan misses is discovered by the
//! *post-document* pass the driver runs on the complete body, so a miss costs
//! speculative overlap, never a missing request.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use url::Url;

use crate::client::Client;
use crate::hn_timeline::{self, BlockingRole, DiscoveredResource};
use crate::timing::RequestTiming;
use crate::Request;

/// Longest start tag the scanner will hold across chunk boundaries (16 KiB).
///
/// A tag longer than this is pathological (a data URI in an attribute, or a
/// peer trying to make us buffer). The carry is truncated and counted in
/// [`PreloadScanner::resyncs`]; a real scanner drops the same way.
pub const MAX_TAG_BYTES: usize = 16 * 1024;

/// How many speculative requests a single wave issues (Chrome's per-origin
/// connection cap, `kMaxConnectionsPerOrigin`).
///
/// The preload scanner is LOW priority by construction: a discovery is a
/// request the parser will make anyway, so it must never bury the origin. A
/// page with hundreds of tags therefore issues its discoveries in waves of
/// six over pooled sockets — the same fan-out W351A measured for a concurrent
/// group — instead of opening one connection per tag.
pub const MAX_SPECULATIVE_WAVE: usize = 6;

/// KYVELIX-W354A: whether a response head's body is markup the preload
/// scanner can read as it arrives.
///
/// Chrome's preload scanner runs inside the HTML parser, so by construction it
/// only ever sees a document. Our scanner sits in the loader, so it has to
/// make the same decision from the head: a content-ENCODED body is not markup
/// yet (it is decoded when the whole body is buffered, unchanged), and a
/// content type that is plainly not HTML is not a document. Either way the
/// buffered `Response` is identical — only the speculative overlap is lost.
pub(crate) fn markup_scannable(headers: &crate::headers::Headers) -> bool {
    let coded = headers
        .get_all("Content-Encoding")
        .iter()
        .flat_map(|v| v.split(','))
        .any(|t| {
            let t = t.trim().to_ascii_lowercase();
            !t.is_empty() && t != "identity"
        });
    if coded {
        return false;
    }
    match headers.get("Content-Type") {
        None => true,
        Some(v) => {
            let mime = v.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml"
        }
    }
}

/// A streaming preload scanner over one document's body bytes.
///
/// Feed it the body **in arrival order** with [`PreloadScanner::feed`]; each
/// call returns the subresources that became visible in that chunk (and only
/// those), already resolved against the document's base URL and classified by
/// their critical-path role. Occurrences are de-duplicated by URL exactly the
/// way a loader de-duplicates: the first occurrence is the fetch, every later
/// one is an in-tab cache hit (see [`hn_timeline::Timeline::cache_hits`]).
#[derive(Debug, Clone)]
pub struct PreloadScanner {
    /// Document base every URL resolves against.
    base: Url,
    /// Unterminated tail carried from the previous feed.
    carry: Vec<u8>,
    /// Absolute document offset `carry[0]` sits at.
    carry_at: usize,
    /// Total body bytes fed so far.
    fed: usize,
    /// URLs already reported (the loader's "in flight" set).
    /// KYVELIX-W502A: HashSet (was Vec + O(N²) linear scan per tag).
    seen: HashSet<String>,
    /// Everything discovered, in document order — first occurrences only.
    discovered: Vec<DiscoveredResource>,
    /// Later occurrences of an already-discovered URL.
    repeats: usize,
    /// Carry truncations (pathological unterminated tags).
    resyncs: usize,
    /// KYVELIX-W378A: origins named by `<link rel=preconnect>` /
    /// `<link rel=dns-prefetch>` hints seen in this chunk, waiting to be
    /// drained by the loader (the "first origin hint" early-connect hook).
    pending_origin_hints: Vec<url::Url>,
    /// Origins already hinted once (dedup — a page repeating a preconnect
    /// hint for the same origin does not re-warm it).
    seen_origins: HashSet<String>,
    /// KYVELIX-W462A: origins of subresources discovered in this chunk
    /// (script/link/img/...), waiting to be drained by the loader for
    /// auto-preconnect. Excludes the document's own origin.
    pending_auto_origins: Vec<url::Url>,
    /// Auto-discovered origins already queued once.
    seen_auto_origins: HashSet<String>,
    /// KYVELIX-W502A: the document origin's serialization, hoisted out of
    /// the per-tag loop (was recomputed for every tag).
    base_origin: String,
    /// KYVELIX-W534A: reusable per-feed scratch buffers. `scan_buf` holds
    /// `carry ++ chunk` for the duration of one `feed`; `attrs` and
    /// `origin_buf` are the per-tag scratch buffers W519A introduced, kept
    /// across feeds so a chunked document does not allocate them per chunk.
    scan_buf: Vec<u8>,
    attrs: hn_timeline::AttrList,
    origin_buf: String,
}

impl PreloadScanner {
    /// A scanner for `base`, seeded with URLs that must never be discovered
    /// again — the document's own URL above all (a self-referencing
    /// `<img src="…">` is an in-tab cache hit, not a second navigation).
    pub fn new(base: &Url, already_seen: &[String]) -> Self {
        Self {
            base: base.clone(),
            base_origin: base.origin().ascii_serialization(),
            carry: Vec::new(),
            carry_at: 0,
            fed: 0,
            seen: already_seen.iter().cloned().collect(),
            discovered: Vec::new(),
            repeats: 0,
            resyncs: 0,
            pending_origin_hints: Vec::new(),
            seen_origins: HashSet::new(),
            pending_auto_origins: Vec::new(),
            seen_auto_origins: HashSet::new(),
            scan_buf: Vec::new(),
            attrs: hn_timeline::AttrList::new(),
            origin_buf: String::new(),
        }
    }

    /// KYVELIX-W378A: drain the origin hints (`<link rel=preconnect>` /
    /// `<link rel=dns-prefetch>`) discovered since the last call, one entry
    /// per origin (the first hint for that origin). Feed each to
    /// [`Client::preconnect`] (or [`SpeculativePrefetch::submit_preconnect`])
    /// to warm the connection the instant the hint becomes visible — before
    /// the subresource that needs it is discovered.
    pub fn take_origin_hints(&mut self) -> Vec<url::Url> {
        std::mem::take(&mut self.pending_origin_hints)
    }

    /// KYVELIX-W462A: drain the origins of subresources discovered since the
    /// last call (one entry per origin, excluding the document's own origin).
    /// Feed to [`Client::preconnect_origins`] to warm DNS/TCP/TLS for a
    /// multi-origin page's CDN/font/API hosts before their first fetch.
    pub fn take_auto_origins(&mut self) -> Vec<url::Url> {
        std::mem::take(&mut self.pending_auto_origins)
    }

    /// Absolute document offset the next byte will land at.
    pub fn fed_bytes(&self) -> usize {
        self.fed
    }

    /// Everything discovered so far, in document order.
    pub fn discovered(&self) -> &[DiscoveredResource] {
        &self.discovered
    }

    /// How many later occurrences of an already-discovered URL were seen.
    pub fn repeats(&self) -> usize {
        self.repeats
    }

    /// How many times the carry had to be truncated.
    pub fn resyncs(&self) -> usize {
        self.resyncs
    }

    /// Mark `url` as already requested/in flight so it is never discovered.
    pub fn mark_seen(&mut self, url: &str) {
        self.seen.insert(url.to_string());
    }

    /// Forget every discovery and every carried byte — the reset a redirect
    /// body needs (its bytes are not the document the scanner is for).
    pub fn reset(&mut self) {
        self.carry.clear();
        self.scan_buf.clear();
        self.origin_buf.clear();
        self.carry_at = self.fed;
        self.seen.clear();
        self.discovered.clear();
        self.repeats = 0;
        self.pending_origin_hints.clear();
        self.seen_origins.clear();
        self.pending_auto_origins.clear();
        self.seen_auto_origins.clear();
    }

    /// Feed one chunk of the document body, in wire order.
    ///
    /// Returns the resources that became visible in THIS chunk (empty when the
    /// chunk held no complete start tag), in document order, with
    /// [`DiscoveredResource::at_offset`] the absolute byte offset in the
    /// document.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<DiscoveredResource> {
        let mut fresh = Vec::new();
        self.feed_into(chunk, &mut fresh);
        fresh
    }

    /// KYVELIX-W534A: [`PreloadScanner::feed`] into a caller-owned buffer.
    /// The streaming driver reuses one `Vec` across chunks, so a chunked
    /// document pays no per-feed `fresh` allocation; the scanner's own
    /// `scan_buf`/`carry`/`attrs`/`origin_buf` are reused across feeds too.
    pub fn feed_into(&mut self, chunk: &[u8], fresh: &mut Vec<DiscoveredResource>) {
        if chunk.is_empty() {
            return;
        }
        self.fed += chunk.len();
        // `carry ++ chunk` is the region this feed scans; `carry_at` is where
        // it starts in the document. Reuse `scan_buf` instead of allocating a
        // fresh buffer per feed.
        let base = self.carry_at;
        let mut buf = std::mem::take(&mut self.scan_buf);
        buf.clear();
        buf.extend_from_slice(&self.carry);
        buf.extend_from_slice(chunk);

        // KYVELIX-W502A: hoist the env flag out of the per-tag loop.
        let preconnect = preconnect_enabled();
        // KYVELIX-W519A/W534A: reusable scratch buffers (no per-tag Vec /
        // String allocations for attributes or origin keys, and no per-feed
        // allocation either — they live on the scanner).
        let mut attrs = std::mem::take(&mut self.attrs);
        let mut origin_buf = std::mem::take(&mut self.origin_buf);
        origin_buf.clear();
        let bytes = buf.as_slice();
        let mut i = 0usize;
        while i + 1 < bytes.len() {
            if !(bytes[i] == b'<' && bytes[i + 1].is_ascii_alphabetic()) {
                i += 1;
                continue;
            }
            // Tag name: ASCII letters/digits/dashes, as the post-hoc scanner
            // reads it.
            let start = i;
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                j += 1;
            }
            // The tag ends at the next unquoted `>`.
            let mut k = j;
            let mut quote: Option<u8> = None;
            let mut closed = false;
            while k < bytes.len() {
                let c = bytes[k];
                match quote {
                    Some(q) if c == q => quote = None,
                    Some(_) => {}
                    None if c == b'"' || c == b'\'' => quote = Some(c),
                    None if c == b'>' => {
                        closed = true;
                        break;
                    }
                    _ => {}
                }
                k += 1;
            }
            if !closed {
                // Unterminated inside this buffer: the tail (from `<`) is the
                // carry. The scan loop stops here.
                break;
            }
            // KYVELIX-W502A: borrow the tag slice when it is valid UTF-8
            // (the common case) instead of allocating a String per tag.
            let body_cow = String::from_utf8_lossy(&buf[start..=k]);
            let body = body_cow.as_ref();
            i = k + 1;
            // KYVELIX-W502A: parse the tag name + attributes ONCE and share
            // them between the origin-hint collector and the classifier.
            // KYVELIX-W519A: borrowed slices into `body` + a reused buffer.
            let name = hn_timeline::tag_name_ref(body);
            attrs.parse(body);
            // KYVELIX-W378A: early-connect origin hint (first hint per origin).
            // KYVELIX-W387A: `KYVELIX_NET_PRECONNECT=0` disables collection.
            // KYVELIX-W462A: also collect subresource origins for auto-preconnect.
            if preconnect {
                for_each_origin_hint_raw(name, &attrs, body, |raw, kind| {
                    let raw = raw.trim();
                    if raw.is_empty()
                        || raw.starts_with("data:")
                        || raw.starts_with("blob:")
                        || raw.starts_with("about:")
                        || raw.starts_with("javascript:")
                    {
                        return;
                    }
                    let Ok(url) = self.base.join(raw) else { return };
                    if !write_origin(&url, &mut origin_buf) {
                        return;
                    }
                    match kind {
                        OriginHintKind::Preconnect | OriginHintKind::DnsPrefetch => {
                            if !self.seen_origins.contains(origin_buf.as_str()) {
                                self.seen_origins.insert(origin_buf.clone());
                                if let Ok(origin) = Url::parse(&origin_buf) {
                                    self.pending_origin_hints.push(origin);
                                }
                            }
                        }
                        OriginHintKind::Subresource => {
                            if origin_buf != self.base_origin
                                && !self.seen_auto_origins.contains(origin_buf.as_str())
                            {
                                self.seen_auto_origins.insert(origin_buf.clone());
                                if let Ok(origin) = Url::parse(&origin_buf) {
                                    self.pending_auto_origins.push(origin);
                                }
                            }
                        }
                    }
                });
            }
            if let Some(found) =
                hn_timeline::classify_tag_parts(name, &attrs, body, base + start, &self.base)
            {
                // KYVELIX-W519A: check membership by borrowed str first so a
                // repeat (cache hit) allocates nothing.
                if self.seen.contains(found.url.as_str()) {
                    // The loader de-duplicates: a repeat is a cache hit, and a
                    // cache hit never touches the wire.
                    self.repeats += 1;
                } else {
                    self.seen.insert(found.url.as_str().to_string());
                    self.discovered.push(found.clone());
                    fresh.push(found);
                }
            }
        }

        // Everything from the last complete tag up to the next `<` is inert
        // text; from that `<` onwards a tag may still be arriving, so those
        // bytes are kept and rescanned with the next chunk. Reuse `carry`'s
        // allocation instead of `to_vec()` per feed.
        let tail = &buf[i..];
        let lt = tail.iter().position(|&b| b == b'<');
        match lt {
            None => {
                self.carry.clear();
                self.carry_at = self.fed;
            }
            Some(lt) => {
                let mut keep_at = base + i + lt;
                let tail = &buf[i + lt..];
                // Bound the carry: a peer that never closes a tag cannot make
                // us buffer without limit.
                let drop = tail.len().saturating_sub(MAX_TAG_BYTES);
                if drop > 0 {
                    keep_at += drop;
                    self.resyncs += 1;
                }
                self.carry.clear();
                self.carry.extend_from_slice(&tail[drop..]);
                self.carry_at = keep_at;
            }
        }
        self.scan_buf = buf;
        self.attrs = attrs;
        self.origin_buf = origin_buf;
    }

    /// Finish the document: drop the unterminated tail (a half-arrived tag is
    /// not a tag — the parser drops it too) and report what was discovered.
    pub fn finish(&mut self) -> &[DiscoveredResource] {
        self.carry.clear();
        self.scan_buf.clear();
        self.carry_at = self.fed;
        &self.discovered
    }
}

/// KYVELIX-W387A: diagnostic A/B switch for origin preconnect hints.
///
/// Default ON (W378A). `KYVELIX_NET_PRECONNECT=0` skips the
/// `<link rel=preconnect>` / `dns-prefetch` collection so the speculative
/// fetch pays its own connect + TLS. Read live per call so a test or an A/B
/// harness can toggle it in-process.
pub fn preconnect_enabled() -> bool {
    crate::envcfg::env().preconnect
}

/// KYVELIX-W462A: kill switch for the auto-preconnect path (origins discovered
/// in HTML / the preload scanner). Default ON; `KYVELIX_NET_AUTO_PRECONNECT=0`
/// (also false/off/no) or the older `KYVELIX_NET_PRECONNECT=0` disables it.
pub fn auto_preconnect_enabled() -> bool {
    crate::envcfg::env().auto_preconnect
}

/// KYVELIX-W462A: bounded concurrency for auto-preconnect / DNS prefetch.
/// Default 4 (Chrome's per-origin fan-out is 6; 4 keeps a page with many
/// third-party origins from opening a socket storm). Env-tunable, clamped
/// 1..=8.
pub fn auto_preconnect_concurrency() -> usize {
    crate::envcfg::env().auto_preconnect_concurrency
}

/// KYVELIX-W462A: cap on origins warmed per document (connect + dns-prefetch
/// each capped at this many, in document order). Default 8; env-tunable,
/// clamped 1..=32.
pub fn auto_preconnect_max_origins() -> usize {
    crate::envcfg::env().auto_preconnect_max
}

/// KYVELIX-W462A: what kind of origin hint a tag carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginHintKind {
    /// `<link rel=preconnect>` — warm DNS + TCP + TLS.
    Preconnect,
    /// `<link rel=dns-prefetch>` — warm DNS only.
    DnsPrefetch,
    /// A subresource tag (script/link/img/...) — auto-preconnect its origin.
    Subresource,
}

impl OriginHintKind {
    fn rank(self) -> u8 {
        match self {
            OriginHintKind::Preconnect => 3,
            OriginHintKind::DnsPrefetch => 2,
            OriginHintKind::Subresource => 1,
        }
    }
}

/// KYVELIX-W462A: one origin discovered in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginHint {
    /// Origin URL (`scheme://host[:port]/`).
    pub origin: Url,
    pub kind: OriginHintKind,
}

/// KYVELIX-W519A: write `scheme://host[:port]` into `buf` without allocating
/// (the same serialization as `url.origin().ascii_serialization()` for
/// http/https, minus the trailing slash `Url::parse` adds).
fn write_origin(url: &Url, buf: &mut String) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    buf.clear();
    buf.push_str(url.scheme());
    buf.push_str("://");
    buf.push_str(host);
    if let Some(port) = url.port() {
        let _ = write!(buf, ":{port}");
    }
    true
}

/// KYVELIX-W462A: normalize a URL to its origin (`scheme://host[:port]/`).
fn origin_of(url: &Url) -> Option<Url> {
    let mut s = String::new();
    if !write_origin(url, &mut s) {
        return None;
    }
    Url::parse(&s).ok()
}

fn rel_has_token(rel: &str, want: &str) -> bool {
    rel.split_whitespace().any(|t| t.eq_ignore_ascii_case(want))
}

fn rel_has_subresource_token(rel: &str) -> bool {
    const TOKENS: &[&str] = &[
        "stylesheet",
        "icon",
        "shortcut",
        "apple-touch-icon",
        "apple-touch-icon-precomposed",
        "mask-icon",
        "preload",
        "modulepreload",
        "prefetch",
        "manifest",
        "prerender",
    ];
    rel.split_whitespace()
        .any(|t| TOKENS.iter().any(|w| t.eq_ignore_ascii_case(w)))
}

/// KYVELIX-W519A: yield the raw URL + hint kind carried by one start tag
/// without allocating a Vec or lowercasing `rel`. Explicit
/// `<link rel=preconnect>` / `<link rel=dns-prefetch>` hints win over the
/// subresource classification of the same tag.
fn for_each_origin_hint_raw(
    name: &str,
    attrs: &hn_timeline::AttrList,
    tag_body: &str,
    mut f: impl FnMut(&str, OriginHintKind),
) {
    let get = |n: &str| -> Option<&str> {
        attrs.get(tag_body, n).map(|v| v.trim()).filter(|v| !v.is_empty())
    };
    if name.eq_ignore_ascii_case("link") {
        let rel = get("rel").unwrap_or("");
        if let Some(href) = get("href") {
            if rel_has_token(rel, "preconnect") {
                f(href, OriginHintKind::Preconnect);
            } else if rel_has_token(rel, "dns-prefetch") {
                f(href, OriginHintKind::DnsPrefetch);
            } else if rel_has_subresource_token(rel) {
                // Only rel values that actually fetch a resource; a
                // canonical/alternate/license link is metadata, not a
                // connection the page will make.
                f(href, OriginHintKind::Subresource);
            }
        }
    } else if name.eq_ignore_ascii_case("script")
        || name.eq_ignore_ascii_case("img")
        || name.eq_ignore_ascii_case("iframe")
        || name.eq_ignore_ascii_case("embed")
        || name.eq_ignore_ascii_case("audio")
        || name.eq_ignore_ascii_case("video")
        || name.eq_ignore_ascii_case("track")
        || name.eq_ignore_ascii_case("input")
    {
        if let Some(src) = get("src") {
            f(src, OriginHintKind::Subresource);
        }
        if name.eq_ignore_ascii_case("video") {
            if let Some(poster) = get("poster") {
                f(poster, OriginHintKind::Subresource);
            }
        }
    } else if name.eq_ignore_ascii_case("source") {
        if let Some(src) = get("src") {
            f(src, OriginHintKind::Subresource);
        }
        if let Some(srcset) = get("srcset") {
            let first = srcset
                .split(',')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            f(first, OriginHintKind::Subresource);
        }
    } else if name.eq_ignore_ascii_case("object") {
        if let Some(data) = get("data") {
            f(data, OriginHintKind::Subresource);
        }
    }
}

/// KYVELIX-W552A: bounded memoization for [`scan_origin_hints`].
///
/// cdp's auto-preconnect hook scans the committed document to test for a
/// third-party origin and then `spawn_preconnect_origins_from_html` scans it
/// again; streaming drivers/benches also call the scanner and a spawn helper
/// on the same bytes. This small LRU stores only the compact origin plan
/// (never the HTML) keyed by `(base, len, 128-bit content hash)`, so the
/// second call on identical input is O(hints) instead of another full scan.
/// Entries expire after 30 s and the cache is capped at 8 documents with at
/// most 256 hints each (bounded memory; oversized plans are not cached).
const SCAN_HINTS_CACHE_MAX_ENTRIES: usize = 8;
const SCAN_HINTS_CACHE_MAX_HINTS: usize = 256;
const SCAN_HINTS_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
struct ScanHintsKey {
    base: String,
    len: usize,
    h1: u64,
    h2: u64,
}

struct ScanHintsEntry {
    key: ScanHintsKey,
    hints: Vec<OriginHint>,
    at: Instant,
}

struct ScanHintsCache {
    entries: Vec<ScanHintsEntry>,
    scans: u64,
    hits: u64,
}

static SCAN_HINTS_CACHE: OnceLock<Mutex<ScanHintsCache>> = OnceLock::new();

fn scan_hints_cache() -> &'static Mutex<ScanHintsCache> {
    SCAN_HINTS_CACHE.get_or_init(|| {
        Mutex::new(ScanHintsCache {
            entries: Vec::new(),
            scans: 0,
            hits: 0,
        })
    })
}

fn fnv1a_pair(data: &[u8], base: &str) -> (u64, u64) {
    let mut a = 0xcbf29ce484222325u64;
    let mut b = 0x84222325cbf29ce4u64;
    for &byte in data {
        a ^= byte as u64;
        a = a.wrapping_mul(0x100000001b3);
        b ^= (byte as u64).rotate_left(3) ^ 0xa5;
        b = b.wrapping_mul(0x100000001b3);
    }
    for &byte in base.as_bytes() {
        a ^= byte as u64;
        a = a.wrapping_mul(0x100000001b3);
        b ^= (byte as u64).wrapping_add(0x9e);
        b = b.wrapping_mul(0x100000001b3);
    }
    a ^= data.len() as u64;
    b ^= (data.len() as u64).rotate_left(17) ^ base.len() as u64;
    (a, b)
}

/// KYVELIX-W552A: counters for the origin-hint scan cache (actual scans vs
/// cache hits) — measurement/diagnostics for the duplicate-scan fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanHintsStats {
    pub scans: u64,
    pub hits: u64,
    pub entries: usize,
}

/// KYVELIX-W552A: current scan/hit counters.
pub fn scan_origin_hints_stats() -> ScanHintsStats {
    let c = scan_hints_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    ScanHintsStats {
        scans: c.scans,
        hits: c.hits,
        entries: c.entries.len(),
    }
}

/// KYVELIX-W552A: drop the memoized origin-hint plans (tests/benchmarks).
pub fn clear_scan_origin_hints_cache() {
    let mut c = scan_hints_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    c.entries.clear();
    c.scans = 0;
    c.hits = 0;
}

/// KYVELIX-W462A: scan a complete HTML document for every origin it names —
/// explicit `<link rel=preconnect>` / `<link rel=dns-prefetch>` hints plus the
/// origins of its subresource tags (script/link/img/source/video/iframe/...).
/// Deduplicated by origin, strongest hint kind wins, in discovery order.
/// The document's own origin is included; callers that want only third-party
/// origins filter it out (see [`Client::preconnect_origins_from_html`]).
///
/// KYVELIX-W552A: memoized (bounded LRU, see [`scan_origin_hints_stats`]) so
/// repeated scans of identical bytes (e.g. cdp pre-check + spawn helper) run
/// the parser once.
pub fn scan_origin_hints(base: &Url, html: &str) -> Vec<OriginHint> {
    let (h1, h2) = fnv1a_pair(html.as_bytes(), base.as_str());
    let key = ScanHintsKey {
        base: base.as_str().to_string(),
        len: html.len(),
        h1,
        h2,
    };
    let now = Instant::now();
    if let Ok(mut c) = scan_hints_cache().lock() {
        c.entries
            .retain(|e| now.duration_since(e.at) < SCAN_HINTS_CACHE_TTL);
        if let Some(pos) = c.entries.iter().position(|e| e.key == key) {
            c.hits += 1;
            return c.entries[pos].hints.clone();
        }
    }
    let out = scan_origin_hints_uncached(base, html);
    if let Ok(mut c) = scan_hints_cache().lock() {
        c.scans += 1;
        if out.len() <= SCAN_HINTS_CACHE_MAX_HINTS {
            let now = Instant::now();
            c.entries
                .retain(|e| now.duration_since(e.at) < SCAN_HINTS_CACHE_TTL && e.key != key);
            if c.entries.len() >= SCAN_HINTS_CACHE_MAX_ENTRIES {
                if let Some((idx, _)) = c.entries.iter().enumerate().min_by_key(|(_, e)| e.at) {
                    c.entries.remove(idx);
                }
            }
            c.entries.push(ScanHintsEntry {
                key,
                hints: out.clone(),
                at: now,
            });
        }
    }
    out
}

fn scan_origin_hints_uncached(base: &Url, html: &str) -> Vec<OriginHint> {
    let mut out: Vec<OriginHint> = Vec::new();
    // KYVELIX-W502A: index by origin (was an O(N²) linear scan per hint).
    let mut index: HashMap<Url, usize> = HashMap::new();
    // KYVELIX-W519A: reuse attribute / per-tag hint / origin-key buffers.
    let mut attrs = hn_timeline::AttrList::new();
    let mut tag_hints: Vec<(Url, OriginHintKind)> = Vec::new();
    let mut origin_buf = String::new();
    for tag in hn_timeline::scan_tags(html) {
        attrs.parse(tag.body);
        let name = hn_timeline::tag_name_ref(tag.body);
        tag_hints.clear();
        for_each_origin_hint_raw(name, &attrs, tag.body, |raw, kind| {
            let raw = raw.trim();
            if raw.is_empty()
                || raw.starts_with("data:")
                || raw.starts_with("blob:")
                || raw.starts_with("about:")
                || raw.starts_with("javascript:")
            {
                return;
            }
            let Ok(url) = base.join(raw) else { return };
            if !write_origin(&url, &mut origin_buf) {
                return;
            }
            let Ok(origin) = Url::parse(&origin_buf) else { return };
            if let Some(existing) = tag_hints.iter_mut().find(|(o, _)| *o == origin) {
                if kind.rank() > existing.1.rank() {
                    existing.1 = kind;
                }
            } else {
                tag_hints.push((origin, kind));
            }
        });
        for (origin, kind) in tag_hints.drain(..) {
            if let Some(&i) = index.get(&origin) {
                if kind.rank() > out[i].kind.rank() {
                    out[i].kind = kind;
                }
            } else {
                index.insert(origin.clone(), out.len());
                out.push(OriginHint { origin, kind });
            }
        }
    }
    out
}

/// One speculative request handed to the prefetcher.
#[derive(Debug, Clone)]
pub struct PrefetchJob {
    /// Index in the driver's `pending` list — how an outcome finds its record.
    pub slot: usize,
    /// Absolute URL to fetch.
    pub url: Url,
    /// Critical-path role (recorded on the outcome, drives the timeline).
    pub role: BlockingRole,
    /// Byte offset in the document where the scanner found it.
    pub at_offset: usize,
    /// Wall offset (ms from the navigation anchor) the scanner saw it at.
    pub t_discovered_ms: f64,
}

/// What one speculative fetch did, measured against the navigation anchor.
#[derive(Debug, Clone)]
pub struct PrefetchOutcome {
    pub slot: usize,
    pub url: String,
    pub role: BlockingRole,
    pub at_offset: usize,
    pub status: u16,
    pub error: bool,
    pub bytes: usize,
    /// Wall offset (ms from the anchor) the group this member belonged to was
    /// issued at — which, for a speculative fetch, is *during* the document.
    pub t_start_ms: f64,
    /// Wall offset (ms from the anchor) this member finished at.
    pub t_done_ms: f64,
    /// The hop's W339A phase split, straight off the worker's timing ring.
    pub timings: Vec<RequestTiming>,
}

/// KYVELIX-W378A: what the prefetch worker accepts — a speculative fetch, or
/// an origin preconnect hint (`<link rel=preconnect>`).
enum PrefetchTask {
    Fetch(PrefetchJob),
    Preconnect(Url),
}

/// The loader half of the preload scanner (KYVELIX-W354A).
///
/// One worker thread owns a sibling [`Client`] — the SAME connection pool,
/// HTTP cache, dictionary store and `Alt-Svc` cache as the caller's (see
/// [`Client::sibling`]), so a prefetch warms the pools and caches the
/// navigation's own requests will use. Discoveries arrive over a channel in
/// document order and are issued in WAVES of [`MAX_SPECULATIVE_WAVE`]
/// concurrent requests — W351A's group shape: h2 streams on one connection, or
/// up to six h1 sockets, pooled for the next wave — so a wave of head-blocking
/// resources costs one round trip instead of one per member, and a page with
/// hundreds of tags cannot bury the origin in speculative connections.
///
/// The worker never touches the document's socket: the caller keeps reading
/// the body on its own thread, which is exactly the overlap being measured.
pub struct SpeculativePrefetch {
    /// Closed (dropped) to tell the worker no more discoveries are coming.
    tx: Option<Sender<PrefetchTask>>,
    worker: Option<JoinHandle<Vec<PrefetchOutcome>>>,
    /// The navigation anchor every reported offset is relative to.
    anchor: Instant,
    /// Discoveries handed over so far.
    submitted: usize,
}

impl SpeculativePrefetch {
    /// Spawn the worker sharing `client`'s state, anchored at `anchor`.
    pub fn spawn(client: &Client, anchor: Instant) -> Self {
        // A sibling, not the client itself: the worker needs `&mut Client`
        // (its own timing ring, its own cookie jar entries) while the caller
        // keeps driving the document. Every SHARED part — the pool, the HTTP
        // cache, the dictionaries, the Alt-Svc cache — is the same object, so
        // a prefetch that finishes leaves a warm socket and a warm cache
        // behind for the navigation's own requests.
        let mut worker_client = client.sibling();
        let (tx, rx): (Sender<PrefetchTask>, Receiver<PrefetchTask>) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("kyvelix-preload".into())
            // KYVELIX-W475A: 512 KiB stack (default 2 MiB).
            .stack_size(512 * 1024)
            .spawn(move || {
                let offset = |when: Instant| {
                    when.saturating_duration_since(anchor).as_secs_f64() * 1e3
                };
                let mut outcomes: Vec<PrefetchOutcome> = Vec::new();
                // The worker's work queue: arrivals while a wave is in flight
                // wait here for the next one, so nothing the scanner found is
                // ever dropped and nothing is issued beyond the in-flight cap.
                let mut backlog: std::collections::VecDeque<PrefetchJob> =
                    std::collections::VecDeque::new();
                loop {
                    // KYVELIX-W378A: origin hints warm a connection on the
                    // worker's shared pool the moment they arrive — before the
                    // first subresource request to that origin.
                    let mut preconnects: Vec<Url> = Vec::new();
                    if backlog.is_empty() {
                        // Nothing to do: wait for the next discovery. `Err` is
                        // the sender hanging up (the document is done).
                        match rx.recv() {
                            Ok(PrefetchTask::Fetch(first)) => backlog.push_back(first),
                            Ok(PrefetchTask::Preconnect(origin)) => {
                                preconnects.push(origin);
                            }
                            Err(_) => break,
                        }
                    }
                    // Everything already discovered rides this wave: the
                    // scanner's burst, not a queue of one.
                    while let Ok(more) = rx.try_recv() {
                        match more {
                            PrefetchTask::Fetch(job) => backlog.push_back(job),
                            PrefetchTask::Preconnect(origin) => preconnects.push(origin),
                        }
                    }
                    for origin in preconnects {
                        let _ = worker_client.preconnect(&origin);
                    }
                    if backlog.is_empty() {
                        continue;
                    }
                    let wave: Vec<PrefetchJob> = backlog
                        .drain(..backlog.len().min(MAX_SPECULATIVE_WAVE))
                        .collect();
                    // KYVELIX-W462A: warm the origins of this wave concurrently
                    // (bounded) before the grouped fetch, so a multi-origin
                    // wave overlaps its DNS/TCP/TLS handshakes instead of
                    // paying them one origin group at a time. No-op when the
                    // origin is already pooled or the kill switch is off.
                    if auto_preconnect_enabled() {
                        let mut origins: Vec<Url> = Vec::new();
                        for j in &wave {
                            if let Some(o) = origin_of(&j.url) {
                                if !origins.contains(&o) {
                                    origins.push(o);
                                }
                            }
                        }
                        if origins.len() > 1 {
                            let _ = worker_client.preconnect_origins(&origins);
                        }
                    }
                    let t_issue = offset(Instant::now());
                    let reqs: Vec<Request> =
                        wave.iter().map(|j| Request::get(j.url.clone())).collect();
                    let results = worker_client.fetch_many(&reqs);
                    let group_done = offset(Instant::now());
                    let ring = worker_client.take_request_timings();
                    for (slot, res) in results.into_iter().enumerate() {
                        let job = &wave[slot];
                        let hop = ring.iter().find(|h| h.url == job.url.to_string());
                        let spend = hop.map(|h| h.t_queued_ms + h.t_total_ms).unwrap_or(0.0);
                        let t_done = (t_issue + spend).min(group_done.max(t_issue));
                        outcomes.push(PrefetchOutcome {
                            slot: job.slot,
                            url: job.url.to_string(),
                            role: job.role,
                            at_offset: job.at_offset,
                            status: res.as_ref().map(|r| r.status).unwrap_or(0),
                            error: res.is_err(),
                            bytes: res.as_ref().map(|r| r.body.len()).unwrap_or(0),
                            t_start_ms: t_issue,
                            t_done_ms: t_done,
                            timings: hop.cloned().into_iter().collect(),
                        });
                    }
                }
                outcomes
            })
            .expect("spawn the preload worker");
        Self {
            tx: Some(tx),
            worker: Some(worker),
            anchor,
            submitted: 0,
        }
    }

    /// Hand one discovery to the worker. Never blocks the caller's document
    /// read: the channel is unbounded and the worker issues the wave on its
    /// own thread.
    ///
    /// A dead worker (a panicking fetch path cannot happen here — errors come
    /// back as outcomes) is tolerated: the discovery is dropped, which costs
    /// the speculative overlap and nothing else.
    pub fn submit(&mut self, job: PrefetchJob) -> bool {
        self.submitted += 1;
        match self.tx.as_ref() {
            Some(tx) => tx.send(PrefetchTask::Fetch(job)).is_ok(),
            None => false,
        }
    }

    /// KYVELIX-W378A: hand the worker an origin hint (`<link rel=preconnect>`
    /// / `dns-prefetch`) to warm immediately on the shared connection pool.
    /// Never blocks the document read; not counted in [`Self::submitted`]
    /// (which counts speculative fetches).
    pub fn submit_preconnect(&mut self, origin: Url) -> bool {
        match self.tx.as_ref() {
            Some(tx) => tx.send(PrefetchTask::Preconnect(origin)).is_ok(),
            None => false,
        }
    }

    /// Discoveries handed over so far.
    pub fn submitted(&self) -> usize {
        self.submitted
    }

    /// The anchor every reported offset is relative to.
    pub fn anchor(&self) -> Instant {
        self.anchor
    }

    /// Close the channel and join the worker, collecting every outcome.
    ///
    /// Called once the document is complete: no discovery can arrive after it,
    /// so the worker's queue drains and the thread exits.
    pub fn join(mut self) -> Vec<PrefetchOutcome> {
        self.tx.take();
        match self.worker.take() {
            Some(h) => h.join().unwrap_or_default(),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://news.ycombinator.com/").unwrap()
    }

    /// HN's 2026 shape, as the streaming scanner sees it.
    const HN_SHAPE: &str = r##"<html><head><link rel="icon" href="y18.svg"><link rel="stylesheet" href="news.css?a"><link rel="alternate" type="application/rss+xml" href="rss"><title>Hacker News</title></head><body><img src="y18.svg" width="18" height="18"><img src="s.gif" height="1" width="14"><img src="s.gif" height="10" width="0"></body><script src="hn.js?a"></script></html>"##;

    fn urls(found: &[DiscoveredResource]) -> Vec<String> {
        found.iter().map(|r| r.url.to_string()).collect()
    }

    #[test]
    fn one_byte_chunks_discover_the_same_set_in_the_same_order() {
        // The carry buffer's job: a document trickled in one byte at a time
        // must yield exactly what the post-hoc scanner finds on the whole
        // body, with the loader's de-dupe applied (first occurrence per URL),
        // in the same document order, with the same offsets.
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let mut streamed: Vec<DiscoveredResource> = Vec::new();
        for b in HN_SHAPE.as_bytes() {
            streamed.extend(scanner.feed(&[*b]));
        }
        // `feed` reports only what became visible in that chunk (a discovery
        // is never reported twice), and an unterminated tail is dropped at
        // EOF exactly like a parser drops it.
        let _ = scanner.finish();
        let mut whole = hn_timeline::discover_subresources(HN_SHAPE, &base());
        // The loader's rule the post-hoc scanner deliberately leaves to it:
        // the first occurrence requests, the rest are cache hits.
        let mut seen: Vec<String> = Vec::new();
        whole.retain(|r| {
            let key = r.url.to_string();
            if seen.contains(&key) {
                false
            } else {
                seen.push(key);
                true
            }
        });
        assert_eq!(urls(&streamed), urls(&whole));
        assert_eq!(
            streamed.iter().map(|r| r.at_offset).collect::<Vec<_>>(),
            whole.iter().map(|r| r.at_offset).collect::<Vec<_>>(),
            "offsets are absolute document positions, not chunk-relative"
        );
        assert_eq!(scanner.fed_bytes(), HN_SHAPE.len());
    }

    #[test]
    fn w534a_feed_into_reuses_one_buffer_across_chunks() {
        // The streaming driver reuses one `fresh` Vec for every chunk; the
        // result must be identical to the allocating `feed` path.
        let mut a = PreloadScanner::new(&base(), &[]);
        let mut b = PreloadScanner::new(&base(), &[]);
        let mut streamed_a: Vec<DiscoveredResource> = Vec::new();
        let mut streamed_b: Vec<DiscoveredResource> = Vec::new();
        let mut fresh: Vec<DiscoveredResource> = Vec::new();
        for chunk in HN_SHAPE.as_bytes().chunks(7) {
            streamed_a.extend(a.feed(chunk));
            fresh.clear();
            b.feed_into(chunk, &mut fresh);
            streamed_b.extend(fresh.drain(..));
        }
        let _ = a.finish();
        let _ = b.finish();
        assert_eq!(urls(&streamed_a), urls(a.discovered()));
        assert_eq!(urls(&streamed_a), urls(&streamed_b));
        assert_eq!(urls(a.discovered()), urls(b.discovered()));
        assert_eq!(a.repeats(), b.repeats());
        assert_eq!(a.fed_bytes(), b.fed_bytes());
    }

    #[test]
    fn discoveries_arrive_before_the_document_ends() {
        // The whole point: the head's resources are visible in the FIRST
        // chunk, long before the body (and the tail script) have arrived.
        let (head, rest) = HN_SHAPE.split_at(HN_SHAPE.find("</head>").unwrap());
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let early = scanner.feed(head.as_bytes());
        assert_eq!(
            urls(&early),
            vec![
                "https://news.ycombinator.com/y18.svg".to_string(),
                "https://news.ycombinator.com/news.css?a".to_string(),
            ],
            "the favicon and the stylesheet are discoverable from the head"
        );
        // Nothing has been fed of the body yet — and they are already out.
        assert!(scanner.fed_bytes() < HN_SHAPE.len());
        let later = scanner.feed(rest.as_bytes());
        assert_eq!(
            urls(&later),
            vec![
                "https://news.ycombinator.com/s.gif".to_string(),
                "https://news.ycombinator.com/hn.js?a".to_string(),
            ],
            "the logo repeat is a cache hit, so the spacers and the tail
             script are what the body adds"
        );
    }

    #[test]
    fn repeats_are_cache_hits_not_fetches() {
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let all: Vec<DiscoveredResource> = scanner.feed(HN_SHAPE.as_bytes());
        // The logo `<img>` repeats the favicon URL and the spacer repeats:
        // six tags, four distinct URLs.
        assert_eq!(all.len(), 4, "one discovery per distinct URL");
        assert_eq!(scanner.repeats(), 2, "the two repeats are cache hits");
    }

    fn deduped_urls(html: &str, base: &Url) -> Vec<String> {
        // The post-hoc scanner keeps repeats; the loader de-duplicates them.
        // The streaming scanner applies the loader's rule as it goes, so this
        // is the shape the two are compared in.
        let mut seen: Vec<String> = Vec::new();
        hn_timeline::discover_subresources(html, base)
            .iter()
            .filter_map(|r| {
                let key = r.url.to_string();
                if seen.contains(&key) {
                    None
                } else {
                    seen.push(key.clone());
                    Some(key)
                }
            })
            .collect()
    }

    #[test]
    fn a_tag_split_across_chunks_is_found_once() {
        // Every cut position must produce the same set: the carry buffer
        // survives a boundary in the tag name, in an attribute name and in
        // the middle of a quoted URL.
        let want = deduped_urls(HN_SHAPE, &base());
        for cut in 1..HN_SHAPE.len() {
            let mut scanner = PreloadScanner::new(&base(), &[]);
            let mut found = scanner.feed(&HN_SHAPE.as_bytes()[..cut]);
            found.extend(scanner.feed(&HN_SHAPE.as_bytes()[cut..]));
            let got: Vec<String> = found.iter().map(|r| r.url.to_string()).collect();
            assert_eq!(
                got, want,
                "cut at byte {cut} must discover the whole document's set"
            );
            let mut deduped = got.clone();
            deduped.dedup();
            assert_eq!(got, deduped, "no URL is ever discovered twice");
        }
    }

    #[test]
    fn quoted_gt_and_entities_do_not_end_a_tag_early() {
        let html = r#"<img src="a.png" data-x='y>z'><script src="t.js"></script>"#;
        let mut scanner = PreloadScanner::new(&Url::parse("https://x.test/").unwrap(), &[]);
        let found = scanner.feed(html.as_bytes());
        assert_eq!(
            urls(&found),
            vec!["https://x.test/a.png".to_string(), "https://x.test/t.js".to_string()],
            "a quoted `>` inside an attribute value does not close the tag"
        );
    }

    #[test]
    fn data_urls_and_unknown_rels_are_not_discoveries() {
        let html = r#"<link rel="alternate" href="rss"><img src="data:image/gif;base64,R0"><img src="blob:x"><link rel="stylesheet" href="ok.css">"#;
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let found = scanner.feed(html.as_bytes());
        assert_eq!(
            urls(&found),
            vec!["https://news.ycombinator.com/ok.css".to_string()],
            "`rel=alternate`, `data:` and `blob:` never touch the wire"
        );
    }

    #[test]
    fn an_unterminated_tail_is_dropped_at_finish() {
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let found = scanner.feed(b"<html><body><img src=\"s.gif\"><link rel=\"styles");
        assert_eq!(urls(&found), vec!["https://news.ycombinator.com/s.gif".to_string()]);
        // The half-arrived tag is still carried, not lost.
        assert!(!scanner.discovered().is_empty());
        scanner.finish();
        // ... and dropped at EOF exactly like a parser drops it.
        let rest = scanner.feed(b"heet\" href=\"news.css?a\">");
        assert!(rest.is_empty(), "the tag never completed, so it is not a tag");
    }

    #[test]
    fn mark_seen_keeps_the_document_url_from_being_rediscovered() {
        let html = r#"<img src="/"><img src="s.gif">"#;
        let mut scanner =
            PreloadScanner::new(&base(), &[base().to_string()]);
        let found = scanner.feed(html.as_bytes());
        assert_eq!(
            urls(&found),
            vec!["https://news.ycombinator.com/s.gif".to_string()],
            "a self-referencing img is an in-tab cache hit"
        );
    }

    #[test]
    fn reset_clears_a_redirect_bodys_discoveries() {
        let mut scanner = PreloadScanner::new(&base(), &[]);
        let body = scanner.feed(b"<img src=\"from-redirect.png\">");
        assert_eq!(body.len(), 1);
        scanner.reset();
        assert!(scanner.discovered().is_empty());
        let after = scanner.feed(b"<img src=\"real.png\">");
        assert_eq!(urls(&after), vec!["https://news.ycombinator.com/real.png".to_string()]);
    }

    #[test]
    fn w378a_origin_hints_are_detected_once_and_resolved() {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let mut scanner = PreloadScanner::new(&base, &[]);
        let html = r#"<html><head><link rel="preconnect" href="https://cdn.example.com"><link rel="dns-prefetch" href="//static.example.com/x"><link rel="preconnect" href="https://cdn.example.com/again"><link rel="stylesheet" href="a.css"></head></html>"#;
        let found = scanner.feed(html.as_bytes());
        assert_eq!(found.len(), 1);
        let hints: Vec<String> = scanner
            .take_origin_hints()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(
            hints,
            vec!["https://cdn.example.com/", "https://static.example.com/"]
        );
        assert!(scanner.take_origin_hints().is_empty(), "drained");
    }

    #[test]
    fn w462a_scan_origin_hints_covers_hints_and_subresources() {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let html = r#"<html><head>
            <link rel="preconnect" href="https://cdn.example.com/x">
            <link rel="dns-prefetch" href="//dns.example.com/y">
            <link rel="stylesheet" href="https://css.example.com/a.css">
            <script src="https://js.example.com/a.js"></script>
            <img src="https://img.example.com/a.png">
            <img src="data:image/png;base64,AAAA">
            <img src="/same-origin.png">
            <link rel="preconnect" href="https://img.example.com/again">
        </head></html>"#;
        let hints = scan_origin_hints(&base, html);
        let get = |o: &str| hints.iter().find(|h| h.origin.as_str() == o).map(|h| h.kind);
        assert_eq!(get("https://cdn.example.com/"), Some(OriginHintKind::Preconnect));
        assert_eq!(get("https://dns.example.com/"), Some(OriginHintKind::DnsPrefetch));
        assert_eq!(get("https://css.example.com/"), Some(OriginHintKind::Subresource));
        assert_eq!(get("https://js.example.com/"), Some(OriginHintKind::Subresource));
        assert_eq!(
            get("https://img.example.com/"),
            Some(OriginHintKind::Preconnect),
            "strongest hint kind wins for a repeated origin"
        );
        assert_eq!(get("https://news.ycombinator.com/"), Some(OriginHintKind::Subresource));
        assert_eq!(hints.len(), 6, "deduped by origin, data: dropped");
    }

    #[test]
    fn w462a_preload_scanner_collects_auto_origins() {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let mut scanner = PreloadScanner::new(&base, &[]);
        let html = r#"<html><head><link rel="stylesheet" href="https://css.example.com/a.css"><script src="https://js.example.com/a.js"></script></head><body><img src="https://css.example.com/b.png"><img src="/local.png"></body></html>"#;
        let _ = scanner.feed(html.as_bytes());
        let auto: Vec<String> = scanner
            .take_auto_origins()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(
            auto,
            vec!["https://css.example.com/", "https://js.example.com/"],
            "subresource origins deduped, document origin excluded"
        );
        assert!(scanner.take_auto_origins().is_empty(), "drained");
    }

    #[test]
    fn w519a_attrlist_case_insensitive_and_ipv6_origin() {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let mut scanner = PreloadScanner::new(&base, &[]);
        let html = r#"<LINK REL="PreConnect" HREF="https://[2001:db8::1]:8443/x"><SCRIPT SRC="https://cdn.example.com/a.js"></SCRIPT><IMG SRC="https://cdn.example.com/a.js">"#;
        let found = scanner.feed(html.as_bytes());
        assert_eq!(found.len(), 1, "case-insensitive tag/attr names: {found:?}");
        assert_eq!(found[0].url.as_str(), "https://cdn.example.com/a.js");
        let hints: Vec<String> = scanner
            .take_origin_hints()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(hints, vec!["https://[2001:db8::1]:8443/".to_string()]);
        let auto: Vec<String> = scanner
            .take_auto_origins()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(auto, vec!["https://cdn.example.com/".to_string()]);
    }

    #[test]
    fn w502a_seen_dedup_and_origin_hints() {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let mut scanner = PreloadScanner::new(&base, &[]);
        let html = r#"<html><head><link rel="preconnect" href="https://cdn.example.com/"><link rel="preconnect" href="https://cdn.example.com/"><script src="https://cdn.example.com/a.js"></script><script src="https://cdn.example.com/a.js"></script><img src="/local.png"></head></html>"#;
        let found = scanner.feed(html.as_bytes());
        assert_eq!(found.len(), 2, "unique URLs only: {found:?}");
        assert_eq!(scanner.repeats(), 1, "duplicate script counted as repeat");
        let hints = scanner.take_origin_hints();
        assert_eq!(hints.len(), 1, "preconnect origin deduped");
        let auto = scanner.take_auto_origins();
        assert_eq!(auto.len(), 1, "subresource origin deduped, base excluded");
        assert_eq!(auto[0].as_str(), "https://cdn.example.com/");
        // mark_seen prevents a later discovery of the same URL.
        scanner.mark_seen("https://cdn.example.com/b.js");
        let more = scanner.feed(b"<script src=\"https://cdn.example.com/b.js\"></script>");
        assert!(more.is_empty());
        assert_eq!(scanner.repeats(), 2);
    }

    #[test]
    fn w552a_scan_origin_hints_cache_hits_and_bounds() {
        clear_scan_origin_hints_cache();
        let base = Url::parse("https://w552a-doc.example/").unwrap();
        let mut html = String::from("<!doctype html><html><head>");
        for i in 0..30 {
            html.push_str(&format!(
                r#"<link rel="stylesheet" href="https://cdn{i}.w552a.example/a.css">"#
            ));
        }
        html.push_str("</head><body>");
        while html.len() < 20_000 {
            html.push_str("<p>w552a cache padding text lorem ipsum dolor</p>");
        }
        html.push_str("</body></html>");

        let first = scan_origin_hints(&base, &html);
        assert!(first.len() >= 30);
        let s1 = scan_origin_hints_stats();
        assert_eq!((s1.scans, s1.hits), (1, 0), "first call scans: {s1:?}");
        let second = scan_origin_hints(&base, &html);
        assert_eq!(first, second, "cached result identical");
        let s2 = scan_origin_hints_stats();
        assert_eq!((s2.scans, s2.hits), (1, 1), "second call hits: {s2:?}");

        // Different base URL must not reuse a cached plan from another base.
        let base2 = Url::parse("https://w552a-other.example/").unwrap();
        let _ = scan_origin_hints(&base2, &html);
        let s3 = scan_origin_hints_stats();
        assert_eq!((s3.scans, s3.hits), (2, 1), "base part of key: {s3:?}");

        // Cache is bounded to 8 entries even with many distinct documents.
        for i in 0..16 {
            let doc = format!("<html><head><link rel=\"preconnect\" href=\"https://u{i}.w552a.example/\"></head></html>");
            let _ = scan_origin_hints(&base, &doc);
        }
        let s4 = scan_origin_hints_stats();
        assert!(
            s4.entries <= SCAN_HINTS_CACHE_MAX_ENTRIES,
            "scan cache bounded: {s4:?}"
        );
        clear_scan_origin_hints_cache();
    }
}
