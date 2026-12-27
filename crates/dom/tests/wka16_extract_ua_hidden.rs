//! KYVELIX-WKA16 — extraction-mode UA-only visibility.
//!
//! Chrome-visible-text parity for extraction (`Kyvelix.extract` `text`) drops
//! two hiding signals that need no stylesheet parse but that the W410A
//! *honeypot* answers deliberately keep:
//!
//! * `aria-hidden="true"` subtrees (decorative / duplicated mobile copies);
//! * the children of a **closed** `<details>` other than its first `<summary>`
//!   (the HTML user-agent rule).
//!
//! `inline_visibility` / `is_inline_hidden_subtree` (honeypot probes) and
//! `Document::innerText` (Chrome `innerText` parity) must be unchanged — both
//! are asserted here alongside the extraction result.

use dom::{extract_document, extract_document_compact, parse_html, NativeExtractOptions};

const HTML: &str = r##"<!doctype html><html><body>
<p>VIS_A alpha</p>
<div aria-hidden="true">ARIA_HIDDEN text</div>
<details><summary>VIS_SUMMARY open</summary><div>DETAILS_CLOSED body</div></details>
<details open><summary>VIS_SUMMARY2</summary><div>DETAILS_OPEN body</div></details>
<div hidden>HIDDEN_ATTR text</div>
<p>VIS_B bravo</p>
</body></html>"##;

fn text(html: &str) -> String {
    let doc = parse_html(html);
    let opts = NativeExtractOptions {
        base_url: None,
        ..Default::default()
    };
    extract_document_compact(&doc, &opts)
        .expect("extract")
        .text
        .to_string()
}

#[test]
fn wka16_extraction_drops_aria_hidden_and_closed_details() {
    let t = text(HTML);
    assert!(t.contains("VIS_A alpha"), "{t}");
    assert!(t.contains("VIS_B bravo"), "{t}");
    assert!(t.contains("VIS_SUMMARY open"), "summary stays: {t}");
    assert!(t.contains("DETAILS_OPEN body"), "open details stays: {t}");
    assert!(!t.contains("ARIA_HIDDEN"), "aria-hidden leaked: {t}");
    assert!(!t.contains("DETAILS_CLOSED"), "closed details leaked: {t}");
    assert!(!t.contains("HIDDEN_ATTR"), "hidden attr leaked: {t}");
}

#[test]
fn wka16_honeypot_answers_and_inner_text_are_unchanged() {
    let doc = parse_html(HTML);
    // W410A: `aria-hidden` is not rendering visibility for the probe answer.
    let aria = doc.query_selector("div[aria-hidden]").unwrap().unwrap();
    assert!(doc.inline_visibility(aria).visible, "aria-hidden must stay visible to the probe");
    assert!(
        doc.extract_ua_hidden(aria),
        "the extraction-only reader reports it"
    );
    // A closed `<details>` body is UA-hidden only for extraction.
    let body = doc
        .query_selector("details > div")
        .unwrap()
        .expect("details child");
    assert!(doc.inline_visibility(body).visible);
    // `innerText` keeps Chrome parity: aria-hidden text IS rendered.
    let inner = doc.inner_text(doc.body().expect("body"));
    assert!(inner.contains("ARIA_HIDDEN text"), "{inner}");
}

#[test]
fn wka16_pages_without_hidden_content_are_unchanged() {
    let plain = "<!doctype html><html><body><h1>T</h1><p>one two</p><div><span>three</span></div></body></html>";
    let doc = parse_html(plain);
    let opts = NativeExtractOptions::default();
    let a = extract_document_compact(&doc, &opts).expect("compact").text;
    let b = extract_document(&doc, &opts).expect("owned").text;
    assert_eq!(a, b, "compact and owned extraction agree");
    assert_eq!(a, "T\n\none two\n\nthree");
}
