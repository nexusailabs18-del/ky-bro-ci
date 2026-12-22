//! KYVELIX-W410A — DOM-only visibility + CSS-free selector guarantee.
//!
//! Visibility checks in the scraping path read inline `style` + the `hidden`
//! attribute directly in Rust (no stylesheet, no CSS engine, no allocation).
//! Selector matching is DOM-tree only: the dom crate has no stylesheet store
//! and the selector engine never invokes the style parser (proven both
//! structurally and with the in-crate parse counter).

use dom::{parse_html, Document, InlineVisibility};

#[test]
fn w410a_selector_engine_is_structurally_css_free() {
    // 1. The dom crate does not depend on css at all.
    let manifest = include_str!("../Cargo.toml");
    assert!(
        !manifest.contains("css"),
        "dom crate must not depend on the CSS crate"
    );

    // 2. The querySelector walk and Selector::matches / pseudo_matches
    //    functions reference no stylesheet/rule/computed-style APIs.
    let src = include_str!("../src/document.rs");
    let qs_start = src.find("pub fn query_selector_all").expect("query_selector_all present");
    let qs_end = src[qs_start..]
        .find("pub fn add_event_listener")
        .expect("add_event_listener follows match_selectors");
    let qs_region = &src[qs_start..qs_start + qs_end];

    let sel_start = src.find("impl Selector {").expect("impl Selector present");
    let sel_end = src[sel_start..]
        .find("pub enum SelectorError")
        .expect("SelectorError follows selector matching");
    let sel_region = &src[sel_start..sel_start + sel_end];

    let forbidden = [
        "stylesheet",
        "style_sheet",
        "stylerule",
        "styledeclaration",
        "computedstyle",
        "parse_declarations",
        "compute_document_styles",
        "style_version",
        "inline_visibility",
        "dom::css",
        "css::",
        "__kycss",
    ];
    for (label, region) in [("query_selector/match_selectors", qs_region), ("Selector::matches", sel_region)] {
        let lower = region.to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !lower.contains(needle),
                "{label} references forbidden CSS/style token `{needle}`"
            );
        }
    }
}

#[test]
fn w410a_query_selector_ignores_stylesheets_and_visibility() {
    let doc = parse_html(
        "<!doctype html><html><head>\
         <link rel=stylesheet href=/site.css>\
         <style>.secret{display:none} .gone{visibility:hidden} .x > span{color:red}</style>\
         </head><body>\
         <div id=root class=secret style='display:none'>\
           <span class='x price' data-k='v'>42</span>\
           <em class=honeypot style='visibility:hidden'>decoy</em>\
           <i class=hidden-by-class>class-hidden</i>\
         </div></body></html>",
    );

    // `.secret` would be display:none via the stylesheet, but selection is a
    // pure DOM-tree match and still returns the element.
    let secret = doc.query_selector_all(".secret").unwrap();
    assert_eq!(secret, vec![doc.get_element_by_id("root").unwrap()]);
    assert_eq!(doc.query_selector_all(".secret > span.x").unwrap().len(), 1);
    assert_eq!(doc.query_selector_all(".price[data-k=v]").unwrap().len(), 1);
    // Inline display:none does not hide an element from selector matching.
    let inline_hidden = doc.query_selector_all("[style='display:none']").unwrap();
    assert_eq!(inline_hidden.len(), 1);
    // Honeypot text/class selectors still match at DOM level, independent of
    // CSS or the inline visibility fast path.
    assert_eq!(doc.query_selector_all("em.honeypot").unwrap().len(), 1);
    assert_eq!(doc.query_selector_all("i.hidden-by-class").unwrap().len(), 1);
    // Structural selectors are tree-only too.
    assert_eq!(doc.query_selector_all("div#root > :nth-child(2)").unwrap().len(), 1);
    assert_eq!(doc.query_selector_all("div:has(> span.price)").unwrap().len(), 1);
}

#[test]
fn w410a_inline_visibility_edge_cases() {
    let mut doc = parse_html(
        "<html><body>\
         <div id=spaced style=\"  display :  none  \">a</div>\
         <div id=upper style=\"DISPLAY:NONE\">b</div>\
         <div id=imp style=\"display:none!important\">c</div>\
         <div id=imp_spaced style=\"display: none ! important\">d</div>\
         <div id=vis style=\"visibility: hidden\">e</div>\
         <div id=collapse style=\"VISIBILITY:COLLAPSE\">f</div>\
         <div id=hiddenattr hidden>g</div>\
         <div id=hidden_until hidden=\"until-found\">h</div>\
         <div id=hidden_overridden hidden style=\"display:block\">i</div>\
         <div id=aria aria-hidden=\"true\">j</div>\
         <div id=aria_style aria-hidden=\"true\" style=\"visibility:hidden\">k</div>\
         <div id=block style=\"display:block; color:red\">l</div>\
         <div id=dup1 style=\"display:none; display:block\">m</div>\
         <div id=dup2 style=\"display:block; display:none\">n</div>\
         <div id=dup3 style=\"display:none!important; display:block\">o</div>\
         <div id=dup4 style=\"display:none; display:block!important\">p</div>\
         <div id=invalid_dup style=\"display:none; display:bogus\">q</div>\
         <div id=url style=\"background:url('data:image/svg+xml;display:none'); display:block\">r</div>\
         <div id=comment style=\"/* display:none */ display:block\">s</div>\
         <div id=classhidden class=secret style=\"\">t</div>\
         <div id=empty></div>\
         </body></html>",
    );
    let v = |id: &str| doc.inline_visibility(doc.get_element_by_id(id).unwrap());

    let spaced = v("spaced");
    assert_eq!(spaced, InlineVisibility { visible: false, display_none: true, visibility_hidden: false });
    assert!(v("upper").display_none && !v("upper").visible);
    assert!(v("imp").display_none && !v("imp").visible);
    assert!(v("imp_spaced").display_none && !v("imp_spaced").visible);

    let vis = v("vis");
    assert_eq!(vis, InlineVisibility { visible: false, display_none: false, visibility_hidden: true });
    assert!(v("collapse").visibility_hidden && !v("collapse").visible);

    assert!(v("hiddenattr").display_none && !v("hiddenattr").visible);
    assert!(!v("hidden_until").visible, "hidden attr hides regardless of value");
    assert!(
        !v("hidden_overridden").visible && v("hidden_overridden").display_none,
        "HTML hidden UA rule wins over inline display:block"
    );
    assert!(v("aria").visible, "aria-hidden is not visibility");
    assert!(!v("aria_style").visible, "inline visibility still applies with aria-hidden");

    assert!(v("block").visible);
    assert!(v("dup1").visible, "later normal declaration wins");
    assert!(!v("dup2").visible);
    assert!(!v("dup3").visible, "earlier !important beats later normal");
    assert!(v("dup4").visible, "later !important wins");
    assert!(!v("invalid_dup").visible, "invalid later declaration ignored");
    assert!(v("url").visible, "semicolon inside quoted url() is not a delimiter");
    assert!(v("comment").visible, "commented-out declaration ignored");

    // Class-based hiding needs CSS: the inline-only fast path reports visible
    // and documents the lazy-CSS handoff (Blueprint honeypot flag or
    // getComputedStyle() triggers the full stylesheet cascade).
    assert_eq!(v("classhidden"), InlineVisibility::VISIBLE);
    assert!(v("empty").visible);

    // Non-elements report visible.
    let text = doc.create_text("plain");
    assert!(doc.inline_visibility(text).visible);
}

#[test]
fn w410a_style_mutation_invalidates_cache() {
    let mut doc = parse_html("<html><body><div id=x></div></body></html>");
    let x = doc.get_element_by_id("x").unwrap();
    assert!(doc.inline_visibility(x).visible);

    // node_mut -> Node::set_attr path.
    doc.node_mut(x).unwrap().set_attr("style", "display:none");
    assert!(!doc.inline_visibility(x).visible);
    doc.node_mut(x).unwrap().set_attr("style", "display:block");
    assert!(doc.inline_visibility(x).visible);
    doc.node_mut(x).unwrap().set_attr("style", "display:none; color:red");
    assert!(!doc.inline_visibility(x).visible);
    doc.node_mut(x).unwrap().remove_attr("style");
    assert!(doc.inline_visibility(x).visible);

    // Direct ElementData::set_attr path (same epoch bump).
    doc.node_mut(x).unwrap().data.as_element_mut().unwrap().set_attr("style", "visibility:hidden");
    assert!(doc.inline_visibility(x).visibility_hidden);
    doc.node_mut(x).unwrap().data.as_element_mut().unwrap().set_attr("hidden", "");
    assert!(doc.inline_visibility(x).display_none);
    doc.node_mut(x).unwrap().data.as_element_mut().unwrap().remove_attr("hidden");
    assert!(!doc.inline_visibility(x).display_none && doc.inline_visibility(x).visibility_hidden);

    // Manual style_version bump also drops the cached flags.
    let _ = doc.bump_style_version(x);
    assert!(doc.inline_visibility(x).visibility_hidden);
    // Case-insensitive attribute name direct write.
    doc.node_mut(x).unwrap().set_attr("STYLE", "display:NONE");
    assert!(!doc.inline_visibility(x).visible);
}

#[test]
fn w410a_subtree_pruning_helper() {
    let mut doc = parse_html("<html><body><div id=a><span id=b><em id=c>x</em></span></div></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let c = doc.get_element_by_id("c").unwrap();
    assert!(!doc.is_inline_hidden_subtree(c));
    doc.node_mut(a).unwrap().set_attr("style", "display:none");
    assert!(doc.is_inline_hidden_subtree(a));
    assert!(doc.is_inline_hidden_subtree(b));
    assert!(doc.is_inline_hidden_subtree(c));
    doc.node_mut(a).unwrap().set_attr("style", "visibility:hidden");
    assert!(doc.is_inline_hidden_subtree(c));
    doc.node_mut(c).unwrap().set_attr("style", "visibility:visible");
    assert!(!doc.is_inline_hidden_subtree(c));
    doc.node_mut(a).unwrap().set_attr("style", "display:none; visibility:hidden");
    assert!(doc.is_inline_hidden_subtree(c), "display:none cannot be overridden by descendants");

    // Fresh doc built programmatically (no parser) for Document wrappers.
    let mut d2 = Document::new();
    let root = d2.create_element("html");
    d2.document_children.push(root);
    let div = d2.create_element("div");
    d2.append_child(root, div).unwrap();
    d2.node_mut(div).unwrap().set_attr("hidden", "");
    assert!(d2.is_inline_hidden_subtree(root) == false);
    assert!(d2.is_inline_hidden_subtree(div));
}
