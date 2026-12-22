//! KYVELIX-W192A: dom-crate ownership boundary for the WPT `html/dom` triage.
//!
//! Wave-192 agent A triaged the 10 non-passing tests of the `html/dom` WPT
//! subset (live BEFORE run: 122P / 7F / 94KF / 3Reg of 226). Every failure
//! root-caused to the cdp prelude or the net stack — none to this crate:
//!
//! | WPT test                                   | owner  | root cause |
//! |--------------------------------------------|--------|------------|
//! | elements/name-content-attribute-and-property | prelude | generic `name` reflector on HTMLElement.prototype (prelude.js:16111) reflects for every tag; spec reflects only a/button/embed/fieldset/form/frame/iframe/img/input/map/meta/object/output/param/select/slot/textarea |
//! | elements/the-innertext-…/innertext-with-white-spaces | prelude | `innerText` getter returns `textContent` verbatim (prelude.js:16685): no `<br>`→LF, no block-boundary LF, no white-space-style collapsing |
//! | render-blocking/{element-render-blocking-042,-top-of-document,-insert-named-anchor,-form-stack-removal,link-rel-expect-supported} | prelude/cdp | `blocking=render` IDL exists but the `rel=expect` render-blocking state machine is entirely absent (0 hits for `rel=expect`/`'expect'` in prelude.js + dispatch.rs); `DOMTokenList.supports()` unimplemented |
//! | historical.html                            | prelude | `document.all` [[IsHTMLDDA]] poison returns `undefined`, so `document.all.war` throws instead of yielding `undefined` (QuickJS cannot trap `typeof`) |
//! | documents/…/load-event-after-readystatechange-starts-load | net/cdp | `blob:` URL scripts fire `error` — `URL.createObjectURL` mints the URL but the blob fetch path fails (probe-verified) |
//! | documents/…/document-lastModified          | cdp    | `loadIntoDocument` installs a FRESH document (prelude.js:36070) but line 41717 assigns `_lastModifiedHeader` to the stale install-time `doc` closure (prelude.js:34387); the live document never sees the Last-Modified header (probe-verified: Network.responseReceived carries it, `document._lastModifiedHeader === null`) |
//!
//! These tests pin the dom-side contracts the failing tests depend on. If
//! one of them fails, the bug IS dom-crate-owned and belongs to this wave's
//! fix scope; while they pass, the boundary above stays enforceable.

use dom::node::NodeId;
use dom::{parse_html, Document, ElementData, NodeData};

/// First element matching `selector` in document order.
fn first_by_tag(doc: &Document, selector: &str) -> Option<NodeId> {
    doc.query_selector_all(selector).ok()?.into_iter().next()
}

/// Mutable element view (dom's attribute store is tag-agnostic by design).
fn element_mut(doc: &mut Document, id: NodeId) -> &mut ElementData {
    match &mut doc.node_mut(id).expect("node exists").data {
        NodeData::Element(el) => el,
        other => panic!("expected an element, got {other:?}"),
    }
}

#[test]
fn w192a_text_nodes_preserve_whitespace_around_br() {
    // WPT innertext-with-white-spaces expects innerText "abc\ndef" for
    // `abc <br>def` under collapsible white-space: the space before <br>
    // disappears and <br> renders as LF. That rendered-text collection is
    // prelude-owned (the prelude's innerText getter is the bug). Dom's
    // contract is narrower and exact: the TEXT NODES survive parsing
    // verbatim — Chrome's textContent for this markup is "abc def" too.
    let doc = parse_html("<div>abc <br>def</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "abc def");
    assert_eq!(
        doc.query_selector_all("br").unwrap().len(),
        1,
        "the <br> element itself stays in the tree (innerText's LF source)"
    );

    // No whitespace collapsing at parse time: two spaces stay two spaces.
    let doc = parse_html("<div>abc  <br>def</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "abc  def");
}

#[test]
fn w192a_text_nodes_preserve_leading_and_trailing_whitespace() {
    // The innerText test's leading/trailing cases (" abc" → "abc" under
    // collapsible white-space) are prelude rendering rules. Dom stores the
    // text node verbatim; a parser that trimmed here would break textContent
    // for every consumer (CDP DOM.getOuterHTML, serializers, innerText).
    let doc = parse_html("<div> abc </div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), " abc ");

    let doc = parse_html("<div>\tabc\t</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "\tabc\t");
}

#[test]
fn w192a_input_stream_normalizes_cr_to_lf() {
    // html spec "preprocessing the input stream": CRLF and a lone CR each
    // become LF before tokenization. The innerText test's CR cases
    // ("abc\rdef" → "abc\ndef", "\r\rabc" → "\n\nabc") depend on this
    // normalization happening HERE, in the dom parser — not in the prelude.
    let doc = parse_html("<div>abc\r\ndef</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "abc\ndef");

    let doc = parse_html("<div>abc\rdef</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "abc\ndef");

    let doc = parse_html("<div>abc\r\rdef</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    assert_eq!(doc.text_content(div), "abc\n\ndef");
}

#[test]
fn w192a_name_attribute_storage_is_tag_agnostic() {
    // WPT name-content-attribute-and-property: `abbr.name = "bar"` must NOT
    // change the content attribute — only the spec's reflecting tags (a,
    // button, embed, fieldset, form, frame, iframe, img, input, map, meta,
    // object, output, param, select, slot, textarea) get a reflecting `name`
    // IDL attribute. WHICH tags reflect is prelude policy (the generic
    // HTMLElement `name` accessor is the bug); dom's contract is the passive
    // store — setAttribute/getAttribute/removeAttribute round-trip on any
    // tag, with no tag-based special cases.
    let mut doc = Document::new();
    let abbr = doc.create_element("abbr");
    {
        let el = element_mut(&mut doc, abbr);
        el.set_attr("name", "foo");
        assert_eq!(el.get_attr("name"), Some("foo"));
        el.set_attr("name", "bar");
        assert_eq!(el.get_attr("name"), Some("bar"), "second set replaces");
        el.remove_attr("name");
        assert_eq!(el.get_attr("name"), None, "remove clears");
        assert!(!el.has_attr("name"));
    }
    // A reflecting tag stores identically — the store never decides policy.
    let meta = doc.create_element("meta");
    {
        let el = element_mut(&mut doc, meta);
        el.set_attr("name", "foo");
        assert_eq!(el.get_attr("name"), Some("foo"));
    }
}

#[test]
fn w192a_obsolete_elements_stay_in_the_tree_with_attrs() {
    // WPT historical.html reads `document.getElementsByTagName("applet")[0]`
    // (and its name/align attributes) before asserting the historical API
    // surface. document.all / named access / HTMLUnknownElement branding are
    // prelude-owned; the TREE and its attributes are dom's contract —
    // obsolete elements parse as ordinary elements and keep their attrs.
    let doc = parse_html("<applet name=war align=left></applet>");
    let applet = first_by_tag(&doc, "applet").expect("applet element kept in tree");
    let el = doc.node(applet).unwrap().data.as_element().expect("element node");
    assert_eq!(el.get_attr("name"), Some("war"));
    assert_eq!(el.get_attr("align"), Some("left"));

    // The other historical tags from the same test survive too.
    for tag in ["attachment", "layer", "nolayer"] {
        let doc = parse_html(&format!("<{tag}></{tag}>"));
        assert!(
            first_by_tag(&doc, tag).is_some(),
            "<{tag}> must stay in the tree"
        );
    }
}

#[test]
fn w192a_serializer_roundtrips_parsed_text() {
    // The CDP DOM.* snapshot path serializes dom trees; a serializer that
    // dropped or re-escaped text would surface as prelude-visible corruption
    // the WPT runs could not explain. Pin the round-trip for the same markup
    // the innerText test uses.
    let doc = parse_html("<div>abc <br>def</div>");
    let div = first_by_tag(&doc, "div").expect("div in tree");
    let html = doc.inner_html(div);
    assert!(
        html.contains("abc") && html.contains("def") && html.contains("<br"),
        "inner_html keeps text and the <br>: {html}"
    );
    let reparsed = parse_html(&format!("<div>{html}</div>"));
    let div2 = first_by_tag(&reparsed, "div").expect("div in tree");
    assert_eq!(reparsed.text_content(div2), "abc def");
}