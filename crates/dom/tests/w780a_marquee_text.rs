//! KYVELIX-W780A — `<marquee>` is an inline-block box, so it never opens a
//! line of its own in rendered text.
//!
//! The UA stylesheet gives `marquee` `display: inline-block`, but `ua_kind` in
//! `inner_text.rs` listed it with the block-level tags, so every adjacent pair
//! was split by a line break the page does not have. Measured in Chrome 156 on
//! `<marquee>One</marquee><marquee>Two</marquee>`: innerText `"OneTwo"`; the
//! engine answered `"One\nTwo"`. A ticker/notice strip therefore arrived as
//! extra lines that no reader sees, and — the worse direction — text that the
//! page renders on one line was broken apart mid-phrase.
//!
//! Both rendered-text entry points (`Document::innerText` and the extraction
//! `text` contract) share `inner_text.rs`, so this asserts both.

use dom::{extract_document, parse_html, Document, NativeExtractOptions};

fn body_it(doc: &Document) -> String {
    let body = doc.body().expect("body");
    doc.inner_text(body)
}

const MARQUEES: &str = "<html><body><marquee>One</marquee><marquee>Two</marquee></body></html>";

#[test]
fn w780a_adjacent_marquees_stay_on_one_line() {
    let doc = parse_html(MARQUEES);
    assert_eq!(body_it(&doc), "OneTwo", "inline-block marquee boxes");
}

#[test]
fn w780a_extraction_text_agrees_with_inner_text() {
    let doc = parse_html(MARQUEES);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(e.text, body_it(&doc), "one rendered-text path");
    assert!(!e.text.contains("One\nTwo"), "marquee split: {:?}", e.text);
}

#[test]
fn w780a_marquee_between_blocks_keeps_their_breaks() {
    // The surrounding `<div>`s still supply the only line breaks.
    let doc = parse_html("<html><body><div>a</div><marquee>b</marquee><div>c</div></body></html>");
    assert_eq!(body_it(&doc), "a\nb\nc");
}
