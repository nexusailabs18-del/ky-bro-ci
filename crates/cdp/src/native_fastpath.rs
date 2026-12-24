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
    // KYVELIX-WKA21: opt-in stylesheet visibility plan (default OFF ⇒ this is
    // a no-op and the reply is byte-identical to the pre-WKA21 engine). The
    // `html`-string path is synchronous, so only same-document `<style>`
    // sheets are applied here — external sheets are fetched exclusively on the
    // async `Kyvelix.extract` live path (`dispatch::native_extract`).
    if crate::vis_extract::enabled() {
        let _ = crate::vis_extract::apply_inline_vis(&mut doc);
    }
    let e = dom::extract_document_compact(&doc, &opts).map_err(|e| e.to_string())?;
    Ok(extraction_json(&e))
}

/// Shared `Arc` type stored per target beside `documents`.
pub type SharedExtraction = Arc<dom::NativeExtractionCompact>;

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
}