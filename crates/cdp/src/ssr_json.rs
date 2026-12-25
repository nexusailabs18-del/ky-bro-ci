//! KYVELIX-W714A — SSR / hydration JSON fallback for extraction.
//!
//! WHY: a growing share of real pages ship their content as an embedded JSON
//! payload that client script turns into DOM. When the script does not (or
//! cannot) run, the document has **no visible text at all** even though the
//! full content is sitting in the HTML. W714A measured exactly this on the
//! pinned engine (`KYVELIX_EXTRACTION_MODE=1`, QuickJS):
//!
//! * `https://www.bbc.com/news` — 390,181 B response, DOM = 132 nodes, the SSR
//!   root `<div id="__next">` EMPTY, `document.title` '', `body.innerText`
//!   0 chars, `body.textContent` 95,541 chars = exactly the length of the
//!   `<script id="__NEXT_DATA__" type="application/json">` payload. (The same
//!   HTML with its `<script>` elements stripped parses to 1,327 nodes with the
//!   SSR markup intact and a correct title — so this is not a parser defect:
//!   the page's own hydration replaces the server DOM and then fails.)
//! * `https://www.youtube.com/` — 914,850 B response, 415 nodes, `ytd-app`
//!   shell with 121 chars of whitespace, `innerText` 0 chars, and the initial
//!   feed (`ytInitialData`, 15,971 chars) present only as script text.
//!
//! So the extraction contract gains a **separate** `json` field: the visible
//! `text` is never polluted (W711A block detection and every text fixture stay
//! byte-identical); a client that sees thin text can read `json.text` and still
//! get the page's content, in reading order, deduped, with the low-value
//! plumbing (urls, ids, hashes, cookies, class names) filtered out.
//!
//! Recognised payloads (all read from the Rust arena — no JS, no network):
//!
//! * `<script type="application/json">`, `application/ld+json`, `text/json`,
//!   and `id="__NEXT_DATA__"` regardless of type;
//! * inline classic scripts assigning a known hydration global:
//!   `__NEXT_DATA__`, `__NUXT__`, `__INITIAL_STATE__`, `__PRELOADED_STATE__`,
//!   `__APOLLO_STATE__`, `__INITIAL_DATA__`, `ytInitialData`,
//!   `ytInitialPlayerResponse`, `__INITIAL_PROPS__`, `preloadedState`.
//!
//! Everything is size-capped and error-tolerant: a payload that does not parse
//! is counted and skipped, never fatal.

use serde_json::{json, Value};

/// Hard caps so one hostile page cannot inflate an extraction reply.
const MAX_PAYLOADS: usize = 24;
const MAX_ITEMS: usize = 4_000;
const MAX_CHARS: usize = 24_000;
/// A string this long is content whatever its key is.
const LONG_STRING: usize = 24;
/// Below this, the visible text is "thin" and the JSON payload is the content.
pub const THIN_TEXT_CHARS: usize = 200;

/// Hydration globals that carry page data in an inline script.
const GLOBALS: &[&str] = &[
    "__NEXT_DATA__",
    "__NUXT__",
    "__INITIAL_STATE__",
    "__PRELOADED_STATE__",
    "__APOLLO_STATE__",
    "__INITIAL_DATA__",
    "__INITIAL_PROPS__",
    "ytInitialData",
    "ytInitialPlayerResponse",
    "preloadedState",
    "initialState",
];

/// Keys whose string value is content (matched case-insensitively, `_`/`-`
/// ignored, substring match).
const STRONG_KEYS: &[&str] = &[
    "title", "headline", "name", "text", "description", "summary", "subheadline",
    "standfirst", "excerpt", "snippet", "label", "caption", "body", "content",
    "alt", "alttext", "videotitle", "rich text", "richtext", "quote", "answer",
    "question", "author", "byline", "intro", "lede", "paragraph", "synopsis",
];

/// Keys whose string value is plumbing — never emitted, even when long.
const SKIP_KEYS: &[&str] = &[
    "url", "uri", "href", "src", "srcset", "image", "img", "thumbnail", "thumb",
    "icon", "logo", "avatar", "banner", "color", "colour", "css", "style",
    "class", "classname", "id", "guid", "urn", "hash", "token", "nonce", "cookie",
    "etag", "cursor", "signature", "key", "path", "domain", "origin", "referer",
    "referrer", "useragent", "mimetype", "contenttype", "encoding", "locale",
    "timezone", "datestring", "base64", "svg", "datauri", "stylesheet", "font",
    // Continuation/telemetry blobs (YouTube's payloads are full of them).
    "continuation", "clicktrackingparams", "trackingparams", "params",
    "visitordata", "serialized", "encoded", "debug", "logging", "metric",
    "impression", "servicerendertracking", "tracking", "attribution", "sharetarget",
];

#[derive(Debug, Clone)]
pub struct Payload {
    /// Where the payload came from: `script#__NEXT_DATA__`, `script[1]`, …
    pub source: String,
    /// `next-data` | `json-ld` | `json` | `global:<name>`
    pub kind: String,
    pub bytes: usize,
    pub chars: usize,
    pub items: usize,
}

#[derive(Debug, Default, Clone)]
pub struct SsrJson {
    pub payloads: Vec<Payload>,
    pub text: String,
    pub items: usize,
    pub skipped: usize,
}

impl SsrJson {
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty() || self.text.is_empty()
    }

    /// The `Kyvelix.extract` `json` member. `visible_chars` is the reply's own
    /// visible `text` length; `payload_bytes` is the raw script size, used to
    /// flag a page whose *content* only exists as an unrendered payload.
    /// KYVELIX-W758A/W760A: the visible `text` never carries script source any
    /// more (the extractor renders the html text rules), so a JSON-only page
    /// reports `text: ""` and `payload_dominant`/`text_thin` are exactly the
    /// "the content is in `json.text`" signal.
    pub fn to_json(&self, visible_chars: usize, payload_bytes: usize) -> Value {
        let dominant = payload_bytes > 0 && payload_bytes * 2 >= visible_chars;
        json!({
            "payloads": self.payloads.iter().map(|p| json!({
                "source": p.source,
                "kind": p.kind,
                "bytes": p.bytes,
                "chars": p.chars,
                "items": p.items,
            })).collect::<Vec<_>>(),
            "text": self.text.clone(),
            "chars": self.text.chars().count(),
            "items": self.items,
            "skipped": self.skipped,
            "visible_chars": visible_chars,
            "payload_bytes": payload_bytes,
            "payload_dominant": dominant,
            "text_thin": visible_chars < THIN_TEXT_CHARS || dominant,
        })
    }

    /// Total raw size of every payload that contributed text.
    pub fn payload_bytes(&self) -> usize {
        self.payloads.iter().map(|p| p.bytes).sum()
    }

    /// KYVELIX-WKA35: characters contributed by a recognised *framework*
    /// hydration payload (`__NEXT_DATA__`, `__next_f` RSC, `__NUXT__`,
    /// `__INITIAL_STATE__` family, JSON-LD). Generic `application/json` blobs
    /// (GitHub's `react-app.embeddedData`) and YouTube's renderer data are
    /// deliberately excluded, so the tier-0 sufficiency gate only trusts the
    /// frameworks whose payload *is* the server-rendered page.
    pub fn framework_content_chars(&self) -> usize {
        self.payloads
            .iter()
            .filter(|p| is_framework_kind(&p.kind))
            .map(|p| p.chars)
            .sum()
    }
}

/// KYVELIX-WKA35: is this payload kind a framework whose embedded data is the
/// page content (so a thin visible text can still be "sufficient")? Generic
/// JSON and YouTube renderer globals are intentionally not included.
fn is_framework_kind(kind: &str) -> bool {
    matches!(kind, "next-data" | "next-rsc" | "json-ld")
        || matches!(
            kind,
            "global:__NUXT__"
                | "global:__INITIAL_STATE__"
                | "global:__PRELOADED_STATE__"
                | "global:__APOLLO_STATE__"
                | "global:__INITIAL_DATA__"
                | "global:__INITIAL_PROPS__"
                | "global:preloadedState"
                | "global:initialState"
        )
}

/// Scan a parsed document for SSR/hydration JSON payloads.
pub fn from_document(doc: &dom::Document) -> SsrJson {
    let mut out = SsrJson::default();
    let Ok(scripts) = doc.query_selector_all("script") else {
        return out;
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut idx = 0usize;
    // KYVELIX-WKA35: Next.js App Router streams its RSC payload as
    // `self.__next_f.push([1,"…"])` across MANY <script> elements, so the
    // chunks are accumulated here and parsed once after the scan.
    let mut rsc_buf = String::new();
    for id in scripts {
        if out.payloads.len() >= MAX_PAYLOADS {
            break;
        }
        let Some(node) = doc.node(id) else { continue };
        if node.tag_name().map(|t| !t.eq_ignore_ascii_case("script")).unwrap_or(true) {
            continue;
        }
        // An external script's text is empty; `src` payloads are not shipped
        // data, so skip them without paying for the text.
        if node.get_attr("src").map(|s| !s.trim().is_empty()).unwrap_or(false) {
            continue;
        }
        let ty = node.get_attr("type").unwrap_or("").trim().to_ascii_lowercase();
        let essence = ty.split(';').next().unwrap_or("").trim().to_string();
        let el_id = node.get_attr("id").unwrap_or("").trim().to_string();
        let text = doc.text_content(id);
        if text.trim().is_empty() {
            continue;
        }
        idx += 1;
        let label = if !el_id.is_empty() {
            format!("script#{}", el_id)
        } else {
            format!("script[{}]", idx)
        };
        // 1) A JSON data-block script.
        let is_json_block = matches!(
            essence.as_str(),
            "application/json" | "application/ld+json" | "text/json" | "application/x-json"
        ) || el_id == "__NEXT_DATA__";
        if is_json_block {
            let kind = if el_id == "__NEXT_DATA__" {
                "next-data"
            } else if essence == "application/ld+json" {
                "json-ld"
            } else {
                "json"
            };
            if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
                collect(&mut out, &mut seen, &label, kind, text.len(), &v);
            } else {
                out.skipped += 1;
            }
            continue;
        }
        if essence == "module" {
            continue;
        }
        // 3) Next.js App Router RSC streaming payload. Chunks are split across
        //    scripts; accumulate and parse once at the end.
        if text.contains("self.__next_f.push(") {
            collect_rsc_chunks(&text, &mut rsc_buf);
            continue;
        }
        // 2) An inline classic script assigning a hydration global.
        for g in GLOBALS {
            let Some(pos) = find_assignment(&text, g) else { continue };
            let Some(start) = text[pos..]
                .find(|c: char| c == '{' || c == '[')
                .map(|p| pos + p)
            else {
                continue;
            };
            let Some(end) = scan_json_value(&text, start) else { continue };
            let slice = &text[start..end];
            if let Ok(v) = serde_json::from_str::<Value>(slice) {
                collect(&mut out, &mut seen, &label, &format!("global:{}", g), text.len(), &v);
                break;
            } else {
                out.skipped += 1;
            }
        }
    }
    if !rsc_buf.is_empty() {
        parse_rsc(&mut out, &mut seen, &rsc_buf);
    }
    out
}

/// Same scan over a detached HTML string (`Kyvelix.extract { html }`).
pub fn from_html(html: &str) -> SsrJson {
    let doc = dom::parse_html(html);
    from_document(&doc)
}

// ---------------------------------------------------------------------------
// KYVELIX-WKA35 — Next.js App Router RSC streaming payload (`self.__next_f`)
// ---------------------------------------------------------------------------
//
// App-Router pages stream their flight payload as a run of
//   self.__next_f.push([1,"<chunk>"])
// The chunks concatenate to a newline-delimited wire format `<hexid>:<json>`
// where a JSON value is a React element `["$", type, key, props]`, a props
// object, an array of children, or a scalar. Text children live under a
// `children` key (string or array). This is the payload that carries the page
// content of nextjs.org / vercel.com, which the visible SSR text omits.

/// Accumulate every `self.__next_f.push([1,"…"])` string literal in one script.
fn collect_rsc_chunks(script: &str, buf: &mut String) {
    const MARK: &str = "self.__next_f.push(";
    let mut from = 0usize;
    while let Some(rel) = script[from..].find(MARK) {
        let at = from + rel + MARK.len();
        from = at;
        let rest = &script[at..];
        let Some(q) = rest.find('"') else { break };
        // Between `push(` and the string there may only be `[1,` + whitespace.
        if rest[..q]
            .chars()
            .any(|c| c != '[' && c != '1' && c != ',' && !c.is_whitespace())
        {
            continue;
        }
        let bytes = rest.as_bytes();
        let mut i = q + 1;
        let mut closed = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => {
                    closed = true;
                    break;
                }
                _ => i += 1,
            }
        }
        if !closed {
            break;
        }
        let lit = &rest[q..=i];
        if let Ok(s) = serde_json::from_str::<String>(lit) {
            buf.push_str(&s);
        }
        from = at + i + 1;
    }
}

/// Parse the accumulated RSC wire format and append its content strings.
fn parse_rsc(out: &mut SsrJson, seen: &mut std::collections::HashSet<String>, buf: &str) {
    let before_items = out.items;
    let before_len = out.text.len();
    let mut parts: Vec<String> = Vec::new();
    for line in buf.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else { continue };
        let id = &line[..colon];
        // Row id is a hex number (`1`, `a`, `1f`, …). `I[...]`/`$…` rows have
        // no colon and are skipped by the find above.
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let val = &line[colon + 1..];
        if !(val.starts_with('[') || val.starts_with('{')) {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(val) {
            walk_rsc(&v, "", false, seen, &mut parts);
        }
    }
    for p in parts {
        if out.items >= MAX_ITEMS || out.text.len() >= MAX_CHARS {
            break;
        }
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        out.text.push_str(&p);
        out.items += 1;
    }
    let added = out.items.saturating_sub(before_items);
    if added > 0 {
        out.payloads.push(Payload {
            source: "next-rsc".to_string(),
            kind: "next-rsc".to_string(),
            bytes: buf.len(),
            chars: out.text.len().saturating_sub(before_len),
            items: added,
        });
    }
}

/// Depth-first walk of an RSC value collecting content strings. React elements
/// (`["$", type, key, props]`) contribute through their props; text children
/// live under `children`; other props contribute only when their key is a
/// content key.
fn walk_rsc(
    v: &Value,
    key: &str,
    under_children: bool,
    seen: &mut std::collections::HashSet<String>,
    parts: &mut Vec<String>,
) {
    match v {
        Value::String(s) => {
            if under_children || is_content_key(key) {
                if let Some(t) = keep_rsc_string(s, key, under_children) {
                    if seen.insert(t.clone()) {
                        parts.push(t);
                    }
                }
            }
        }
        Value::Array(arr) => {
            if arr.first().and_then(Value::as_str) == Some("$") {
                // React element: props are the 4th element.
                if let Some(props) = arr.get(3) {
                    walk_rsc(props, "props", false, seen, parts);
                }
            } else {
                for x in arr {
                    walk_rsc(x, key, under_children, seen, parts);
                }
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                walk_rsc(val, k, k == "children", seen, parts);
            }
        }
        _ => {}
    }
}

/// Is `key` a content-bearing property name? Matches the same strong-key set as
/// the JSON walker, but as a prefix/suffix test on the normalised key.
fn is_content_key(key: &str) -> bool {
    let nk = norm_key(key);
    if nk.is_empty() {
        return false;
    }
    STRONG_KEYS
        .iter()
        .any(|k| nk == *k || nk.ends_with(*k) || nk.starts_with(*k))
}

/// Structural words that are never page text even when they look like prose.
const RSC_STRUCTURAL: &[&str] = &[
    "children", "components", "utils", "precomputed", "props", "segment", "home",
    "layout", "template", "page", "loading", "error", "notfound",
];

/// Boilerplate error-boundary phrases that a payload may embed.
const RSC_BOILER: &[&str] = &["could not be found", "page not found", "404 not found"];

/// Keep a content string from an RSC value. Applies the JSON masks plus
/// RSC-specific rejection (code, CSS, meta, paths, segment names) and, for a
/// text node under `children`, accepts short prose that `keep_string`'s length
/// floor would otherwise drop.
fn keep_rsc_string(s: &str, key: &str, force: bool) -> Option<String> {
    let folded = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() {
        return None;
    }
    let low = folded.to_ascii_lowercase();
    if RSC_BOILER.iter().any(|b| low.contains(b)) {
        return None;
    }
    if low.starts_with("next.") || low.contains("size-adjust") {
        return None;
    }
    let structural = RSC_STRUCTURAL.iter().any(|w| low == *w);
    if structural {
        return None;
    }
    if folded.starts_with('/')
        || folded.starts_with('#')
        || folded.starts_with('$')
    {
        return None;
    }
    if folded.contains('{')
        || folded.contains('}')
        || folded.contains("=>")
        || folded.contains("function(")
        || folded.contains("window.")
        || folded.contains("document.")
        || folded.contains("localStorage")
        || folded.contains("CSS.")
        || folded.contains("const ")
        || folded.contains("return ")
    {
        return None;
    }
    if folded.contains('=') && !folded.contains(' ') {
        return None;
    }
    if let Some(t) = keep_string(&folded, key) {
        return Some(t);
    }
    // A short text node under `children` (`Docs`, `Evals`, …): keep it when it
    // is genuinely prose. The length floor is skipped only in this position.
    if force {
        let letters = folded.chars().filter(|c| c.is_alphabetic()).count();
        if letters >= 2 && (folded.contains(' ') || folded.chars().count() >= 4) {
            return Some(folded);
        }
    }
    None
}

/// Locate `global` used as an assignment target (not a bare mention):
/// `__NEXT_DATA__ = …`, `window.__INITIAL_STATE__ = …`, `var ytInitialData=…`.
fn find_assignment(text: &str, global: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(global) {
        let at = from + rel;
        from = at + global.len();
        // Reject a longer identifier that merely ends with the name
        // (`x__NEXT_DATA__` / `myInitialState`); a `.` before it is fine
        // (`window.__INITIAL_STATE__`).
        if at > 0 {
            let prev = bytes[at - 1] as char;
            if (prev.is_ascii_alphanumeric() || prev == '_' || prev == '$') && prev != '.' {
                continue;
            }
        }
        if let Some(next) = bytes.get(at + global.len()) {
            let n = *next as char;
            if n.is_ascii_alphanumeric() || n == '_' || n == '$' {
                continue;
            }
        }
        // Must be followed by `=` (not `==` and not a property read).
        let rest = &text[at + global.len()..];
        let trimmed = rest.trim_start();
        if trimmed.starts_with('=') && !trimmed.starts_with("==") {
            return Some(at + global.len() + (rest.len() - trimmed.len()));
        }
    }
    None
}

/// String-aware brace/bracket matcher: returns the exclusive end index of the
/// JSON value starting at `start` (`{` or `[`).
fn scan_json_value(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let open = *bytes.get(start)? as char;
    let close = if open == '{' { '}' } else { ']' };
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    let ch = c as char;
                    // A `{…]` mismatch means we are not looking at JSON.
                    if ch == close {
                        return Some(i + 1);
                    }
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn collect(
    out: &mut SsrJson,
    seen: &mut std::collections::HashSet<String>,
    source: &str,
    kind: &str,
    bytes: usize,
    v: &Value,
) {
    let before_items = out.items;
    let before_len = out.text.len();
    let mut parts: Vec<String> = Vec::new();
    walk(v, "", seen, &mut parts);
    for p in parts {
        if out.items >= MAX_ITEMS || out.text.len() >= MAX_CHARS {
            break;
        }
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        out.text.push_str(&p);
        out.items += 1;
    }
    out.payloads.push(Payload {
        source: source.to_string(),
        kind: kind.to_string(),
        bytes,
        chars: out.text.len().saturating_sub(before_len),
        items: out.items.saturating_sub(before_items),
    });
}

/// Depth-first walk in document order, keeping content-looking strings.
fn walk(v: &Value, key: &str, seen: &mut std::collections::HashSet<String>, parts: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                walk(val, k, seen, parts);
            }
        }
        Value::Array(arr) => {
            for val in arr {
                walk(val, key, seen, parts);
            }
        }
        Value::String(s) => {
            if let Some(t) = keep_string(s, key) {
                if seen.insert(t.clone()) {
                    parts.push(t);
                }
            }
        }
        _ => {}
    }
}

fn norm_key(k: &str) -> String {
    k.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn keep_string(s: &str, key: &str) -> Option<String> {
    let folded: String = {
        let mut o = String::with_capacity(s.len());
        let mut sp = false;
        for ch in s.chars() {
            if ch.is_whitespace() {
                if !sp && !o.is_empty() {
                    o.push(' ');
                }
                sp = true;
            } else {
                o.push(ch);
                sp = false;
            }
        }
        let t = o.trim();
        t.to_string()
    };
    if folded.chars().count() < 3 {
        return None;
    }
    let nk = norm_key(key);
    if !nk.is_empty() && SKIP_KEYS.iter().any(|k| nk.contains(k)) {
        return None;
    }
    let strong = !nk.is_empty() && STRONG_KEYS.iter().any(|k| nk.contains(k));
    if !strong && folded.chars().count() < LONG_STRING {
        return None;
    }
    // Plumbing masks: urls, hex/base64 blobs, css/class soup, JSON fragments.
    if folded.starts_with("http://") || folded.starts_with("https://") || folded.starts_with("//") {
        return None;
    }
    if folded.starts_with('{') || folded.starts_with('[') || folded.starts_with("data:") {
        return None;
    }
    if folded.len() >= 16 && folded.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    // A GUID/UUID fragment (`1be257ac-0987-4396-89dc`): hex digits and dashes
    // only. Not prose, so never content.
    if folded.len() >= 16 && folded.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    // A SCREAMING_SNAKE_CASE constant (`FEED_NUDGE_CONTENTS_LOCATION_UNKNOWN`):
    // an enum name from the page's data model, not content.
    if folded.len() >= 12
        && !folded.contains(' ')
        && folded
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    // An opaque id/token: one unbroken token that mixes upper + lower case with
    // digits (`CBUQoogMIhMIjd-2tN_pmAMVYGrrCB2p2AGw`). Prose of that length has
    // spaces.
    if folded.len() >= 16 && !folded.contains(' ') {
        let has_upper = folded.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = folded.chars().any(|c| c.is_ascii_lowercase());
        let has_digit = folded.chars().any(|c| c.is_ascii_digit());
        if has_digit && (has_upper || has_lower) && folded.len() * 3 >= 48 {
            return None;
        }
    }
    if folded.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == ':' || c == '+' || c == ' ') {
        return None;
    }
    // Long unbroken token: a base64/hash/key, not prose.
    let longest_word = folded.split_whitespace().map(|w| w.chars().count()).max().unwrap_or(0);
    if folded.chars().count() >= 40 && longest_word * 4 >= folded.chars().count() * 3 {
        return None;
    }
    Some(folded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_data_page() -> String {
        let payload = json!({
            "props": {
                "pageProps": {
                    "state": {
                        "serverEnv": "live",
                        "correlationId": "1be257ac-0987-4396-89dc-fc5594dcb0f6",
                        "flagPoles": {"ngas": {"urn": "urn:pubpipe:gnflagpoles:ngas", "Guid":
                            "e229d810-0dcd-45f0-a61b-ff6a4178aff7"}},
                        "pageData": {
                            "title": "BBC News - Breaking news, video and the latest top stories",
                            "description": "Visit BBC News for the latest news, breaking news, video, audio and analysis.",
                            "items": [
                                {"headline": "Middle East talks resume in Cairo",
                                 "summary": "Negotiators returned to the table after a week of strikes.",
                                 "url": "https://www.bbc.com/news/articles/abc123",
                                 "id": "abc123"},
                                {"headline": "Storm warning issued for northern coast",
                                 "summary": "Forecasters warn of 80mph gusts overnight."}
                            ]
                        }
                    }
                }
            }
        });
        format!(
            r#"<html><head><title></title></head><body><div id="__next"></div>
<script id="__NEXT_DATA__" type="application/json">{}</script></body></html>"#,
            payload
        )
    }

    #[test]
    fn w714a_next_data_is_extracted_as_structured_text() {
        let j = from_html(&next_data_page());
        assert!(!j.is_empty(), "next-data payload must be found");
        assert_eq!(j.payloads.len(), 1);
        assert_eq!(j.payloads[0].kind, "next-data");
        assert!(j.text.contains("Middle East talks resume in Cairo"), "{}", j.text);
        assert!(j.text.contains("Storm warning issued for northern coast"));
        assert!(j.text.contains("Negotiators returned to the table"));
        // Plumbing is filtered: no urls / ids / urn / guid.
        assert!(!j.text.contains("bbc.com/news/articles"), "{}", j.text);
        assert!(!j.text.contains("urn:pubpipe"), "{}", j.text);
        assert!(!j.text.contains("e229d810"), "{}", j.text);
        // Order is document order.
        let a = j.text.find("Middle East talks").unwrap();
        let b = j.text.find("Storm warning").unwrap();
        assert!(a < b);
    }

    #[test]
    fn w714a_json_block_types_and_ldjson() {
        let html = r#"<html><body>
            <script type="application/ld+json">{"@type":"NewsArticle","headline":"Ld headline here","url":"https://x/y"}</script>
            <script type="application/json">{"items":[{"name":"Generic json name value"}]}</script>
        </body></html>"#;
        let j = from_html(html);
        assert_eq!(j.payloads.len(), 2);
        assert_eq!(j.payloads[0].kind, "json-ld");
        assert!(j.text.contains("Ld headline here"));
        assert!(j.text.contains("Generic json name value"));
        assert!(!j.text.contains("https://x/y"));
    }

    #[test]
    fn w714a_youtube_style_global_assignment() {
        let html = r#"<html><body><ytd-app></ytd-app>
<script>var ytInitialData = {"contents":{"twoColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":
{"title":"Home","content":{"richGridRenderer":{"contents":[{"richItemRenderer":{"content":
{"videoRenderer":{"videoId":"dQw4w9WgXcQ","title":{"runs":[{"text":"A very interesting video title"}]},
"longBylineText":{"runs":[{"text":"Some Channel"}]},"thumbnail":{"thumbnails":[{"url":"https://i.ytimg.com/x.jpg"}]}}}}}]}}}}]}}};</script>
<script>window.__INITIAL_STATE__ = {"locale":"en","feed":[{"title":"Second payload title here"}]};</script>
</body></html>"#;
        let j = from_html(html);
        assert!(j.payloads.iter().any(|p| p.kind == "global:ytInitialData"), "{:?}", j.payloads);
        assert!(j.text.contains("A very interesting video title"), "{}", j.text);
        assert!(j.text.contains("Second payload title here"));
        assert!(!j.text.contains("dQw4w9WgXcQ"), "{}", j.text);
        assert!(!j.text.contains("i.ytimg.com"), "{}", j.text);
    }

    #[test]
    fn w714a_malformed_and_absent_payloads_are_not_fatal() {
        let html = r#"<html><body><p>Real visible text here</p>
            <script id="__NEXT_DATA__" type="application/json">{not json</script>
            <script>var __NUXT__ = {"a":1,};</script>
            <script src="https://cdn.example/app.js"></script>
        </body></html>"#;
        let j = from_html(html);
        assert!(j.payloads.is_empty());
        assert!(j.is_empty());
        assert!(j.skipped >= 1);
        assert!(!html.contains("no-such-thing"));
    }

    #[test]
    fn w714a_normal_page_has_no_json_field() {
        let html = r#"<html><head><title>Hacker News</title></head>
            <body><center><table><tr class="athing"><td><a href="/x">A story</a></td></tr></table></center>
            <script>window.__kyX = 1;</script></body></html>"#;
        let j = from_html(html);
        assert!(j.is_empty(), "{:?}", j.payloads);
    }

    #[test]
    fn w714a_caps_and_dedup() {
        let mut items = Vec::new();
        for i in 0..500 {
            items.push(json!({"headline": format!("Headline number {} with enough text", i % 50)}));
        }
        let payload = json!({"pageData": {"items": items}});
        let html = format!(
            r#"<html><body><script type="application/json">{}</script></body></html>"#,
            payload
        );
        let j = from_html(&html);
        assert!(!j.is_empty());
        // 50 distinct headlines, not 500 (dedup), and the caps hold.
        assert!(j.items <= 60, "items={}", j.items);
        assert!(j.text.chars().count() <= MAX_CHARS);
    }

    #[test]
    fn w714a_assignment_lookalikes_are_rejected() {
        assert!(find_assignment("var ytInitialData = {}", "ytInitialData").is_some());
        assert!(find_assignment("window.__INITIAL_STATE__={}", "__INITIAL_STATE__").is_some());
        assert!(find_assignment("if (a__NEXT_DATA__ == 1) {}", "__NEXT_DATA__").is_none());
        assert!(find_assignment("x.myInitialState = 1", "initialState").is_none());
        assert!(find_assignment("read(__NUXT__)", "__NUXT__").is_none());
    }

    #[test]
    fn w714a_scan_json_value_matches_braces() {
        let s = r#"= {"a":{"b":"}"},"c":[1,2,{"d":"x"}]};"#;
        let start = s.find('{').unwrap();
        let end = scan_json_value(s, start).unwrap();
        assert_eq!(&s[start..end], r#"{"a":{"b":"}"},"c":[1,2,{"d":"x"}]}"#);
        assert!(scan_json_value(r#"{"a":1]"#, 0).is_none());
        assert!(scan_json_value(r#"{"a":1"#, 0).is_none());
    }

    #[test]
    fn w714a_keep_string_mask() {
        assert!(keep_string("https://example.com/x", "title").is_none());
        assert!(keep_string("d41d8cd98f00b204e9800998ecf8427e", "x").is_none());
        assert!(keep_string("1be257ac-0987-4396-89dc", "x").is_none());
        assert!(keep_string("A perfectly ordinary headline", "x").is_some());
        assert!(keep_string("short", "headline").is_some());
        assert!(keep_string("short", "id").is_none());
        assert_eq!(keep_string("  a   b  ", "text").unwrap(), "a b");
    }

    #[test]
    fn w714a_thin_text_flag() {
        let j = from_html(&next_data_page());
        let pb = j.payload_bytes();
        let v = j.to_json(0, pb);
        assert_eq!(v["text_thin"], json!(true));
        assert_eq!(v["payload_dominant"], json!(true));
        assert!(pb > 0);
        assert!(v["chars"].as_u64().unwrap() > 0);
        assert_eq!(v["payloads"][0]["kind"], json!("next-data"));
    }

    /// KYVELIX-WKA35: the App-Router RSC payload (`self.__next_f.push`) is
    /// parsed and its `children` text is extracted.
    #[test]
    fn wka35_next_rsc_payload_is_extracted() {
        let rsc = concat!(
            "1:\"$Sreact.fragment\"\n",
            "2:[\"$\",\"h1\",null,{\"children\":\"The React Framework for the Web\"}]\n",
            "3:[\"$\",\"p\",null,{\"children\":\"Built-in Optimizations\"}]\n",
            "4:[\"$\",\"div\",null,{\"className\":\"x\",\"children\":[\"$\",\"span\",null,{\"children\":\"Dynamic HTML Streaming\"}]}]\n"
        );
        let lit = serde_json::to_string(rsc).unwrap();
        let html = format!(
            r#"<html><body><div id="__next"></div>
<script>self.__next_f.push([1,{}])</script></body></html>"#,
            lit
        );
        let j = from_html(&html);
        assert!(
            j.payloads.iter().any(|p| p.kind == "next-rsc"),
            "{:?}",
            j.payloads
        );
        assert!(j.text.contains("The React Framework for the Web"), "{}", j.text);
        assert!(j.text.contains("Built-in Optimizations"), "{}", j.text);
        assert!(j.text.contains("Dynamic HTML Streaming"), "{}", j.text);
        // The class name is plumbing, never content.
        assert!(!j.text.contains("\"x\""), "{}", j.text);
        assert!(j.framework_content_chars() > 0);
    }

    /// KYVELIX-WKA35: a generic `application/json` blob (GitHub's embedded
    /// data) and a JSON-only page are NOT framework content, so the tier-0
    /// gate can never be satisfied by them.
    #[test]
    fn wka35_generic_json_is_not_framework_content() {
        let html = r#"<html><body>
<script type="application/json" data-target="react-app.embeddedData">
{"payload":{"items":[{"name":"Some long enough content string here"}]}}
</script></body></html>"#;
        let j = from_html(html);
        assert!(j.payloads.iter().all(|p| p.kind != "next-rsc"));
        assert_eq!(j.framework_content_chars(), 0, "{:?}", j.payloads);
        // A JSON-LD block IS framework content (SEO schema is page data).
        let ld = r#"<html><body><script type="application/ld+json">
{"@type":"NewsArticle","headline":"A real article headline for the page","url":"https://x/y"}</script></body></html>"#;
        let j2 = from_html(ld);
        assert!(j2.framework_content_chars() > 0, "{:?}", j2.payloads);
    }
}
