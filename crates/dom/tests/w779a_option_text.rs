//! KYVELIX-W779A — `<option>` is a block-level box, so distinct option labels
//! are never glued together in scraped text.
//!
//! Every UA stylesheet (html.css) gives `option` `display: block` (and
//! `optgroup` the same), i.e. it generates a block-level box. The rendered-text
//! walk already treated `optgroup` as block-level but `option` fell through to
//! `Kind::Inline`, so a `<select>` whose labels are separate visible lines was
//! flattened to one word: `<option>One</option><option>Two</option>` answered
//! `"OneTwo"` instead of `"One\nTwo"`. Scraping a page with a form/dropdown
//! (prices, sizes, regions) merged the labels into text that appears nowhere on
//! the page.
//!
//! Both rendered-text entry points (`Document::innerText` and the extraction
//! `text` contract) share `inner_text.rs`, so this asserts both.

use dom::{extract_document, parse_html, Document, NativeExtractOptions};

fn body_it(doc: &Document) -> String {
    let body = doc.body().expect("body");
    doc.inner_text(body)
}

const OPTIONS: &str = "<html><body><select name=\"size\">\
     <optgroup label=\"Sizes\"><option>Small</option><option>Medium</option></optgroup>\
     <option>Large</option></select></body></html>";

#[test]
fn w779a_option_labels_are_line_separated() {
    let doc = parse_html(OPTIONS);
    let it = body_it(&doc);
    assert!(
        !it.contains("SmallMedium") && !it.contains("MediumLarge"),
        "option labels glued together: {it:?}"
    );
    assert_eq!(it, "Small\nMedium\nLarge", "block-level option/optgroup boxes");
}

#[test]
fn w779a_extraction_text_agrees_with_inner_text() {
    let doc = parse_html(OPTIONS);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");
    assert_eq!(e.text, body_it(&doc), "one rendered-text path");
    assert!(!e.text.contains("SmallMedium"), "labels glued: {:?}", e.text);
}

#[test]
fn w779a_optgroup_and_option_share_the_block_rule() {
    // Adjacent block-level boxes: the RLC run collapses to max(1) = one LF,
    // exactly like two `<div>`s.
    let doc = parse_html("<html><body><select><optgroup><option>A</option></optgroup><option>B</option></select></body></html>");
    assert_eq!(body_it(&doc), "A\nB");
}
