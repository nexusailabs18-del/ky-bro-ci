//! KYVELIX-W343A: the HN resource critical path — network-side timeline.
//!
//! W339A made the cost of each *fetch phase* observable (queue / connect /
//! TLS / first byte / body). This module composes those per-hop numbers on
//! top of the one thing W339A deliberately does not model: *which request
//! blocks what*. A browser's navigation has a critical path —
//!
//! ```text
//!   document ──► stylesheet ──(gates execution of)──► parser-blocking script
//!        │                                                    │
//!        └── icon / images (never gate `load` before the above)
//! ```
//!
//! — and the network layer is where every edge of that graph is actually
//! paid for. [`BlockingRole`] classifies a discovered subresource the way the
//! loader does, [`Timeline`] records the wall-clock arrival of each request
//! from a single navigation anchor, and [`Timeline::blocking_deps`] /
//! [`Timeline::dcl_gate_ms`] / [`Timeline::load_gate_ms`] derive the two
//! numbers a page-level trace (testkit's `Page.lifecycleEvent` clock) has to
//! agree with.
//!
//! Observation only, exactly like [`crate::timing`]: no request is retried,
//! reordered, delayed or dropped, and nothing in the CDP-visible response
//! path reads from here.
//!
//! ## The blocking model (what [`BlockingRole`] encodes)
//!
//! | role | blocks parser | blocks paint | gates `DOMContentLoaded` |
//! |------|----------------|--------------|--------------------------|
//! | document | yes (it *is* the parse input) | — | yes, directly |
//! | render-blocking stylesheet | no | yes | **transitively**: a later parser-blocking script may not execute until every earlier stylesheet is loaded |
//! | parser-blocking script | yes | — | yes, directly |
//! | icon / image | no | no | no (they gate `load` only) |
//!
//! The stylesheet → DCL edge is the transitive one: per the HTML spec a
//! stylesheet on its own does not hold `DOMContentLoaded`, but on a classic
//! HN-shaped page the document's only script sits *after* it in the parse,
//! so the script's wait for the CSSOM becomes the page's DCL wait. That is
//! what the `gates_dcl` flag in [`BlockingDep`] computes, transitively.
//!
//! ## Discovery
//!
//! [`discover_subresources`] is a scanner over the document bytes, not an
//! HTML parser: `net` owns the wire, and the parser lives in `dom`. It
//! recognises exactly the elements whose fetch `net` must schedule and
//! records their document order, which is what the issue order of a
//! navigation looks like. It deliberately does not understand inline
//! `<script>` contents, `<style>` blocks, or attribute values containing
//! `>`; a full parse is `dom`'s job and is out of scope here.

use url::Url;

use crate::client::Client;
use crate::{NetError, Request};

/// Role a discovered request plays in the document's critical path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingRole {
    /// The navigation document itself.
    Document,
    /// `<link rel="stylesheet">` — render-blocking.
    RenderBlockingStylesheet,
    /// `<script src>` without `async`/`defer` — parser-blocking.
    ParserBlockingScript,
    /// `<link rel="icon">` (and the `shortcut icon` / `apple-touch-icon`
    /// spellings) — non-render-blocking.
    Icon,
    /// `<img src>` — non-render-blocking.
    Image,
    /// Fetched, but not on the HN critical path (e.g. a `defer`/`async`
    /// script that also loaded, or a `rel` this model does not classify).
    Other,
}

impl BlockingRole {
    /// Short stable label for tables and logs.
    pub fn label(self) -> &'static str {
        match self {
            BlockingRole::Document => "document",
            BlockingRole::RenderBlockingStylesheet => "css",
            BlockingRole::ParserBlockingScript => "script",
            BlockingRole::Icon => "icon",
            BlockingRole::Image => "image",
            BlockingRole::Other => "other",
        }
    }

    /// Long label, used in the log lines.
    pub fn long(self) -> &'static str {
        match self {
            BlockingRole::Document => "navigation document",
            BlockingRole::RenderBlockingStylesheet => "render-blocking stylesheet",
            BlockingRole::ParserBlockingScript => "parser-blocking script",
            BlockingRole::Icon => "favicon/icon",
            BlockingRole::Image => "image",
            BlockingRole::Other => "other subresource",
        }
    }

    /// A request in this role holds the parser (the document is the parse
    /// input; a classic script blocks parsing until it has executed).
    pub fn blocks_parser(self) -> bool {
        matches!(
            self,
            BlockingRole::Document | BlockingRole::ParserBlockingScript
        )
    }

    /// A request in this role holds first paint.
    pub fn blocks_paint(self) -> bool {
        matches!(self, BlockingRole::RenderBlockingStylesheet)
    }

    /// What this request blocked — the report's `blocked_what` column.
    ///
    /// `transitively_gates_dcl` is supplied by [`Timeline`] (it depends on
    /// whether a parser-blocking request was issued after this one).
    pub fn blocked_what(self, transitively_gates_dcl: bool) -> String {
        match self {
            BlockingRole::Document => "parse (DCL + load bootstrap)".into(),
            BlockingRole::RenderBlockingStylesheet if transitively_gates_dcl => {
                "first paint + execution of a later script (→ DCL)".into()
            }
            BlockingRole::RenderBlockingStylesheet => "first paint (→ load)".into(),
            BlockingRole::ParserBlockingScript => "parser (DCL, direct)".into(),
            BlockingRole::Icon => "nothing — load only".into(),
            BlockingRole::Image => "nothing — load only".into(),
            BlockingRole::Other => "nothing — load only".into(),
        }
    }
}

/// One subresource the document asks for, in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredResource {
    /// Absolute URL (resolved against the document's base).
    pub url: Url,
    /// Role in the critical path.
    pub role: BlockingRole,
    /// Byte offset in the document where the element was found — the parse
    /// position, which is what fixes the issue order.
    pub at_offset: usize,
}

/// Scan a document body for the subresource fetches it schedules.
///
/// The result is in document order and keeps every occurrence — including
/// repeats. De-duplication is the *loader's* job, not the scanner's: the
/// second `<img src="s.gif">` on HN must be visible as a duplicate so the
/// timeline can record it as an in-tab cache hit instead of pretending the
/// document never asked for it (see [`trace_navigation`]).
///
/// KYVELIX-W354A: the streaming scanner ([`crate::preload::PreloadScanner`])
/// classifies one tag at a time through [`classify_tag`], the very function
/// this loop uses per tag — so a discovery made mid-download and one made
/// after the document completed are the same request, in the same order, with
/// the same absolute offset.
pub fn discover_subresources(html: &str, base: &Url) -> Vec<DiscoveredResource> {
    let mut out: Vec<DiscoveredResource> = Vec::new();
    // KYVELIX-W519A: one reusable attribute buffer for the whole document
    // (was a fresh Vec<(String, String)> per tag).
    let mut attrs = AttrList::new();
    for tag in scan_tags(html) {
        attrs.parse(tag.body);
        let name = tag_name_ref(tag.body);
        if let Some(found) = classify_tag_parts(name, &attrs, tag.body, tag.at_offset, base) {
            out.push(found);
        }
    }
    out
}

/// KYVELIX-W519A: borrowed tag name (no allocation). Callers compare
/// case-insensitively; `tag_name` keeps the lowercased owned form for any
/// caller that needs it.
pub(crate) fn tag_name_ref(tag_body: &str) -> &str {
    let body = tag_body.trim_start_matches('<');
    let end = body
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(body.len());
    &body[..end.min(body.len())]
}

/// KYVELIX-W502A: classify a tag whose name and attributes were already
/// parsed (the preload scanner parses once and shares them with the origin
/// hint collector). KYVELIX-W519A: attributes are borrowed slices and names
/// are compared case-insensitively, so no per-attribute String is allocated.
pub(crate) fn classify_tag_parts(
    name: &str,
    attrs: &AttrList,
    tag_body: &str,
    at_offset: usize,
    base: &Url,
) -> Option<DiscoveredResource> {
    let get = |name: &str| -> Option<&str> { attrs.get(tag_body, name) };
    // A valueless boolean attribute (`defer`, `async`, `hidden`) is
    // *present*, so `get` (which drops empty values) is not the right
    // probe for it.
    let has = |name: &str| attrs.has(tag_body, name);
    let is_link = name.eq_ignore_ascii_case("link");
    let role = if is_link {
        match rel_value(get("rel")) {
            Some(LinkRel::Stylesheet) => Some(BlockingRole::RenderBlockingStylesheet),
            Some(LinkRel::Icon) => Some(BlockingRole::Icon),
            Some(LinkRel::Other) => None,
            None => None,
        }
    } else if name.eq_ignore_ascii_case("script") {
        // `async`/`defer` scripts still load but never block the
        // parser, so they are not on the critical path.
        if get("src").is_some() && !has("async") && !has("defer") {
            Some(BlockingRole::ParserBlockingScript)
        } else {
            get("src").map(|_| BlockingRole::Other)
        }
    } else if name.eq_ignore_ascii_case("img") {
        get("src").map(|_| BlockingRole::Image)
    } else {
        None
    };
    let Some(role) = role else { return None };
    let raw = if is_link { get("href") } else { get("src") }?;
    // `data:` / `blob:` URLs never touch the network.
    if raw.starts_with("data:") || raw.starts_with("blob:") || raw.starts_with("about:") {
        return None;
    }
    let url = base.join(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(DiscoveredResource {
        url,
        role,
        at_offset,
    })
}

/// `<link rel>` values the loader treats as a fetch.
enum LinkRel {
    Stylesheet,
    Icon,
    Other,
}

fn rel_value(raw: Option<&str>) -> Option<LinkRel> {
    // KYVELIX-W519A: compare case-insensitively without allocating a
    // lowercased copy of the rel value.
    let rel = raw?.trim();
    if rel.eq_ignore_ascii_case("stylesheet") {
        Some(LinkRel::Stylesheet)
    } else if rel.eq_ignore_ascii_case("icon")
        || rel.eq_ignore_ascii_case("shortcut icon")
        || rel.eq_ignore_ascii_case("apple-touch-icon")
        || rel.eq_ignore_ascii_case("apple-touch-icon-precomposed")
    {
        Some(LinkRel::Icon)
    } else {
        // `alternate` (RSS), `preload` handled elsewhere, `manifest`, …
        Some(LinkRel::Other)
    }
}

pub(crate) struct Tag<'a> {
    pub(crate) body: &'a str,
    pub(crate) at_offset: usize,
}

/// Split a document into start-tag bodies. Positional and cheap: no DOM, no
/// allocation per text node, no entity decoding.
pub(crate) fn scan_tags(html: &str) -> Vec<Tag<'_>> {
    let mut tags = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1].is_ascii_alphabetic() {
            let start = i;
            let mut j = i + 1;
            // Tag names are ASCII letters/digits/dashes.
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-')
            {
                j += 1;
            }
            // The tag body ends at the next `>`; a quoted attribute value may
            // legally contain `>`, so honour quotes.
            let mut k = j;
            let mut quote: Option<u8> = None;
            while k < bytes.len() {
                let c = bytes[k];
                match quote {
                    Some(q) if c == q => quote = None,
                    Some(_) => {}
                    None if c == b'"' || c == b'\'' => quote = Some(c),
                    None if c == b'>' => break,
                    _ => {}
                }
                k += 1;
            }
            let body = html.get(start..k).unwrap_or("");
            // KYVELIX-W354A: the tag name is read off the body (shared with
            // the streaming scanner's [`classify_tag`]), not carried here.
            tags.push(Tag {
                body,
                at_offset: start,
            });
            i = k + 1;
        } else {
            i += 1;
        }
    }
    tags
}

/// KYVELIX-W519A: reusable attribute list storing byte ranges into the tag
/// body, so one buffer can be reused across tags with no per-attribute String
/// allocations and no lifetime entanglement with the caller's tag slice.
#[derive(Debug, Clone, Default)]
pub(crate) struct AttrList {
    ranges: Vec<(u32, u32, u32, u32)>,
    src_start: usize,
}

impl AttrList {
    pub(crate) fn new() -> Self {
        Self {
            ranges: Vec::new(),
            src_start: 0,
        }
    }

    pub(crate) fn parse(&mut self, tag_body: &str) {
        self.ranges.clear();
        let body = tag_body.trim_start_matches('<');
        let after_name = body
            .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .unwrap_or(body.len());
        self.src_start = after_name.min(body.len());
        let src = &body[self.src_start..];
        let bytes = src.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
                i += 1;
            }
            let name_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'/'
            {
                i += 1;
            }
            if i == name_start {
                i += 1;
                continue;
            }
            let name_end = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut val_start = i;
            let mut val_end = i;
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let q = bytes[i];
                    i += 1;
                    val_start = i;
                    while i < bytes.len() && bytes[i] != q {
                        i += 1;
                    }
                    val_end = i.min(src.len());
                    i += 1;
                } else {
                    val_start = i;
                    while i < bytes.len()
                        && !bytes[i].is_ascii_whitespace()
                        && bytes[i] != b'>'
                    {
                        i += 1;
                    }
                    val_end = i.min(src.len());
                }
            }
            self.ranges.push((
                name_start as u32,
                name_end as u32,
                val_start as u32,
                val_end as u32,
            ));
        }
    }

    fn src<'a>(&self, tag_body: &'a str) -> &'a str {
        let body = tag_body.trim_start_matches('<');
        &body[self.src_start.min(body.len())..]
    }

    pub(crate) fn get<'a>(&self, tag_body: &'a str, name: &str) -> Option<&'a str> {
        let src = self.src(tag_body);
        for &(ns, ne, vs, ve) in &self.ranges {
            let n = &src[ns as usize..ne as usize];
            if n.eq_ignore_ascii_case(name) {
                let v = &src[vs as usize..ve as usize];
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }

    pub(crate) fn has(&self, tag_body: &str, name: &str) -> bool {
        let src = self.src(tag_body);
        self.ranges
            .iter()
            .any(|&(ns, ne, _, _)| src[ns as usize..ne as usize].eq_ignore_ascii_case(name))
    }
}

/// One request on the timeline: wall-clock offsets from the navigation anchor
/// plus the W339A in-hop phase split.
#[derive(Debug, Clone)]
pub struct HopRecord {
    /// 0-based issue order (0 is the document).
    pub order: usize,
    /// Absolute URL that was requested.
    pub url: String,
    pub role: BlockingRole,
    /// Hops taken (1 unless a redirect was followed).
    pub hops: usize,
    pub status: u16,
    pub error: bool,
    /// Response body length actually read.
    pub bytes: usize,
    /// W339A: the hop rode a pooled keep-alive connection.
    pub pooled: bool,
    /// W339A: the hop went over HTTP/3.
    pub h3: bool,
    /// Wall time (ms from the navigation anchor) the request was issued at.
    pub t_start_ms: f64,
    /// Wall time the first response byte arrived (t_start + queue +
    /// server think time).
    pub t_first_byte_ms: f64,
    /// Wall time the hop finished (body transferred, post-processing done).
    pub t_done_ms: f64,
    /// W339A phase split inside this hop.
    pub t_queued_ms: f64,
    pub t_connect_ms: f64,
    pub t_tls_ms: f64,
    /// W339A's own dispatch → first-byte number (server think time).
    pub t_first_byte_hop_ms: f64,
    /// t_done - t_first_byte: body transfer + decoding/CORB post-processing.
    pub t_rest_ms: f64,
    /// KYVELIX-W354A: this request was issued SPECULATIVELY, by the preload
    /// scanner, while the document was still downloading. `false` means it
    /// waited for the document to complete (the W351A shape, or a discovery
    /// the scanner could not make in time).
    pub speculative: bool,
    /// KYVELIX-W354A: byte offset in the document where this request's tag was
    /// found — `usize::MAX`-free `0` for the document itself, which has no tag.
    pub discovered_at_offset: usize,
}

impl HopRecord {
    /// Build a record from the wall offsets plus the final W339A hop.
    pub fn new(
        order: usize,
        role: BlockingRole,
        url: &Url,
        t_start_ms: f64,
        t_done_ms: f64,
        hops: usize,
        status: u16,
        error: bool,
        bytes: usize,
        hop: Option<&crate::timing::RequestTiming>,
    ) -> Self {
        let (queued, connect, tls, fb, pooled, h3) = match hop {
            Some(h) => (
                h.t_queued_ms,
                h.t_connect_ms,
                h.t_tls_ms,
                h.t_first_byte_ms,
                h.pooled,
                h.h3,
            ),
            None => (0.0, 0.0, 0.0, 0.0, false, false),
        };
        // A pooled hop's connect/TLS phases read as ~0; the dispatch → first
        // byte gap still carries the whole network wait.
        let t_first_byte_ms = t_start_ms + queued + fb;
        let t_rest_ms = (t_done_ms - t_first_byte_ms).max(0.0);
        Self {
            order,
            url: url.to_string(),
            role,
            hops,
            status,
            error,
            bytes,
            pooled,
            h3,
            t_start_ms,
            t_first_byte_ms,
            t_done_ms,
            t_queued_ms: queued,
            t_connect_ms: connect,
            t_tls_ms: tls,
            t_first_byte_hop_ms: fb,
            t_rest_ms,
            // KYVELIX-W354A: `new` builds the POST-document shape; the
            // speculative driver overwrites these two on the records the
            // preload scanner started early.
            speculative: false,
            discovered_at_offset: 0,
        }
    }
}

/// One derived blocking dependency.
#[derive(Debug, Clone)]
pub struct BlockingDep {
    pub role: BlockingRole,
    pub url: String,
    /// When this request finished (ms from the navigation anchor).
    pub t_done_ms: f64,
    /// Whether this request's finish gates the page's `DOMContentLoaded`.
    pub gates_dcl: bool,
    /// One-line human explanation of the edge.
    pub explanation: String,
}

/// The complete network-side timeline of one navigation.
#[derive(Debug, Clone, Default)]
pub struct Timeline {
    /// Document URL that was navigated to.
    pub base: String,
    /// Requests actually issued, in issue order.
    pub records: Vec<HopRecord>,
    /// Subresources the document asks for but the tab already holds
    /// (`(url, role)`) — no request goes on the wire, exactly like a browser.
    pub cache_hits: Vec<(String, BlockingRole)>,
}

impl Timeline {
    /// The latest finish among the requests that gate
    /// `DOMContentLoaded` — the network-side number a page-level
    /// `Page.domContentEventFired` must not precede.
    ///
    /// Parse work itself (incremental DOM construction) is not a network
    /// cost, so this is a *lower bound*: DCL cannot fire before it, and on a
    /// page whose only blocking requests are these it fires right after.
    pub fn dcl_gate_ms(&self) -> Option<f64> {
        let deps = self.blocking_deps();
        let mut gate: Option<f64> = None;
        // The document is always a DCL gate.
        for dep in &deps {
            if dep.gates_dcl {
                gate = Some(gate.map_or(dep.t_done_ms, |g: f64| g.max(dep.t_done_ms)));
            }
        }
        gate
    }

    /// The latest finish among every issued request (the `load` gate).
    pub fn load_gate_ms(&self) -> Option<f64> {
        self.records
            .iter()
            .map(|r| r.t_done_ms)
            .fold(None, |acc: Option<f64>, t| {
                Some(acc.map_or(t, |a: f64| a.max(t)))
            })
    }

    /// Every derived blocking dependency, in critical-path order.
    pub fn blocking_deps(&self) -> Vec<BlockingDep> {
        let mut deps = Vec::with_capacity(self.records.len());
        for rec in &self.records {
            let later_parser_block = self
                .records
                .iter()
                .any(|r| r.order > rec.order && r.role.blocks_parser());
            let gates_dcl = match rec.role {
                BlockingRole::Document => true,
                BlockingRole::ParserBlockingScript => true,
                BlockingRole::RenderBlockingStylesheet => later_parser_block,
                _ => false,
            };
            let explanation = match rec.role {
                BlockingRole::Document => {
                    "the parse input: every other request is issued from it".into()
                }
                BlockingRole::RenderBlockingStylesheet if later_parser_block => format!(
                    "render-blocking: a later parser-blocking request may not execute until this CSSOM is built → gates DCL transitively"
                ),
                BlockingRole::RenderBlockingStylesheet => {
                    "render-blocking: holds first paint; no later parser-blocking request → DCL unaffected".into()
                }
                BlockingRole::ParserBlockingScript => {
                    "parser-blocking: holds DOM construction → gates DCL directly".into()
                }
                BlockingRole::Icon | BlockingRole::Image | BlockingRole::Other => {
                    "non-render-blocking: occupies the connection, gates neither DCL nor first paint".into()
                }
            };
            deps.push(BlockingDep {
                role: rec.role,
                url: rec.url.clone(),
                t_done_ms: rec.t_done_ms,
                gates_dcl,
                explanation,
            });
        }
        deps.sort_by(|a, b| {
            b.gates_dcl
                .cmp(&a.gates_dcl)
                .then(a.t_done_ms.partial_cmp(&b.t_done_ms).unwrap_or(std::cmp::Ordering::Equal))
        });
        deps
    }

    /// Human "blocking deps" log — what [`Timeline::blocking_deps`] says,
    /// one line per request, in issue order: what it blocked plus why.
    pub fn blocking_log(&self) -> Vec<String> {
        let deps = self.blocking_deps();
        let mut lines = Vec::with_capacity(self.records.len() + 2);
        for rec in &self.records {
            let dep = deps.iter().find(|d| d.url == rec.url).expect("dep per record");
            lines.push(format!(
                "BLOCKDEP ord={} role={} t_start={:.1}ms t_done={:.1}ms url={} :: {} | {}",
                rec.order,
                rec.role.long(),
                rec.t_start_ms,
                rec.t_done_ms,
                rec.url,
                rec.role.blocked_what(
                    matches!(rec.role, BlockingRole::RenderBlockingStylesheet) && dep.gates_dcl
                ),
                dep.explanation,
            ));
        }
        if let Some(dcl) = self.dcl_gate_ms() {
            lines.push(format!(
                "BLOCKDEP-SUM dcl_gate={dcl:.1}ms (DCL cannot fire before this; parse work is additional and not a network cost)"
            ));
        }
        if let Some(load) = self.load_gate_ms() {
            lines.push(format!("BLOCKDEP-SUM load_gate={load:.1}ms"));
        }
        lines
    }
}

/// Drive one navigation through the REAL client path and record its timeline.
///
/// The document goes through [`Client::fetch`] (navigation semantics:
/// redirects followed), the discovered subresources through
/// [`Client::fetch_many`] (one CONCURRENT group — see KYVELIX-W351A below).
/// The W339A ring is drained after every request so each [`HopRecord`] keeps
/// its own phase split.
///
/// `t_start_ms`/`t_done_ms` are wall offsets from the instant this function
/// was entered, which is the navigation start.
///
/// KYVELIX-W351A: `fn trace_navigation` → [`trace_navigation_concurrent`];
/// the serialized pre-W351A driver stays available as
/// [`trace_navigation_serialized`] so the overlap is measurable against the
/// same document, the same client and the same fixture.
pub fn trace_navigation(
    client: &mut Client,
    base: &Url,
) -> Result<Timeline, NetError> {
    trace_navigation_concurrent(client, base)
}

/// KYVELIX-W351A: one navigation whose subresources are issued CONCURRENTLY,
/// exactly as a browser's loader does — which is the default driver.
///
/// Everything the parser has reached is in flight at once: on HTTP/2 the whole
/// same-origin group rides ONE connection as concurrent streams, on HTTP/1.1
/// it fans out over up to six connections written before any response is read.
/// A subresource's `t_start` is therefore the group's issue instant and only
/// its completion is ordered — the shape a real page load has, instead of the
/// pre-W351A one where each member started after its predecessor finished.
pub fn trace_navigation_concurrent(
    client: &mut Client,
    base: &Url,
) -> Result<Timeline, NetError> {
    trace_with(client, base, Issue::Concurrent)
}

/// KYVELIX-W351A: one navigation whose subresources are issued ONE AT A TIME
/// — the pre-W351A driver, kept as the A/B baseline.
///
/// Every subresource goes through a single [`Client::fetch_once`] that awaits
/// the previous one's response. On the HN shape that puts the icon at 1005ms,
/// the stylesheet at 1250, the image at 1495 and the script at 1741: each
/// member starts only when its predecessor finished, because the driver has
/// nothing else to ask. Nothing in the client serializes those requests —
/// this function's loop does — which is exactly the difference
/// [`trace_navigation_concurrent`] measures.
///
/// Observation only: no request is reordered, delayed or dropped, and the
/// resulting [`Timeline`] feeds the same blocking-model derivation.
pub fn trace_navigation_serialized(
    client: &mut Client,
    base: &Url,
) -> Result<Timeline, NetError> {
    trace_with(client, base, Issue::Serialized)
}

/// KYVELIX-W354A: one navigation whose subresources start DURING the document
/// download — Chrome's preload-scanner shape, and the default the engine wants
/// for a page load.
///
/// The document is fetched through [`Client::fetch_streaming`], which feeds
/// every chunk of body bytes to the scanner as it arrives; each discovery is
/// handed to a [`SpeculativePrefetch`] worker (a sibling client on its own
/// thread) the moment it is visible, so the head's `<link>`/`<script>`/`<img>`
/// requests are on the wire while the document's body is still transferring.
/// When the document completes, the worker is joined and the timeline is
/// assembled from the COMPLETE document scan — the speculative fetches only
/// annotate (and pre-empt) records it already asks for, so the record set is
/// exactly the loader's request set, in document order, whichever way each
/// member was issued.
///
/// The difference from [`trace_navigation_concurrent`] is therefore visible in
/// one column: a speculative record's `t_start` is *inside* the document's
/// download instead of after it. See [`Timeline::speculation`].
pub fn trace_navigation_speculative(
    client: &mut Client,
    base: &Url,
) -> Result<Timeline, NetError> {
    use std::collections::HashMap;
    use std::time::Instant;

    use crate::client::redirect_request;
    use crate::preload::{PrefetchJob, PreloadScanner, PrefetchOutcome, SpeculativePrefetch};

    let anchor = Instant::now();
    let offset = |when: Instant| when.saturating_duration_since(anchor).as_secs_f64() * 1e3;

    let mut timeline = Timeline {
        base: base.to_string(),
        records: Vec::new(),
        cache_hits: Vec::new(),
    };

    // ---- the document, streamed ------------------------------------------
    // `scanner` is the streaming reader over the body bytes, and `prefetch`
    // is the loader half on its own thread. The complete (decoded) body comes
    // back with the response, and is what the authoritative post-document scan
    // below reads — so nothing has to be accumulated here.
    let mut scanner = PreloadScanner::new(base, &[base.to_string()]);
    let mut prefetch = SpeculativePrefetch::spawn(client, anchor);
    let mut url = base.clone();
    let doc_start = offset(Instant::now());
    // KYVELIX-W534A: one reusable discovery buffer for every chunk of every
    // hop (no per-feed `Vec` allocation in the streaming scanner).
    let mut fresh: Vec<DiscoveredResource> = Vec::new();
    let doc = loop {
        // A fresh scanner per hop: a redirect body is not the document the
        // preload scanner is for, so its discoveries are dropped exactly like
        // the parser drops them.
        let req = Request::get(url.clone());
        let mut sink = |chunk: &[u8]| {
            fresh.clear();
            scanner.feed_into(chunk, &mut fresh);
            for found in fresh.drain(..) {
                // Hand the discovery over the instant it is visible — the
                // worker issues its wave while the document keeps streaming.
                prefetch.submit(PrefetchJob {
                    slot: found.at_offset,
                    url: found.url,
                    role: found.role,
                    at_offset: found.at_offset,
                    t_discovered_ms: offset(Instant::now()),
                });
            }
            // KYVELIX-W378A: a `<link rel=preconnect>` discovered mid-download
            // warms that origin on the worker's shared pool immediately, so
            // the first real subresource to it starts on a ready socket.
            for origin in scanner.take_origin_hints() {
                prefetch.submit_preconnect(origin);
            }
        };
        let resp = client.fetch_streaming(req.clone(), &mut sink)?;
        // `fetch_streaming` is ONE hop by design (a redirect body is not the
        // document the scanner is for), so the redirect loop is driven here —
        // which is also where the scanner gets reset for the next hop.
        if resp.is_redirect() && resp.header("Location").is_some() {
            scanner.reset();
            let next = redirect_request(&req, &resp)?;
            url = next.url;
            continue;
        }
        break resp;
    };
    let doc_stop = offset(Instant::now());
    scanner.finish();
    let doc_hops = client.take_request_timings();
    timeline.records.push(HopRecord::new(
        0,
        BlockingRole::Document,
        base,
        doc_start,
        doc_stop,
        doc_hops.len().max(1),
        doc.status,
        !doc.ok(),
        doc.body.len(),
        doc_hops.last(),
    ));

    // ---- the discoveries the scanner made mid-download -------------------
    // The document is complete, so close the channel and collect the worker's
    // outcomes — everything it issued during the download.
    let speculative: Vec<PrefetchOutcome> = prefetch.join();

    // ---- assemble the records in DOCUMENT order -------------------------
    // The complete scan is authoritative: it is what the loader would ask for
    // if nothing had been speculated. It reads the DECODED final body
    // (`doc.body`), which is the one difference the streaming scanner cannot
    // make up for — a coded body is not markup while it arrives, so its
    // subresources are discovered here and issued by the residual pass below
    // instead of speculatively. Nothing is lost either way; only the overlap.
    let text = String::from_utf8_lossy(&doc.body).into_owned();
    let mut issued: Vec<String> = vec![url.to_string()];
    let mut wanted: Vec<DiscoveredResource> = Vec::new();
    for found in discover_subresources(&text, &url) {
        let key = found.url.to_string();
        if issued.contains(&key) {
            timeline.cache_hits.push((key, found.role));
            continue;
        }
        issued.push(key);
        wanted.push(found);
    }
    // Successful speculative outcomes, by URL: they pre-empt a request.
    let mut pre: HashMap<String, &PrefetchOutcome> = HashMap::new();
    for outcome in &speculative {
        if !outcome.error {
            pre.insert(outcome.url.clone(), outcome);
        }
    }
    let mut slots: Vec<Option<HopRecord>> = (0..wanted.len()).map(|_| None).collect();
    for (i, found) in wanted.iter().enumerate() {
        let Some(outcome) = pre.get(&found.url.to_string()) else {
            continue;
        };
        let mut rec = HopRecord::new(
            0,
            found.role,
            &found.url,
            outcome.t_start_ms,
            outcome.t_done_ms,
            1,
            outcome.status,
            outcome.error,
            outcome.bytes,
            outcome.timings.last(),
        );
        rec.speculative = true;
        rec.discovered_at_offset = outcome.at_offset;
        slots[i] = Some(rec);
    }
    let residual: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_none())
        .map(|(i, _)| i)
        .collect();
    if !residual.is_empty() {
        let t_issue = offset(Instant::now());
        let reqs: Vec<Request> = residual
            .iter()
            .map(|&i| Request::get(wanted[i].url.clone()))
            .collect();
        let results = client.fetch_many(&reqs);
        let group_done = offset(Instant::now());
        let ring = client.take_request_timings();
        for (k, res) in results.into_iter().enumerate() {
            let found = &wanted[residual[k]];
            let hop = ring.iter().find(|h| h.url == found.url.to_string());
            let spend = hop.map(|h| h.t_queued_ms + h.t_total_ms).unwrap_or(0.0);
            let t_done = (t_issue + spend).min(group_done.max(t_issue));
            slots[residual[k]] = Some(HopRecord::new(
                0,
                found.role,
                &found.url,
                t_issue,
                t_done,
                1,
                res.as_ref().map(|r| r.status).unwrap_or(0),
                res.is_err(),
                res.as_ref().map(|r| r.body.len()).unwrap_or(0),
                hop,
            ));
            if let Err(e) = res {
                return Err(e);
            }
        }
    }
    for slot in slots.into_iter().flatten() {
        let mut rec = slot;
        rec.order = timeline.records.len();
        timeline.records.push(rec);
    }
    Ok(timeline)
}

/// KYVELIX-W354A: what the speculative issue bought, measured against the
/// document's own completion — the number a preload scanner exists to move.
#[derive(Debug, Clone)]
pub struct Speculation {
    /// Subresources issued (the document excluded).
    pub subresources: usize,
    /// How many of them the preload scanner started DURING the download.
    pub speculative: usize,
    /// The document's finish time (ms from the navigation anchor).
    pub doc_t_done_ms: f64,
    /// Earliest speculative issue instant, if any was issued.
    pub earliest_t_start_ms: Option<f64>,
    /// `doc_t_done_ms - earliest_t_start_ms`: how much of the subresource work
    /// overlapped the document download. Negative when nothing started early.
    pub overlap_ms: f64,
    /// How many speculative requests started strictly before the document
    /// finished.
    pub started_before_doc: usize,
}

impl Timeline {
    /// KYVELIX-W354A: the speculative summary for this navigation.
    pub fn speculation(&self) -> Speculation {
        let doc_t_done_ms = self
            .records
            .iter()
            .find(|r| r.role == BlockingRole::Document)
            .map(|r| r.t_done_ms)
            .unwrap_or(0.0);
        let sub = |predicate: &dyn Fn(&HopRecord) -> bool| {
            self.records
                .iter()
                .filter(|r| r.role != BlockingRole::Document && predicate(r))
                .count()
        };
        let earliest = self
            .records
            .iter()
            .filter(|r| r.speculative)
            .map(|r| r.t_start_ms)
            .fold(None, |acc: Option<f64>, t| {
                Some(acc.map_or(t, |a: f64| a.min(t)))
            });
        let speculative = sub(&|r| r.speculative);
        let started_before_doc = sub(&|r| r.speculative && r.t_start_ms < doc_t_done_ms);
        Speculation {
            subresources: sub(&|_| true),
            speculative,
            doc_t_done_ms,
            earliest_t_start_ms: earliest,
            overlap_ms: earliest.map_or(0.0, |e| doc_t_done_ms - e),
            started_before_doc,
        }
    }

    /// One-line machine-checkable summary of [`Timeline::speculation`].
    pub fn speculation_summary(&self) -> String {
        let s = self.speculation();
        format!(
            "KYVELIX-W354A speculative={}/{} started_before_doc={} overlap={:.1}ms \
             (document done at {:.1}ms, earliest speculative start {:.1}ms)",
            s.speculative,
            s.subresources,
            s.started_before_doc,
            s.overlap_ms,
            s.doc_t_done_ms,
            s.earliest_t_start_ms.unwrap_or(0.0)
        )
    }
}

/// How the driver issues the discovered subresources (KYVELIX-W351A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Issue {
    /// One concurrent group (a browser's loader; the default).
    Concurrent,
    /// One `fetch_once` at a time (the pre-W351A baseline).
    Serialized,
}

fn trace_with(
    client: &mut Client,
    base: &Url,
    issue: Issue,
) -> Result<Timeline, NetError> {
    use std::time::Instant;
    let anchor = Instant::now();
    let offset = |when: Instant| when.saturating_duration_since(anchor).as_secs_f64() * 1e3;

    let mut timeline = Timeline {
        base: base.to_string(),
        records: Vec::new(),
        cache_hits: Vec::new(),
    };

    // ---- the document -----------------------------------------------------
    let doc_start = offset(Instant::now());
    let (doc, _redirects) = client.fetch(Request::get(base.clone()))?;
    let doc_stop = offset(Instant::now());
    let doc_hops = client.take_request_timings();
    let doc_record = HopRecord::new(
        0,
        BlockingRole::Document,
        base,
        doc_start,
        doc_stop,
        doc_hops.len().max(1),
        doc.status,
        !doc.ok(),
        doc.body.len(),
        doc_hops.last(),
    );
    timeline.records.push(doc_record);

    // ---- the subresources the document schedules -------------------------
    let html = String::from_utf8_lossy(&doc.body).into_owned();
    // Everything already requested or in flight. A subresource that resolves
    // to an issued URL is served from the in-tab cache — the browser never
    // re-requests it, so neither do we.
    let mut issued: Vec<String> = vec![base.to_string()];
    let mut pending: Vec<DiscoveredResource> = Vec::new();
    for found in discover_subresources(&html, base) {
        let key = found.url.to_string();
        if issued.contains(&key) {
            timeline.cache_hits.push((key, found.role));
            continue;
        }
        issued.push(key);
        pending.push(found);
    }

    // KYVELIX-W351A: how the discovered subresources are ISSUED is the
    // difference this wave measures, and it is a property of the driver, not
    // of the client: the client can serve a concurrent group on either
    // transport (`Client::fetch_many` — h2 streams, or up to six h1
    // connections written before any response is read).
    //
    //  * [`Issue::Concurrent`] — everything the parser has reached is in
    //    flight at once, so a member's `t_start` is the group's issue instant
    //    and only its completion is ordered. That is Chrome's loader:
    //    blocking roles gate EXECUTION (parser, first paint, DCL), never
    //    issue.
    //  * [`Issue::Serialized`] — one `fetch_once` at a time, each awaiting the
    //    previous one's response. On the HN shape that puts the icon at
    //    1005ms, the stylesheet at 1250, the image at 1495 and the script at
    //    1741: each member starts only when its predecessor finished, because
    //    the driver has nothing else to ask. Kept as the A/B baseline.
    match issue {
        Issue::Concurrent if !pending.is_empty() => {
            // One issue instant for the whole group: the writes that follow it
            // are microseconds apart, which is why a member's `t_done` is taken
            // from its own timing record rather than from a wall clock sampled
            // after the group returned.
            let t_issue = offset(Instant::now());
            let reqs: Vec<Request> = pending
                .iter()
                .map(|found| Request::get(found.url.clone()))
                .collect();
            let results = client.fetch_many(&reqs);
            let group_done = offset(Instant::now());
            let ring = client.take_request_timings();
            for (slot, res) in results.into_iter().enumerate() {
                let found = &pending[slot];
                // The member's own hop record (matched on URL, so a member that
                // was retried still resolves to the right slot).
                let hop = ring.iter().find(|h| h.url == found.url.to_string());
                // Total time this member spent, from the group's issue instant.
                // The ring's clock starts inside `fetch_many` (after the client's
                // entry work), so this is the member's duration shifted onto the
                // navigation anchor — and never later than the group's own
                // wall-clock end.
                let spend = hop.map(|h| h.t_queued_ms + h.t_total_ms).unwrap_or(0.0);
                let t_done = (t_issue + spend).min(group_done.max(t_issue));
                timeline.records.push(HopRecord::new(
                    timeline.records.len(),
                    found.role,
                    &found.url,
                    t_issue,
                    t_done,
                    1,
                    res.as_ref().map(|r| r.status).unwrap_or(0),
                    res.is_err(),
                    res.as_ref().map(|r| r.body.len()).unwrap_or(0),
                    hop,
                ));
                // A member that failed fails the trace, exactly as the serial
                // form did (`fetch_once(...)?`), and in document order.
                if let Err(e) = res {
                    return Err(e);
                }
            }
        }
        Issue::Serialized | Issue::Concurrent => {
            for found in &pending {
                let t_start = offset(Instant::now());
                let resp = client.fetch_once(&Request::get(found.url.clone()))?;
                let t_done = offset(Instant::now());
                let hops = client.take_request_timings();
                timeline.records.push(HopRecord::new(
                    timeline.records.len(),
                    found.role,
                    &found.url,
                    t_start,
                    t_done,
                    hops.len().max(1),
                    resp.status,
                    !resp.ok(),
                    resp.body.len(),
                    hops.last(),
                ));
            }
        }
    }
    Ok(timeline)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HN's real head + body shape (2026 layout): favicon + stylesheet in the
    /// head, an RSS `alternate` that must NOT be fetched, two `<img>`s per
    /// URL (cache hits), and the tail script after `</body>`.
    const HN_SHAPE: &str = r##"<html><head><meta name="referrer" content="origin"><meta name="viewport" content="width=device-width, initial-scale=1.0"><link rel="icon" href="y18.svg"><link rel="stylesheet" type="text/css" href="news.css?nWNYcQ7X3845HJabfmRR"><link rel="alternate" type="application/rss+xml" title="RSS" href="rss"><title>Hacker News</title></head><body><center><table id="hnmain" border="0" cellpadding="0" cellspacing="0" width="85%" bgcolor="#f6f6ef"><tr><td bgcolor="#ff6600"><a href="https://news.ycombinator.com"><img src="y18.svg" width="18" height="18"></a></td></tr><tr><td><img src="s.gif" height="1" width="14"></td></tr><tr><td><img src="s.gif" height="10" width="0"></td></tr></table></center></body><script type="text/javascript" src="hn.js?nWNYcQ7X3845HJabfmRR"></script></html>"##;

    fn base() -> Url {
        Url::parse("https://news.ycombinator.com/").unwrap()
    }

    #[test]
    fn discovers_hn_assets_in_document_order() {
        let found = discover_subresources(HN_SHAPE, &base());
        let urls: Vec<String> = found.iter().map(|r| r.url.to_string()).collect();
        assert_eq!(
            urls,
            vec![
                // head: favicon link, then the stylesheet (RSS `alternate`
                // is never fetched)
                "https://news.ycombinator.com/y18.svg".to_string(),
                "https://news.ycombinator.com/news.css?nWNYcQ7X3845HJabfmRR".to_string(),
                // body: the logo (same URL as the favicon) and two spacers
                "https://news.ycombinator.com/y18.svg".to_string(),
                "https://news.ycombinator.com/s.gif".to_string(),
                "https://news.ycombinator.com/s.gif".to_string(),
                // tail: the only script, after `</body>`
                "https://news.ycombinator.com/hn.js?nWNYcQ7X3845HJabfmRR".to_string(),
            ],
            "document order, repeats kept so the loader can de-duplicate"
        );
        assert_eq!(
            found.iter().map(|r| r.role).collect::<Vec<_>>(),
            vec![
                BlockingRole::Icon,
                BlockingRole::RenderBlockingStylesheet,
                BlockingRole::Image,
                BlockingRole::Image,
                BlockingRole::Image,
                BlockingRole::ParserBlockingScript,
            ]
        );
        assert!(!urls.iter().any(|u| u.ends_with("/rss")), "`rel=alternate` is not a fetch");
    }

    #[test]
    fn document_offset_order_is_parse_order() {
        let found = discover_subresources(HN_SHAPE, &base());
        let mut offsets: Vec<usize> = found.iter().map(|r| r.at_offset).collect();
        offsets.sort_unstable();
        assert_eq!(offsets, found.iter().map(|r| r.at_offset).collect::<Vec<_>>());
    }

    #[test]
    fn loader_dedupes_repeats_into_cache_hits() {
        // The loader rule that `discover_subresources` deliberately does not
        // apply: the first occurrence requests, the rest are cache hits.
        let found = discover_subresources(HN_SHAPE, &base());
        let mut timeline = Timeline::default();
        let mut issued: Vec<String> = vec![base().to_string()];
        for f in &found {
            let key = f.url.to_string();
            if issued.contains(&key) {
                timeline.cache_hits.push((key, f.role));
                continue;
            }
            issued.push(key);
            timeline.records.push(HopRecord::new(
                timeline.records.len(),
                f.role,
                &f.url,
                0.0,
                1.0,
                1,
                200,
                false,
                1,
                None,
            ));
        }
        let requested: Vec<&str> = timeline.records.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            requested,
            vec![
                "https://news.ycombinator.com/y18.svg",
                "https://news.ycombinator.com/news.css?nWNYcQ7X3845HJabfmRR",
                "https://news.ycombinator.com/s.gif",
                "https://news.ycombinator.com/hn.js?nWNYcQ7X3845HJabfmRR",
            ],
            "the repeated logo image and the repeated spacer are cache hits"
        );
        let hits: Vec<(String, BlockingRole)> = timeline.cache_hits.clone();
        assert_eq!(
            hits,
            vec![
                ("https://news.ycombinator.com/y18.svg".to_string(), BlockingRole::Image),
                ("https://news.ycombinator.com/s.gif".to_string(), BlockingRole::Image),
            ]
        );
    }

    fn stub_timeline() -> Timeline {
        let mk = |order: usize, role: BlockingRole, path: &str, start: f64, done: f64| HopRecord {
            order,
            url: format!("https://news.ycombinator.com/{path}"),
            role,
            hops: 1,
            status: 200,
            error: false,
            bytes: 10,
            pooled: order > 0,
            h3: false,
            t_start_ms: start,
            t_first_byte_ms: start + (done - start) / 2.0,
            t_done_ms: done,
            t_queued_ms: 0.0,
            t_connect_ms: if order == 0 { 40.0 } else { 0.0 },
            t_tls_ms: if order == 0 { 30.0 } else { 0.0 },
            t_first_byte_hop_ms: (done - start) / 2.0,
            t_rest_ms: (done - start) / 2.0,
            speculative: false,
            discovered_at_offset: 0,
        };
        Timeline {
            base: "https://news.ycombinator.com/".into(),
            records: vec![
                mk(0, BlockingRole::Document, "", 0.0, 60.0),
                mk(1, BlockingRole::Icon, "y18.svg", 15.0, 45.0),
                mk(2, BlockingRole::RenderBlockingStylesheet, "news.css", 30.0, 90.0),
                mk(3, BlockingRole::Image, "s.gif", 35.0, 52.0),
                mk(4, BlockingRole::ParserBlockingScript, "hn.js", 55.0, 120.0),
            ],
            cache_hits: Vec::new(),
        }
    }

    #[test]
    fn dcl_gate_is_the_latest_blocking_finish() {
        let t = stub_timeline();
        // Document (60) + transitively-CSS (90) + the tail script (120).
        // The icon (45) and the image (52) are NOT DCL gates.
        assert_eq!(t.dcl_gate_ms(), Some(120.0));
        // `load` waits for the latest request, whichever it is.
        assert_eq!(t.load_gate_ms(), Some(120.0));
    }

    #[test]
    fn stylesheet_only_page_does_not_gate_dcl() {
        let mut t = stub_timeline();
        t.records.retain(|r| r.role != BlockingRole::ParserBlockingScript);
        // Without a later parser-blocking request the CSS gates paint only.
        let deps = t.blocking_deps();
        let css = deps
            .iter()
            .find(|d| d.role == BlockingRole::RenderBlockingStylesheet)
            .expect("css dep");
        assert!(!css.gates_dcl);
        assert_eq!(t.dcl_gate_ms(), Some(60.0), "document is still a DCL gate");
        assert_eq!(t.load_gate_ms(), Some(90.0), "CSS still gates `load`");
    }

    #[test]
    fn log_reports_transitive_and_non_blocking_edges() {
        let t = stub_timeline();
        let log = t.blocking_log();
        assert!(log.iter().any(|l| l.contains("gates DCL transitively")));
        assert!(log.iter().any(|l| l.contains("gates DCL directly")));
        assert!(log
            .iter()
            .any(|l| l.contains("role=favicon/icon") && l.contains("non-render-blocking")));
        assert!(log.iter().any(|l| l.contains("dcl_gate=120.0ms")));
        assert!(log.iter().any(|l| l.contains("load_gate=120.0ms")));
    }

    #[test]
    fn hop_record_starts_after_the_document_first_byte() {
        let rec = HopRecord::new(
            1,
            BlockingRole::RenderBlockingStylesheet,
            &Url::parse("https://news.ycombinator.com/news.css").unwrap(),
            30.0,
            95.0,
            1,
            200,
            false,
            7456,
            Some(&crate::timing::RequestTiming {
                method: "GET".into(),
                url: "https://news.ycombinator.com/news.css".into(),
                status: 200,
                error: false,
                t_queued_ms: 1.0,
                t_connect_ms: 0.0,
                t_tls_ms: 0.0,
                t_dns_ms: 0.0,
                t_tcp_ms: 0.0,
                t_first_byte_ms: 40.0,
                t_headers_ms: 0.0,
                t_transfer_ms: 0.0,
                t_post_ms: 0.0,
                t_total_ms: 65.0,
                pooled: true,
                stale_retry: false,
                h3: false,
                redirect_index: 0,
                redirected: false,
                tls_resumed: false,
                lna_preflight_ms: 0.0,
            }),
        );
        // t_first_byte = t_start + queue + server think time.
        assert!((rec.t_first_byte_ms - 71.0).abs() < 1e-9);
        // Body + post-processing is the remainder.
        assert!((rec.t_rest_ms - 24.0).abs() < 1e-9);
        assert!(rec.pooled);
    }

    #[test]
    fn script_and_img_classification() {
        let html = r#"<html><body><img src="a.png"><img src="b.png" data-x='y>z'><script src="s.js" defer></script><script src="t.js"></script><script>inline()</script></body></html>"#;
        let found = discover_subresources(html, &Url::parse("https://x.test/").unwrap());
        let roles: Vec<String> = found
            .iter()
            .map(|r| format!("{}@{}", r.role.label(), r.url.path()))
            .collect();
        assert_eq!(
            roles,
            vec![
                "image@/a.png".to_string(),
                "image@/b.png".to_string(),
                // `defer` never blocks the parser.
                "other@/s.js".to_string(),
                "script@/t.js".to_string(),
            ],
            "inline scripts and quoted `>` in attribute values are handled"
        );
    }
}