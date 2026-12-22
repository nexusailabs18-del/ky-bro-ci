//! KYVELIX-W111A: dom-crate CSS selector engine conformance probes.
//!
//! `Document::query_selector_all` is the engine behind the CDP `DOM.*`
//! domain (`DOM.querySelector` / `DOM.querySelectorAll`), which is what
//! Puppeteer's `page.$` / `page.$$` and Playwright's locators call. A
//! selector that silently matches the wrong set is a correctness bug in
//! `crates/dom`, not a rendering nicety.

use dom::parse_html;

/// Tag names of the nodes matched by `selector`, in document order.
fn sel(html: &str, selector: &str) -> Vec<String> {
    let doc = parse_html(html);
    doc.query_selector_all(selector)
        .unwrap_or_else(|e| panic!("selector {selector:?} failed to parse: {e}"))
        .iter()
        .filter_map(|n| doc.node(*n))
        .filter_map(|node| node.data.as_element())
        .map(|el| el.tag_name.clone())
        .collect()
}

/// `id` attribute of each match, in document order.
fn sel_ids(html: &str, selector: &str) -> Vec<String> {
    let doc = parse_html(html);
    doc.query_selector_all(selector)
        .unwrap_or_else(|e| panic!("selector {selector:?} failed to parse: {e}"))
        .iter()
        .filter_map(|n| doc.node(*n))
        .filter_map(|node| node.data.as_element())
        .map(|el| el.attrs.iter().find(|a| a.name == "id").map(|a| a.value.clone()).unwrap_or_default())
        .collect()
}

const DOC: &str = r#"<!DOCTYPE html><html><head></head><body>
<div id="a" class="one two"><p id="p1">x</p><p id="p2" class="two">y</p></div>
<div id="b"><span id="s1">z</span></div>
<p id="p3" class="one">w</p>
</body></html>"#;

// ---------------------------------------------------------------------------
// Compound selectors must AND every simple part, not pick one as the base.
// ---------------------------------------------------------------------------

#[test]
fn w111a_compound_tag_plus_id_ands_both() {
    // `div#a` is tag AND id. Matching every <div> (ignoring #a) breaks every
    // Puppeteer `page.$('div#a')` call on a page with more than one div.
    assert_eq!(sel_ids(DOC, "div#a"), vec!["a".to_string()]);
    assert_eq!(sel_ids(DOC, "div#b"), vec!["b".to_string()]);
    assert_eq!(sel_ids(DOC, "p#p2"), vec!["p2".to_string()]);
}

#[test]
fn w111a_compound_tag_plus_class_plus_id_ands_all() {
    assert_eq!(sel_ids(DOC, "p.two#p2"), vec!["p2".to_string()]);
    assert_eq!(sel_ids(DOC, "div.one.two#a"), vec!["a".to_string()]);
    // A class the element does not have must exclude it.
    assert!(sel_ids(DOC, "div.three#a").is_empty(), "div.three#a must not match");
}

#[test]
fn w111a_compound_id_plus_class_ands_both() {
    assert_eq!(sel_ids(DOC, "#p2.two"), vec!["p2".to_string()]);
    assert!(sel_ids(DOC, "#p2.one").is_empty(), "#p2.one must not match");
}

// ---------------------------------------------------------------------------
// Type selectors are ASCII case-insensitive in HTML documents.
// ---------------------------------------------------------------------------

#[test]
fn w111a_type_selector_is_case_insensitive() {
    assert_eq!(sel(DOC, "DIV").len(), 2, "DIV must match both divs");
    assert_eq!(sel(DOC, "div").len(), 2);
    assert_eq!(sel(DOC, "P").len(), 3, "P must match all three p elements");
    assert_eq!(sel(DOC, "Span").len(), 1);
}

// ---------------------------------------------------------------------------
// Structural pseudo-classes count ELEMENT children only.
// ---------------------------------------------------------------------------

#[test]
fn w111a_first_child_ignores_text_nodes() {
    // <p id="p1"> is the first *element* child of #a even though a text node
    // precedes it in the child list.
    assert_eq!(sel_ids(DOC, "p:first-child"), vec!["p1".to_string()]);
    assert_eq!(sel_ids(DOC, "span:first-child"), vec!["s1".to_string()]);
}

#[test]
fn w111a_last_child_ignores_text_nodes() {
    assert_eq!(sel_ids(DOC, "p:last-child"), vec!["p2".to_string(), "p3".to_string()]);
}

#[test]
fn w111a_nth_child_counts_elements_only() {
    assert_eq!(sel_ids(DOC, "p:nth-child(2)"), vec!["p2".to_string()]);
    assert_eq!(sel_ids(DOC, "div:nth-child(2)"), vec!["b".to_string()]);
}

#[test]
fn w111a_nth_child_anb_syntax() {
    // odd / even / 2n+1 forms.
    assert_eq!(sel_ids(DOC, "p:nth-child(odd)"), vec!["p1".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "p:nth-child(2n+1)"), vec!["p1".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "p:nth-child(even)"), vec!["p2".to_string()]);
}

#[test]
fn w111a_nth_last_child() {
    assert_eq!(sel_ids(DOC, "p:nth-last-child(1)"), vec!["p2".to_string(), "p3".to_string()]);
}

#[test]
fn w111a_of_type_pseudo_classes() {
    // `:first-of-type` is scoped to the parent: p1 is the first <p> in #a,
    // p3 is the only <p> in <body>.
    assert_eq!(sel_ids(DOC, "p:first-of-type"), vec!["p1".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "p:last-of-type"), vec!["p2".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "p:only-of-type"), vec!["p3".to_string()]);
    assert_eq!(sel_ids(DOC, "span:only-of-type"), vec!["s1".to_string()]);
    // #a is the first <div> child of <body>; #b is the second.
    assert_eq!(sel_ids(DOC, "div:first-of-type"), vec!["a".to_string()]);
    assert_eq!(sel_ids(DOC, "div:last-of-type"), vec!["b".to_string()]);
    assert_eq!(sel_ids(DOC, "div:nth-of-type(2)"), vec!["b".to_string()]);
}

#[test]
fn w111a_only_child_and_empty_and_root() {
    assert_eq!(sel_ids(DOC, "span:only-child"), vec!["s1".to_string()]);
    assert_eq!(sel_ids(DOC, "p:only-child"), Vec::<String>::new());
    assert_eq!(sel(DOC, ":empty"), vec!["head".to_string()]);
    assert_eq!(sel(DOC, ":root"), vec!["html".to_string()]);
    assert_eq!(sel(DOC, ":scope"), vec!["html".to_string()]);
}

#[test]
fn w111a_empty_ignores_comments_and_requires_an_element() {
    // A comment does not make an element non-empty; text does.
    let html = r#"<div id="c"><!-- hi --></div><div id="t">x</div><div id="w"> </div><div id="e"></div>"#;
    let empty = sel_ids(html, ":empty");
    assert!(empty.contains(&"c".to_string()), "#c (comment only) must be :empty: {empty:?}");
    assert!(empty.contains(&"e".to_string()), "#e (no children) must be :empty: {empty:?}");
    assert!(!empty.contains(&"t".to_string()), "#t (text) must not be :empty: {empty:?}");
    assert!(!empty.contains(&"w".to_string()), "#w (whitespace text) must not be :empty: {empty:?}");
    // Text nodes themselves never match `:empty`.
    assert_eq!(sel_ids(html, "#t:empty"), Vec::<String>::new());
    // An element child makes the parent non-empty.
    let nested = r#"<div id="outer"><div id="inner"></div></div>"#;
    let nested_empty = sel_ids(nested, ":empty");
    assert!(nested_empty.contains(&"inner".to_string()), "#inner must be :empty: {nested_empty:?}");
    assert!(!nested_empty.contains(&"outer".to_string()), "#outer must not be :empty: {nested_empty:?}");
}

// ---------------------------------------------------------------------------
// Functional / logical pseudo-classes.
// ---------------------------------------------------------------------------

#[test]
fn w111a_not_pseudo_class() {
    assert_eq!(sel_ids(DOC, "p:not(.two)"), vec!["p1".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "div:not(#a)"), vec!["b".to_string()]);
    assert_eq!(sel_ids(DOC, "p:not(p)"), Vec::<String>::new());
}

#[test]
fn w111a_is_and_where_pseudo_classes() {
    assert_eq!(sel_ids(DOC, ":is(p, span)"), vec!["p1".to_string(), "p2".to_string(), "s1".to_string(), "p3".to_string()]);
    assert_eq!(sel_ids(DOC, "p:where(.one, .two)"), vec!["p2".to_string(), "p3".to_string()]);
}

// ---------------------------------------------------------------------------
// Sibling combinators.
// ---------------------------------------------------------------------------

#[test]
fn w111a_adjacent_sibling_combinator() {
    // p3's previous *element* sibling is <div id=b>, not a <p>.
    assert_eq!(sel_ids(DOC, "#p1 + p"), vec!["p2".to_string()]);
    assert_eq!(sel_ids(DOC, "p + p"), vec!["p2".to_string()]);
    assert_eq!(sel_ids(DOC, "#a + div"), vec!["b".to_string()]);
}

#[test]
fn w111a_general_sibling_combinator() {
    assert_eq!(sel_ids(DOC, "#p1 ~ p"), vec!["p2".to_string()]);
    assert_eq!(sel_ids(DOC, "#a ~ p"), vec!["p3".to_string()]);
    assert_eq!(sel_ids(DOC, "#p3 ~ p"), Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// Attribute operators.
// ---------------------------------------------------------------------------

#[test]
fn w111a_attribute_operators() {
    // `~=` matches one whitespace-separated token.
    assert_eq!(sel_ids(DOC, "[class~=two]"), vec!["a".to_string(), "p2".to_string()]);
    assert_eq!(sel_ids(DOC, "[class~=one]"), vec!["a".to_string(), "p3".to_string()]);
    // `^=` / `$=` / `*=` prefix / suffix / substring.
    assert_eq!(sel_ids(DOC, "[id^=p]"), vec!["p1".to_string(), "p2".to_string(), "p3".to_string()]);
    // s1's id also ends in "1".
    assert_eq!(sel_ids(DOC, "[id$=1]"), vec!["p1".to_string(), "s1".to_string()]);
    assert_eq!(sel_ids(DOC, "[id$=3]"), vec!["p3".to_string()]);
    assert_eq!(sel_ids(DOC, "[id*=2]"), vec!["p2".to_string()]);
    // `|=` matches the exact value, or the value followed by "-" + anything.
    assert_eq!(sel_ids(DOC, "[id|=p]"), Vec::<String>::new());
    assert_eq!(sel_ids(r#"<p id="p"></p><p id="p-1"></p><p id="q"></p>"#, "[id|=p]"), vec!["p".to_string(), "p-1".to_string()]);
    // Plain `=` is exact.
    assert_eq!(sel_ids(DOC, "[id=p2]"), vec!["p2".to_string()]);
    // Presence.
    assert_eq!(sel(DOC, "[class]").len(), 3);
}

#[test]
fn w111a_attribute_operator_does_not_degrade_to_presence() {
    // Before the fix, `[class~=two]` parsed as "has a class attribute".
    let html = r#"<div class="alpha"></div><div class="beta"></div>"#;
    assert!(sel_ids(html, "[class~=beta]").len() == 1, "[class~=beta] must match exactly one");
    assert!(sel_ids(html, "[class~=gamma]").is_empty(), "[class~=gamma] must match none");
}

// ---------------------------------------------------------------------------
// Universal selector in compound position.
// ---------------------------------------------------------------------------

#[test]
fn w111a_universal_in_compound_position() {
    // html, head, body, div#a, p1, p2, div#b, s1, p3 = 9 elements.
    assert_eq!(sel(DOC, "*.one").len(), 2, "*.one must match the two .one elements");
    assert_eq!(sel(DOC, "*").len(), 9, "* must match every element");
    assert_eq!(sel(DOC, "*#a").len(), 1, "*#a must match only #a");
}

// ---------------------------------------------------------------------------
// Selector groups.
// ---------------------------------------------------------------------------

#[test]
fn w111a_selector_group_dedupes_and_keeps_document_order() {
    assert_eq!(sel_ids(DOC, "p, span, div"), vec!["a".to_string(), "p1".to_string(), "p2".to_string(), "b".to_string(), "s1".to_string(), "p3".to_string()]);
}