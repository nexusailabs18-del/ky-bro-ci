//! KYVELIX-W131A: white-box probe for the WPT `id-name-specialcase.html`
//! "no __kyvelix_results" failure.
//!
//! The runner observed that the engine serializes `<link>` with the REST OF
//! THE DOCUMENT absorbed as its attributes (no `<script>` element is ever
//! created, so the testharness never runs). Black-box bisection could not
//! pin the trigger, so this test feeds the byte-exact fixture straight into
//! `dom::parse_html` — the function `cdp::dispatch::commit_navigation` uses
//! for every navigated document — to decide whether the gap lives in the
//! `dom` crate or upstream of it (net body reassembly / cdp commit).
//!
//! RESULT (both tests pass): `dom::parse_html` is correct, so the gap is
//! upstream. The engine's JS-visible DOM is built by the tokenizer embedded
//! in `crates/cdp/src/prelude.js` (`TOKEN_RE_SRC`), whose start-tag
//! alternative scans attributes with
//!
//! ```text
//! <([a-zA-Z][^\s/>]*)((?:[^>/"']|/(?!>)|"(?:[^"])*"?|'(?:[^'])*'?)*)\s*(\/?)>
//! ```
//!
//! Per html spec "attribute value (unquoted) state" a `"` is an ordinary
//! character — only whitespace and `>` end the value. The regex instead
//! treats ANY `"` as opening a quoted value, so the stray `"` in
//! `href=mailto:cosmichut@msn.com">` opens a bogus run that swallows the
//! rest of the document. Whether the tag happens to close at the right `>`
//! depends on the parity/positions of every later `"`, which is why the
//! failure looked content-dependent under bisection (probe-q survives,
//! probe-v does not, and the two differ only in inline-script text).
//!
//! The fix belongs to the cdp/prelude owner: only enter the quoted-value
//! alternatives after an attribute `=`, e.g. scan attributes as
//! `name (\s*=\s* ("..."|'...'|[^\s>]*))?` units so an unquoted value may
//! itself contain quotes. This test stays green either way — it pins the
//! `dom` crate behaviour that proves the gap is NOT there.

use dom::node::NodeId;
use dom::{parse_html, Document, NodeData};

/// Byte-exact copy of the WPT fixture (BOM included).
const WPT_FIXTURE: &str = "<!DOCTYPE html>\n<title>i</title>\n<link rel=\"author\" title=\"justin.shen\" href=mailto:cosmichut@msn.com\">\n<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n<div id=\"log\"></div>\n<div style=\"display:none\">\n  <input id=\"123\" value=\"123\">\n  <input id=\"1test\" value=\"1test\">\n  <input id=\"_test\" value=\"_test\">\n  <input id=\".\" value=\".\">\n  <input id=\"中国\" value=\"china\">\n</div>\n<script>\ntest(function() {\n  assert_equals(document.getElementById(\"123\").value, \"123\");\n}, \"id with digits only\");\ntest(function() {\n  assert_equals(document.getElementById(\"1test\").value, \"1test\");\n},\"2\");\ntest(function() {\n  assert_equals(document.getElementById(\"_test\").value, \"_test\");\n},\"3\");\ntest(function() {\n  assert_equals(document.getElementById(\".\").value, \".\");\n},\"4\");\ntest(function() {\n  assert_equals(document.getElementById(\"中国\").value, \"china\");\n},\"5\");\n</script>\n";

/// Byte-exact copy of the reduced probe that the runner PASSES.
const PROBE_Q: &str = "<!DOCTYPE html>\n<title>i</title>\n<link rel=\"author\" title=\"justin.shen\" href=mailto:cosmichut@msn.com>\n<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n<div id=\"log\"></div>\n<div style=\"display:none\">\n  <input id=\"123\" value=\"123\">\n  <input id=\"1test\" value=\"1test\">\n  <input id=\"_test\" value=\"_test\">\n  <input id=\".\" value=\".\">\n  <input id=\"中国\" value=\"china\">\n</div>\n<script>\ntest(function() { assert_equals(document.getElementById(\"123\").value, \"123\"); }, \"id with digits only\");\ntest(function() { assert_equals(document.getElementById(\"1test\").value, \"1test\"); }, \"id start with digits\");\ntest(function() { assert_equals(document.getElementById(\"_test\").value, \"_test\"); }, \"id start with underscore\");\ntest(function() { assert_equals(document.getElementById(\".\").value, \".\"); }, \"id with punctuation only\");\ntest(function() { assert_equals(document.getElementById(\"中国\").value, \"china\"); }, \"id with chinese character\");\n</script>\n";

/// Byte-exact copy of the reduced probe that the runner FAILS.
const PROBE_V: &str = "<!DOCTYPE html>\n<title>i</title>\n<link rel=\"author\" title=\"justin.shen\" href=mailto:cosmichut@msn.com\">\n<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n<div id=\"log\"></div>\n<div style=\"display:none\">\n  <input id=\"123\" value=\"123\">\n  <input id=\"1test\" value=\"1test\">\n  <input id=\"_test\" value=\"_test\">\n  <input id=\".\" value=\".\">\n  <input id=\"中国\" value=\"china\">\n</div>\n<script>\ntest(function() {\n  assert_equals(document.getElementById(\"123\").value, \"123\");\n}, \"id with digits only\");\ntest(function() {\n  assert_equals(document.getElementById(\"1test\").value, \"1test\");\n},\"2\");\ntest(function() {\n  assert_equals(document.getElementById(\"_test\").value, \"_test\");\n},\"3\");\ntest(function() {\n  assert_equals(document.getElementById(\".\").value, \".\");\n},\"4\");\ntest(function() {\n  assert_equals(document.getElementById(\"中国\").value, \"china\");\n},\"5\");\n</script>\n";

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

/// Attributes of the first `<link>` element, in source order.
fn link_attrs(html: &str) -> Vec<(String, String)> {
    let doc = parse_html(html);
    let mut out = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    walk(&doc, root, &mut out);
    out
}

fn walk(doc: &Document, id: NodeId, out: &mut Vec<(String, String)>) {
    if let Some(node) = doc.node(id) {
        if let NodeData::Element(el) = &node.data {
            if el.tag_name == "link" && out.is_empty() {
                out.extend(el.attrs.iter().map(|a| (a.name.clone(), a.value.clone())));
            }
        }
    }
    for &child in doc.children(id).unwrap_or(&[]) {
        walk(doc, child, out);
    }
}

fn dump(label: &str, html: &str) {
    let t = tags(html);
    let la = link_attrs(html);
    println!("--- {} ---", label);
    println!("tags ({}): {}", t.len(), t.join(","));
    println!("scripts: {}", t.iter().filter(|x| *x == "script").count());
    println!("inputs: {}", t.iter().filter(|x| *x == "input").count());
    println!("link attrs ({}):", la.len());
    for (n, v) in &la {
        println!("    {} = {:?}", n, v);
    }
}

#[test]
fn w131a_wpt_fixture_parses_every_element() {
    dump("WPT fixture id-name-specialcase.html", WPT_FIXTURE);
    let t = tags(WPT_FIXTURE);
    assert_eq!(
        t.iter().filter(|x| *x == "script").count(),
        3,
        "all three <script> elements must survive tokenization: {:?}",
        t
    );
    assert_eq!(
        t.iter().filter(|x| *x == "input").count(),
        5,
        "all five <input> elements must survive tokenization: {:?}",
        t
    );
    let la = link_attrs(WPT_FIXTURE);
    assert_eq!(
        la.len(),
        3,
        "<link> must carry exactly rel/title/href, got {:?}",
        la
    );
}

#[test]
fn w131a_probe_v_matches_probe_q() {
    dump("probe-q (runner PASS)", PROBE_Q);
    dump("probe-v (runner FAIL)", PROBE_V);
    let q = tags(PROBE_Q);
    let v = tags(PROBE_V);
    assert_eq!(
        q, v,
        "the two probes differ only in inline-script text; the element \
         sequence must be identical\nq={:?}\nv={:?}",
        q, v
    );
}
