//! KYVELIX-W152A: tokenizer NULL / duplicate-attribute / DOCTYPE probes.
//!
//! Wave-152 agent A. The html5lib `.dat` corpus is 100% green, so none of
//! the behaviours pinned here were covered by it — they were found by
//! diffing this parser against the html5lib 1.1 reference implementation on
//! a hand-built edge-case matrix (NULL bytes in tag names / attribute names
//! / attribute values, duplicate attributes, `<p =x>`, DOCTYPE public and
//! system identifiers, numeric character references).
//!
//! Every expectation below was verified against html5lib 1.1 first.

use dom::node::NodeId;
use dom::{parse_html, Document, NodeData};

/// The document's first element with `tag`, as `(tag_name, sorted attrs)`.
fn first_element(html: &str, tag: &str) -> Option<(String, Vec<(String, String)>)> {
    let doc = parse_html(html);
    find(&doc, doc.document_element().unwrap_or_else(|| NodeId::new(0)), tag)
}

fn find(doc: &Document, id: NodeId, tag: &str) -> Option<(String, Vec<(String, String)>)> {
    let node = doc.node(id)?;
    if let NodeData::Element(el) = &node.data {
        if el.tag_name == tag {
            let mut attrs: Vec<(String, String)> = el
                .attrs
                .iter()
                .map(|a| (a.name.clone(), a.value.clone()))
                .collect();
            attrs.sort();
            return Some((el.tag_name.clone(), attrs));
        }
    }
    for &c in doc.children(id).unwrap_or(&[]) {
        if let Some(hit) = find(doc, c, tag) {
            return Some(hit);
        }
    }
    None
}

/// The document's DOCTYPE, as `(name, public_id, system_id)`.
fn doctype(html: &str) -> Option<(String, String, String)> {
    let doc = parse_html(html);
    let mut out = None;
    for c in doc.document_children.iter().copied().collect::<Vec<_>>() {
        walk_doctype(&doc, c, &mut out);
        if out.is_some() {
            return out;
        }
    }
    out
}

fn walk_doctype(doc: &Document, id: NodeId, out: &mut Option<(String, String, String)>) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Doctype { name, public_id, system_id } = &node.data {
            *out = Some((name.clone(), public_id.clone(), system_id.clone()));
            return;
        }
        for &c in doc.children(id).unwrap_or(&[]) {
            walk_doctype(doc, c, out);
        }
    }
}

/// Every text node in the document, in document order.
fn texts(html: &str) -> Vec<String> {
    let doc = parse_html(html);
    let mut out = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    collect_text(&doc, root, &mut out);
    out
}

fn collect_text(doc: &Document, id: NodeId, out: &mut Vec<String>) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Text(t) = &node.data {
            out.push(t.clone());
        }
        for &c in doc.children(id).unwrap_or(&[]) {
            collect_text(doc, c, out);
        }
    }
}

// ---------------------------------------------------------------------------
// NULL → U+FFFD inside a tag
// ---------------------------------------------------------------------------

#[test]
fn w152a_null_in_tag_name_is_replacement_char() {
    // html spec "tag name state": a U+0000 NULL is an
    // "unexpected-null-character" parse error that appends U+FFFD to the
    // tag name. The NULL used to be kept verbatim, so `<p\0>` produced an
    // element literally named "p\0" that no end tag, selector or CSS rule
    // could ever match.
    let (tag, attrs) = first_element("<p\x00>x", "p\u{FFFD}").expect("p\\u{FFFD} element");
    assert_eq!(tag, "p\u{FFFD}");
    assert!(attrs.is_empty());
    assert_eq!(texts("<p\x00>x"), vec!["x".to_string()]);
}

#[test]
fn w152a_null_in_foreign_tag_name_is_replacement_char() {
    // Same rule inside foreign content.
    let doc = parse_html("<svg><p\x00></svg>");
    let mut found = false;
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    walk_tags(&doc, root, &mut |t| {
        if t == "p\u{FFFD}" {
            found = true;
        }
    });
    assert!(found, "expected a p\\u{{FFFD}} element inside the svg");
}

fn walk_tags(doc: &Document, id: NodeId, f: &mut dyn FnMut(&str)) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Element(el) = &node.data {
            f(&el.tag_name);
        }
        for &c in doc.children(id).unwrap_or(&[]) {
            walk_tags(doc, c, f);
        }
    }
}

#[test]
fn w152a_null_in_attribute_name_is_replacement_char() {
    let (_, attrs) = first_element("<p a\x00b=\"c\">x", "p").expect("p element");
    assert_eq!(attrs, vec![("a\u{FFFD}b".to_string(), "c".to_string())]);
}

#[test]
fn w152a_null_before_attribute_name_is_replacement_char() {
    // html spec "before attribute name state": a NULL starts a new
    // attribute whose name is U+FFFD.
    let (_, attrs) = first_element("<p \x00a=b>x", "p").expect("p element");
    assert_eq!(attrs, vec![("\u{FFFD}a".to_string(), "b".to_string())]);
}

#[test]
fn w152a_null_after_self_closing_slash_is_replacement_char() {
    // `<p/\0>` — the `/` puts the tokenizer in the self-closing state, the
    // NULL is reconsumed by "before attribute name" and names the attribute.
    let (_, attrs) = first_element("<p/\x00>x", "p").expect("p element");
    assert_eq!(attrs, vec![("\u{FFFD}".to_string(), String::new())]);
}

#[test]
fn w152a_null_in_attribute_values_is_replacement_char() {
    for html in [
        "<p title=\"a\x00b\">x",
        "<p title='a\x00b'>x",
        "<p title=a\x00b>x",
    ] {
        let (_, attrs) = first_element(html, "p").expect("p element");
        assert_eq!(
            attrs,
            vec![("title".to_string(), "a\u{FFFD}b".to_string())],
            "input {html:?}"
        );
    }
}

#[test]
fn w152a_null_in_rawtext_and_rcdata_is_replacement_char() {
    // Already correct before this wave (KYVELIX-W79A) — pinned so the
    // tokenizer states stay consistent with the tag-internal ones.
    assert_eq!(texts("<script>a\x00b</script>"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("<style>a\x00b</style>"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("<title>a\x00b</title>"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("<textarea>a\x00b</textarea>"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("<plaintext>a\x00b"), vec!["a\u{FFFD}b".to_string()]);
}

#[test]
fn w152a_null_in_body_text_is_dropped() {
    // html spec "data state" emits the NULL as-is; the "in body" rules drop
    // it (the tokenizer must NOT pre-replace it, or U+FFFD text nodes would
    // appear in the body).
    assert_eq!(texts("a\x00b"), vec!["ab".to_string()]);
}

// ---------------------------------------------------------------------------
// Duplicate attributes: the FIRST occurrence wins
// ---------------------------------------------------------------------------

#[test]
fn w152a_duplicate_attribute_keeps_the_first() {
    // html spec: when the tree builder creates an element for a start tag
    // token, a duplicate attribute is DROPPED. `set_attr` (the DOM
    // `setAttribute` API) overwrites, which is right there but wrong for
    // token processing.
    let (_, attrs) = first_element("<p a=1 a=2>x", "p").expect("p element");
    assert_eq!(attrs, vec![("a".to_string(), "1".to_string())]);

    let (_, attrs) = first_element("<p a=\"1\" a='2'>x", "p").expect("p element");
    assert_eq!(attrs, vec![("a".to_string(), "1".to_string())]);

    let (_, attrs) = first_element("<p a=1 b=2 a=3>x", "p").expect("p element");
    assert_eq!(
        attrs,
        vec![("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())]
    );
}

#[test]
fn w152a_duplicate_attribute_is_case_insensitive() {
    // Attribute names are lowercased by "attribute name state", so the
    // duplicate check is case-insensitive for free.
    let (_, attrs) = first_element("<p A=1 a=2>x", "p").expect("p element");
    assert_eq!(attrs, vec![("a".to_string(), "1".to_string())]);
}

#[test]
fn w152a_duplicate_attribute_after_foreign_adjustment() {
    // The dedup happens on the ADJUSTED name, so `viewBox`/`viewbox` and
    // `xlink:href`/`XLINK:HREF` collapse to one attribute.
    let (_, attrs) = first_element("<svg viewBox=1 viewbox=2></svg>", "svg").expect("svg");
    assert_eq!(attrs, vec![("viewBox".to_string(), "1".to_string())]);

    let (_, attrs) =
        first_element("<svg><a xlink:href=1 XLINK:HREF=2></a></svg>", "a").expect("a");
    assert_eq!(attrs, vec![("xlink:href".to_string(), "1".to_string())]);
}

#[test]
fn w152a_duplicate_attribute_with_null_names_stay_distinct() {
    // `a\0b` and `ab` are different names once the NULL becomes U+FFFD, so
    // both survive — and neither is duplicated.
    let (_, attrs) = first_element("<p a\x00b=1 ab=2>x", "p").expect("p element");
    assert_eq!(
        attrs,
        vec![
            ("ab".to_string(), "2".to_string()),
            ("a\u{FFFD}b".to_string(), "1".to_string()),
        ]
    );
}

// ---------------------------------------------------------------------------
// A leading `=` in the attribute-name position
// ---------------------------------------------------------------------------

#[test]
fn w152a_leading_equals_starts_the_attribute_name() {
    // html spec "before attribute name state": a leading `=` is an
    // "unexpected-equals-sign-before-attribute-name" parse error that
    // starts the attribute NAME with `=`.
    let (_, attrs) = first_element("<p =x>y", "p").expect("p element");
    assert_eq!(attrs, vec![("=x".to_string(), String::new())]);

    let (_, attrs) = first_element("<p ==>y", "p").expect("p element");
    assert_eq!(attrs, vec![("=".to_string(), String::new())]);
}

// ---------------------------------------------------------------------------
// CDATA sections
// ---------------------------------------------------------------------------

#[test]
fn w152a_cdata_in_foreign_content_is_text() {
    assert_eq!(texts("<svg><![CDATA[x]]></svg>"), vec!["x".to_string()]);
    assert_eq!(texts("<math><![CDATA[x]]></math>"), vec!["x".to_string()]);
    // Nested markup inside the section stays literal.
    assert_eq!(texts("<svg><g><![CDATA[<b>]]></g></svg>"), vec!["<b>".to_string()]);
    // An unterminated section runs to EOF.
    assert_eq!(texts("<svg><![CDATA[x]"), vec!["x]".to_string()]);
    // NULL inside a CDATA section is U+FFFD.
    assert_eq!(texts("<svg><![CDATA[a\x00b]]></svg>"), vec!["a\u{FFFD}b".to_string()]);
}

#[test]
fn w152a_cdata_in_html_content_is_a_bogus_comment() {
    let doc = parse_html("<![CDATA[x]]>");
    let mut comments = Vec::new();
    for c in doc.document_children.iter().copied().collect::<Vec<_>>() {
        walk_comments(&doc, c, &mut comments);
    }
    assert_eq!(comments, vec!["[CDATA[x]]".to_string()]);
}

fn walk_comments(doc: &Document, id: NodeId, out: &mut Vec<String>) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Comment(c) = &node.data {
            out.push(c.clone());
        }
        for &c in doc.children(id).unwrap_or(&[]) {
            walk_comments(doc, c, out);
        }
    }
}

#[test]
fn w152a_cdata_is_case_sensitive_and_needs_no_space() {
    // `[CDATA[` is a case-SENSITIVE match, and `<![CDATA [x]]>` is not a
    // CDATA section at all — both become bogus comments.
    let doc = parse_html("<svg><![cdata[x]]></svg>");
    let mut comments = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    walk_comments(&doc, root, &mut comments);
    assert_eq!(comments, vec!["[cdata[x]]".to_string()]);

    let doc = parse_html("<svg><![CDATA [x]]></svg>");
    let mut comments = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    walk_comments(&doc, root, &mut comments);
    assert_eq!(comments, vec!["[CDATA [x]]".to_string()]);
}

// ---------------------------------------------------------------------------
// DOCTYPE
// ---------------------------------------------------------------------------

#[test]
fn w152a_doctype_identifiers() {
    assert_eq!(
        doctype("<!DOCTYPE html>"),
        Some(("html".to_string(), String::new(), String::new()))
    );
    assert_eq!(
        doctype("<!DOCTYPE   html   >"),
        Some(("html".to_string(), String::new(), String::new()))
    );
    // A bare `<!DOCTYPE>` is a missing-doctype-name parse error.
    assert_eq!(
        doctype("<!DOCTYPE>"),
        Some((String::new(), String::new(), String::new()))
    );
    // No whitespace is required between `<!DOCTYPE` and the name.
    assert_eq!(
        doctype("<!DOCTYPEhtml><p>x"),
        Some(("html".to_string(), String::new(), String::new()))
    );
    // PUBLIC without a system identifier.
    assert_eq!(
        doctype("<!DOCTYPE html PUBLIC \"a\">"),
        Some(("html".to_string(), "a".to_string(), String::new()))
    );
    // SYSTEM without a public identifier.
    assert_eq!(
        doctype("<!DOCTYPE html SYSTEM \"about:legacy-compat\">"),
        Some(("html".to_string(), String::new(), "about:legacy-compat".to_string()))
    );
    // Both, single- or double-quoted.
    assert_eq!(
        doctype("<!DOCTYPE html PUBLIC \"a\" \"b\">"),
        Some(("html".to_string(), "a".to_string(), "b".to_string()))
    );
    assert_eq!(
        doctype("<!DOCTYPE html PUBLIC 'a' 'b'>"),
        Some(("html".to_string(), "a".to_string(), "b".to_string()))
    );
    // Unquoted identifiers are a parse error and are dropped.
    assert_eq!(
        doctype("<!DOCTYPE html PUBLIC a b>"),
        Some(("html".to_string(), String::new(), String::new()))
    );
    // A NULL in the name is U+FFFD.
    assert_eq!(
        doctype("<!DOCTYPE html\x00><p>x"),
        Some(("html\u{FFFD}".to_string(), String::new(), String::new()))
    );
}

#[test]
fn w152a_doctype_only_before_html() {
    // A second DOCTYPE, or one after the body has started, is ignored.
    assert!(doctype("<!DOCTYPE html><!DOCTYPE html><p>x").is_some());
    assert!(doctype("<p>x<!DOCTYPE html>").is_none());
    assert!(doctype("<head><!DOCTYPE html></head><p>x").is_none());
}

// ---------------------------------------------------------------------------
// Numeric character references
// ---------------------------------------------------------------------------

#[test]
fn w152a_numeric_character_references() {
    // Leading zeros and both `x`/`X` hex markers.
    assert_eq!(texts("a&#00000065;b"), vec!["aAb".to_string()]);
    assert_eq!(texts("a&#X41;b"), vec!["aAb".to_string()]);
    assert_eq!(texts("a&#x41;b"), vec!["aAb".to_string()]);
    // Control characters are kept as-is (only NULL and surrogates map to
    // U+FFFD).
    assert_eq!(texts("a&#1;b"), vec!["a\u{1}b".to_string()]);
    assert_eq!(texts("a&#9;b"), vec!["a\tb".to_string()]);
    assert_eq!(texts("a&#12;b"), vec!["a\u{c}b".to_string()]);
    // NULL, surrogates and out-of-range code points are U+FFFD.
    assert_eq!(texts("a&#0;b"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("a&#x0;b"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("a&#xD800;b"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("a&#xDFFF;b"), vec!["a\u{FFFD}b".to_string()]);
    assert_eq!(texts("a&#1114112;b"), vec!["a\u{FFFD}b".to_string()]);
    // The maximum valid code point survives.
    assert_eq!(texts("a&#x10FFFF;b"), vec!["a\u{10FFFF}b".to_string()]);
    // Windows-1252 remapping for the C1 range.
    assert_eq!(texts("a&#128;b"), vec!["a\u{20AC}b".to_string()]);
    assert_eq!(texts("a&#x80;b"), vec!["a\u{20AC}b".to_string()]);
    // A missing semicolon still decodes (the historical rule).
    assert_eq!(texts("a&#0b"), vec!["a\u{FFFD}b".to_string()]);
}

#[test]
fn w152a_named_character_references() {
    // Longest match wins, and a match followed by an alphanumeric or `=`
    // stays literal (the historical rule).
    assert_eq!(texts("a&ampb"), vec!["a&b".to_string()]);
    assert_eq!(texts("a&AMPb"), vec!["a&b".to_string()]);
    assert_eq!(texts("a&notin;b"), vec!["a\u{2209}b".to_string()]);
    assert_eq!(texts("a&notit;b"), vec!["a\u{AC}it;b".to_string()]);
    assert_eq!(texts("a&foo;b"), vec!["a&foo;b".to_string()]);
    assert_eq!(texts("a&#;b"), vec!["a&#;b".to_string()]);
    assert_eq!(texts("a&;b"), vec!["a&;b".to_string()]);
}

#[test]
fn w152a_character_references_in_attribute_values() {
    // Attribute values decode references (with the historical rule), and a
    // bare `&` stays literal.
    let (_, attrs) = first_element("<p title=\"&\">x", "p").expect("p element");
    assert_eq!(attrs, vec![("title".to_string(), "&".to_string())]);

    let (_, attrs) = first_element("<p title=\"&amp\">x", "p").expect("p element");
    assert_eq!(attrs, vec![("title".to_string(), "&".to_string())]);

    let (_, attrs) = first_element("<p title=\"a&#0;b&#x80;c\">x", "p").expect("p element");
    assert_eq!(
        attrs,
        vec![("title".to_string(), "a\u{FFFD}b\u{20AC}c".to_string())]
    );
}

#[test]
fn w152a_character_references_in_rcdata_but_not_rawtext() {
    // RCDATA (title/textarea) decodes references; RAWTEXT (style) does not.
    assert_eq!(texts("<title>&#65;</title>"), vec!["A".to_string()]);
    assert_eq!(texts("<style>&#65;</style>"), vec!["&#65;".to_string()]);
}

#[test]
fn w152a_character_references_are_not_decoded_in_attribute_names() {
    let (_, attrs) = first_element("<p a&#0;b=c>x", "p").expect("p element");
    assert_eq!(attrs, vec![("a&#0;b".to_string(), "c".to_string())]);
}