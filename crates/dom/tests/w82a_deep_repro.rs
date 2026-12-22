//! KYVELIX-W82A: stack-overflow repro — deeply nested HTML must not crash
//! the dom crate (serialize/text_content recursion) nor the parser.

use dom::html::parse_html;

fn deep_html(depth: usize) -> String {
    let mut s = String::with_capacity(depth * 12);
    s.push_str("<!DOCTYPE html><html><body>");
    for _ in 0..depth {
        s.push_str("<div>");
    }
    s.push_str("x");
    for _ in 0..depth {
        s.push_str("</div>");
    }
    s.push_str("</body></html>");
    s
}

#[test]
fn w82a_parse_deep_nesting_does_not_crash() {
    let doc = parse_html(&deep_html(200_000));
    let body = doc.body().expect("body");
    let kids = doc.children(body).unwrap();
    assert_eq!(kids.len(), 1);
}

#[test]
fn w82a_serialize_deep_nesting_does_not_crash() {
    let doc = parse_html(&deep_html(200_000));
    let body = doc.body().expect("body");
    let html = doc.inner_html(body);
    assert!(html.len() > 200_000 * 5);
    let outer = doc.outer_html(body);
    assert!(outer.starts_with("<body>"));
}

#[test]
fn w82a_text_content_deep_nesting_does_not_crash() {
    let doc = parse_html(&deep_html(200_000));
    let body = doc.body().expect("body");
    let t = doc.text_content(body);
    assert_eq!(t, "x");
}
