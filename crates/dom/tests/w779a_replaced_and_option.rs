//! KYVELIX-W779A — two UA rules the native rendered-text model was missing,
//! both capturing Chrome's `innerText` and both affecting scraped text:
//!
//! * `<option>` is a block-level box, so `select.innerText` is one option per
//!   line. The pre-W779A answer glued the labels together (`"onetwothree"`),
//!   which is what a scraper saw for every filter/dropdown on a page.
//! * a *replaced* element's descendants generate no text boxes, so a
//!   `<textarea>`'s default value and a `<canvas>`/`<video>`/`<progress>`
//!   fallback text is not rendered text (Chrome answers `""` for the element
//!   itself and omits it from `body.innerText`). Before W779A a form's
//!   placeholder text showed up in the extraction snapshot as page content.
//!
//! Every expected string below was captured from Chromium 156.0.8078.129
//! (`element.innerText` on the same markup), so these are Chrome-exact
//! assertions, not snapshots of our own output.

use dom::{parse_html, Document};

fn body_it(doc: &Document) -> String {
    let body = doc.body().expect("body");
    doc.inner_text(body)
}

#[test]
fn w779a_select_options_are_one_per_line() {
    // Chrome 156: `"Filters\none\ntwo\nthree\n\ntail"` — the `<div>` gives one
    // LF, each `<option>` one, and the trailing `<p>` two.
    let doc = parse_html(
        "<html><body><div>Filters</div>\
         <select><option>one</option><option>two</option><option>three</option></select>\
         <p>tail</p></body></html>",
    );
    assert_eq!(
        body_it(&doc),
        "Filters\none\ntwo\nthree\n\ntail",
        "Chrome 156 innerText for a page with a select"
    );
    // The dropdown alone: the option line breaks are its whole text shape.
    let markup = "<html><body><select><option>one</option><option>two</option>\
                  <option>three</option></select></body></html>";
    let doc = parse_html(markup);
    let select = doc
        .get_elements_by_tag_name("select")
        .first()
        .copied()
        .expect("select");
    let it = doc.inner_text(select);
    assert_eq!(it, "one\ntwo\nthree", "Chrome 156 select.innerText");
    // The pre-W779A answer was the glued `"onetwothree"`.
    assert!(!it.contains("onetwo"));
}

#[test]
fn w779a_optgroup_label_is_not_text_and_options_keep_lines() {
    // Chrome 156: `"o1\no2"` (the `label` attribute is not text).
    let doc = parse_html(
        "<html><body><select><optgroup label='GRP'>\
         <option>o1</option><option>o2</option></optgroup></select></body></html>",
    );
    assert_eq!(body_it(&doc), "o1\no2");
}

#[test]
fn w779a_adjacent_selects_share_one_option_run() {
    // Chrome 156: `"a\nb\nc"` — the two selects are inline, so the option runs
    // are adjacent and collapse to one LF each.
    let doc = parse_html(
        "<html><body><select><option>a</option></select>\
         <select><option>b</option><option>c</option></select></body></html>",
    );
    assert_eq!(body_it(&doc), "a\nb\nc");
}

#[test]
fn w779a_textarea_default_value_is_not_rendered_text() {
    // Chrome 156: `"comment\n\nafter"`, and `textarea.innerText` is `""`.
    let doc = parse_html(
        "<html><body><div>comment</div><textarea>default text</textarea>\
         <p>after</p></body></html>",
    );
    assert_eq!(body_it(&doc), "comment\n\nafter");
    let ta = doc
        .get_elements_by_tag_name("textarea")
        .first()
        .copied()
        .expect("textarea");
    assert_eq!(doc.inner_text(ta), "", "Chrome 156 textarea.innerText");
    // ...and the extraction snapshot (the `Kyvelix.extract` text) agrees.
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    assert!(
        !snap.text.contains("default text"),
        "textarea default value leaked into extract text: {:?}",
        snap.text
    );
    assert_eq!(snap.text, "comment\n\nafter");
}

#[test]
fn w779a_replaced_fallback_content_is_not_rendered_text() {
    // Chrome 156: `"media\n\nunder"` — none of the fallback strings render.
    let doc = parse_html(
        "<html><body><div>media</div><canvas>CANVAS-FALLBACK</canvas>\
         <video>VIDEO-FALLBACK</video><progress>PROG</progress><p>under</p></body></html>",
    );
    assert_eq!(body_it(&doc), "media\n\nunder");
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    for leaked in ["CANVAS-FALLBACK", "VIDEO-FALLBACK", "PROG"] {
        assert!(
            !snap.text.contains(leaked),
            "{leaked} leaked into extract text: {:?}",
            snap.text
        );
    }
    assert_eq!(snap.text, "media\n\nunder");
}

#[test]
fn w779a_void_and_form_controls_are_still_elements_in_the_snapshot() {
    // Skipping a replaced element's *descendants* must not skip the element:
    // its `value`/`alt`/`href`-style attributes are still scraped.
    let doc = parse_html(
        "<html><body><img alt='ALT' src='a.png'><input name='q' value='v'></body></html>",
    );
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    assert_eq!(snap.text, "", "Chrome 156: no rendered text for img/input");
    let mut seen: Vec<(&str, &str)> = snap
        .attrs
        .iter()
        .map(|a| (a.name.as_str(), a.value.as_str()))
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, vec![("alt", "ALT"), ("name", "q"), ("src", "a.png"), ("value", "v")]);
}
