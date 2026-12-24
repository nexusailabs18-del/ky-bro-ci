//! KYVELIX-WKA21 — opt-in stylesheet **visibility plan** wiring for the
//! native extraction paths.
//!
//! WKA16 implemented the plan engine (`css::visplan`): it evaluates a page's
//! `display` / `visibility` / `content-visibility` rules against the Rust
//! arena and returns the per-element hiding decisions, with a cheap
//! `sheet_may_hide` fast path. The gap was that the `Kyvelix.extract` path
//! (`dispatch::native_extract`) never applied it — only the scrape-wire bridge
//! (`offset_bridge`) ran `vis_index::apply_payload_sheets`. This module closes
//! that gap and adds the owner-approved **opt-in** fetch gate.
//!
//! ## Flag design (owner decision, default OFF)
//!
//! Hidden-text filtering via stylesheets is **opt-in** and **default OFF**.
//! The single switch is [`FLAG_ENV`] (`KYVELIX_VIS_FETCH_CSS`, default `0`):
//!
//! * **off (default)** — nothing below runs; the extraction path is
//!   byte-identical to the pre-WKA21 engine and the W434 resource policy stays
//!   at 0 violations (no new network request of any kind);
//! * **on** — every native extraction path applies the same-document `<style>`
//!   visibility plan, and *may* fetch a bounded number of **same-origin**
//!   `<link rel=stylesheet>` files (never a cross-origin CDN) so rules that
//!   live in external sheets are honoured too.
//!
//! Bounds when on: at most [`max_sheets`] external sheets (`KYVELIX_VIS_CSS_MAX`,
//! default 2), each capped to [`MAX_SHEET_BYTES`] (256 KiB) and each fetch
//! bounded by [`FETCH_TIMEOUT_MS`] (2.5 s). The external fetch only fires when
//! the page already carries hiding-candidate rules in its same-document sheets
//! ([`may_hide`]) — a page whose inline CSS cannot hide anything is not
//! fetched for. This keeps the added latency to the pages that actually need
//! CSS.
//!
//! The plan is written into each element's inline `style` attribute
//! (`css::visplan::apply_visibility`), the encoding the existing inline-only
//! dom reader already understands. `css::visplan` never writes during
//! [`css::visplan::build`], so the selectors that produced the plan can never
//! be influenced by the declarations it applies.

use dom::Document;

/// Opt-in gate. `1/true/yes/on` enables the plan (and the bounded fetch);
/// anything else (including unset) keeps the byte-identical default.
pub const FLAG_ENV: &str = "KYVELIX_VIS_FETCH_CSS";
/// Maximum same-origin external sheets fetched per extraction when enabled.
pub const MAX_ENV: &str = "KYVELIX_VIS_CSS_MAX";
/// Default for [`MAX_ENV`].
pub const DEFAULT_MAX_SHEETS: usize = 2;
/// Hard per-sheet byte cap for a fetched external stylesheet.
pub const MAX_SHEET_BYTES: usize = 256 * 1024;
/// Wall-clock budget for a single external stylesheet fetch.
pub const FETCH_TIMEOUT_MS: u64 = 2500;
/// Diagnostic env (`KYVELIX_VIS_DEBUG=1`) — one line per applied plan.
pub const DEBUG_ENV: &str = "KYVELIX_VIS_DEBUG";

fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// The owner-approved opt-in switch. Default `false`.
pub fn enabled() -> bool {
    env_flag(FLAG_ENV)
}

/// Maximum external sheets to fetch (`KYVELIX_VIS_CSS_MAX`, default 2).
pub fn max_sheets() -> usize {
    match std::env::var(MAX_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_MAX_SHEETS),
        Err(_) => DEFAULT_MAX_SHEETS,
    }
}

/// Diagnostic switch (`KYVELIX_VIS_DEBUG=1`) — one line per applied plan and
/// per live-path fetch.
pub fn debug() -> bool {
    env_flag(DEBUG_ENV)
}

/// What the wiring needs from a document before it can build a plan.
#[derive(Debug, Default, Clone)]
pub struct VisInputs {
    /// Same-document `<style>` texts (already-resident CSS, never fetched).
    pub inline_sheets: Vec<String>,
    /// Absolute URLs of same-origin `<link rel=stylesheet>` files.
    pub same_origin_links: Vec<String>,
}

/// Same-document `<style>` texts, in document order.
pub fn inline_sheets(doc: &Document) -> Vec<String> {
    let mut out = Vec::new();
    for id in doc.query_selector_all("style").unwrap_or_default() {
        let mut t = String::new();
        doc.text_content_into(id, &mut t);
        if !t.is_empty() {
            out.push(t);
        }
    }
    out
}

fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Collect the inline sheets plus the **same-origin** external stylesheet URLs
/// (resolved against `base`, then the document `url`). Cross-origin CDN links
/// are dropped: the opt-in fetch never crosses an origin boundary.
pub fn collect(doc: &Document, base: Option<&str>) -> VisInputs {
    let inline_sheets = inline_sheets(doc);
    let mut same_origin_links = Vec::new();
    let base_url = base
        .and_then(|b| url::Url::parse(b).ok())
        .or_else(|| doc.url.clone());
    let Some(base_url) = base_url else {
        return VisInputs {
            inline_sheets,
            same_origin_links,
        };
    };
    for id in doc.query_selector_all("link").unwrap_or_default() {
        let Some(node) = doc.node(id) else { continue };
        let Some(el) = node.data.as_element() else {
            continue;
        };
        let is_sheet = el.attrs.iter().any(|a| {
            a.name.eq_ignore_ascii_case("rel")
                && a.value
                    .split_whitespace()
                    .any(|t| t.eq_ignore_ascii_case("stylesheet"))
        });
        if !is_sheet {
            continue;
        }
        let Some(href) = el
            .attrs
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("href"))
            .map(|a| a.value.as_str())
        else {
            continue;
        };
        let Ok(abs) = base_url.join(href) else { continue };
        if !matches!(abs.scheme(), "http" | "https") {
            continue;
        }
        if !same_origin(&base_url, &abs) {
            continue;
        }
        let s = abs.to_string();
        if !same_origin_links.iter().any(|u| u == &s) {
            same_origin_links.push(s);
        }
    }
    VisInputs {
        inline_sheets,
        same_origin_links,
    }
}

/// True when any of `sheets` could hide something (the `sheet_may_hide` fast
/// path). A page that fails this is never fetched for and needs no plan.
pub fn may_hide(sheets: &[String]) -> bool {
    sheets.iter().any(|s| css::visplan::sheet_may_hide(s))
}

/// Cap a fetched stylesheet to [`MAX_SHEET_BYTES`] on a UTF-8 boundary.
pub fn cap(mut css_text: String) -> String {
    if css_text.len() <= MAX_SHEET_BYTES {
        return css_text;
    }
    let mut cut = MAX_SHEET_BYTES;
    while cut > 0 && !css_text.is_char_boundary(cut) {
        cut -= 1;
    }
    css_text.truncate(cut);
    css_text
}

/// Build + apply the plan from `sheets` onto `doc`. Returns the plan stats.
/// When `sheets` cannot hide anything the fast path returns an empty plan and
/// the document is untouched.
pub fn apply_with(doc: &mut Document, sheets: &[String]) -> css::visplan::HiddenPlan {
    let opts = css::scrape::VisScanOptions::default();
    let plan = css::visplan::apply_visibility(doc, sheets, &opts);
    if env_flag(DEBUG_ENV) {
        eprintln!(
            "[WKA21] visplan fast_path={} sheets={} bytes={} rules={} hidden={} visible_override={} capped={}",
            plan.fast_path,
            plan.sheets_scanned,
            plan.bytes_scanned,
            plan.rules,
            plan.nodes.len(),
            plan.visibility_visible.len(),
            plan.capped
        );
    }
    plan
}

/// Apply only the same-document `<style>` visibility plan (no fetch). Used by
/// the synchronous `html`-string extraction path where a network fetch is not
/// available.
pub fn apply_inline_vis(doc: &mut Document) -> css::visplan::HiddenPlan {
    let sheets = inline_sheets(doc);
    if sheets.is_empty() || !may_hide(&sheets) {
        // No hiding-candidate CSS: report the fast path truthfully (nothing
        // parsed) and leave the document untouched.
        let mut plan = css::visplan::HiddenPlan::default();
        plan.fast_path = true;
        return plan;
    }
    apply_with(doc, &sheets)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML_HIDDEN: &str = r##"<html><head><style>
        .gone{display:none} .vh{visibility:hidden} .ok{color:red}
    </style></head><body>
        <p>keep me</p><div class="gone">SECRET_DISPLAY</div>
        <div class="vh">SECRET_VIS</div><div class="ok">VISIBLE_OK</div>
    </body></html>"##;

    #[test]
    fn wka21_apply_inline_vis_drops_hidden_text() {
        let mut doc = dom::parse_html(HTML_HIDDEN);
        let plan = apply_inline_vis(&mut doc);
        assert!(!plan.fast_path);
        assert!(plan.nodes.len() >= 2, "hidden={}", plan.nodes.len());
        let opts = dom::NativeExtractOptions::default();
        let ext = dom::extract_document_compact(&doc, &opts).expect("extract");
        assert!(ext.text.contains("keep me"), "{}", ext.text);
        assert!(ext.text.contains("VISIBLE_OK"), "{}", ext.text);
        assert!(!ext.text.contains("SECRET_DISPLAY"), "{}", ext.text);
        assert!(!ext.text.contains("SECRET_VIS"), "{}", ext.text);
    }

    #[test]
    fn wka21_no_hiding_css_is_fast_path_noop() {
        let mut doc =
            dom::parse_html("<html><head><style>.a{color:red}</style></head><body><p>hi</p></body></html>");
        let plan = apply_inline_vis(&mut doc);
        assert!(plan.fast_path, "no hiding declaration => fast path");
        assert!(plan.is_empty());
    }

    #[test]
    fn wka21_collect_same_origin_only() {
        let html = r##"<html><head>
            <style>.x{display:none}</style>
            <link rel="stylesheet" href="/app.css">
            <link rel="stylesheet" href="https://cdn.example.net/lib.css">
            <link rel="icon" href="/favicon.ico">
        </head><body></body></html>"##;
        let doc = dom::parse_html(html);
        let inp = collect(&doc, Some("https://site.example/page"));
        assert_eq!(inp.inline_sheets.len(), 1);
        assert_eq!(inp.same_origin_links.len(), 1, "{:?}", inp.same_origin_links);
        assert!(inp.same_origin_links[0].starts_with("https://site.example/"));
        // the CDN link must be excluded (never cross-an-origin fetch).
        assert!(!inp.same_origin_links.iter().any(|u| u.contains("cdn.example.net")));
    }

    #[test]
    fn wka21_collect_ignores_non_stylesheet_links() {
        let doc = dom::parse_html(
            r##"<html><head><link rel="icon" href="/f.ico"></head><body></body></html>"##,
        );
        let inp = collect(&doc, Some("https://site.example/"));
        assert!(inp.same_origin_links.is_empty());
    }

    #[test]
    fn wka21_may_hide_and_cap() {
        assert!(!may_hide(&[".a{color:red}".to_string()]));
        assert!(may_hide(&[".a{display:none}".to_string()]));
        let big = "a".repeat(MAX_SHEET_BYTES + 20);
        assert_eq!(cap(big).len(), MAX_SHEET_BYTES);
        let small = ".a{color:red}".to_string();
        assert_eq!(cap(small.clone()), small);
    }

    #[test]
    fn wka21_flag_parsing_and_default_off() {
        // The public gate name is fixed and defaults OFF.
        assert_eq!(FLAG_ENV, "KYVELIX_VIS_FETCH_CSS");
        // Exercise the parser on a private variable so this test can never race
        // a concurrent extraction that reads the real gate.
        let probe = "KYVELIX_WKA21_TEST_FLAG";
        std::env::remove_var(probe);
        assert!(!env_flag(probe), "unset => off");
        for on in ["1", "true", "YES", "on", " On "] {
            std::env::set_var(probe, on);
            assert!(env_flag(probe), "{on:?} should enable");
        }
        for off in ["0", "false", "no", "off", ""] {
            std::env::set_var(probe, off);
            assert!(!env_flag(probe), "{off:?} should disable");
        }
        std::env::remove_var(probe);
    }
}
