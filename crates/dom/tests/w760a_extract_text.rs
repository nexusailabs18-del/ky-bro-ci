//! KYVELIX-W760A — the extraction `text` is the *rendered* text.
//!
//! Regression for the last script-text leak in the extraction API: a bare
//! `Kyvelix.extract` on a script-heavy page (YouTube: one multi-hundred-KB
//! inline bundle + an empty visible body) must return the page's *visible*
//! text, never the bundle source, and every extraction entry point (default
//! options, `include_attrs`, the snapshot API, the streaming/buffered APIs and
//! `element.innerText`) must agree because they share the html "rendered text
//! collection" rules of `crates/dom/src/inner_text.rs`.
//!
//! Measured on the pinned engine before the fix (W758A §5): `Kyvelix.extract`
//! on youtube.com returned **61,145 chars of `<script>` source** with visible
//! text 0 — the same length as `document.body.textContent`. The reference
//! strings below are Chrome 131's `document.body.innerText` on the identical
//! markup (block separator rules: 2 LF for `<p>`, 1 otherwise, `<br>` = LF,
//! table cells TAB / rows LF, collapsible whitespace collapsed, `<pre>` kept).

use dom::{extract_document, extract_document_compact, parse_html, NativeExtractOptions};

/// A YouTube-like page: one inline 200 KB classic bundle + a small visible
/// body. `body.innerText` is exactly `VISIBLE`.
const VISIBLE: &str = "Visible heading\n\nVisible paragraph.";

fn script_heavy_page() -> String {
    // ~200 KB of script source (the YouTube/BBC shape: one huge inline bundle).
    let mut js = String::with_capacity(210_000);
    js.push_str("(function ytBootstrapConfig(){\n");
    let line = "var ytcfg={d:function(){return window.yt&&window.yt.config_||{}}};var a='";
    let mut i = 0usize;
    while js.len() < 200_000 {
        js.push_str(line);
        js.push_str(&format!("payload-{i}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
        js.push_str("';\n");
        i += 1;
    }
    js.push_str("})();\n");
    format!(
        "<!doctype html><html><head><title>YouTube</title>\
         <style>.yt{{display:none}}</style></head><body>\
         <h1>Visible heading</h1><p>Visible paragraph.</p>\
         <script nonce=\"abc\">{js}</script>\
         </body></html>"
    )
}

#[test]
fn w760a_script_heavy_page_default_extract_is_visible_text_only() {
    let html = script_heavy_page();
    assert!(html.len() > 200_000, "fixture must be script-heavy");
    let doc = parse_html(&html);
    let opts = NativeExtractOptions::default();
    let e = extract_document(&doc, &opts).expect("extract");

    // The default call returns only the visible text.
    assert_eq!(e.text, VISIBLE, "default extraction text is rendered text");
    assert!(!e.text.contains("ytBootstrapConfig"), "script source leaked");
    assert!(!e.text.contains("payload-"), "script source leaked");
    assert!(!e.text.contains("display:none"), "style source leaked");
    // ...and it is not dominated by the script: <0.1% of the page bytes.
    assert!(
        e.text.len() * 1000 < html.len(),
        "text ({} B) is dominated by the script-heavy page ({} B)",
        e.text.len(),
        html.len()
    );
    assert!(e.has_scripts, "the page does report its script hazard");
}

#[test]
fn w760a_default_and_include_attrs_agree_on_text() {
    let html = script_heavy_page();
    let doc = parse_html(&html);
    let bare = extract_document(&doc, &NativeExtractOptions::default()).expect("bare");
    // The CDP wire symptom: `Kyvelix.extract` (no options) vs
    // `Kyvelix.extract {include_attrs:true}` took different text paths.
    let with_attrs = extract_document(
        &doc,
        &NativeExtractOptions {
            include_attrs: true,
            collect_nodes: true,
            ..Default::default()
        },
    )
    .expect("attrs");
    let compact = extract_document_compact(&doc, &NativeExtractOptions::default()).expect("compact");
    assert_eq!(bare.text, with_attrs.text, "default vs include_attrs text");
    assert_eq!(bare.text, compact.text, "owned vs compact text");
    assert_eq!(bare.text, VISIBLE);
    // The snapshot API (the deferred/commit-time cached shape) agrees too.
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    assert_eq!(snap.text, bare.text, "snapshot vs owned text");
    assert!(!snap.text.contains("payload-"), "snapshot leaked script source");
}

#[test]
fn w760a_extraction_text_equals_inner_text() {
    // One implementation, two getters: extraction text and `innerText` must be
    // the same string for the same subtree/visibility options.
    let html = script_heavy_page();
    let doc = parse_html(&html);
    let body = doc.body().unwrap();
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(e.text, doc.inner_text(body), "extraction text == innerText");

    // `visibility:hidden` keeps its boxes (only `display:none` removes them),
    // so its block line breaks stay while its own text is skipped — the two
    // paths must agree here too (they diverged before W760A's gate fix).
    let doc = parse_html(
        "<html><body><div>a</div>\
         <p style=\"visibility:hidden\">hidden-vis <span style=\"visibility:visible\">shown</span></p>\
         <div>b</div></body></html>",
    );
    let body = doc.body().unwrap();
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(e.text, doc.inner_text(body), "hidden-visibility text == innerText");
    assert!(!e.text.contains("hidden-vis"), "visibility:hidden text leaked");
    assert!(e.text.contains("shown"), "visibility:visible override lost");
    assert!(e.text.contains('a') && e.text.contains('b'));
}

#[test]
fn w760a_rendered_rules_blocks_pre_and_tables() {
    // `<p>` = 2 LF, block = 1 LF, `<pre>` keeps its whitespace, `<div>` =
    // whitespace-collapsing single LF, `<br>` = LF, `<script>`/`<style>`/
    // `<noscript>`/`<template>` contribute nothing.
    let html = "<!doctype html><html><body>\
        <h1>Head</h1><p>Para one</p><p>Para two</p>\
        <pre>a   b\n c</pre><div>x   y</div>\
        line<br>break\
        <noscript>NOSCRIPT-SOURCE</noscript>\
        <template>TEMPLATE-SOURCE</template>\
        <style>.s{color:red}</style><script>var s=1;</script>\
        </body></html>";
    let doc = parse_html(html);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(
        e.text,
        "Head\n\nPara one\n\nPara two\n\na   b\n c\nx y\nline\nbreak",
        "rendered rules"
    );
    assert!(!e.text.contains("NOSCRIPT"), "noscript source leaked");
    assert!(!e.text.contains("TEMPLATE-SOURCE"), "template source leaked");
    assert!(!e.text.contains("color:red"), "style source leaked");
    assert!(!e.text.contains("var s=1"), "script source leaked");
    assert_eq!(e.text, doc.inner_text(doc.body().unwrap()));

    let table = "<!doctype html><html><body><table>\
        <tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr>\
        </table></body></html>";
    let doc = parse_html(table);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("table");
    assert_eq!(e.text, "a\tb\nc\td", "table cell TAB / row LF");
    assert_eq!(e.text, doc.inner_text(doc.body().unwrap()));
}

#[test]
fn w760a_option_matrix_stays_consistent() {
    let html = script_heavy_page();
    let doc = parse_html(&html);
    // normalize_whitespace collapses the rendered separators to single spaces
    // (JS `norm()` parity for scraper comparisons) and never re-adds script
    // text.
    let norm = extract_document(
        &doc,
        &NativeExtractOptions {
            normalize_whitespace: true,
            ..Default::default()
        },
    )
    .expect("norm");
    assert_eq!(norm.text, "Visible heading Visible paragraph.");
    // max_text_len truncates the rendered text on a char boundary.
    let lim = extract_document(
        &doc,
        &NativeExtractOptions {
            max_text_len: Some(7),
            ..Default::default()
        },
    )
    .expect("limit");
    assert_eq!(lim.text, "Visible");
    assert!(lim.truncated);
    // only_visible:false keeps the raw textContent-parity mode (scripts still
    // excluded — W758A) with no separators.
    let raw = extract_document(
        &doc,
        &NativeExtractOptions {
            only_visible: false,
            ..Default::default()
        },
    )
    .expect("raw");
    assert!(!raw.text.contains("payload-"), "raw mode still excludes scripts");
    assert!(raw.text.contains("Visible heading"));
}

#[test]
fn w760a_script_only_page_extracts_nothing() {
    let html = "<!doctype html><html><head><title>T</title></head><body><script>var only=1;</script></body></html>";
    let doc = parse_html(html);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(e.text, "");
    assert_eq!(e.text, doc.inner_text(doc.body().unwrap()));
}
