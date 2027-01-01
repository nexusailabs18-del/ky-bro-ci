//! KYVELIX-WKA65 — crawl mode for `kyvelix scrape` (`--follow`, `--depth`).
//!
//! Everything here is **pure**: no CDP, no tokio, no engine, no filesystem. The
//! crawl rules live in this module so they are unit-testable deterministically;
//! `mod.rs` only wires them to the scheduler.
//!
//! * **URL normalisation / dedupe** ([`canonicalize`], [`classify_link`]) —
//!   fragments stripped, query params sorted, relative hrefs resolved against
//!   the page that carried them, host case and default ports normalised.
//! * **Link classification** — one verdict per anchor: follow it, or skip it
//!   with a *named* reason (`unsupported-scheme`, `denied-host`, `max-depth`,
//!   `dedupe`, `blocked-parent`, `frontier-full`, `max-pages`, `empty`,
//!   `unparseable`).
//! * **Host rules** ([`HostRules`]) — `same-host` (the lineage site host),
//!   `all` (requires an explicit `--allow-host`), the glob allow/deny lists and
//!   the `--same-path-prefix` gate.
//! * **Anchor selector** ([`LinkSelector`]) — the simple-CSS subset that is
//!   evaluable on the *extracted* anchor attributes, so `--follow selector`
//!   works on a tier-0 skip without materialising the JS DOM.
//! * **The bounded frontier** ([`Crawler`]) — breadth-first admission with a
//!   hard cap on queued URLs, a global page budget, and the per-reason
//!   accounting the summary reports.
//!
//! Crawling is **off** unless `--depth >= 1`: at the default `--depth 0`
//! `mod.rs` never builds a [`Crawler`], never parses `links[]` out of the
//! extraction reply and never adds a field to the JSONL — the WKA39/WKA42
//! scrape output stays byte-identical.

use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use serde_json::{json, Value};
use url::{form_urlencoded, Url};

/// Maximum number of discovered links a single page record lists (followed or
/// skipped). The counters stay exact; only the arrays are capped, and the
/// record carries `true` in the matching `*_truncated` flag when a cap bit.
pub const EMIT_CAP: usize = 100;

// ---------------------------------------------------------------------------
// Skip reasons (the documented vocabulary)
// ---------------------------------------------------------------------------

/// The href was empty (`<a href="">`) — nothing to resolve.
pub const SKIP_EMPTY: &str = "empty";
/// `mailto:`, `javascript:`, `tel:`, `data:`, `blob:`, `ftp:`, … — never
/// followed, at any depth, in any mode.
pub const SKIP_SCHEME: &str = "unsupported-scheme";
/// The href could not be turned into an absolute http(s) URL.
pub const SKIP_UNPARSEABLE: &str = "unparseable";
/// The host (or path prefix) gate refused it.
pub const SKIP_HOST: &str = "denied-host";
/// The link sits deeper than `--depth`.
pub const SKIP_DEPTH: &str = "max-depth";
/// Already admitted (or already the current page) — `--dedupe`.
pub const SKIP_DEDUPE: &str = "dedupe";
/// The parent page was blocked or errored: its links are recorded, never
/// expanded.
pub const SKIP_BLOCKED_PARENT: &str = "blocked-parent";
/// KYVELIX-WKA111 P0-5: the parent document's status is an error (4xx/5xx), so
/// its links are recorded but not followed (opt in with `--follow-error-status`).
pub const SKIP_ERROR_STATUS_PARENT: &str = "error-status-parent";
/// The queued-URL cap (`--max-frontier`) is full.
pub const SKIP_FRONTIER_FULL: &str = "frontier-full";
/// The global page budget (`--max-pages`) is spent.
pub const SKIP_MAX_PAGES: &str = "max-pages";

// ---------------------------------------------------------------------------
// Follow modes
// ---------------------------------------------------------------------------

/// `--follow <same-host|all|selector>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowMode {
    /// Only links whose host equals the crawl lineage's site host.
    SameHost,
    /// Any host, but only inside the mandatory `--allow-host` allow-list.
    All,
    /// Same safety rules as `same-host`, but only anchors matching
    /// `--follow-selector`.
    Selector,
}

impl FollowMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "same-host" | "samehost" | "same_host" => Some(Self::SameHost),
            "all" => Some(Self::All),
            "selector" => Some(Self::Selector),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameHost => "same-host",
            Self::All => "all",
            Self::Selector => "selector",
        }
    }
}

// ---------------------------------------------------------------------------
// URL normalisation
// ---------------------------------------------------------------------------

/// Canonical form of an absolute http(s) URL — **the dedupe key, never the
/// request URL** (KYVELIX-WKA111 P0-6).
///
/// * scheme and host are lower-cased by [`Url`] itself, and the default port is
///   dropped (`:80` / `:443`);
/// * the fragment is stripped;
/// * an empty `?` query is dropped;
/// * query parameters are sorted (stable, by decoded name then value) and
///   re-serialised, so `?b=2&a=1` and `?a=1&b=2` are one page;
/// * the path is left byte-for-byte (it is case-sensitive).
///
/// Sorting is an *equivalence policy*: it is only ever used to answer "have we
/// already offered this page?". Fetching the canonical form rewrote the
/// request (`?tag=z&tag=a` became `?tag=a&tag=z` and served a different body),
/// so the crawler fetches [`resolve_link`]'s verbatim URL instead.
///
/// Returns `None` for any non-http(s) scheme or an unparseable URL — both are
/// "not a page we can crawl".
pub fn canonicalize(raw: &str) -> Option<Url> {
    let mut u = Url::parse(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.set_fragment(None);
    if u.query().map(str::is_empty).unwrap_or(false) {
        u.set_query(None);
    }
    if let Some(q) = u.query() {
        let mut pairs: Vec<(String, String)> = form_urlencoded::parse(q.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        let mut ser = form_urlencoded::Serializer::new(String::new());
        ser.extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let sorted = ser.finish();
        u.set_query(Some(&sorted));
    }
    Some(u)
}

/// The dedupe key of a URL (its canonical serialisation), or `None`.
pub fn canonical_key(raw: &str) -> Option<String> {
    canonicalize(raw).map(|u| u.to_string())
}

/// The URL to **fetch**: `raw` parsed as http(s), with only the fragment
/// stripped (it is never sent). Query order, repeated keys and their original
/// encoding are preserved byte-for-byte, because a server may legitimately
/// serve different content for `?tag=z&tag=a` and `?tag=a&tag=z`.
pub fn resolve_url(raw: &str) -> Option<Url> {
    let mut u = Url::parse(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.set_fragment(None);
    Some(u)
}

/// Resolve one href against `base` into the URL to fetch (no dedupe
/// normalisation applied).
pub fn resolve_link(base: &str, href: &str) -> Option<Url> {
    let h = href.trim();
    if h.is_empty() {
        return None;
    }
    if let Ok(u) = Url::parse(h) {
        return resolve_url(u.as_str());
    }
    let b = Url::parse(base).ok()?;
    let joined = b.join(h).ok()?;
    resolve_url(joined.as_str())
}

/// The host of a URL, lower-cased (`""` when absent).
pub fn host_of(u: &Url) -> String {
    u.host_str()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default()
}

/// The verdict for one href found on the page `base`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkVerdict {
    /// An absolute, canonical http(s) URL to consider.
    Follow(String),
    /// Not a crawl target; the reason is one of the `SKIP_*` constants.
    Skip(&'static str),
}

/// Resolve one href against the page that carried it and classify it.
///
/// `mailto:` / `javascript:` / `tel:` / `data:` are refused before any host
/// logic runs (`unsupported-scheme`), so they can never reach the frontier even
/// with `--follow all`.
pub fn classify_link(base: &str, href: &str) -> LinkVerdict {
    let h = href.trim();
    if h.is_empty() {
        return LinkVerdict::Skip(SKIP_EMPTY);
    }
    // An href that parses on its own is absolute (or a scheme-only form such
    // as `mailto:`), so the scheme check happens here.
    if let Ok(u) = Url::parse(h) {
        if !matches!(u.scheme(), "http" | "https") {
            return LinkVerdict::Skip(SKIP_SCHEME);
        }
        return match resolve_url(u.as_str()) {
            Some(c) => LinkVerdict::Follow(c.to_string()),
            None => LinkVerdict::Skip(SKIP_UNPARSEABLE),
        };
    }
    let Ok(b) = Url::parse(base) else {
        return LinkVerdict::Skip(SKIP_UNPARSEABLE);
    };
    match b.join(h) {
        Ok(u) => match resolve_url(u.as_str()) {
            Some(c) => LinkVerdict::Follow(c.to_string()),
            // `//host/x` and friends: a joined URL that is still not http(s).
            None => LinkVerdict::Skip(SKIP_SCHEME),
        },
        Err(_) => LinkVerdict::Skip(SKIP_UNPARSEABLE),
    }
}

// ---------------------------------------------------------------------------
// Host globs
// ---------------------------------------------------------------------------

/// Shell-style host glob: `*` matches any run of characters (dots included),
/// `?` matches exactly one. Matching is case-insensitive.
///
/// A pattern with a leading `*.` additionally matches the bare domain, so
/// `*.example.com` covers both `www.example.com` and `example.com` (the form
/// operators actually write).
pub fn glob_match(pattern: &str, host: &str) -> bool {
    let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if p.is_empty() || h.is_empty() {
        return false;
    }
    if glob_bytes(p.as_bytes(), h.as_bytes()) {
        return true;
    }
    if let Some(rest) = p.strip_prefix("*.") {
        let own = rest.as_bytes();
        if glob_bytes(own, h.as_bytes()) {
            return true;
        }
    }
    false
}

fn glob_bytes(p: &[u8], h: &[u8]) -> bool {
    let (mut pi, mut hi) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while hi < h.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == h[hi]) {
            pi += 1;
            hi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = pi;
            mark = hi;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            hi = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// The host / path gate for one candidate URL.
#[derive(Clone, Debug, Default)]
pub struct HostRules {
    pub mode_site_only: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub path_prefix: Option<String>,
}

impl HostRules {
    /// `site_host` is the crawl lineage's own host (the seed's host, carried
    /// down the tree). `url` is the canonical candidate.
    pub fn permits(&self, site_host: &str, url: &Url) -> bool {
        let host = host_of(url);
        if host.is_empty() {
            return false;
        }
        // Deny always wins.
        if self.deny.iter().any(|p| glob_match(p, &host)) {
            return false;
        }
        // `same-host` / `selector` never leave the lineage host; an
        // `--allow-host` list can only narrow that further.
        if self.mode_site_only {
            if host != site_host {
                return false;
            }
        } else if !self.allow.iter().any(|p| glob_match(p, &host)) {
            // `all` without a matching allow entry is off-site: refused. (The
            // CLI refuses `--follow all` with no `--allow-host` at startup, so
            // this is the second line of defence.)
            return false;
        }
        if !self.allow.is_empty() && !self.allow.iter().any(|p| glob_match(p, &host)) {
            return false;
        }
        if let Some(prefix) = &self.path_prefix {
            if !prefix.is_empty() && !url.path().starts_with(prefix.as_str()) {
                return false;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Anchor selector (`--follow selector`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttrTest {
    Exists(String),
    Equals(String, String),
    Includes(String, String),
    Prefix(String, String),
    Suffix(String, String),
    Contains(String, String),
}

#[derive(Clone, Debug)]
struct Compound {
    tag: Option<String>,
    classes: Vec<String>,
    ids: Vec<String>,
    attrs: Vec<AttrTest>,
}

/// `--follow-selector`: a comma-separated list of **simple** selectors
/// (`a`, `.nav`, `#main`, `a.next`, `a[rel~=next]`, `a[href^="/docs"]`).
///
/// Descendant combinators and pseudo-classes are rejected at startup: they need
/// the live DOM, and materialising the JS DOM is exactly what extraction mode
/// avoids (a tier-0 page must not be forced to run its own hydration just to
/// enumerate links). Everything here is evaluated against the *extracted*
/// anchor attributes, which `Kyvelix.extract` already returns by default.
#[derive(Clone, Debug)]
pub struct LinkSelector {
    parts: Vec<Compound>,
}

impl LinkSelector {
    pub fn parse(spec: &str) -> Result<Self> {
        let mut parts = Vec::new();
        for raw in spec.split(',') {
            let p = raw.trim();
            if p.is_empty() {
                continue;
            }
            parts.push(parse_compound(p)?);
        }
        if parts.is_empty() {
            anyhow::bail!("--follow-selector is empty");
        }
        Ok(Self { parts })
    }

    /// `attrs` are the extracted `(name, value)` pairs of the anchor node.
    pub fn matches(&self, tag: &str, attrs: &[(String, String)]) -> bool {
        self.parts.iter().any(|c| compound_matches(c, tag, attrs))
    }
}

fn ident_at(b: &[u8], mut i: usize) -> Option<(String, usize)> {
    let start = i;
    while i < b.len()
        && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b'_' || b[i] >= 0x80)
    {
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((String::from_utf8_lossy(&b[start..i]).to_string(), i))
}

fn parse_compound(p: &str) -> Result<Compound> {
    let b = p.as_bytes();
    let mut c = Compound {
        tag: None,
        classes: Vec::new(),
        ids: Vec::new(),
        attrs: Vec::new(),
    };
    let mut i = 0usize;
    let mut seen_any = false;
    while i < b.len() {
        match b[i] {
            b'*' => {
                i += 1;
                seen_any = true;
            }
            b'.' => {
                let (name, next) = ident_at(b, i + 1).ok_or_else(|| {
                    anyhow::anyhow!("--follow-selector: `.` needs a class name in {p:?}")
                })?;
                c.classes.push(name);
                i = next;
                seen_any = true;
            }
            b'#' => {
                let (name, next) = ident_at(b, i + 1).ok_or_else(|| {
                    anyhow::anyhow!("--follow-selector: `#` needs an id in {p:?}")
                })?;
                c.ids.push(name);
                i = next;
                seen_any = true;
            }
            b'[' => {
                let close = p[i..]
                    .find(']')
                    .map(|k| i + k)
                    .ok_or_else(|| anyhow::anyhow!("--follow-selector: unclosed `[` in {p:?}"))?;
                let body = &p[i + 1..close];
                c.attrs.push(parse_attr_test(body)?);
                i = close + 1;
                seen_any = true;
            }
            b' ' | b'>' | b'+' | b'~' | b':' | b',' => {
                anyhow::bail!(
                    "--follow-selector: combinators and pseudo-classes are not supported \
                     ({p:?}); use a simple selector like `a.nav`, `.next` or `a[rel~=next]`"
                );
            }
            _ => {
                if seen_any {
                    anyhow::bail!(
                        "--follow-selector: unexpected byte {:?} in {p:?}",
                        b[i] as char
                    );
                }
                let (name, next) = ident_at(b, i)
                    .ok_or_else(|| anyhow::anyhow!("--follow-selector: cannot parse {p:?}"))?;
                c.tag = Some(name);
                i = next;
                seen_any = true;
            }
        }
    }
    if !seen_any {
        anyhow::bail!("--follow-selector: empty simple selector in {p:?}");
    }
    Ok(c)
}

fn parse_attr_test(body: &str) -> Result<AttrTest> {
    let body = body.trim();
    let unquote = |v: &str| -> String {
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .unwrap_or(v);
        let v = v
            .strip_prefix('\'')
            .and_then(|x| x.strip_suffix('\''))
            .unwrap_or(v);
        v.to_string()
    };
    for op in ["~=", "^=", "$=", "*=", "="] {
        if let Some(pos) = body.find(op) {
            let name = body[..pos].trim().to_ascii_lowercase();
            if name.is_empty() {
                anyhow::bail!("--follow-selector: attribute test {body:?} has no name");
            }
            let value = unquote(&body[pos + op.len()..]);
            return Ok(match op {
                "~=" => AttrTest::Includes(name, value),
                "^=" => AttrTest::Prefix(name, value),
                "$=" => AttrTest::Suffix(name, value),
                "*=" => AttrTest::Contains(name, value),
                _ => AttrTest::Equals(name, value),
            });
        }
    }
    let name = body.to_ascii_lowercase();
    if name.is_empty() {
        anyhow::bail!("--follow-selector: empty attribute test `[]`");
    }
    Ok(AttrTest::Exists(name))
}

fn attr_values<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn compound_matches(c: &Compound, tag: &str, attrs: &[(String, String)]) -> bool {
    if let Some(t) = &c.tag {
        if !t.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    for class in &c.classes {
        let has = attrs.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("class") && v.split_whitespace().any(|x| x == class)
        });
        if !has {
            return false;
        }
    }
    for id in &c.ids {
        if attr_values(attrs, "id") != Some(id.as_str()) {
            return false;
        }
    }
    c.attrs.iter().all(|t| match t {
        AttrTest::Exists(n) => attr_values(attrs, n).is_some(),
        AttrTest::Equals(n, v) => attr_values(attrs, n) == Some(v.as_str()),
        AttrTest::Includes(n, v) => attr_values(attrs, n)
            .map(|x| x.split_whitespace().any(|w| w == v))
            .unwrap_or(false),
        AttrTest::Prefix(n, v) => attr_values(attrs, n)
            .map(|x| x.starts_with(v))
            .unwrap_or(false),
        AttrTest::Suffix(n, v) => attr_values(attrs, n)
            .map(|x| x.ends_with(v))
            .unwrap_or(false),
        AttrTest::Contains(n, v) => attr_values(attrs, n)
            .map(|x| x.contains(v))
            .unwrap_or(false),
    })
}

// ---------------------------------------------------------------------------
// Discovery: anchors out of the extraction reply
// ---------------------------------------------------------------------------

/// One anchor found on a page (absolute when resolvable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawLink {
    pub url: String,
    pub text: String,
}

/// Pull the anchors out of a `Kyvelix.extract` reply.
///
/// `base` resolves a link the engine left unresolved (a relative href on a
/// document without a base URL). When `selector` is set, only anchors whose
/// extracted attributes match are returned — in selector mode an unmatched
/// anchor is not a crawl candidate at all (it is not "skipped"; it is not
/// discovered).
pub fn discover_links(
    extract: &Value,
    base: &str,
    selector: Option<&LinkSelector>,
) -> Vec<RawLink> {
    let Some(links) = extract.get("links").and_then(Value::as_array) else {
        return Vec::new();
    };
    // node -> (tag, attrs) only when a selector must be evaluated.
    let node_meta: std::collections::HashMap<u64, (String, Vec<(String, String)>)> =
        if selector.is_some() {
            let mut map: std::collections::HashMap<u64, (String, Vec<(String, String)>)> =
                std::collections::HashMap::new();
            if let Some(attrs) = extract.get("attrs").and_then(Value::as_array) {
                for a in attrs {
                    let Some(node) = a.get("node").and_then(Value::as_u64) else {
                        continue;
                    };
                    let Some(tag) = a.get("tag").and_then(Value::as_str) else {
                        continue;
                    };
                    let name = a.get("name").and_then(Value::as_str).unwrap_or("");
                    let value = a.get("value").and_then(Value::as_str).unwrap_or("");
                    let e = map
                        .entry(node)
                        .or_insert_with(|| (tag.to_ascii_lowercase(), Vec::new()));
                    if !name.is_empty() {
                        e.1.push((name.to_ascii_lowercase(), value.to_string()));
                    }
                }
            }
            map
        } else {
            Default::default()
        };

    let mut out = Vec::with_capacity(links.len());
    for l in links {
        let href = l.get("href").and_then(Value::as_str).unwrap_or("");
        let resolved = l.get("resolved").and_then(Value::as_str).unwrap_or("");
        let text = l.get("text").and_then(Value::as_str).unwrap_or("");
        if let Some(sel) = selector {
            let node = l.get("node").and_then(Value::as_u64).unwrap_or(u64::MAX);
            let (tag, attrs) = node_meta
                .get(&node)
                .cloned()
                .unwrap_or_else(|| ("a".to_string(), Vec::new()));
            if !sel.matches(&tag, &attrs) {
                continue;
            }
        }
        let url = if !resolved.is_empty() {
            resolved.to_string()
        } else if let Ok(b) = Url::parse(base) {
            b.join(href)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| href.to_string())
        } else {
            href.to_string()
        };
        out.push(RawLink {
            url,
            text: text.to_string(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Crawl configuration
// ---------------------------------------------------------------------------

/// The crawl half of `kyvelix scrape --…`, already validated.
#[derive(Clone, Debug)]
pub struct CrawlConfig {
    pub mode: FollowMode,
    pub max_depth: usize,
    /// `0` = no page budget.
    pub max_pages: usize,
    pub dedupe: bool,
    pub max_frontier: usize,
    pub rules: HostRules,
    pub selector: Option<LinkSelector>,
    /// KYVELIX-WKA111 P0-5: expand links of a 4xx/5xx document (default OFF).
    pub follow_error_status: bool,
}

/// Raw `--flag` values, validated by [`CrawlConfig::build`].
#[derive(Clone, Debug)]
pub struct CrawlOptions {
    pub follow: Option<String>,
    pub depth: usize,
    pub max_pages: usize,
    pub dedupe: bool,
    pub max_frontier: usize,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub path_prefix: Option<String>,
    pub selector: Option<String>,
    /// KYVELIX-WKA111 P0-5: opt-in expansion of error documents.
    pub follow_error_status: bool,
}

impl CrawlOptions {
    /// `Ok(None)` = plain scrape (`--depth 0`, today's behaviour).
    pub fn build(self) -> Result<Option<CrawlConfig>> {
        if self.depth == 0 {
            if let Some(f) = &self.follow {
                anyhow::bail!(
                    "--follow {f} needs a depth: pass --depth N (N >= 1); the default --depth 0 \
                     scrapes exactly the URLs given"
                );
            }
            if self.selector.is_some() {
                anyhow::bail!("--follow-selector requires --follow selector --depth N");
            }
            return Ok(None);
        }
        if self.max_frontier == 0 {
            anyhow::bail!("--max-frontier must be at least 1");
        }
        let mode = match &self.follow {
            Some(f) => FollowMode::parse(f).ok_or_else(|| {
                anyhow::anyhow!("unknown --follow {f:?} (expected same-host, all or selector)")
            })?,
            None => FollowMode::SameHost,
        };
        if mode == FollowMode::All && self.allow.is_empty() {
            anyhow::bail!(
                "--follow all requires an explicit --allow-host: off-site crawling is never \
                 implicit (add --allow-host example.com, or use --follow same-host)"
            );
        }
        let selector = match (&self.selector, mode) {
            (Some(spec), FollowMode::Selector) => Some(LinkSelector::parse(spec)?),
            (Some(_), _) => anyhow::bail!("--follow-selector is only valid with --follow selector"),
            (None, FollowMode::Selector) => {
                anyhow::bail!("--follow selector requires --follow-selector <simple-css>")
            }
            (None, _) => None,
        };
        Ok(Some(CrawlConfig {
            mode,
            max_depth: self.depth,
            max_pages: self.max_pages,
            dedupe: self.dedupe,
            max_frontier: self.max_frontier,
            rules: HostRules {
                mode_site_only: mode != FollowMode::All,
                allow: self.allow,
                deny: self.deny,
                path_prefix: self.path_prefix,
            },
            selector,
            follow_error_status: self.follow_error_status,
        }))
    }
}

// ---------------------------------------------------------------------------
// The crawler: bounded frontier + admission + accounting
// ---------------------------------------------------------------------------

/// KYVELIX-WKA111 P0-5: may a document with this wire status expand its links?
///
/// `2xx` is a page of the site; `0` means "status not observed" (a tier-0 skip
/// or a missed navigation tap), which is not an error. Everything else —
/// `3xx` stubs left as the document, `4xx`/`5xx` error documents — is **not**
/// eligible. Opt in for inspection with
/// [`CrawlConfig::follow_error_status`].
pub fn status_is_expandable(status: u16) -> bool {
    status == 0 || (200..=299).contains(&status)
}

/// What happened to one discovered link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Admit it to the frontier at `depth`.
    Follow { url: String, depth: usize },
    /// Record it with a reason and do not crawl it.
    Skipped { url: String, reason: &'static str },
}

/// The page that carried the links.
pub struct ParentView<'a> {
    /// The parent's final (post-redirect) URL — the resolution base.
    pub url: &'a str,
    pub depth: usize,
    /// The crawl lineage's site host (the seed's host).
    pub site_host: &'a str,
    /// Blocked, errored or an ineligible document status: record the links,
    /// never expand them. `skip_reason` names *why* (defaults to
    /// [`SKIP_BLOCKED_PARENT`]).
    pub blocked: bool,
    /// KYVELIX-WKA111 P0-5: the recorded reason for a non-expanded parent.
    pub skip_reason: Option<&'static str>,
}

/// Per-reason skip counters plus the shape of the crawl.
#[derive(Clone, Debug, Default)]
pub struct CrawlStats {
    pub pages: usize,
    pub by_depth: BTreeMap<usize, usize>,
    pub followed: usize,
    pub skipped: BTreeMap<String, usize>,
    pub frontier_peak: usize,
    pub max_pages_hit: usize,
    pub frontier_full: usize,
}

impl CrawlStats {
    fn bump(&mut self, reason: &'static str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
        if reason == SKIP_FRONTIER_FULL {
            self.frontier_full += 1;
        }
        if reason == SKIP_MAX_PAGES {
            self.max_pages_hit += 1;
        }
    }

    /// Why the crawl ended (indicative; the frontier is drained exactly).
    pub fn stop_reason(&self, cfg: &CrawlConfig) -> &'static str {
        if cfg.max_pages > 0 && (self.max_pages_hit > 0 || self.pages >= cfg.max_pages) {
            "max-pages"
        } else if self.frontier_full > 0 {
            "frontier-full"
        } else {
            "exhausted"
        }
    }

    pub fn to_json(&self, cfg: &CrawlConfig) -> Value {
        json!({
            "mode": cfg.mode.as_str(),
            "depth": cfg.max_depth,
            "max_pages": cfg.max_pages,
            "max_frontier": cfg.max_frontier,
            "dedupe": cfg.dedupe,
            "pages": self.pages,
            "by_depth": self.by_depth.iter().map(|(k, v)| (k.to_string(), json!(v)))
                .collect::<serde_json::Map<String, Value>>(),
            "followed": self.followed,
            "frontier_peak": self.frontier_peak,
            "skipped_by_reason": self.skipped,
            "stopped": self.stop_reason(cfg),
        })
    }
}

/// The crawl state machine: dedupe set, page budget, frontier cap, counters.
pub struct Crawler {
    cfg: CrawlConfig,
    seen: HashSet<String>,
    admitted: usize,
    pub stats: CrawlStats,
}

impl Crawler {
    pub fn new(cfg: CrawlConfig) -> Self {
        Self {
            cfg,
            seen: HashSet::new(),
            admitted: 0,
            stats: CrawlStats::default(),
        }
    }

    #[cfg(test)]
    pub fn config(&self) -> &CrawlConfig {
        &self.cfg
    }

    /// KYVELIX-WKA111 P0-5: `--follow-error-status` (default OFF).
    pub fn follows_error_status(&self) -> bool {
        self.cfg.follow_error_status
    }

    /// Register one seed URL (`depth 0`, its own site host). Returns the
    /// canonical key when the seed is admitted. A seed that repeats an earlier
    /// seed is dropped (`Ok(false)`) — seeds are not error cases.
    pub fn add_seed(&mut self, url: &str) -> bool {
        let key = canonical_key(url).unwrap_or_else(|| url.to_string());
        if self.cfg.dedupe && !self.seen.insert(key) {
            return false;
        }
        self.admitted += 1;
        *self.stats.by_depth.entry(0).or_insert(0) += 1;
        self.stats.pages += 1;
        true
    }

    /// A page finished. Offer its links; each becomes an [`Admission`].
    ///
    /// `frontier_len` is how many URLs are queued but not yet started. The
    /// capacity is `--max-frontier - frontier_len`, so the *queued* set is
    /// memory-bounded no matter how many links the pages carry.
    pub fn offer(
        &mut self,
        parent: &ParentView<'_>,
        links: &[RawLink],
        frontier_len: usize,
    ) -> Vec<Admission> {
        let mut out = Vec::with_capacity(links.len());
        let child_depth = parent.depth + 1;
        // Capacity left in the frontier right now; each admitted link spends
        // one slot.
        let mut room = self.cfg.max_frontier.saturating_sub(frontier_len);
        let mut page_room = if self.cfg.max_pages == 0 {
            usize::MAX
        } else {
            self.cfg.max_pages.saturating_sub(self.admitted)
        };
        for link in links {
            if parent.blocked {
                let reason = parent.skip_reason.unwrap_or(SKIP_BLOCKED_PARENT);
                out.push(Admission::Skipped {
                    url: link.url.clone(),
                    reason,
                });
                self.stats.bump(reason);
                continue;
            }
            match classify_link(parent.url, &link.url) {
                LinkVerdict::Skip(reason) => {
                    out.push(Admission::Skipped {
                        url: link.url.clone(),
                        reason,
                    });
                    self.stats.bump(reason);
                }
                LinkVerdict::Follow(url) => {
                    // Precedence: depth → host/path → dedupe → page budget →
                    // frontier cap. Documented in docs/scrape-cli.md.
                    if child_depth > self.cfg.max_depth {
                        out.push(Admission::Skipped {
                            url,
                            reason: SKIP_DEPTH,
                        });
                        self.stats.bump(SKIP_DEPTH);
                        continue;
                    }
                    let parsed = match Url::parse(&url) {
                        Ok(u) => u,
                        Err(_) => {
                            out.push(Admission::Skipped {
                                url,
                                reason: SKIP_UNPARSEABLE,
                            });
                            self.stats.bump(SKIP_UNPARSEABLE);
                            continue;
                        }
                    };
                    if !self.cfg.rules.permits(parent.site_host, &parsed) {
                        out.push(Admission::Skipped {
                            url,
                            reason: SKIP_HOST,
                        });
                        self.stats.bump(SKIP_HOST);
                        continue;
                    }
                    // KYVELIX-WKA111 P0-6: dedupe compares the *equivalent*
                    // form, the frontier keeps the verbatim URL (fetch what
                    // the page actually linked to, in its original order).
                    let dedupe_key = canonical_key(&url).unwrap_or_else(|| url.clone());
                    if self.cfg.dedupe && self.seen.contains(&dedupe_key) {
                        out.push(Admission::Skipped {
                            url,
                            reason: SKIP_DEDUPE,
                        });
                        self.stats.bump(SKIP_DEDUPE);
                        continue;
                    }
                    if page_room == 0 {
                        out.push(Admission::Skipped {
                            url,
                            reason: SKIP_MAX_PAGES,
                        });
                        self.stats.bump(SKIP_MAX_PAGES);
                        continue;
                    }
                    if room == 0 {
                        out.push(Admission::Skipped {
                            url,
                            reason: SKIP_FRONTIER_FULL,
                        });
                        self.stats.bump(SKIP_FRONTIER_FULL);
                        continue;
                    }
                    // The dedupe set records **admitted** URLs, so a link the
                    // frontier cap refused stays offerable: another page that
                    // links to it later can still get it admitted once the
                    // queue has drained.
                    if self.cfg.dedupe {
                        self.seen.insert(dedupe_key);
                    }
                    room -= 1;
                    page_room = page_room.saturating_sub(1);
                    self.admitted += 1;
                    self.stats.followed += 1;
                    *self.stats.by_depth.entry(child_depth).or_insert(0) += 1;
                    self.stats.pages += 1;
                    out.push(Admission::Follow {
                        url,
                        depth: child_depth,
                    });
                }
            }
        }
        out
    }

    /// Record the peak queue depth (called after admissions).
    pub fn note_frontier(&mut self, frontier_len: usize) {
        self.stats.frontier_peak = self.stats.frontier_peak.max(frontier_len);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(depth: usize) -> CrawlConfig {
        CrawlOptions {
            follow: Some("same-host".into()),
            depth,
            max_pages: 0,
            dedupe: true,
            max_frontier: 4096,
            allow: vec![],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: false,
        }
        .build()
        .expect("config")
        .expect("crawl mode")
    }

    fn link(url: &str) -> RawLink {
        RawLink {
            url: url.into(),
            text: String::new(),
        }
    }

    // ---- normalisation / dedupe -------------------------------------------

    #[test]
    fn canonicalize_normalises_for_dedupe() {
        // Fragments are stripped: one page, two anchors.
        assert_eq!(
            canonical_key("http://h.test/doc#a").as_deref(),
            canonical_key("http://h.test/doc#b").as_deref()
        );
        // Query parameters are sorted (stable, by name then value).
        assert_eq!(
            canonical_key("http://h.test/p?b=2&a=1").as_deref(),
            canonical_key("http://h.test/p?a=1&b=2").as_deref()
        );
        // A repeated parameter keeps both values, sorted.
        assert_eq!(
            canonical_key("http://h.test/p?a=2&a=1").unwrap(),
            "http://h.test/p?a=1&a=2"
        );
        // Default ports and host case are normalised; a bare host gains `/`.
        assert_eq!(
            canonical_key("HTTP://H.Test:80").as_deref(),
            Some("http://h.test/")
        );
        assert_eq!(
            canonical_key("https://h.test:443/x").as_deref(),
            Some("https://h.test/x")
        );
        // A non-default port stays (it is a different origin).
        assert_eq!(
            canonical_key("http://h.test:8080/x").as_deref(),
            Some("http://h.test:8080/x")
        );
        // An empty query is dropped.
        assert_eq!(
            canonical_key("http://h.test/x?").as_deref(),
            canonical_key("http://h.test/x").as_deref()
        );
        // The path is case-sensitive and kept as-is.
        assert_ne!(
            canonical_key("http://h.test/A").as_deref(),
            canonical_key("http://h.test/a").as_deref()
        );
        // Only http(s) is a page.
        assert_eq!(canonical_key("mailto:a@b.test"), None);
        assert_eq!(canonical_key("javascript:void(0)"), None);
        assert_eq!(canonical_key("file:///etc/passwd"), None);
        assert_eq!(canonical_key("not a url"), None);
    }

    /// KYVELIX-WKA111 P0-5: only a 2xx (or an unobserved `0`) document may
    /// expand its links; a 4xx/5xx/3xx document may not.
    #[test]
    fn wka111_status_eligibility_gates_expansion() {
        for ok in [0u16, 200, 201, 204, 299] {
            assert!(status_is_expandable(ok), "{ok} must be expandable");
        }
        for bad in [301u16, 302, 304, 400, 403, 404, 410, 429, 500, 503] {
            assert!(!status_is_expandable(bad), "{bad} must not be expandable");
        }
    }

    /// The refusal is recorded with the reason the operator needs, and the
    /// opt-in is visible to the driver.
    #[test]
    fn wka111_parent_skip_reason_is_recorded_and_opt_in_exposed() {
        let mut c = Crawler::new(cfg(1));
        c.add_seed("http://h.test/");
        let p = ParentView {
            url: "http://h.test/",
            depth: 0,
            site_host: "h.test",
            blocked: true,
            skip_reason: Some(SKIP_ERROR_STATUS_PARENT),
        };
        let out = c.offer(&p, &[link("http://h.test/a")], 0);
        assert!(matches!(
            &out[0],
            Admission::Skipped {
                reason: SKIP_ERROR_STATUS_PARENT,
                ..
            }
        ));
        assert_eq!(c.stats.skipped.get(SKIP_ERROR_STATUS_PARENT), Some(&1));
        assert!(!c.follows_error_status(), "the opt-in is OFF by default");
        let opted = CrawlOptions {
            follow: Some("same-host".into()),
            depth: 1,
            max_pages: 0,
            dedupe: true,
            max_frontier: 16,
            allow: vec![],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: true,
        }
        .build()
        .unwrap()
        .unwrap();
        assert!(Crawler::new(opted).follows_error_status());
    }

    #[test]
    fn classify_link_resolves_relative_and_refuses_exotic_schemes() {
        let base = "http://h.test/dir/page";
        assert_eq!(
            classify_link(base, "other"),
            LinkVerdict::Follow("http://h.test/dir/other".into())
        );
        assert_eq!(
            classify_link(base, "/root"),
            LinkVerdict::Follow("http://h.test/root".into())
        );
        // KYVELIX-WKA111 P0-6: the resolved URL is fetched VERBATIM — query
        // order and repeated keys are the server's semantics, not ours.
        assert_eq!(
            classify_link(base, "../up?z=1&a=2"),
            LinkVerdict::Follow("http://h.test/up?z=1&a=2".into())
        );
        assert_eq!(
            classify_link(base, "/p?tag=z&tag=a"),
            LinkVerdict::Follow("http://h.test/p?tag=z&tag=a".into())
        );
        assert_eq!(
            classify_link(base, "/p?a=1&b=2"),
            LinkVerdict::Follow("http://h.test/p?a=1&b=2".into())
        );
        assert_eq!(
            classify_link(base, "http://other.test/x#frag"),
            LinkVerdict::Follow("http://other.test/x".into())
        );
        assert_eq!(
            classify_link(base, "mailto:ops@h.test"),
            LinkVerdict::Skip(SKIP_SCHEME)
        );
        assert_eq!(
            classify_link(base, "javascript:void(0)"),
            LinkVerdict::Skip(SKIP_SCHEME)
        );
        assert_eq!(
            classify_link(base, "tel:+15551234"),
            LinkVerdict::Skip(SKIP_SCHEME)
        );
        assert_eq!(
            classify_link(base, "data:text/html,<b>x</b>"),
            LinkVerdict::Skip(SKIP_SCHEME)
        );
        assert_eq!(classify_link(base, "   "), LinkVerdict::Skip(SKIP_EMPTY));
    }

    // ---- the same-host/allow/deny/path gate -------------------------------

    #[test]
    fn host_rules_keep_same_host_and_refuse_off_site() {
        let same = cfg(2);
        let site = "h.test";
        assert!(same
            .rules
            .permits(site, &Url::parse("http://h.test/a").unwrap()));
        assert!(!same
            .rules
            .permits(site, &Url::parse("http://other.test/a").unwrap()));
        // A subdomain is a different host: `same-host` is literal.
        assert!(!same
            .rules
            .permits(site, &Url::parse("http://www.h.test/a").unwrap()));
        // `--allow-host` can only NARROW a same-host crawl: it never opens
        // off-site, and it can refuse a site-host URL that is not listed.
        let mut narrowed = same.clone();
        narrowed.rules.allow = vec!["h.test".into()];
        assert!(narrowed
            .rules
            .permits(site, &Url::parse("http://h.test/a").unwrap()));
        narrowed.rules.allow = vec!["*.other.test".into()];
        assert!(
            !narrowed
                .rules
                .permits(site, &Url::parse("http://h.test/a").unwrap()),
            "an allow list that does not cover the site host refuses it"
        );
        assert!(
            !narrowed
                .rules
                .permits(site, &Url::parse("http://a.other.test/a").unwrap()),
            "same-host never leaves the lineage host, whatever the allow list says"
        );
    }

    #[test]
    fn follow_all_needs_an_explicit_allow_host() {
        let err = CrawlOptions {
            follow: Some("all".into()),
            depth: 1,
            max_pages: 0,
            dedupe: true,
            max_frontier: 16,
            allow: vec![],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: false,
        }
        .build()
        .expect_err("--follow all without --allow-host must fail");
        assert!(err.to_string().contains("--allow-host"), "{err}");
        // With an allow-list it is admitted, and the list is enforced.
        let c = CrawlOptions {
            follow: Some("all".into()),
            depth: 1,
            max_pages: 0,
            dedupe: true,
            max_frontier: 16,
            allow: vec!["*.allowed.test".into()],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: false,
        }
        .build()
        .unwrap()
        .unwrap();
        assert_eq!(c.mode, FollowMode::All);
        assert!(c
            .rules
            .permits("h.test", &Url::parse("http://x.allowed.test/a").unwrap()));
        assert!(!c
            .rules
            .permits("h.test", &Url::parse("http://evil.test/a").unwrap()));
    }

    #[test]
    fn deny_wins_over_allow_and_path_prefix_is_enforced() {
        let c = CrawlOptions {
            follow: Some("all".into()),
            depth: 1,
            max_pages: 0,
            dedupe: true,
            max_frontier: 16,
            allow: vec!["*.test".into()],
            deny: vec!["private.test".into()],
            path_prefix: Some("/docs".into()),
            selector: None,
            follow_error_status: false,
        }
        .build()
        .unwrap()
        .unwrap();
        assert!(c
            .rules
            .permits("h.test", &Url::parse("http://a.test/docs/x").unwrap()));
        assert!(!c
            .rules
            .permits("h.test", &Url::parse("http://private.test/docs/x").unwrap()));
        assert!(!c
            .rules
            .permits("h.test", &Url::parse("http://a.test/blog/x").unwrap()));
    }

    #[test]
    fn glob_matches_hosts_the_way_operators_write_them() {
        assert!(glob_match("*.example.com", "a.example.com"));
        assert!(glob_match("*.example.com", "a.b.example.com"));
        // The leading `*.` also covers the bare domain.
        assert!(glob_match("*.example.com", "example.com"));
        assert!(!glob_match("*.example.com", "example.com.evil.test"));
        assert!(glob_match("example.com", "example.com"));
        assert!(!glob_match("example.com", "www.example.com"));
        assert!(glob_match("*example.com", "www.example.com"));
        assert!(glob_match("h?.test", "h1.test"));
        assert!(!glob_match("h?.test", "h12.test"));
        assert!(glob_match("A.Example.COM", "a.example.com"));
        assert!(!glob_match("", "a.test"));
    }

    // ---- the bounded frontier --------------------------------------------

    #[test]
    fn breadth_first_admission_and_the_frontier_cap() {
        let mut c = Crawler::new(
            CrawlOptions {
                follow: Some("same-host".into()),
                depth: 3,
                max_pages: 0,
                dedupe: true,
                max_frontier: 2,
                allow: vec![],
                deny: vec![],
                path_prefix: None,
                selector: None,
                follow_error_status: false,
            }
            .build()
            .unwrap()
            .unwrap(),
        );
        assert!(c.add_seed("http://h.test/"));
        let parent = ParentView {
            url: "http://h.test/",
            depth: 0,
            site_host: "h.test",
            blocked: false,
            skip_reason: None,
        };
        let links: Vec<RawLink> = ["/1", "/2", "/3", "/4"]
            .iter()
            .map(|p| link(&format!("http://h.test{p}")))
            .collect();
        // Document order decides: the first two fit the cap, the rest are
        // named `frontier-full` (never silently dropped).
        let out = c.offer(&parent, &links, 0);
        assert_eq!(
            out[0],
            Admission::Follow {
                url: "http://h.test/1".into(),
                depth: 1
            }
        );
        assert_eq!(
            out[1],
            Admission::Follow {
                url: "http://h.test/2".into(),
                depth: 1
            }
        );
        assert!(matches!(
            &out[2],
            Admission::Skipped {
                reason: SKIP_FRONTIER_FULL,
                ..
            }
        ));
        assert!(matches!(
            &out[3],
            Admission::Skipped {
                reason: SKIP_FRONTIER_FULL,
                ..
            }
        ));
        assert_eq!(c.stats.pages, 3, "seed + two admitted");
        assert_eq!(c.stats.by_depth.get(&1), Some(&2));
        assert_eq!(c.stats.frontier_full, 2);

        // With the queue already at the cap there is no room for the two
        // *admitted* URLs (now `dedupe`, they are in the visited set) and the
        // two the cap refused before are still offered — and refused again,
        // because the frontier is full.
        let out = c.offer(&parent, &links, 2);
        assert!(matches!(
            &out[0],
            Admission::Skipped {
                reason: SKIP_DEDUPE,
                ..
            }
        ));
        assert!(matches!(
            &out[1],
            Admission::Skipped {
                reason: SKIP_DEDUPE,
                ..
            }
        ));
        assert!(matches!(
            &out[2],
            Admission::Skipped {
                reason: SKIP_FRONTIER_FULL,
                ..
            }
        ));
        assert!(matches!(
            &out[3],
            Admission::Skipped {
                reason: SKIP_FRONTIER_FULL,
                ..
            }
        ));
    }

    #[test]
    fn dedupe_is_stable_across_pages_and_can_be_disabled() {
        let mut c = Crawler::new(cfg(2));
        c.add_seed("http://h.test/");
        let p0 = ParentView {
            url: "http://h.test/",
            depth: 0,
            site_host: "h.test",
            blocked: false,
            skip_reason: None,
        };
        let out = c.offer(
            &p0,
            &[
                link("http://h.test/a?y=2&x=1"),
                link("http://h.test/a?x=1&y=2#frag"),
                link("http://h.test/a?x=1&y=2"),
            ],
            0,
        );
        // KYVELIX-WKA111 P0-6: the admitted URL is the page's own link,
        // untouched (`?y=2&x=1`, not the sorted `?x=1&y=2`); dedupe below
        // still recognises the re-ordered form as the same page.
        match &out[0] {
            Admission::Follow { url, .. } => assert_eq!(url, "http://h.test/a?y=2&x=1"),
            other => panic!("expected Follow, got {other:?}"),
        }
        // The re-ordered query and the fragment are the same page as the first
        // link (a *different* path or query is a different page).
        assert!(matches!(
            &out[1],
            Admission::Skipped {
                reason: SKIP_DEDUPE,
                ..
            }
        ));
        assert!(matches!(
            &out[2],
            Admission::Skipped {
                reason: SKIP_DEDUPE,
                ..
            }
        ));

        // Dedupe off: every occurrence is admitted.
        let nt = CrawlOptions {
            follow: Some("same-host".into()),
            depth: 2,
            max_pages: 0,
            dedupe: false,
            max_frontier: 64,
            allow: vec![],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: false,
        }
        .build()
        .unwrap()
        .unwrap();
        let mut c = Crawler::new(nt);
        c.add_seed("http://h.test/");
        let out = c.offer(&p0, &[link("http://h.test/a"), link("http://h.test/a")], 0);
        assert!(matches!(&out[0], Admission::Follow { .. }));
        assert!(matches!(&out[1], Admission::Follow { .. }));
    }

    #[test]
    fn depth_host_and_page_budgets_are_reported_precisely() {
        let mut c = Crawler::new(
            CrawlOptions {
                follow: Some("same-host".into()),
                depth: 1,
                max_pages: 2,
                dedupe: true,
                max_frontier: 64,
                allow: vec![],
                deny: vec![],
                path_prefix: None,
                selector: None,
                follow_error_status: false,
            }
            .build()
            .unwrap()
            .unwrap(),
        );
        c.add_seed("http://h.test/");
        // depth 1 is the last level: its children are max-depth.
        let p1 = ParentView {
            url: "http://h.test/a",
            depth: 1,
            site_host: "h.test",
            blocked: false,
            skip_reason: None,
        };
        let out = c.offer(&p1, &[link("http://h.test/b")], 0);
        assert!(matches!(
            &out[0],
            Admission::Skipped {
                reason: SKIP_DEPTH,
                ..
            }
        ));
        assert_eq!(c.stats.skipped.get(SKIP_DEPTH), Some(&1));

        // Seed + one page = the 2-page budget is spent: the next is max-pages.
        let p0 = ParentView {
            url: "http://h.test/",
            depth: 0,
            site_host: "h.test",
            blocked: false,
            skip_reason: None,
        };
        let out = c.offer(&p0, &[link("http://h.test/x")], 0);
        assert!(
            matches!(&out[0], Admission::Follow { .. }),
            "first page admitted"
        );
        let out = c.offer(&p0, &[link("http://h.test/y")], 0);
        assert!(matches!(
            &out[0],
            Admission::Skipped {
                reason: SKIP_MAX_PAGES,
                ..
            }
        ));
        assert_eq!(c.stats.stop_reason(c.config()), "max-pages");
    }

    #[test]
    fn off_site_links_are_denied_by_default_and_named() {
        let mut c = Crawler::new(cfg(2));
        c.add_seed("http://h.test/");
        let p0 = ParentView {
            url: "http://h.test/",
            depth: 0,
            site_host: "h.test",
            blocked: false,
            skip_reason: None,
        };
        let out = c.offer(
            &p0,
            &[
                link("http://other.test/x"),
                link("mailto:a@b"),
                link("javascript:x"),
            ],
            0,
        );
        assert!(matches!(
            &out[0],
            Admission::Skipped {
                reason: SKIP_HOST,
                ..
            }
        ));
        assert!(matches!(
            &out[1],
            Admission::Skipped {
                reason: SKIP_SCHEME,
                ..
            }
        ));
        assert!(matches!(
            &out[2],
            Admission::Skipped {
                reason: SKIP_SCHEME,
                ..
            }
        ));
        assert_eq!(c.stats.followed, 0);
    }

    #[test]
    fn blocked_parent_links_are_recorded_but_never_expanded() {
        let mut c = Crawler::new(cfg(3));
        c.add_seed("http://h.test/");
        let blocked = ParentView {
            url: "http://h.test/wall",
            depth: 1,
            site_host: "h.test",
            blocked: true,
            skip_reason: None,
        };
        let out = c.offer(
            &blocked,
            &[link("http://h.test/next"), link("http://h.test/other")],
            0,
        );
        assert!(out.iter().all(|a| matches!(
            a,
            Admission::Skipped {
                reason: SKIP_BLOCKED_PARENT,
                ..
            }
        )));
        assert_eq!(c.stats.followed, 0);
        assert_eq!(c.stats.skipped.get(SKIP_BLOCKED_PARENT), Some(&2));
    }

    // ---- selector mode ----------------------------------------------------

    #[test]
    fn selector_parses_and_matches_anchor_attributes() {
        let sel = LinkSelector::parse("a.next, .nav-link, a[rel~=next]").unwrap();
        let attrs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert!(sel.matches("a", &attrs(&[("class", "next btn")])));
        assert!(sel.matches("a", &attrs(&[("class", "nav-link")])));
        assert!(sel.matches("a", &attrs(&[("rel", "me next")])));
        assert!(!sel.matches("a", &attrs(&[("class", "footer")])));
        assert!(!sel.matches("div", &attrs(&[("class", "next")])));
        let docs = LinkSelector::parse("a[href^=\"/docs\"]").unwrap();
        assert!(docs.matches("a", &attrs(&[("href", "/docs/a")])));
        assert!(!docs.matches("a", &attrs(&[("href", "/blog/a")])));
        // Combinators/pseudo-classes are a startup error, not a silent no-op.
        assert!(LinkSelector::parse("div a").is_err());
        assert!(LinkSelector::parse("a:first-child").is_err());
        assert!(LinkSelector::parse("[unclosed").is_err());
        assert!(LinkSelector::parse("").is_err());
    }

    #[test]
    fn discover_links_reads_the_extract_reply() {
        let reply = json!({
            "links": [
                {"node": 1, "href": "/a", "resolved": "http://h.test/a", "text": "A"},
                {"node": 2, "href": "b", "resolved": null, "text": "B"},
                {"node": 3, "href": "/nav", "resolved": "http://h.test/nav", "text": "N"},
            ],
            "attrs": [
                {"node": 1, "tag": "a", "name": "class", "value": "next"},
                {"node": 3, "tag": "a", "name": "class", "value": "footer"},
            ]
        });
        let all = discover_links(&reply, "http://h.test/dir/page", None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].url, "http://h.test/a");
        // No `resolved`: the base resolves the relative href.
        assert_eq!(all[1].url, "http://h.test/dir/b");
        assert_eq!(all[1].text, "B");

        let sel = LinkSelector::parse(".next").unwrap();
        let picked = discover_links(&reply, "http://h.test/dir/page", Some(&sel));
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].url, "http://h.test/a");
    }

    #[test]
    fn seeds_are_registered_once_and_site_host_is_the_lineage_host() {
        let mut c = Crawler::new(cfg(1));
        assert!(c.add_seed("http://h.test/"));
        assert!(
            !c.add_seed("http://h.test/#frag"),
            "same seed, different fragment"
        );
        assert_eq!(c.stats.pages, 1);
        assert_eq!(c.stats.by_depth.get(&0), Some(&1));
    }
}
