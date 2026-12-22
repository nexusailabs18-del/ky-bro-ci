//! KYVELIX-W152A: table insertion-mode dispatch regressions.
//!
//! Wave-152 agent A. The html spec's "in row"/"in table body" fallbacks say
//! "process the token using the rules for the 'in table' insertion mode" —
//! html5lib implements that by *calling* the "in table" phase's method
//! without reassigning `parser.phase`, so the insertion mode survives the
//! dispatch unless the "in table" rules themselves change it. This parser
//! dispatches on `self.mode`, so the fallbacks switch the mode temporarily
//! and restore it afterwards; the restore is decided by a mode epoch (see
//! `HtmlParser::mode_epoch`), not by the resulting mode.
//!
//! The bug this pins: a nested `<table>` inside a row ends in "in table"
//! again (the "in table" `<table>` rule pops back to the table context and
//! the "in body" `<table>` rule re-enters "in table"), so the old
//! "restore when the mode still reads InTable" heuristic wrongly rewound the
//! mode to "in row". Every later `<tr>`/`</tr>`/`</table>` was then handled
//! by the wrong rules and the second table was never closed (WPT
//! tricky01.dat case 7 — the last failing case of the whole `.dat` corpus).

use dom::node::NodeId;
use dom::{parse_html, Document, NodeData};

/// Compact tree dump: one line per node, elements as `<tag>`, text as
/// `"…"`. Mirrors the shape of the html5lib reference trees used while
/// fixing the bug.
fn tree(html: &str) -> Vec<String> {
    let doc = parse_html(html);
    let mut out = Vec::new();
    let root = doc.document_element().unwrap_or_else(|| NodeId::new(0));
    dump(&doc, root, 0, &mut out);
    out
}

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

/// The body's children only (drops the synthetic head and re-bases the
/// indentation so the body's children sit at column 0 — `tree` starts at the
/// html element, so its children are two levels deep).
fn body_children(html: &str) -> Vec<String> {
    tree(html)
        .into_iter()
        .skip_while(|l| l.trim() != "<body>")
        .skip(1)
        .map(|l| {
            l.strip_prefix("  ")
                .and_then(|l| l.strip_prefix("  "))
                .unwrap_or(&l)
                .to_string()
        })
        .collect()
}

#[test]
fn w152a_tricky01_case7() {
    // WPT tricky01.dat case 7 — "insanely badly-nested tag sequence". The
    // expected tree is the html5lib 1.1 reference tree (verified against the
    // vendored .dat expectation, which is byte-identical to upstream at the
    // pinned revision).
    let html = "<TABLE>\n<TR>\n<CENTER><CENTER><TD></TD></TR><TR>\n<FONT>\n<TABLE><tr></tr></TABLE>\n</P>\n<a></font><font></a>\nThis page contains an insanely badly-nested tag sequence.";
    assert_eq!(
        body_children(html),
        vec![
            "<center>".to_string(),
            "  <center>".to_string(),
            "<font>".to_string(),
            "  \"\\n\"".to_string(),
            "<table>".to_string(),
            "  \"\\n\"".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      \"\\n\"".to_string(),
            "      <td>".to_string(),
            "    <tr>".to_string(),
            "      \"\\n\"".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "<font>".to_string(),
            "  \"\\n\"".to_string(),
            "  <p>".to_string(),
            "  \"\\n\"".to_string(),
            "  <a>".to_string(),
            "<a>".to_string(),
            "  <font>".to_string(),
            "<font>".to_string(),
            "  \"\\nThis page contains an insanely badly-nested tag sequence.\"".to_string(),
        ],
    );
}

#[test]
fn w152a_nested_table_in_row_keeps_in_table_mode() {
    // The focused form of the tricky01 bug: the `<table>` inside the row
    // must leave the insertion mode at "in table", so the following `<td>`
    // is handled by the "in table" rules (a new row in the SECOND table)
    // rather than by the "in row" rules.
    let html = "<table><tr><font><table><tr></tr></table><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<font>".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "<font>".to_string(),
            "  \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_nested_table_in_table_body_keeps_in_table_mode() {
    // Same dispatch through "in table body": the nested `<table>` closes the
    // open tbody, so the second table is a sibling of the first one's tbody.
    let html = "<table><tbody><table><tr><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_in_row_anything_else_restores_the_mode() {
    // The other half of the epoch check: a `<style>` dispatched through the
    // "in table" rules does NOT change the insertion mode, so "in row" is
    // restored and the following `<td>` lands in the SAME row.
    let html = "<table><tbody><tr><style>x</style><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <style>".to_string(),
            "        \"x\"".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_in_row_end_tag_anything_else_restores_the_mode() {
    // `</div>` is dispatched through the "in table" rules (the table voodoo);
    // those rules leave the mode alone, so "in row" is restored.
    let html = "<table><tr></div><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_in_row_formatting_end_tag_restores_the_mode() {
    // `</font>` runs the adoption agency through the table voodoo and must
    // not leave the parser stuck in "in table".
    let html = "<table><tr><font>x</font><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<font>".to_string(),
            "  \"x\"".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_select_in_row_switches_to_in_select() {
    // A sub-rule that DOES change the mode still wins: `<select>` in a row
    // is foster-parented and switches the mode to "in select" (WPT
    // tests17.dat case 0).
    let html = "<!doctype html><table><tr><select><td>";
    assert_eq!(
        body_children(html),
        vec!["<select>".to_string(), "<table>".to_string(), "  <tbody>".to_string(), "    <tr>".to_string(), "      <td>".to_string()],
    );
}

#[test]
fn w152a_script_in_row_returns_to_in_row() {
    // The rawtext half of the dispatch: `<script>` in a row is inserted by
    // the "in head" rules (no foster parenting), and the run's "original
    // insertion mode" is the dispatch ORIGIN ("in row"), not the temporary
    // "in table". Without that, `</script>` re-entered "in table" and the
    // following `<td>` opened a second row instead of filling the first.
    let html = "<table><tbody><tr><script>x</script><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <script>".to_string(),
            "        \"x\"".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_textarea_in_row_is_foster_parented() {
    // `<textarea>` has no "in table" arm, so it goes through the table
    // voodoo (foster parenting) and the mode is restored to "in row"
    // afterwards — the `<td>` still lands in the row.
    let html = "<table><tbody><tr><textarea>x</textarea><td>y</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<textarea>".to_string(),
            "  \"x\"".to_string(),
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        \"y\"".to_string(),
        ],
    );
}

#[test]
fn w152a_nested_table_in_cell() {
    // A nested table inside a cell: "in cell" anything else dispatches to
    // "in table", whose `<table>` rule closes the cell's table. The second
    // `<td>` after `</table>` must reopen a cell in the OUTER row.
    let html = "<table><tr><td><table><tr><td>y</table><td>z</table>";
    assert_eq!(
        body_children(html),
        vec![
            "<table>".to_string(),
            "  <tbody>".to_string(),
            "    <tr>".to_string(),
            "      <td>".to_string(),
            "        <table>".to_string(),
            "          <tbody>".to_string(),
            "            <tr>".to_string(),
            "              <td>".to_string(),
            "                \"y\"".to_string(),
            "      <td>".to_string(),
            "        \"z\"".to_string(),
        ],
    );
}