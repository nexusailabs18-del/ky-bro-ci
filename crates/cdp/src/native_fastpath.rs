//! KYVELIX-W431A — native extraction fast path wiring (cdp side).
//!
//! Phase 4 of the lazy-DOM-arena campaign (W421A arena → W422A native
//! extractor → W424A wrapper bridge → W428A compact/buffered variants).
//!
//! In extraction mode (`KYVELIX_EXTRACTION_MODE`), a navigation whose HTML
//! can never run page script (no `<script>`), whose visibility the native
//! extractor can resolve without the CSS cascade (no `display`/`visibility`
//! rule in any same-document sheet, no external sheet), and whose document
//! has no `<iframe>` child realms, is served by the native path:
//!
//! 1. commit keeps the Rust [`dom::Document`] (unchanged parse) and caches a
//!    [`dom::NativeExtractionCompact`] beside it (`native_extractions`);
//! 2. the eager `__kyvelix_load_document` JS shim eval — the live parse that
//!    builds `class KEl` wrapper objects / the JS DOM mirror (W419A: 4.89 MB
//!    HN, 49.99 MB 1MB, ~166 ms) — is **deferred**: the page HTML and the
//!    response metadata are staged in [`PendingDoc`];
//! 3. the first CDP request that can observe JS/DOM state
//!    (`Runtime.*` evaluate / `DOM.*` via the W349A mirror sync) **materializes**
//!    the shim on demand with the identical `__kyvelix_load_document` call, so
//!    Playwright/Puppeteer/Selenium keep seeing a normal DOM.
//!
//! `Kyvelix.extract` answers the extraction straight from the Rust arena, so a
//! scraper that does not need a JS DOM never materializes one. Escalation
//! (`has_scripts`, unresolved CSS visibility, `<iframe>`, non-HTML MIME, empty
//! body) falls back to the unchanged JS path — see
//! `dom::extract` module docs for the authoritative rule.
//!
//! No prelude change is involved (the shim's lifecycle entry points are reused
//! verbatim), so the W416A prelude artifacts stay byte-identical.

use std::sync::Arc;

use serde_json::{json, Value};

/// Opt-out env (`0/false/no/off` disables). Default ON — but only ever
/// consulted in extraction mode; full_compat never reaches this module.
pub const FASTPATH_ENV: &str = "KYVELIX_NATIVE_FASTPATH";

pub fn enabled() -> bool {
    // Read live (not cached): a test or a client can flip the switch between
    // navigations, and the read happens once per commit/extract call.
    match std::env::var(FASTPATH_ENV) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// Minimum HTML byte size for the deferred-JS-DOM trade.
///
/// Deferring trades a fixed materialization cost (the shim parse, paid on the
/// first JS/DOM request) for a cheaper commit. Measured on this engine
/// (W431A, QuickJS, textContent predicate): 12 KB eager 144 ms vs deferred
/// 209 ms (+65 ms), 20 KB eager 379 ms vs deferred 336 ms (-43 ms), 45 KB
/// eager 1.10 s vs deferred 0.94 s, 154 KB eager 2.8 s vs deferred 1.5 s.
/// 16 KiB is the crossover, so smaller pages keep the eager path (native
/// extraction is still available and just as cheap there).
pub const DEFAULT_MIN_BYTES: usize = 16 * 1024;

/// `KYVELIX_NATIVE_FASTPATH_MIN` (bytes) overrides [`DEFAULT_MIN_BYTES`];
/// `0` defers every qualifying page (test/tuning knob).
pub fn min_bytes() -> usize {
    match std::env::var("KYVELIX_NATIVE_FASTPATH_MIN") {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_MIN_BYTES),
        Err(_) => DEFAULT_MIN_BYTES,
    }
}

/// Cheap ASCII pre-scan for a `<script` start tag (case-insensitive).
///
/// Bounded false-positive risk is intentional: a `&lt;script` in a comment or
/// attribute only costs the (unchanged) JS path, never a wrong fast path. A
/// miss is impossible for a real `<script` tag.
pub fn html_may_have_scripts(html: &str) -> bool {
    let b = html.as_bytes();
    if b.len() < 7 {
        return false;
    }
    let mut i = 0;
    while i + 7 <= b.len() {
        if let Some(off) = b[i..].iter().position(|c| *c == b'<') {
            let p = i + off;
            if p + 7 <= b.len() {
                let w = &b[p..p + 7];
                if w.eq_ignore_ascii_case(b"<script") {
                    return true;
                }
            }
            i = p + 1;
        } else {
            return false;
        }
    }
    false
}

/// Same-document CSS cannot hide anything when no sheet mentions a
/// visibility-relevant property (W423A pre-scan semantics) and no external
/// sheet exists to consult. Conservative in every uncertain case.
pub fn css_can_hide(doc: &dom::Document) -> bool {
    // An external sheet we cannot read (no fetch on this path) => unresolved.
    let links = doc.query_selector_all("link").unwrap_or_default();
    if !links.is_empty() {
        for id in links {
            if let Some(node) = doc.node(id) {
                if let Some(el) = node.data.as_element() {
                    if el
                        .attrs
                        .iter()
                        .any(|a| a.name.eq_ignore_ascii_case("rel")
                            && a.value
                                .split_whitespace()
                                .any(|t| t.eq_ignore_ascii_case("stylesheet")))
                    {
                        return true;
                    }
                }
            }
        }
    }
    let mut texts: Vec<String> = Vec::new();
    for id in doc.query_selector_all("style").unwrap_or_default() {
        let mut t = String::new();
        doc.text_content_into(id, &mut t);
        if !t.is_empty() {
            texts.push(t);
        }
    }
    if texts.is_empty() {
        return false;
    }
    // KYVELIX-W468A: W467A scan — true when any sheet carries a visibility
    // rule (including matching @media), an @import (unresolved without a
    // fetch), nested CSS, or an unknown at-rule block. Conservative: any of
    // those declines the deferred fast path.
    crate::vis_index::css_may_hide(&texts)
}

/// The staged navigation an unmaterialized fast-path target materializes from.
#[derive(Debug, Clone)]
pub struct PendingDoc {
    pub html: String,
    pub url: String,
    pub last_modified: Option<String>,
    pub content_type: String,
    pub referrer_policy: String,
    pub csp: String,
    pub link_header: String,
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The exact `__kyvelix_load_document` call the eager path runs — shared so a
/// deferred materialization is byte-identical to the commit-time parse.
pub fn load_document_eval_args(
    html: &str,
    url: &str,
    last_modified: &Option<String>,
    content_type: &str,
    referrer_policy: &str,
    csp: &str,
    link_header: &str,
) -> String {
    format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document ? (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, {}, true, {}, {}, {}, {}) : '[]' }} catch (e) {{ console.error('load_document error:', e); throw e; }}",
        js_str(html),
        js_str(url),
        match last_modified {
            Some(s) => js_str(s),
            None => "null".to_string(),
        },
        js_str(content_type),
        js_str(referrer_policy),
        js_str(csp),
        js_str(link_header)
    )
}

pub fn load_document_eval(p: &PendingDoc) -> String {
    load_document_eval_args(
        &p.html,
        &p.url,
        &p.last_modified,
        &p.content_type,
        &p.referrer_policy,
        &p.csp,
        &p.link_header,
    )
}

/// Post-materialization tail: stamp the response Content-Type on the live
/// document (same shape as the W77B commit stamp) and settle `readyState`.
///
/// The deferred commit already fired the shim's DCL (`__kyvelix_dcl`), so the
/// load task it queued may never have been pumped in extraction mode; a
/// materialized document is settled to `complete` explicitly (Chrome after
/// load) so `document.readyState` reads correctly for the rest of the session.
pub fn materialize_tail_eval(content_type: &str) -> String {
    format!(
        "try {{ (function() {{ var I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null)); var d = globalThis.document; if (d) {{ if (d._isMainDoc === true && !d._contentType) d._contentType = {mime}; if (d.readyState !== 'complete') d.readyState = 'complete'; }} }})(); }} catch (_) {{}}",
        mime = js_str(content_type)
    )
}

/// Build extraction options from a CDP parameter object (W422A request schema;
/// snake_case keys, camelCase accepted for CDP ergonomics).
pub fn options_from_params(params: &Value, default_base: Option<String>) -> dom::NativeExtractOptions {
    let get = |snake: &str, camel: &str| params.get(snake).or_else(|| params.get(camel));
    let mut o = dom::NativeExtractOptions::default();
    if let Some(v) = get("include_text", "includeText").and_then(Value::as_bool) {
        o.include_text = v;
    }
    if let Some(v) = get("include_attrs", "includeAttrs").and_then(Value::as_bool) {
        o.include_attrs = v;
    }
    if let Some(v) = get("include_links", "includeLinks").and_then(Value::as_bool) {
        o.include_links = v;
    }
    if let Some(v) = get("only_visible", "onlyVisible").and_then(Value::as_bool) {
        o.only_visible = v;
    }
    if let Some(v) = get("max_text_len", "maxTextLen").and_then(Value::as_u64) {
        o.max_text_len = Some(v as usize);
    }
    if let Some(v) = get("collect_nodes", "collectNodes").and_then(Value::as_bool) {
        o.collect_nodes = v;
    }
    if let Some(v) = get("normalize_whitespace", "normalizeWhitespace").and_then(Value::as_bool) {
        o.normalize_whitespace = v;
    }
    for (snake, camel, key) in [
        ("include_selectors", "includeSelectors", 0usize),
        ("exclude_selectors", "excludeSelectors", 1usize),
    ] {
        if let Some(arr) = get(snake, camel).and_then(Value::as_array) {
            let sel: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if key == 0 {
                o.include_selectors = sel;
            } else {
                o.exclude_selectors = sel;
            }
        }
    }
    o.base_url = get("base_url", "baseUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(default_base);
    o
}

/// W422A wire shape for a compact extraction (strings borrowed from the shared
/// arena — no per-attr clone beyond the JSON node itself).
pub fn extraction_json(e: &dom::NativeExtractionCompact) -> Value {
    extraction_json_with_base(e, None)
}

/// Resolve one href exactly like `dom::Document::resolve_url_into` (absolute
/// first, then base join) for links the arena extraction left unresolved
/// because the shared `Arc<Document>` carries no base URL.
fn resolve_href(base: &str, href: &str) -> Option<String> {
    if let Ok(u) = url::Url::parse(href) {
        return Some(u.as_str().to_string());
    }
    let b = url::Url::parse(base).ok()?;
    b.join(href).ok().map(|u| u.as_str().to_string())
}

/// W422A wire shape; `base` fills `links[].resolved` for relative hrefs when
/// the extraction ran on a document without a base URL (the cdp `documents`
/// map holds immutable `Arc<dom::Document>`s).
pub fn extraction_json_with_base(e: &dom::NativeExtractionCompact, base: Option<&str>) -> Value {
    let attrs: Vec<Value> = e
        .attrs_iter()
        .map(|(node, tag, name, value)| json!({ "node": node.as_u32(), "tag": tag, "name": name, "value": value }))
        .collect();
    let links: Vec<Value> = e
        .links_iter()
        .map(|(node, href, resolved, text)| {
            let resolved = match (resolved, base) {
                (Some(r), _) => Some(r.to_string()),
                (None, Some(b)) => resolve_href(b, href),
                (None, None) => None,
            };
            json!({
                "node": node.as_u32(),
                "href": href,
                "resolved": resolved,
                "text": text,
            })
        })
        .collect();
    let nodes: Vec<Value> = e
        .nodes_iter()
        .map(|(node, tag, depth)| json!({ "node": node.as_u32(), "tag": tag, "depth": depth }))
        .collect();
    json!({
        "ok": true,
        "root": e.root.as_u32(),
        "title": e.title(),
        "text": e.text,
        "attrs": attrs,
        "links": links,
        "nodes": nodes,
        "elements_visited": e.elements_visited,
        "text_nodes": e.text_nodes,
        "hidden_nodes_skipped": e.hidden_nodes_skipped,
        "excluded_nodes_skipped": e.excluded_nodes_skipped,
        "truncated": e.truncated,
        "has_scripts": e.has_scripts,
        "has_stylesheets": e.has_stylesheets,
        "css_visibility_unresolved": e.css_visibility_unresolved,
        "metadata": {
            "url": e.metadata.url,
            "base_url": e.metadata.base_url,
            "title": e.metadata.title,
            "quirks_mode": e.metadata.quirks_mode,
            "slots": e.metadata.slots,
            "live_nodes": e.metadata.live_nodes,
        },
    })
}

/// Tag a `Kyvelix.extract` reply with whether the target's JS DOM shim is
/// still deferred (i.e. the answer came from the native arena alone).
pub fn with_deferred_flag(mut v: Value, deferred: bool) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("deferred_js_dom".to_string(), Value::Bool(deferred));
    }
    v
}

/// Extract from a parsed document with CDP parameters (native path; no JS).
pub fn extract_doc_json(
    doc: &dom::Document,
    params: &Value,
    default_base: Option<String>,
) -> Result<Value, String> {
    let opts = options_from_params(params, default_base);
    let base = opts.base_url.clone();
    let e = dom::extract_document_compact(doc, &opts).map_err(|e| e.to_string())?;
    Ok(extraction_json_with_base(&e, base.as_deref()))
}

/// Extract straight from an HTML string (`html` parameter of the Kyvelix
/// extension method and of the `__kyvelix_dom_native_extract` host fn).
pub fn extract_html_json(html: &str, params: &Value) -> Result<Value, String> {
    let opts = options_from_params(params, None);
    // parse once, set the base URL on our own document (mutable here, unlike
    // the shared per-target Arc), then extract from the arena.
    let mut doc = dom::parse_html(html);
    if let Some(base) = opts.base_url.as_deref() {
        doc.set_base_url_str(base);
    }
    let e = dom::extract_document_compact(&doc, &opts).map_err(|e| e.to_string())?;
    Ok(extraction_json(&e))
}

/// Shared `Arc` type stored per target beside `documents`.
pub type SharedExtraction = Arc<dom::NativeExtractionCompact>;

// ===========================================================================
// KYVELIX-WKA27 — TIER-0 TEXT-FIRST EXTRACTION + SUFFICIENCY GATE
// ===========================================================================
//
// The product is the text behind the HTML. Once the document is parsed into
// the Rust arena the extraction is cheap (~32 ms/MB, W422A), so it is run
// immediately at commit time (`t_first_text_ms`) with no JS world, no page
// script and no subresource fetch. A document whose server-rendered text is
// already sufficient never starts the commit/JS path at all — that path (first
// party bundles + hydration) is what costs 18.6 s on aliexpress, while tier-0
// needs milliseconds.
//
// Everything here is pure signal computation plus env configuration; the cdp
// commit path owns the decision and the skip. `KYVELIX_TEXTFIRST=0` disables
// the whole feature (no extraction, no gate, no skip) and restores the
// pre-WKA27 behaviour exactly.

/// Master kill switch. Any value except `0/false/no/off` keeps tier-0 ON.
pub const TEXTFIRST_ENV: &str = "KYVELIX_TEXTFIRST";
/// Minimum visible text characters a tier-0 extraction must carry to be
/// considered sufficient on its own (default [`DEFAULT_TIER0_MIN_CHARS`]).
pub const TIER0_MIN_CHARS_ENV: &str = "KYVELIX_TIER0_MIN_CHARS";
/// Minimum visible-text / HTML-bytes ratio (0.0–1.0). A page whose HTML is
/// almost entirely markup/JS has its content somewhere else, so its shallow
/// text is not sufficient (default [`DEFAULT_TIER0_MIN_RATIO`]).
pub const TIER0_MIN_RATIO_ENV: &str = "KYVELIX_TIER0_MIN_RATIO";
/// Escalation stop: how long the visible text must stay flat before the
/// remaining page scripts are abandoned (default [`DEFAULT_PLATEAU_MS`];
/// `0` disables the plateau stop).
pub const PLATEAU_MS_ENV: &str = "KYVELIX_TEXT_PLATEAU_MS";
/// Escalation stop floor: the plateau may only stop a page whose live text has
/// already reached this many characters (default
/// [`DEFAULT_PLATEAU_MIN_CHARS`]). Measured (WKA27): aliexpress' visible text
/// is 0 for the whole hydration and only appears at the end, so a plateau stop
/// without a floor abandoned the hydration and returned 0 chars where today's
/// JSC path returns 17,408 — the floor makes that impossible.
pub const PLATEAU_MIN_CHARS_ENV: &str = "KYVELIX_TEXT_PLATEAU_MIN_CHARS";

/// Default tier-0 sufficiency floor (chars). Empirically every static text
/// page carries far more; a shell/interstitial carries far less.
pub const DEFAULT_TIER0_MIN_CHARS: usize = 200;
/// Default tier-0 text/HTML ratio floor.
///
/// Chosen from the WKA27 measured table (same-instance tier-0 text vs the
/// post-JS text of the same document): every site whose page JS ADDS content
/// sits below it (vercel 0.004, nextjs 0.013, github 0.012–0.013) and every
/// site whose tier-0 text is already the whole text sits above it
/// (bbc 0.021, react.dev 0.032, wiki 0.050, usa.gov 0.105, HN 0.122).
/// github is byte-identical too, so it stays on today's path only by
/// forgoing a 4× speedup — never by losing payload.
pub const DEFAULT_TIER0_MIN_RATIO: f64 = 0.015;
/// Default plateau window (ms).
pub const DEFAULT_PLATEAU_MS: u64 = 300;
/// Default plateau floor (chars): the plateau stop never fires before the page
/// has produced this much visible text, so a page that hydrates late (text 0
/// until the very end) is never abandoned.
pub const DEFAULT_PLATEAU_MIN_CHARS: usize = 1000;
/// A page that carries a hydration payload but less than this much visible
/// text is the "content lives in the payload" shell shape (youtube: 0 chars,
/// `__NEXT_DATA__`/`ytInitialData` present) — tier-0 must not accept it.
pub const PAYLOAD_SHELL_MIN_CHARS: usize = 2000;

fn env_disabled(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Is tier-0 text-first extraction enabled? `KYVELIX_TEXTFIRST=0` (or
/// false/no/off) disables it; anything else, including unset, keeps it on.
pub fn textfirst_enabled() -> bool {
    match std::env::var(TEXTFIRST_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// `KYVELIX_TIER0_MIN_CHARS` (chars). Invalid/absent ⇒ the default.
pub fn tier0_min_chars() -> usize {
    match std::env::var(TIER0_MIN_CHARS_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_TIER0_MIN_CHARS),
        Err(_) => DEFAULT_TIER0_MIN_CHARS,
    }
}

/// `KYVELIX_TIER0_MIN_RATIO` (0.0–1.0, values above 1 clamp to 1). Invalid,
/// negative or non-finite ⇒ the default.
pub fn tier0_min_ratio() -> f64 {
    match std::env::var(TIER0_MIN_RATIO_ENV) {
        Ok(v) => match v.trim().parse::<f64>() {
            Ok(f) if f.is_finite() && f >= 0.0 => f.min(1.0),
            _ => DEFAULT_TIER0_MIN_RATIO,
        },
        Err(_) => DEFAULT_TIER0_MIN_RATIO,
    }
}

/// `KYVELIX_TEXT_PLATEAU_MS` (`0` disables the plateau stop).
pub fn plateau_ms() -> u64 {
    match std::env::var(PLATEAU_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_PLATEAU_MS),
        Err(_) => DEFAULT_PLATEAU_MS,
    }
}

/// `KYVELIX_TEXT_PLATEAU_MIN_CHARS`: the plateau stop's text floor (chars).
pub fn plateau_min_chars() -> usize {
    match std::env::var(PLATEAU_MIN_CHARS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_PLATEAU_MIN_CHARS),
        Err(_) => DEFAULT_PLATEAU_MIN_CHARS,
    }
}

/// Bounded ASCII-case-insensitive count of `<script` start tags in the raw
/// HTML. A cheap signal only (comments/attributes can inflate it); the gate
/// never relies on it alone.
pub fn script_count(html: &str) -> usize {
    let b = html.as_bytes();
    let mut n = 0usize;
    let mut i = 0usize;
    while i + 7 <= b.len() {
        if b[i] == b'<' && b[i..i + 7].eq_ignore_ascii_case(b"<script") {
            n += 1;
            i += 7;
        } else {
            i += 1;
        }
    }
    n
}

/// Case-insensitive ASCII substring search (no allocation: the payload scan
/// runs on every navigation and the HTML can be megabytes).
fn contains_ascii_ci(hay: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > hay.len() {
        return n.is_empty();
    }
    let first = n[0].to_ascii_lowercase();
    let mut i = 0usize;
    while i + n.len() <= hay.len() {
        if hay[i].to_ascii_lowercase() == first
            && hay[i..i + n.len()].eq_ignore_ascii_case(n)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Does the raw HTML carry a hydration/SSR JSON payload? Cheap needle scan —
/// the content of a `payload_dominant` page lives in that payload, not in the
/// visible text.
pub fn payload_hint(html: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "__next_data__",
        "self.__next_f",
        "__nuxt__",
        "window.__initial_state__",
        "application/ld+json",
        "application/json",
        "ytinitialdata",
        "window.__data",
    ];
    let b = html.as_bytes();
    NEEDLES.iter().any(|n| contains_ascii_ci(b, n))
}

/// Gate inputs, all computed from the tier-0 (pre-JS) extraction.
#[derive(Debug, Clone, Copy)]
pub struct Tier0Signals {
    /// Visible text characters the extraction found (`chars().count()`).
    pub text_len: usize,
    /// Raw HTML bytes (the ratio denominator).
    pub html_len: usize,
    /// Live arena nodes in the parsed document.
    pub nodes: usize,
    /// `elements_visited` by the extractor.
    pub elements: usize,
    /// Visible links extracted.
    pub links: usize,
    /// `<script` start tags in the raw HTML.
    pub script_count: usize,
    /// A hydration/SSR payload is present in the HTML.
    pub payload_hint: bool,
    /// `document.title` length (empty titles are an interstitial signal).
    pub title_len: usize,
}

/// Why the gate accepted or refused the tier-0 text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    /// The pre-JS text is the product: skip the commit/JS path.
    Sufficient,
    /// No visible text at all (JS shell).
    Empty,
    /// Below `KYVELIX_TIER0_MIN_CHARS`.
    ThinChars,
    /// Below `KYVELIX_TIER0_MIN_RATIO`.
    ThinRatio,
    /// Block/challenge/interstitial shape — escalate (never trust it).
    Interstitial,
    /// Hydration payload with a thin visible text.
    PayloadShell,
}

impl GateVerdict {
    /// Stable reason string for diagnostics/reports.
    pub fn reason(self) -> &'static str {
        match self {
            GateVerdict::Sufficient => "sufficient",
            GateVerdict::Empty => "empty-text",
            GateVerdict::ThinChars => "text-thin:chars",
            GateVerdict::ThinRatio => "text-thin:ratio",
            GateVerdict::Interstitial => "block-shape",
            GateVerdict::PayloadShell => "payload-dominant",
        }
    }

    pub fn sufficient(self) -> bool {
        matches!(self, GateVerdict::Sufficient)
    }
}

/// Shape-only block/gate phrases. Deliberately phrase-level: a real article
/// contains none of these in isolation, and the check is additionally bounded
/// to small, link-poor documents.
const GATE_PHRASES: &[&str] = &[
    "access denied",
    "too many requests",
    "unusual traffic",
    "verify you are human",
    "checking your browser",
    "just a moment",
    "attention required",
    "enable javascript and cookies",
    "robot check",
    "are you a robot",
    "captcha",
    "security check",
    "server busy",
    "request blocked",
    "checking if the site connection is secure",
    "press and hold",
    "click the button below",
    "continue shopping",
];

/// Is this a block/challenge/interstitial document? Only credible when the
/// page is small (`<= 600` visible chars) and essentially script-free
/// (`<= 1` script): an interstitial is by construction tiny, while a real
/// page is neither.
pub fn block_shape(text: &str, signals: &Tier0Signals) -> bool {
    if signals.text_len > 600 || signals.script_count > 1 {
        return false;
    }
    let folded = text.to_ascii_lowercase();
    GATE_PHRASES.iter().any(|p| folded.contains(p))
}

/// Compute the gate signals from an extraction.
pub fn signals_from_extraction(e: &dom::NativeExtractionCompact, html: &str) -> Tier0Signals {
    Tier0Signals {
        text_len: e.text.chars().count(),
        html_len: html.len(),
        nodes: e.metadata.live_nodes,
        elements: e.elements_visited,
        links: e.links.len(),
        script_count: script_count(html),
        payload_hint: payload_hint(html),
        title_len: e.title().chars().count(),
    }
}

/// The sufficiency gate. Order matters: an empty/thin document can never be
/// sufficient, a block shape always escalates, and a payload shell escalates
/// even when its visible text would otherwise pass `MIN_CHARS`.
pub fn tier0_gate_for_text(sig: &Tier0Signals, text: &str) -> GateVerdict {
    tier0_gate_with(sig, text, tier0_min_chars(), tier0_min_ratio())
}

/// The gate with explicit thresholds (pure; the env-configured wrapper is
/// [`tier0_gate_for_text`]). Kept separate so the decision is unit-testable
/// without mutating process-global environment.
pub fn tier0_gate_with(
    sig: &Tier0Signals,
    text: &str,
    min_chars: usize,
    min_ratio: f64,
) -> GateVerdict {
    if sig.text_len == 0 {
        return GateVerdict::Empty;
    }
    if sig.text_len < min_chars {
        return GateVerdict::ThinChars;
    }
    if block_shape(text, sig) {
        return GateVerdict::Interstitial;
    }
    // Payload shell first (more specific than the ratio): a hydrated app whose
    // content lives in `__NEXT_DATA__`/`ytInitialData` must escalate even when
    // its shallow text would pass the ratio floor.
    if sig.payload_hint && sig.text_len < PAYLOAD_SHELL_MIN_CHARS {
        return GateVerdict::PayloadShell;
    }
    let ratio = sig.text_len as f64 / sig.html_len.max(1) as f64;
    if ratio < min_ratio {
        return GateVerdict::ThinRatio;
    }
    GateVerdict::Sufficient
}

/// Per-navigation tier-0 record: what the pre-JS text was, when it was ready,
/// and what the gate decided. Published as the `Kyvelix.textFirst` event and
/// returned by `Kyvelix.textFirstStats`; the extraction reply itself is never
/// touched (it stays byte-identical).
#[derive(Debug, Clone)]
pub struct TextFirstStats {
    pub url: String,
    /// Navigation start → tier-0 extraction complete (ms, zero JS).
    pub t_first_text_ms: f64,
    pub tier0_chars: usize,
    pub html_len: usize,
    pub ratio: f64,
    pub nodes: usize,
    pub elements: usize,
    pub links: usize,
    pub scripts: usize,
    pub payload_hint: bool,
    pub title_len: usize,
    pub min_chars: usize,
    pub min_ratio: f64,
    pub reason: String,
    pub sufficient: bool,
    /// The commit/JS path was skipped entirely (no page script executed).
    pub skipped: bool,
    pub plateau_ms: u64,
    /// The plateau stop's live-text floor (chars).
    pub plateau_min_chars: usize,
    /// Escalated escalation stop counters (0 when JS was skipped).
    pub plateau_stopped: bool,
    pub plateau_peak_chars: usize,
    pub plateau_probes: u32,
}

impl TextFirstStats {
    pub fn from_signals(url: &str, sig: &Tier0Signals, verdict: GateVerdict) -> Self {
        Self {
            url: url.to_string(),
            t_first_text_ms: 0.0,
            tier0_chars: sig.text_len,
            html_len: sig.html_len,
            ratio: if sig.html_len == 0 {
                0.0
            } else {
                sig.text_len as f64 / sig.html_len as f64
            },
            nodes: sig.nodes,
            elements: sig.elements,
            links: sig.links,
            scripts: sig.script_count,
            payload_hint: sig.payload_hint,
            title_len: sig.title_len,
            min_chars: tier0_min_chars(),
            min_ratio: tier0_min_ratio(),
            reason: verdict.reason().to_string(),
            sufficient: verdict.sufficient(),
            skipped: false,
            plateau_ms: plateau_ms(),
            plateau_min_chars: plateau_min_chars(),
            plateau_stopped: false,
            plateau_peak_chars: 0,
            plateau_probes: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "t_first_text_ms": self.t_first_text_ms,
            "tier0_chars": self.tier0_chars,
            "html_len": self.html_len,
            "ratio": self.ratio,
            "nodes": self.nodes,
            "elements": self.elements,
            "links": self.links,
            "scripts": self.scripts,
            "payload_hint": self.payload_hint,
            "title_len": self.title_len,
            "min_chars": self.min_chars,
            "min_ratio": self.min_ratio,
            "reason": self.reason,
            "sufficient": self.sufficient,
            "skipped": self.skipped,
            "plateau_ms": self.plateau_ms,
            "plateau_min_chars": self.plateau_min_chars,
            "plateau_stopped": self.plateau_stopped,
            "plateau_peak_chars": self.plateau_peak_chars,
            "plateau_probes": self.plateau_probes,
        })
    }
}

// ===========================================================================
// KYVELIX-WKA32 — TEXT FROM ANYWHERE (1): same-origin <iframe> documents
// ===========================================================================
//
// WKA27 made the tier-0 extraction the product's text. It walks the MAIN
// document only, so text that lives inside an `<iframe>` never reached
// `Kyvelix.extract` — and a document that carries any `<iframe>` at all was
// excluded from the tier-0 skip ("a frame's document loads from the main
// parse's frame queue"), which means iframe pages paid the whole JS path and
// still returned no iframe text.
//
// WKA32 closes that from the Rust side, with no JS:
//   * `src` resolving to the SAME origin as the navigation (scheme+host+port)
//     is fetched once, at commit time, by the same persona-consistent client
//     the frame queue uses, and its own native extraction is appended to the
//     parent text;
//   * `srcdoc` and `data:text/html,…` frames are self-contained, so they are
//     decoded in place (no network at all);
//   * a CROSS-ORIGIN frame is never fetched here (documented product rule:
//     the engine must not issue a cross-origin subrequest just to read text),
//     and nested frames are not followed (one level, bounded).
//
// Budgets are hard: `KYVELIX_IFRAME_MAX` frames, `KYVELIX_IFRAME_MAX_BYTES`
// per frame, `KYVELIX_IFRAME_BUDGET_MS` total. A page with no same-origin
// frame does zero extra work — its tier-0 cost is unchanged.
//
// `KYVELIX_IFRAMES=0` disables the whole feature (text byte-identical to
// WKA27 for every page).

/// Master kill switch for same-origin iframe text (default ON, extraction
/// mode only — the cdp commit path is the only caller).
pub const IFRAMES_ENV: &str = "KYVELIX_IFRAMES";
/// Maximum number of same-origin frames included per document.
pub const IFRAME_MAX_ENV: &str = "KYVELIX_IFRAME_MAX";
/// Maximum response bytes read per frame document.
pub const IFRAME_MAX_BYTES_ENV: &str = "KYVELIX_IFRAME_MAX_BYTES";
/// Total wall-clock budget for all frame fetches of one navigation (ms).
pub const IFRAME_BUDGET_MS_ENV: &str = "KYVELIX_IFRAME_BUDGET_MS";
pub const DEFAULT_IFRAME_MAX: usize = 8;
pub const DEFAULT_IFRAME_MAX_BYTES: usize = 512 * 1024;
pub const DEFAULT_IFRAME_BUDGET_MS: u64 = 1200;

pub fn iframes_enabled() -> bool {
    match std::env::var(IFRAMES_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

pub fn iframe_max() -> usize {
    match std::env::var(IFRAME_MAX_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_IFRAME_MAX),
        Err(_) => DEFAULT_IFRAME_MAX,
    }
}

pub fn iframe_max_bytes() -> usize {
    match std::env::var(IFRAME_MAX_BYTES_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_IFRAME_MAX_BYTES),
        Err(_) => DEFAULT_IFRAME_MAX_BYTES,
    }
}

pub fn iframe_budget_ms() -> u64 {
    match std::env::var(IFRAME_BUDGET_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_IFRAME_BUDGET_MS),
        Err(_) => DEFAULT_IFRAME_BUDGET_MS,
    }
}

/// One `<iframe>`'s contribution to the parent text.
#[derive(Debug, Clone, Default)]
pub struct IframeText {
    /// Raw `src` attribute (or "" for `srcdoc`).
    pub src: String,
    /// Absolute URL the frame document was read from ("" when inline).
    pub resolved: String,
    /// `"srcdoc"` | `"data"` | `"http"` — how the document was obtained.
    pub kind: &'static str,
    pub same_origin: bool,
    /// The document was actually read (inline decode or fetch) this navigation.
    pub fetched: bool,
    pub status: u16,
    pub chars: usize,
    pub fetch_ms: f64,
    /// Why the frame contributed no text (None when it contributed).
    pub skipped: Option<&'static str>,
    pub text: String,
}

impl IframeText {
    /// Did this frame add text to the parent payload?
    pub fn included(&self) -> bool {
        self.skipped.is_none() && !self.text.is_empty()
    }

    /// Wire shape for `Kyvelix.extract`'s optional `iframes` object. The full
    /// text is not repeated (it is already inside `text`); a short sample is
    /// published so a caller can see *what* the frame contributed.
    pub fn to_json(&self) -> Value {
        json!({
            "src": self.src,
            "resolved": self.resolved,
            "kind": self.kind,
            "same_origin": self.same_origin,
            "fetched": self.fetched,
            "status": self.status,
            "chars": self.chars,
            "fetch_ms": self.fetch_ms,
            "included": self.included(),
            "skipped": self.skipped,
            "sample": self.text.chars().take(160).collect::<String>(),
        })
    }
}

/// The `<iframe>` specs of a document, in document order: `(src, srcdoc)`.
/// Kept here (rather than in the cdp caller) so the commit-time collector and
/// the extract-time top-up sweep read the arena the same way.
pub fn iframe_specs(doc: &dom::Document) -> Vec<(String, Option<String>)> {
    doc.query_selector_all("iframe")
        .unwrap_or_default()
        .iter()
        .filter_map(|n| doc.node(*n))
        .filter_map(|node| {
            node.data.as_element().map(|e| {
                let get = |name: &str| {
                    e.attrs
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(name))
                        .map(|a| a.value.as_str().to_string())
                };
                (get("src").unwrap_or_default(), get("srcdoc"))
            })
        })
        .collect()
}

/// Same-origin test by `(scheme, host, port)` — the only relation under which
/// this engine reads a frame document without a cross-origin subrequest.
pub fn same_origin(base: &str, other: &str) -> bool {
    fn key(u: &str) -> Option<(String, String, u16)> {
        let p = url::Url::parse(u).ok()?;
        let host = p.host_str()?.to_ascii_lowercase();
        let port = p.port_or_known_default()?;
        Some((p.scheme().to_ascii_lowercase(), host, port))
    }
    match (key(base), key(other)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Percent-decode a `data:text/html,…` URL body. `None` for any other scheme
/// or for a base64 payload (not needed by any measured page; refusing it beats
/// silently mis-decoding).
pub fn data_html(u: &str) -> Option<String> {
    let rest = u.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let meta = &rest[..comma];
    let body = &rest[comma + 1..];
    let lower = meta.to_ascii_lowercase();
    if !(lower.starts_with("text/html") || lower.starts_with("application/xhtml")) {
        return None;
    }
    if lower.contains(";base64") {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Native extraction of one frame document: `(visible text, has_scripts)`.
/// Same parser + same visibility rules as the parent (inline style, `[hidden]`,
/// `aria-hidden`), with the frame URL as the base for links/metadata.
pub fn extract_frame_text(html: &str, base: &str) -> (String, bool) {
    let mut doc = dom::parse_html(html);
    if !base.is_empty() {
        doc.set_base_url_str(base);
    }
    let opts = dom::NativeExtractOptions {
        base_url: if base.is_empty() {
            None
        } else {
            Some(base.to_string())
        },
        ..Default::default()
    };
    match dom::extract_document_compact(&doc, &opts) {
        Ok(e) => (e.text, e.has_scripts),
        Err(_) => (String::new(), false),
    }
}

/// Append every included frame's text to the parent payload, each on its own
/// line (the `\n` block separator the extractor already uses). Returns the
/// number of characters appended (frame text only, separators excluded).
pub fn merge_iframe_text(parent: &mut String, frames: &[IframeText]) -> usize {
    let mut added = 0usize;
    for f in frames {
        if !f.included() {
            continue;
        }
        if !parent.is_empty() {
            parent.push('\n');
        }
        parent.push_str(&f.text);
        added += f.chars;
    }
    added
}

/// The `iframes` summary published beside a `Kyvelix.extract` reply (only when
/// the document actually carried frames, so every frame-free fixture stays
/// byte-identical).
pub fn iframe_summary(frames: &[IframeText]) -> Value {
    let included = frames.iter().filter(|f| f.included()).count();
    let chars: usize = frames.iter().filter(|f| f.included()).map(|f| f.chars).sum();
    let fetch_ms: f64 = frames.iter().map(|f| f.fetch_ms).sum();
    json!({
        "frames": frames.len(),
        "same_origin": frames.iter().filter(|f| f.same_origin).count(),
        "included": included,
        "chars": chars,
        "fetch_ms": (fetch_ms * 100.0).round() / 100.0,
        "items": frames.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    })
}

// ===========================================================================
// KYVELIX-WKA32 — TEXT FROM ANYWHERE (2): bounded lazy reveal (OPT-IN)
// ===========================================================================
//
// Text that only appears after a scroll / "load more" is out of tier-0's
// reach by construction: tier-0 runs before any page JS. `KYVELIX_LAZY_REVEAL=1`
// opts into a bounded reveal pass on the FIRST `Kyvelix.extract` of a
// document whose JS DOM was deferred: materialize the shim (page JS runs),
// scroll to the bottom in `KYVELIX_LAZY_STEPS` steps waiting
// `KYVELIX_LAZY_STEP_WAIT_MS` between them, all inside a hard
// `KYVELIX_LAZY_MAX_MS` budget, then re-extract from the synced arena.
//
// It is OFF by default and must stay that way: it costs the whole page-JS
// path plus `steps × wait`, which is exactly what tier-0 exists to avoid.
// The measured cost/benefit is in the wave report.

pub const LAZY_REVEAL_ENV: &str = "KYVELIX_LAZY_REVEAL";
pub const LAZY_STEPS_ENV: &str = "KYVELIX_LAZY_STEPS";
pub const LAZY_MAX_MS_ENV: &str = "KYVELIX_LAZY_MAX_MS";
pub const LAZY_STEP_WAIT_MS_ENV: &str = "KYVELIX_LAZY_STEP_WAIT_MS";
pub const DEFAULT_LAZY_STEPS: usize = 6;
pub const DEFAULT_LAZY_MAX_MS: u64 = 2500;
pub const DEFAULT_LAZY_STEP_WAIT_MS: u64 = 250;

pub fn lazy_reveal_enabled() -> bool {
    match std::env::var(LAZY_REVEAL_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => false,
    }
}

pub fn lazy_steps() -> usize {
    match std::env::var(LAZY_STEPS_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_LAZY_STEPS),
        Err(_) => DEFAULT_LAZY_STEPS,
    }
}

pub fn lazy_max_ms() -> u64 {
    match std::env::var(LAZY_MAX_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_LAZY_MAX_MS),
        Err(_) => DEFAULT_LAZY_MAX_MS,
    }
}

pub fn lazy_step_wait_ms() -> u64 {
    match std::env::var(LAZY_STEP_WAIT_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_LAZY_STEP_WAIT_MS),
        Err(_) => DEFAULT_LAZY_STEP_WAIT_MS,
    }
}

/// One reveal step: scroll one viewport further down and report where the
/// document stands. Pure DOM arithmetic — it never fetches anything itself;
/// whatever the page's own observers do in response is the page's business.
pub fn lazy_scroll_eval(step: usize) -> String {
    format!(
        "(function(){{try{{\
           var d=globalThis.document;var b=d&&(d.scrollingElement||d.documentElement||d.body);\
           var ih=(globalThis.innerHeight||0)||900;var h=(b&&b.scrollHeight)||0;\
           var y=Math.min(h, Math.round(ih*{step}));\
           if(typeof globalThis.scrollTo==='function')globalThis.scrollTo(0,y);\
           try{{var I=globalThis[Symbol.for('kyvelix.internal')];if(I&&typeof I.__kyDeepFrameState==='function'){{var s=I.__kyDeepFrameState(globalThis);s=s||{{}};}}}}catch(_){{}}\
           var t=d&&d.body?String(d.body.textContent||''):'';t=t.replace(/[\\s\\u00A0]+/g,' ').trim();\
           return JSON.stringify([y|0,h|0,t.length|0]);\
         }}catch(e){{return JSON.stringify([0,0,0]);}}}})()",
        step = step
    )
}

/// Per-navigation record of an executed reveal pass.
#[derive(Debug, Clone, Default)]
pub struct LazyRevealStats {
    pub enabled: bool,
    pub ran: bool,
    pub materialized: bool,
    pub steps: usize,
    pub extra_ms: f64,
    pub chars_before: usize,
    pub chars_after: usize,
    /// Why the pass stopped early ("" when it completed its step count).
    pub stop: String,
}

impl LazyRevealStats {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "ran": self.ran,
            "materialized": self.materialized,
            "steps": self.steps,
            "extra_ms": (self.extra_ms * 100.0).round() / 100.0,
            "chars_before": self.chars_before,
            "chars_after": self.chars_after,
            "gain_chars": self.chars_after.saturating_sub(self.chars_before),
            "stop": self.stop,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hn_like() -> String {
        r#"<html><head><title>T</title><style>body{margin:0}</style></head>
           <body><div class="x" style="display:none">HIDDEN</div><p id="p">Hello
           <a href="/a">A</a></p></body></html>"#
            .to_string()
    }

    #[test]
    fn w431a_script_prescan() {
        assert!(!html_may_have_scripts(""));
        assert!(!html_may_have_scripts("<p>no scripts here</p>"));
        assert!(html_may_have_scripts("<SCRIPT>x</SCRIPT>"));
        assert!(html_may_have_scripts("<body><script src=a.js></script>"));
        assert!(!html_may_have_scripts("<p>scrip t</p>"));
    }

    #[test]
    fn w431a_css_can_hide() {
        let doc = dom::parse_html(&hn_like());
        // body{margin:0} — no display/visibility rule => cannot hide.
        assert!(!css_can_hide(&doc));
        let doc = dom::parse_html("<html><head><style>.h{display:none}</style></head><body></body></html>");
        assert!(css_can_hide(&doc));
        let doc = dom::parse_html("<html><head><link rel=stylesheet href=/a.css></head><body></body></html>");
        assert!(css_can_hide(&doc));
        let doc = dom::parse_html("<html><body><p>x</p></body></html>");
        assert!(!css_can_hide(&doc));
    }

    #[test]
    fn w431a_extraction_json_matches_native_snapshot() {
        let html = hn_like();
        let doc = dom::parse_html(&html);
        let opts = dom::NativeExtractOptions::default();
        let compact = dom::extract_document_compact(&doc, &opts).expect("compact");
        let owned = dom::extract_document(&doc, &opts).expect("owned");
        let j = extraction_json(&compact);
        assert_eq!(j["ok"], json!(true));
        assert_eq!(j["title"], json!(owned.title));
        assert_eq!(j["text"], json!(owned.text));
        assert_eq!(j["attrs"].as_array().unwrap().len(), owned.attrs.len());
        assert_eq!(j["links"].as_array().unwrap().len(), owned.links.len());
        assert_eq!(j["hidden_nodes_skipped"], json!(owned.hidden_nodes_skipped));
        for (i, a) in owned.attrs.iter().enumerate() {
            assert_eq!(j["attrs"][i]["tag"], json!(a.tag));
            assert_eq!(j["attrs"][i]["name"], json!(a.name));
            assert_eq!(j["attrs"][i]["value"], json!(a.value));
        }
        // Inline `display:none` subtree stays hidden in the extraction.
        assert!(owned.hidden_nodes_skipped >= 1);
        assert!(!owned.text.contains("HIDDEN"));
    }

    #[test]
    fn w431a_options_from_params() {
        let p = json!({
            "include_text": false,
            "includeAttrs": false,
            "max_text_len": 7,
            "collect_nodes": true,
            "normalizeWhitespace": true,
            "include_selectors": ["p"],
            "base_url": "http://h/base/"
        });
        let o = options_from_params(&p, Some("http://default/".into()));
        assert!(!o.include_text);
        assert!(!o.include_attrs);
        assert!(o.include_links);
        assert_eq!(o.max_text_len, Some(7));
        assert!(o.collect_nodes);
        assert!(o.normalize_whitespace);
        assert_eq!(o.include_selectors, vec!["p".to_string()]);
        assert_eq!(o.base_url.as_deref(), Some("http://h/base/"));
        // default base falls through when the param is absent
        let o2 = options_from_params(&json!({}), Some("http://default/".into()));
        assert_eq!(o2.base_url.as_deref(), Some("http://default/"));
    }

    #[test]
    fn w431a_load_document_eval_shape() {
        let p = PendingDoc {
            html: "<p>a\"b</p>".into(),
            url: "http://h/".into(),
            last_modified: None,
            content_type: "text/html".into(),
            referrer_policy: String::new(),
            csp: String::new(),
            link_header: String::new(),
        };
        let s = load_document_eval(&p);
        assert!(s.contains("__kyvelix_load_document("));
        assert!(s.contains(r#""<p>a\"b</p>""#));
        assert!(s.contains(", true, "));
        assert!(s.contains("null"));
        let t = materialize_tail_eval("text/html");
        assert!(t.contains("readyState"));
        assert!(t.contains("_contentType"));
    }

    /// The shared builder must reproduce the pre-W431A inline `load_code`
    /// format byte-for-byte (that is what keeps the eager path and the
    /// deferred materialization identical).
    #[test]
    fn w431a_load_document_eval_matches_legacy_format() {
        let html = "<html><body><p>q\"uote</p></body></html>";
        let url = "http://h/p?a=1";
        let last_modified: Option<String> = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
        let content_type = "text/html; charset=utf-8";
        let referrer_policy = "strict-origin-when-cross-origin";
        let csp = "default-src 'self'";
        let link_header = "</a.css>; rel=preload";
        let legacy = format!(
            "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document ? (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, {}, true, {}, {}, {}, {}) : '[]' }} catch (e) {{ console.error('load_document error:', e); throw e; }}",
            serde_json::to_string(html).unwrap_or_default(),
            serde_json::to_string(url).unwrap_or_default(),
            serde_json::to_string(&last_modified).unwrap_or_else(|_| "null".to_string()),
            serde_json::to_string(content_type).unwrap_or_else(|_| "\"text/html\"".to_string()),
            serde_json::to_string(referrer_policy).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(csp).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(link_header).unwrap_or_else(|_| "\"\"".to_string())
        );
        let shared = load_document_eval_args(
            html,
            url,
            &last_modified,
            content_type,
            referrer_policy,
            csp,
            link_header,
        );
        assert_eq!(shared, legacy);
        // `None` last-modified serializes as JS `null` in both forms.
        let none_legacy = format!(
            "try {{ x({}, {}, {}, true, {}, {}, {}, {}) : '[]' }}",
            serde_json::to_string(html).unwrap(),
            serde_json::to_string(url).unwrap(),
            serde_json::to_string(&Option::<String>::None).unwrap_or_else(|_| "null".to_string()),
            serde_json::to_string(content_type).unwrap(),
            serde_json::to_string(referrer_policy).unwrap(),
            serde_json::to_string(csp).unwrap(),
            serde_json::to_string(link_header).unwrap()
        );
        assert!(none_legacy.contains("null"));
        let p = PendingDoc {
            html: html.into(),
            url: url.into(),
            last_modified: None,
            content_type: content_type.into(),
            referrer_policy: referrer_policy.into(),
            csp: csp.into(),
            link_header: link_header.into(),
        };
        assert_eq!(load_document_eval(&p), load_document_eval_args(html, url, &None, content_type, referrer_policy, csp, link_header));
    }

    #[test]
    fn w431a_extract_html_json_parses_once() {
        let html = "<html><head><title>X</title></head><body><p>hello</p><a href=/z>z</a></body></html>";
        let j = extract_html_json(html, &json!({ "base_url": "http://h/" })).expect("ok");
        assert_eq!(j["title"], json!("X"));
        assert_eq!(j["links"][0]["resolved"], json!("http://h/z"));
        assert_eq!(j["has_scripts"], json!(false));
        let j = extract_html_json("<script>1</script>", &json!({})).expect("ok");
        assert_eq!(j["has_scripts"], json!(true));
    }

    // ---- KYVELIX-WKA27: tier-0 text-first gate ----

    fn sig(text_len: usize, html_len: usize) -> Tier0Signals {
        Tier0Signals {
            text_len,
            html_len,
            nodes: 100,
            elements: 50,
            links: 5,
            script_count: 3,
            payload_hint: false,
            title_len: 10,
        }
    }

    #[test]
    fn wka27_script_count_and_payload_hint() {
        assert_eq!(script_count("<p>no</p>"), 0);
        assert_eq!(script_count("<script></script><SCRIPT src=a></SCRIPT>"), 2);
        assert!(!payload_hint("<p>hello</p>"));
        assert!(payload_hint("<script id=\"__NEXT_DATA__\" type=\"application/json\">{}</script>"));
        assert!(payload_hint("<script type=\"APPLICATION/LD+JSON\">{}</script>"));
    }

    /// The gate must accept a real text page and refuse every shell shape.
    /// Env is read live, so the thresholds are exercised explicitly.
    #[test]
    fn wka27_gate_accepts_text_refuses_shells() {
        let saved: Vec<(String, Option<String>)> = [
            TEXTFIRST_ENV,
            TIER0_MIN_CHARS_ENV,
            TIER0_MIN_RATIO_ENV,
            PLATEAU_MS_ENV,
        ]
        .iter()
        .map(|k| (k.to_string(), std::env::var(k).ok()))
        .collect();
        std::env::remove_var(TIER0_MIN_CHARS_ENV);
        std::env::remove_var(TIER0_MIN_RATIO_ENV);
        assert_eq!(tier0_min_chars(), DEFAULT_TIER0_MIN_CHARS);
        assert!((tier0_min_ratio() - DEFAULT_TIER0_MIN_RATIO).abs() < 1e-9);
        assert_eq!(plateau_ms(), DEFAULT_PLATEAU_MS);
        assert!(textfirst_enabled());
        std::env::set_var(TEXTFIRST_ENV, "0");
        assert!(!textfirst_enabled());
        std::env::set_var(TEXTFIRST_ENV, "1");
        assert!(textfirst_enabled());

        // The gate itself is pure: exercise it with the default thresholds.
        const MC: usize = DEFAULT_TIER0_MIN_CHARS;
        const MR: f64 = DEFAULT_TIER0_MIN_RATIO;
        // A real page: 5 KB text on a 30 KB document.
        assert_eq!(
            tier0_gate_with(&sig(5000, 30_000), "real article", MC, MR),
            GateVerdict::Sufficient
        );
        // Empty / thin / low-ratio shells escalate.
        assert_eq!(tier0_gate_with(&sig(0, 30_000), "", MC, MR), GateVerdict::Empty);
        assert_eq!(
            tier0_gate_with(&sig(120, 30_000), "short", MC, MR),
            GateVerdict::ThinChars
        );
        assert_eq!(
            tier0_gate_with(&sig(400, 1_000_000), "thin in a huge document", MC, MR),
            GateVerdict::ThinRatio
        );
        // Payload shell: enough text for MIN_CHARS and a normal text/HTML
        // ratio, but a hydration payload means the content is elsewhere
        // (youtube / app shells).
        let mut p = sig(800, 8_000);
        p.payload_hint = true;
        assert_eq!(tier0_gate_with(&p, "payload", MC, MR), GateVerdict::PayloadShell);
        // Block shape: tiny, script-free, gate phrase.
        let mut b = sig(300, 4_000);
        b.script_count = 0;
        assert_eq!(
            tier0_gate_with(&b, "Access Denied - please verify you are human", MC, MR),
            GateVerdict::Interstitial
        );
        // The same phrase on a real (long, scripted) page is ordinary text.
        let mut longb = sig(300, 3_000);
        longb.script_count = 12;
        assert_eq!(tier0_gate_with(&longb, "access denied", MC, MR), GateVerdict::Sufficient);
        // An explicit floor is honoured.
        assert_eq!(
            tier0_gate_with(&sig(5000, 30_000), "x", 6000, DEFAULT_TIER0_MIN_RATIO),
            GateVerdict::ThinChars
        );

        // Env parsing (invalid values fall back to the defaults).
        std::env::set_var(TIER0_MIN_CHARS_ENV, "bogus");
        assert_eq!(tier0_min_chars(), DEFAULT_TIER0_MIN_CHARS);
        std::env::set_var(TIER0_MIN_RATIO_ENV, "-1");
        assert!((tier0_min_ratio() - DEFAULT_TIER0_MIN_RATIO).abs() < 1e-9);

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(&k, val),
                None => std::env::remove_var(&k),
            }
        }
    }

    /// The gate reads a real extraction: a text page passes, a script-only
    /// shell does not.
    #[test]
    fn wka27_signals_from_real_extraction() {
        let long_text = "word ".repeat(400);
        let html = format!(
            "<html><head><title>t</title></head><body><p>{long_text}</p><script>void 0;</script></body></html>"
        );
        let doc = dom::parse_html(&html);
        let opts = dom::NativeExtractOptions::default();
        let e = dom::extract_document_compact(&doc, &opts).expect("compact");
        let s = signals_from_extraction(&e, &html);
        assert!(s.text_len >= 1900, "text_len={}", s.text_len);
        assert_eq!(s.script_count, 1);
        assert!(!s.payload_hint);
        assert_eq!(
            tier0_gate_with(
                &s,
                &e.text,
                DEFAULT_TIER0_MIN_CHARS,
                DEFAULT_TIER0_MIN_RATIO
            ),
            GateVerdict::Sufficient
        );

        // A JS app shell: no visible text, scripts everywhere.
        let shell = "<html><body><div id=root></div><script src=a.js></script></body></html>";
        let doc = dom::parse_html(shell);
        let e = dom::extract_document_compact(&doc, &opts).expect("compact");
        let s = signals_from_extraction(&e, shell);
        assert_eq!(
            tier0_gate_with(
                &s,
                &e.text,
                DEFAULT_TIER0_MIN_CHARS,
                DEFAULT_TIER0_MIN_RATIO
            ),
            GateVerdict::Empty
        );
    }

    #[test]
    fn wka27_stats_json_shape() {
        let st = TextFirstStats::from_signals(
            "http://h/",
            &sig(5000, 30_000),
            GateVerdict::Sufficient,
        );
        let j = st.to_json();
        assert_eq!(j["tier0_chars"], json!(5000));
        assert_eq!(j["sufficient"], json!(true));
        assert_eq!(j["skipped"], json!(false));
        assert_eq!(j["reason"], json!("sufficient"));
        assert_eq!(j["min_chars"], json!(DEFAULT_TIER0_MIN_CHARS));
    }

    // ---- WKA32: same-origin iframe text ---------------------------------

    #[test]
    fn wka32_same_origin_matrix() {
        assert!(same_origin("https://a.example/x", "https://a.example/y"));
        assert!(same_origin("https://a.example/x", "https://A.EXAMPLE:443/y"));
        assert!(same_origin("http://a.example/", "http://a.example:80/"));
        // scheme / host / port differences are all cross-origin
        assert!(!same_origin("https://a.example/", "http://a.example/"));
        assert!(!same_origin("https://a.example/", "https://b.example/"));
        assert!(!same_origin("https://a.example/", "https://a.example:8443/"));
        assert!(!same_origin("https://a.example/", "https://sub.a.example/"));
        // non-http schemes and junk never compare equal
        assert!(!same_origin("https://a.example/", "about:blank"));
        assert!(!same_origin("https://a.example/", "data:text/html,hi"));
        assert!(!same_origin("", ""));
        assert!(!same_origin("not a url", "https://a.example/"));
    }

    #[test]
    fn wka32_data_url_decodes_percent_escapes() {
        let h = data_html("data:text/html,%3Cp%3EHi%20there%3C%2Fp%3E").expect("decoded");
        assert_eq!(h, "<p>Hi there</p>");
        // charset parameter in the mediatype is still text/html
        assert!(data_html("data:text/html;charset=utf-8,<p>x</p>").is_some());
        // anything else is refused, never guessed
        assert!(data_html("data:image/png,abc").is_none());
        assert!(data_html("data:text/html;base64,PGI+eDwvYj4=").is_none());
        assert!(data_html("https://a.example/").is_none());
        assert!(data_html("data:text/html").is_none());
    }

    #[test]
    fn wka32_frame_extract_respects_visibility() {
        let (text, has_scripts) = extract_frame_text(
            "<html><body><div style=\"display:none\">HIDDEN</div><p>Frame text</p>\
             <script>x()</script></body></html>",
            "https://a.example/frame.html",
        );
        assert!(text.contains("Frame text"), "got {text:?}");
        assert!(!text.contains("HIDDEN"), "hidden inline subtree leaked: {text:?}");
        assert!(has_scripts);
    }

    #[test]
    fn wka32_merge_appends_only_included_frames() {
        let mut parent = String::from("main");
        let frames = vec![
            IframeText {
                src: "/a".into(),
                resolved: "https://a.example/a".into(),
                kind: "http",
                same_origin: true,
                fetched: true,
                status: 200,
                chars: 4,
                fetch_ms: 1.0,
                skipped: None,
                text: "aaaa".into(),
            },
            IframeText {
                src: "https://x.example/".into(),
                resolved: "https://x.example/".into(),
                kind: "http",
                same_origin: false,
                fetched: false,
                status: 0,
                chars: 0,
                fetch_ms: 0.0,
                skipped: Some("cross-origin"),
                text: String::new(),
            },
        ];
        assert_eq!(merge_iframe_text(&mut parent, &frames), 4);
        assert_eq!(parent, "main\naaaa");
        // an empty parent gets no leading separator
        let mut empty = String::new();
        assert_eq!(merge_iframe_text(&mut empty, &frames), 4);
        assert_eq!(empty, "aaaa");
    }

    #[test]
    fn wka32_iframe_summary_counts() {
        let frames = vec![
            IframeText {
                chars: 10,
                text: "0123456789".into(),
                same_origin: true,
                fetched: true,
                kind: "srcdoc",
                fetch_ms: 0.5,
                ..Default::default()
            },
            IframeText {
                same_origin: false,
                skipped: Some("cross-origin"),
                ..Default::default()
            },
        ];
        let j = iframe_summary(&frames);
        assert_eq!(j["frames"], json!(2));
        assert_eq!(j["same_origin"], json!(1));
        assert_eq!(j["included"], json!(1));
        assert_eq!(j["chars"], json!(10));
        assert_eq!(j["items"][1]["skipped"], json!("cross-origin"));
        assert_eq!(j["items"][0]["sample"], json!("0123456789"));
    }

    #[test]
    fn wka32_lazy_reveal_is_off_by_default_and_scroll_is_pure() {
        // default OFF is a hard product rule: the reveal pays the whole JS path.
        assert!(!lazy_reveal_enabled());
        assert_eq!(lazy_steps(), DEFAULT_LAZY_STEPS);
        assert!(lazy_max_ms() >= DEFAULT_LAZY_STEP_WAIT_MS);
        let js = lazy_scroll_eval(3);
        assert!(js.contains("scrollTo"));
        assert!(js.contains("innerHeight"));
        assert!(js.contains("*3"));
        assert!(js.contains("kyDeepFrameState"));
        // no network surface: the step script must never reference fetch/XHR
        assert!(!js.contains("fetch("));
        assert!(!js.contains("XMLHttpRequest"));
    }

    #[test]
    fn wka32_iframe_specs_reads_src_and_srcdoc() {
        let doc = dom::parse_html(
            "<html><body><iframe src=\"/a.html\"></iframe>\
             <iframe srcdoc=\"&lt;p&gt;x&lt;/p&gt;\"></iframe>\
             <iframe></iframe><div>no</div></body></html>",
        );
        let s = iframe_specs(&doc);
        assert_eq!(s.len(), 3, "one spec per <iframe>, got {s:?}");
        assert_eq!(s[0].0, "/a.html");
        assert!(s[0].1.is_none());
        assert!(s[1].1.is_some(), "srcdoc must be read: {s:?}");
        assert_eq!(s[2].0, "");
        assert!(s[2].1.is_none());
    }

    #[test]
    fn wka32_lazy_stats_json_shape() {
        let st = LazyRevealStats {
            enabled: true,
            ran: true,
            materialized: true,
            steps: 4,
            extra_ms: 1234.567,
            chars_before: 100,
            chars_after: 400,
            stop: String::new(),
        };
        let j = st.to_json();
        assert_eq!(j["gain_chars"], json!(300));
        assert_eq!(j["extra_ms"], json!(1234.57));
        assert_eq!(j["steps"], json!(4));
    }
}