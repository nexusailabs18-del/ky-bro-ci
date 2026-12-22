//! KYVELIX-W111A: dom-crate parser / tree-construction probes.
//!
//! Wave-111 agent A. The engine's JS-visible DOM lives in the cdp prelude;
//! the Rust `dom` crate is the CDP `DOM.*` snapshot source and the iframe /
//! subresource discovery parser (`dispatch.rs` parses every navigated
//! document with `dom::parse_html`). These tests pin the tree-construction
//! behaviour that path depends on.

use dom::node::NodeId;
use dom::{parse_html, Document, NodeData};

/// Depth-first tag names of every element in the document (document order).
fn tags(html: &str) -> Vec<String> {
    let doc = parse_html(html);
    let mut out = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    collect(&doc, root, &mut out);
    out
}

fn collect(doc: &Document, id: NodeId, out: &mut Vec<String>) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Element(el) = &node.data {
            out.push(el.tag_name.clone());
        }
    }
    for &child in doc.children(id).unwrap_or(&[]) {
        collect(doc, child, out);
    }
}

fn iframe_srcs(html: &str) -> Vec<String> {
    let doc = parse_html(html);
    doc.query_selector_all("iframe")
        .unwrap_or_default()
        .iter()
        .filter_map(|n| doc.node(*n))
        .filter_map(|node| node.data.as_element())
        .filter_map(|el| {
            el.attrs
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case("src"))
                .map(|a| a.value.clone())
        })
        .collect()
}

#[test]
fn w111a_elements_after_script_are_kept() {
    // html spec: `</script>` returns the tree builder to the previous
    // insertion mode. A regression that leaves the builder in Text mode
    // swallows every element after the first `</script>`.
    let html = r#"<!DOCTYPE html><html><head><script>var a = 1 < 2;</script></head>
<body><p>one</p><script>var b = 3 > 2;</script><p>two</p><img src="x.png"><h1>three</h1></body></html>"#;
    let t = tags(html);
    for want in ["html", "head", "script", "body", "p", "img", "h1"] {
        assert!(t.iter().any(|x| x == want), "missing <{want}> in {t:?}");
    }
    assert_eq!(t.iter().filter(|x| *x == "p").count(), 2, "both <p> kept: {t:?}");
    assert_eq!(t.iter().filter(|x| *x == "script").count(), 2, "both <script> kept: {t:?}");
}

#[test]
fn w111a_iframe_after_script_is_discoverable() {
    // dispatch.rs registers one CDP child frame per `<iframe>` found by the
    // Rust parser. An iframe that follows a `<script>` must still be found.
    let html = r#"<!DOCTYPE html><html><body><script>1</script><iframe src="a.html"></iframe><script>2</script><iframe src="b.html"></iframe></body></html>"#;
    assert_eq!(
        iframe_srcs(html),
        vec!["a.html".to_string(), "b.html".to_string()],
        "both iframes discovered"
    );
}

#[test]
fn w111a_text_mode_resets_after_rawtext_and_rcdata() {
    // style/title/textarea are rawtext/rcdata runs; the builder must return
    // to the enclosing mode afterwards.
    let html = r#"<!DOCTYPE html><html><head><style>a{content:"</style>"}</style><title>x</title></head><body><textarea></textarea><p>after</p></body></html>"#;
    let t = tags(html);
    assert!(t.iter().any(|x| x == "p"), "<p> after rawtext runs kept: {t:?}");
    assert!(t.iter().any(|x| x == "style"), "style kept: {t:?}");
    assert!(t.iter().any(|x| x == "textarea"), "textarea kept: {t:?}");
}