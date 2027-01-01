//! KYVELIX-W779A — `!important` on inline `white-space` / `display` in the
//! rendered-text model (`inner_text.rs`).
//!
//! The rendered-text contract (`Document::innerText` and the extraction text,
//! which share `kind_and_pre`) reads `white-space` from the element's own
//! inline `style` only. Minified pages write the flag without a space
//! (`white-space:pre!important`), and the value comparison used to run on the
//! raw declaration text, so the box was treated as `white-space: normal` and
//! the preserved run was collapsed: scraped text silently lost the line
//! structure of `<pre>`-style blocks. CSS is unambiguous here — a trailing
//! `!important` is a flag, never part of the value, and an `!important`
//! declaration beats a later normal one inside the same block — so the
//! expected strings below are the CSS-spec answer (same rule `visibility.rs`
//! already implements for `display`/`visibility`).

use dom::{parse_html, Document};

fn body_it(doc: &Document) -> String {
    let body = doc.body().expect("body");
    doc.inner_text(body)
}

#[test]
fn w779a_white_space_pre_important_preserves_whitespace() {
    // Spaced flag.
    let doc = parse_html(
        "<html><body><div style='white-space:pre !important'>a   b</div><p>x</p></body></html>",
    );
    assert_eq!(body_it(&doc), "a   b\n\nx");
    // Minified flag (no space before `!`), the shape every bundler emits.
    let doc = parse_html(
        "<html><body><div style='white-space:pre!important'>a   b</div><p>x</p></body></html>",
    );
    assert_eq!(body_it(&doc), "a   b\n\nx");
    // Case-insensitive flag, `pre-wrap` and a preserved newline.
    let doc = parse_html(
        "<html><body><div style='white-space:PRE-WRAP!IMPORTANT'>a  \n  b</div><p>x</p></body></html>",
    );
    assert_eq!(body_it(&doc), "a  \n  b\n\nx");
}

#[test]
fn w779a_important_beats_a_later_normal_declaration() {
    // `!important` wins over a later normal declaration in the same block.
    let doc = parse_html(
        "<html><body><div style='white-space:pre!important;white-space:normal'>a   b</div></body></html>",
    );
    assert_eq!(body_it(&doc), "a   b");
    // ... and a later `!important` still wins over an earlier one.
    let doc = parse_html(
        "<html><body><div style='white-space:pre!important;white-space:normal !important'>a   b</div></body></html>",
    );
    assert_eq!(body_it(&doc), "a b");
}

#[test]
fn w779a_display_none_important_prunes_the_subtree() {
    // Both spellings are `display: none`, so the subtree is not rendered.
    // (`inline_visibility` already honoured the flag for pruning; this keeps
    // the rendered-text box kind from disagreeing with it.)
    for style in ["display:none!important", "display: none !important"] {
        let html = format!(
            "<html><body><div style='{style}'><span>leak</span></div><p>seen</p></body></html>"
        );
        let doc = parse_html(&html);
        assert_eq!(body_it(&doc), "seen", "style={style}");
        let snap = doc.extraction_snapshot(doc.body().unwrap());
        assert!(
            !snap.text.contains("leak"),
            "style={style}: hidden text leaked into extract text ({:?})",
            snap.text
        );
    }
}
