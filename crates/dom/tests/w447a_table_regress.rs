//! KYVELIX-W447A — table parser regression tests (structure, implied tbody,
//! foster parenting, nested tables, inline-string round trips).

use dom::node::NodeId;
use dom::{parse_html, Document, NodeData};

fn dump(doc: &Document, id: NodeId, depth: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(depth);
    match doc.node(id).map(|n| &n.data) {
        Some(NodeData::Text(t)) => out.push(format!("{}{:?}", pad, t)),
        Some(NodeData::Element(el)) => {
            out.push(format!("{}<{}>", pad, el.tag_name));
            for &c in doc.children(id).unwrap_or(&[]) {
                dump(doc, c, depth + 1, out);
            }
        }
        _ => {
            for &c in doc.children(id).unwrap_or(&[]) {
                dump(doc, c, depth, out);
            }
        }
    }
}

fn body_tree(html: &str) -> Vec<String> {
    let doc = parse_html(html);
    let body = doc.body().expect("body");
    let mut out = Vec::new();
    for &c in doc.children(body).unwrap_or(&[]) {
        dump(&doc, c, 0, &mut out);
    }
    out
}

#[test]
fn w447a_well_formed_table_structure_and_implied_tbody() {
    let html = "<!doctype html><table class=\"data\"><thead><tr><th>h</th></tr></thead><tbody><tr class=\"row\" data-id=\"7\"><td class=\"c\">a</td><td><span>b</span></td><td><a href=\"/x\" title=\"t\">link</a></td></tr></tbody></table>";
    let doc = parse_html(html);
    let body = doc.body().unwrap();
    let table = doc.children(body).unwrap()[0];
    let te = doc.node(table).unwrap().data.as_element().unwrap();
    assert_eq!(te.tag_name, "table");
    assert_eq!(te.get_attr("class"), Some("data"));
    let kids = doc.children(table).unwrap();
    assert_eq!(kids.len(), 2, "thead + tbody");
    assert_eq!(doc.node(kids[0]).unwrap().tag_name(), Some("thead"));
    assert_eq!(doc.node(kids[1]).unwrap().tag_name(), Some("tbody"));
    let rows = doc.children(kids[1]).unwrap();
    assert_eq!(rows.len(), 1);
    let tr = rows[0];
    let tre = doc.node(tr).unwrap().data.as_element().unwrap();
    assert_eq!(tre.tag_name, "tr");
    assert_eq!(tre.get_attr("class"), Some("row"));
    assert_eq!(tre.get_attr("data-id"), Some("7"));
    let cells = doc.children(tr).unwrap();
    assert_eq!(cells.len(), 3);
    assert_eq!(doc.text_content(cells[0]), "a");
    assert_eq!(doc.text_content(cells[1]), "b");
    assert_eq!(doc.text_content(cells[2]), "link");
    let a = doc.children(cells[2]).unwrap()[0];
    let ae = doc.node(a).unwrap().data.as_element().unwrap();
    assert_eq!(ae.tag_name, "a");
    assert_eq!(ae.get_attr("href"), Some("/x"));
    assert_eq!(ae.get_attr("title"), Some("t"));

    // `<table><tr>` implies tbody; `<table><td>` implies tbody + tr.
    let t = body_tree("<table><tr><td>x</td></tr></table>");
    assert_eq!(
        t,
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"x\"".to_string(),
        ]
    );
    let t2 = body_tree("<table><td>y</td></table>");
    assert_eq!(
        t2,
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ]
    );
}

#[test]
fn w447a_foster_parenting_malformed_table() {
    // Non-table content inside <table> is foster-parented before the table.
    let t = body_tree("<table><div>foster</div><tr><td>cell</td></tr></table>");
    assert_eq!(
        t,
        vec![
            "<div>".to_string(),
            "  \"foster\"".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"cell\"".to_string(),
        ]
    );
    // Text run with non-whitespace is foster-parented as one unit.
    let t2 = body_tree("<table> x <tr><td>c</td></tr></table>");
    assert_eq!(
        t2,
        vec![
            "\" x \"".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"c\"".to_string(),
        ]
    );
    // Whitespace-only text stays inside the table (current node).
    let doc = parse_html("<table>\n<tr><td>c</td></tr>\n</table>");
    let body = doc.body().unwrap();
    let table = doc.children(body).unwrap()[0];
    let kids = doc.children(table).unwrap();
    assert!(matches!(doc.node(kids[0]).unwrap().data, NodeData::Text(_)));
    assert_eq!(doc.node(kids[1]).unwrap().tag_name(), Some("tbody"));
}

#[test]
fn w447a_nested_table_and_cell_formatting() {
    let t = body_tree(
        "<table><tr><td><table><tr><td>inner</td></tr></table></td><td><b>bold</b></td></tr></table>",
    );
    assert_eq!(
        t,
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        <table>".to_string(),
            "          <tbody>".to_string(),
            "            <tr>".to_string(),
            "              <td>".to_string(),
            "                \"inner\"".to_string(),
            "      <td>".to_string(),
            "        <b>".to_string(),
            "          \"bold\"".to_string(),
        ]
    );
    // Misnested formatting inside a cell is closed by the cell end tag.
    let t2 = body_tree("<table><tr><td><b>x</td></tr></table>");
    assert_eq!(
        t2,
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        <b>".to_string(),
            "          \"x\"".to_string(),
        ]
    );
}

#[test]
fn w447a_inline_string_roundtrip_and_long_values() {
    let long_val = "0123456789abcdefghijklmnopqrstuvwxyz";
    let html = format!(
        "<my-custom-element-long-name data-x=\"{long_val}\" class=\"c\">t</my-custom-element-long-name>"
    );
    let mut doc = parse_html(&html);
    let body = doc.body().unwrap();
    let el = doc.children(body).unwrap()[0];
    let e = doc.node(el).unwrap().data.as_element().unwrap();
    assert_eq!(e.tag_name, "my-custom-element-long-name");
    assert_eq!(e.get_attr("data-x"), Some(long_val));
    assert_eq!(e.get_attr("class"), Some("c"));
    assert_eq!(e.tag_name.clone(), "my-custom-element-long-name".to_string());
    assert_eq!(e.attrs[0].name.clone(), "data-x".to_string());
    assert_eq!(e.attrs[0].value.clone(), long_val.to_string());

    // Mutating attributes across inline/heap boundaries keeps values exact.
    doc.set_attribute(el, "data-x", "short");
    assert_eq!(doc.node(el).unwrap().get_attr("data-x"), Some("short"));
    doc.set_attribute(el, "data-x", long_val);
    assert_eq!(doc.node(el).unwrap().get_attr("data-x"), Some(long_val));
    doc.remove_attribute(el, "data-x");
    assert_eq!(doc.node(el).unwrap().get_attr("data-x"), None);
}

#[test]
fn w447a_many_rows_structure() {
    let mut html = String::from("<!doctype html><table><tbody>");
    for i in 0..1000 {
        html.push_str(&format!("<tr><td>{i}</td><td>v{i}</td></tr>"));
    }
    html.push_str("</tbody></table>");
    let doc = parse_html(&html);
    let body = doc.body().unwrap();
    let table = doc.children(body).unwrap()[0];
    let tbody = doc.children(table).unwrap()[0];
    let rows = doc.children(tbody).unwrap();
    assert_eq!(rows.len(), 1000);
    assert_eq!(doc.text_content(rows[0]), "0v0");
    assert_eq!(doc.text_content(rows[999]), "999v999");
}
