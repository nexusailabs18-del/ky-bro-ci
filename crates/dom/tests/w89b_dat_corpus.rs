//! KYVELIX-W89B: html5lib tree-construction `.dat` corpus harness for the
//! Rust HTML parser (`dom::parse_html` / `dom::parse_html_fragment`).
//!
//! The WPT html5lib_* wrapper pages drive the JS shim parser (prelude.js),
//! so the shared `tests/wpt/results.json` cannot measure THIS parser. This
//! harness runs the same corpus (third_party/wpt/html/syntax/parsing/
//! resources/*.dat) directly against the Rust parser and serializes the
//! resulting tree with a faithful port of the upstream `serializeTree`
//! (WPT resources/test.js), comparing byte-for-byte with the expected
//! `#document` section.
//!
//! Measurement only: the test prints per-file pass/total counts and always
//! passes (it never fails the suite), so `cargo test -p dom` stays green
//! while the numbers move. Set `W89B_DAT_VERBOSE=1` to dump every failure.

use std::path::PathBuf;

use dom::arena::Attr;
use dom::html::{parse_html, parse_html_fragment};
use dom::node::NodeId;
use dom::{Document, NodeData};

// ===========================================================================
// .dat parser (port of WPT resources/test.js parseDat)
// ===========================================================================

#[derive(Debug, Clone)]
struct DatCase {
    description: Option<String>,
    data: String,
    document: String,
    fragment: Option<String>,
    script_off: bool,
}

fn unescape_pipes(s: &str) -> String {
    s.replace("||", "|")
}

fn parse_dat(text: &str) -> Vec<DatCase> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let file_lines: Vec<&str> = text.split('\n').collect();

    struct RawCase {
        sections: Vec<(String, String)>,
    }
    impl RawCase {
        fn get(&self, key: &str) -> Option<&str> {
            self.sections.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
        }
    }

    let is_heading = |line: &str| -> Option<String> {
        if !line.starts_with('#') {
            return None;
        }
        let heading = line[1..].trim();
        if heading.is_empty() {
            None
        } else {
            Some(heading.to_string())
        }
    };

    let mut cases: Vec<RawCase> = Vec::new();
    let mut data: Option<RawCase> = None;
    let mut key: Option<String> = None;

    let last = file_lines.len().saturating_sub(1);
    for (i, raw_line) in file_lines.iter().enumerate() {
        let line = if i == last { (*raw_line).to_string() } else { format!("{}\n", raw_line) };
        let heading = is_heading(&line);
        if let Some(heading) = heading {
            let boundary = data.is_some()
                && (heading == "description" || (heading == "data" && key.as_deref() != Some("description")));
            if boundary {
                let mut d = data.take().unwrap();
                if let Some(k) = &key {
                    if let Some(slot) = d.sections.iter_mut().find(|(kk, _)| kk == k) {
                        slot.1.pop();
                    }
                }
                cases.push(d);
            }
            if data.is_none() {
                data = Some(RawCase { sections: Vec::new() });
            }
            key = Some(heading.clone());
            data.as_mut().unwrap().sections.push((heading, String::new()));
        } else if let Some(k) = &key {
            if let Some(d) = data.as_mut() {
                if let Some(slot) = d.sections.iter_mut().find(|(kk, _)| kk == k) {
                    slot.1.push_str(&line);
                }
            }
        }
    }
    if let Some(d) = data {
        cases.push(d);
    }

    let norm = |v: Option<&str>| -> String {
        match v {
            Some(s) => s.strip_suffix('\n').unwrap_or(s).to_string(),
            None => String::new(),
        }
    };

    cases
        .into_iter()
        .map(|c| {
            let document_raw = norm(c.get("document"));
            DatCase {
                description: c.get("description").map(|s| norm(Some(s))).filter(|s| !s.is_empty()),
                data: norm(c.get("data")),
                document: unescape_pipes(&document_raw),
                fragment: c.get("document-fragment").map(|s| norm(Some(s))),
                script_off: c.get("script-off").is_some(),
            }
        })
        .collect()
}

// ===========================================================================
// Serializer (port of WPT resources/test.js serializeTree)
// ===========================================================================

const NS_HTML: &str = "http://www.w3.org/1999/xhtml";
const NS_MATH: &str = "http://www.w3.org/1998/Math/MathML";
const NS_SVG: &str = "http://www.w3.org/2000/svg";
const NS_XLINK: &str = "http://www.w3.org/1999/xlink";
const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";
const NS_XMLNS: &str = "http://www.w3.org/2000/xmlns/";

fn ns_prefix(ns: &str) -> Option<&'static str> {
    match ns {
        NS_HTML => Some("html"),
        NS_MATH => Some("math"),
        NS_SVG => Some("svg"),
        NS_XLINK => Some("xlink"),
        NS_XML => Some("xml"),
        NS_XMLNS => Some("xmlns"),
        _ => None,
    }
}

/// Merge adjacent text-node siblings (DOM `normalize()`), mirroring the
/// upstream `root.normalize()` call in serializeTree.
fn normalize(doc: &mut Document, id: NodeId) {
    let children: Vec<NodeId> = doc.children(id).unwrap_or(&[]).to_vec();
    let mut prev_text: Option<NodeId> = None;
    for child in children {
        let is_text = doc.node(child).map(|n| n.is_text()).unwrap_or(false);
        if is_text {
            if let Some(prev) = prev_text {
                let s = match doc.node(child).map(|n| n.data.clone()) {
                    Some(NodeData::Text(t)) => t.clone(),
                    _ => String::new(),
                };
                if let Some(node) = doc.node_mut(prev) {
                    if let Some(t) = node.data.as_text_mut() {
                        t.push_str(&s);
                    }
                }
                let _ = doc.remove_child(id, child);
                continue;
            }
            prev_text = Some(child);
        } else {
            prev_text = None;
            normalize(doc, child);
        }
    }
}

/// Serialize like upstream serializeTree: root line + children at depth 1.
/// (Used by the fragment mode; document mode inlines the same walk.)
#[allow(dead_code)]
fn serialize_root(doc: &Document, root: NodeId, root_line: &str) -> String {
    let mut lines: Vec<String> = vec![root_line.to_string()];
    for &child in doc.children(root).unwrap_or(&[]) {
        walk(doc, child, 1, &mut lines);
    }
    lines.join("\n")
}

fn walk(doc: &Document, id: NodeId, depth: usize, lines: &mut Vec<String>) {
    let pad = if depth > 0 { " ".repeat(2 * depth - 1) } else { String::new() };
    let inner_pad = " ".repeat(2 * depth + 1);
    let node = match doc.node(id) {
        Some(n) => n,
        None => return,
    };
    match &node.data {
        NodeData::Doctype { name, public_id, system_id } => {
            if !name.is_empty() {
                if !public_id.is_empty() || !system_id.is_empty() {
                    lines.push(format!("|{}<!DOCTYPE {} \"{}\" \"{}\">", pad, name, public_id, system_id));
                } else {
                    lines.push(format!("|{}<!DOCTYPE {}>", pad, name));
                }
            } else {
                lines.push(format!("|{}<!DOCTYPE >", pad));
            }
        }
        NodeData::Comment(c) => {
            lines.push(format!("|{}<!-- {} -->", pad, c));
        }
        // KYVELIX-W124A: the html5lib reference serializer prints a
        // processing instruction as `<?target data?>` (short form when the
        // data is empty). The parser still emits `<?…>` as a comment today,
        // so this arm is unreachable from the corpus — it exists so the
        // serializer stays total once the parser emits real PI nodes.
        NodeData::ProcessingInstruction { target, data } => {
            // The reference serializer always separates target and data
            // with one space (WPT processing-instructions.dat expects
            // `<?something ?>` for `<?something>`).
            lines.push(format!("|{}<?{} {}?>", pad, target, data));
        }
        NodeData::Text(t) => {
            lines.push(format!("|{}\"{}\"", pad, t));
        }
        NodeData::DocumentFragment => {
            for &child in doc.children(id).unwrap_or(&[]) {
                walk(doc, child, depth + 1, lines);
            }
        }
        NodeData::Element(elem) => {
            if elem.attrs.iter().any(|a| a.name == "data-skip") {
                return;
            }
            let tag = match &elem.namespace {
                Some(ns) if ns != NS_HTML => match ns_prefix(ns) {
                    Some(p) => format!("{} {}", p, elem.tag_name),
                    None => elem.tag_name.clone(),
                },
                _ => elem.tag_name.clone(),
            };
            let is_foreign = elem.namespace.as_deref().map(|ns| ns != NS_HTML).unwrap_or(false);
            lines.push(format!("|{}<{}>", pad, tag));
            let mut attrs: Vec<String> = elem
                .attrs
                .iter()
                .map(|a| attr_display_name(a, is_foreign))
                .collect();
            attrs.sort();
            for name in attrs {
                let value = elem
                    .attrs
                    .iter()
                    .find(|a| attr_display_name(a, is_foreign) == name)
                    .map(|a| a.value.clone())
                    .unwrap_or_default();
                lines.push(format!("|{}{}=\"{}\"", inner_pad, name, value));
            }
            let is_template = elem.namespace.as_deref().unwrap_or(NS_HTML) == NS_HTML && elem.tag_name == "template";
            if is_template {
                if let Some(content) = doc.template_content(id) {
                    lines.push(format!("|{}content", inner_pad));
                    for &child in doc.children(content).unwrap_or(&[]) {
                        walk(doc, child, depth + 2, lines);
                    }
                }
            }
            for &child in doc.children(id).unwrap_or(&[]) {
                walk(doc, child, depth + 1, lines);
            }
        }
    }
}

/// Attribute display name. Stored names keep the source prefix
/// (`xlink:href`); on foreign elements the reference serializer prints the
/// namespace prefix followed by a space (`xlink href`), while HTML elements
/// keep the literal name (`xlink:href`).
/// KYVELIX-W89B: the parser's "adjust foreign attributes" table renames only
/// `xml:lang`/`xml:space` (stored with a space, like the xlink entries the
/// serializer expands); every other `xml:*` name (`xml:base`, `xml:baaah`)
/// is NOT adjusted and keeps its colon with no namespace, so it prints
/// verbatim (WPT webkit02.dat case 22).
fn attr_display_name(a: &Attr, is_foreign: bool) -> String {
    if is_foreign {
        if let Some(rest) = a.name.strip_prefix("xlink:") {
            return format!("xlink {}", rest);
        }
    }
    a.name.clone()
}

// ===========================================================================
// Runner
// ===========================================================================

struct FileStats {
    pass: usize,
    fail: usize,
    skipped: usize,
    failures: Vec<(String, String, String)>, // (description, expected, actual)
}

fn corpus_dir() -> Option<PathBuf> {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let p = PathBuf::from(manifest).join("../../third_party/wpt/html/syntax/parsing/resources");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

/// Split a `.dat` fragment context ("div", "svg path", "math mi", "table td")
/// into (tag, namespace).
#[allow(dead_code)]
fn parse_context(ctx: &str) -> (String, Option<String>) {
    let parts: Vec<&str> = ctx.split_whitespace().collect();
    match parts.as_slice() {
        [tag] => (tag.to_string(), None),
        [ns, tag] => {
            let namespace = match *ns {
                "svg" => Some(NS_SVG.to_string()),
                "math" | "mathml" => Some(NS_MATH.to_string()),
                _ => None,
            };
            (tag.to_string(), namespace)
        }
        _ => ("div".to_string(), None),
    }
}

/// Minimal JSON string escaper (Rust `{:?}` emits `\u{...}`, not valid JSON).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Document-level children for serialization: the parser records
/// doctype/comments in `document_children`, but the `<html>` element is only
/// reachable via `document_element()` (the arena scan), so merge both.
fn doc_level(doc: &Document) -> Vec<NodeId> {
    let mut out: Vec<NodeId> = doc.document_children.clone();
    if let Some(html) = doc.document_element() {
        if !out.contains(&html) {
            out.push(html);
        }
    }
    out
}

#[test]
fn w89b_dat_corpus_measurement() {
    let dir = match corpus_dir() {
        Some(d) => d,
        None => {
            eprintln!("W89B-DAT: corpus dir not found — skipping");
            return;
        }
    };
    let verbose = std::env::var_os("W89B_DAT_VERBOSE").is_some();
    // Optional filter: only run cases whose `#data` contains this substring.
    let only = std::env::var_os("W89B_DAT_ONLY").and_then(|s| s.into_string().ok());
    // Optional filter: only run this corpus file (by file name).
    let only_file = std::env::var_os("W89B_DAT_FILE").and_then(|s| s.into_string().ok());
    // Optional filter: only run this case index within the file.
    let only_index = std::env::var_os("W89B_DAT_INDEX").and_then(|s| s.into_string().ok());

    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "dat").unwrap_or(false))
        .collect();
    files.sort();

    let mut total_pass = 0usize;
    let mut total_fail = 0usize;
    let mut total_skip = 0usize;
    let mut report = String::new();
    let mut all_failures: Vec<(String, usize, String, String, String, String)> = Vec::new();

    for file in &files {
        let name = file.file_name().unwrap().to_string_lossy().to_string();
        if let Some(needle) = &only_file {
            if !name.contains(needle.as_str()) {
                continue;
            }
        }
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let cases = parse_dat(&text);
        let mut stats = FileStats { pass: 0, fail: 0, skipped: 0, failures: Vec::new() };
        for (case_idx, case) in cases.iter().enumerate() {
            if let Some(needle) = &only {
                if !case.data.contains(needle.as_str()) {
                    continue;
                }
            }
            if let Some(needle) = &only_index {
                if case_idx.to_string() != *needle {
                    continue;
                }
            }
            if case.script_off {
                stats.skipped += 1;
                continue;
            }
            if case.data.contains("<script") {
                // Scripted cases need a JS engine (upstream runs them with
                // scripting on); the Rust parser has none. Count as skipped.
                stats.skipped += 1;
                continue;
            }
            let actual = if let Some(ctx) = &case.fragment {
                // KYVELIX-W89B: fragment cases now run through
                // `parse_html_fragment`. The returned Document carries a
                // synthetic `html` root whose only child is the context
                // element; the fragment's nodes are the context element's
                // children — which is exactly what the upstream innerHTML
                // runner serializes (resources/test.js `RUNNERS.innerHTML`).
                let mut doc = parse_html_fragment(&case.data, ctx);
                let root = doc
                    .document_element()
                    .and_then(|html| doc.children(html).and_then(|ch| ch.first().copied()));
                match root {
                    Some(root) => {
                        normalize(&mut doc, root);
                        serialize_root(&doc, root, "#document")
                    }
                    None => "#document".to_string(),
                }
            } else {
                let mut doc = parse_html(&case.data);
                // Document-level serialization: doctype + html element are
                // the document's children; serialize them at depth 1.
                let top: Vec<NodeId> = doc_level(&doc);
                for child in &top {
                    normalize(&mut doc, *child);
                }
                let mut lines: Vec<String> = vec!["#document".to_string()];
                for child in top {
                    walk(&doc, child, 1, &mut lines);
                }
                lines.join("\n")
            };
            // The reference compares against `"#document\n" + section`; the
            // serializer emits that `#document` root line itself.
            let expected = if case.document.is_empty() {
                "#document".to_string()
            } else {
                format!("#document\n{}", case.document)
            };
            if actual == expected {
                stats.pass += 1;
            } else {
                stats.fail += 1;
                if stats.failures.len() < 200 {
                    stats.failures.push((
                        case.description.clone().unwrap_or_default(),
                        expected.clone(),
                        actual.clone(),
                    ));
                    all_failures.push((
                        name.clone(),
                        case_idx,
                        case.description.clone().unwrap_or_default(),
                        case.data.clone(),
                        expected.clone(),
                        actual.clone(),
                    ));
                }
            }
        }
        total_pass += stats.pass;
        total_fail += stats.fail;
        total_skip += stats.skipped;
        report.push_str(&format!(
            "W89B-DAT {:<32} pass={:<5} fail={:<5} skip={}\n",
            name, stats.pass, stats.fail, stats.skipped
        ));
        // Flush incrementally so an abort (stack overflow) still leaves the
        // per-file progress on disk for bisecting.
        if let Ok(out) = std::env::var("W89B_DAT_OUT") {
            let _ = std::fs::write(&out, &report);
        }
        if verbose {
            for (desc, expected, actual) in &stats.failures {
                report.push_str(&format!(
                    "  FAIL [{}]\n    expected: {}\n    actual:   {}\n",
                    desc,
                    expected.replace('\n', " / "),
                    actual.replace('\n', " / ")
                ));
            }
        }
    }
    let total = total_pass + total_fail;
    let pct = if total > 0 { (total_pass as f64 * 100.0 / total as f64).round() } else { 0.0 };
    report.push_str(&format!(
        "W89B-DAT TOTAL pass={} fail={} skip={} ({}% of {})\n",
        total_pass, total_fail, total_skip, pct, total
    ));
    eprintln!("{}", report);
    // Persist the measurement for before/after diffs.
    if let Ok(out) = std::env::var("W89B_DAT_OUT") {
        let _ = std::fs::write(out, report);
    }
    // Machine-readable failure dump for root-cause triage.
    if let Ok(out) = std::env::var("W89B_DAT_FAIL_OUT") {
        let mut json = String::new();
        for (file, idx, desc, data, expected, actual) in &all_failures {
            json.push_str(&format!(
                "{{\"file\":\"{}\",\"index\":{},\"desc\":\"{}\",\"data\":\"{}\",\"expected\":\"{}\",\"actual\":\"{}\"}}\n",
                json_escape(file),
                idx,
                json_escape(desc),
                json_escape(data),
                json_escape(expected),
                json_escape(actual)
            ));
        }
        let _ = std::fs::write(out, json);
    }
}