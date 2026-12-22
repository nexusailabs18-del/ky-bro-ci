//! KYVELIX-W410A: DOM-only inline visibility micro-benchmark (release).
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w410a_bench
//!
//! Measures:
//!   * per-call `inline_visibility` (cold parse vs cached hit) in ns,
//!   * `is_inline_hidden_subtree` warm cost,
//!   * visibility-filtered extraction over the HN fixture (~2000 nodes):
//!     current `Document::text_content` walk vs inline-only filtered walk.

use dom::node::NodeId;
use dom::{parse_html, Document};
use std::time::Instant;

const RUNS: usize = 7;

fn best_ns<F: FnMut()>(mut f: F) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..RUNS {
        let t = Instant::now();
        f();
        let ns = t.elapsed().as_secs_f64() * 1e9;
        if ns < best {
            best = ns;
        }
    }
    best
}

fn load_hn() -> String {
    for p in ["/tmp/opencode/w400a-hn.html", "/tmp/opencode/w391a-hn.html"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            return s;
        }
    }
    panic!("HN fixture not found at /tmp/opencode/w400a-hn.html");
}

fn element_ids(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| doc.node(id).map(|n| n.is_element()).unwrap_or(false))
        .collect()
}

/// Visibility-filtered extraction: iterative DFS, skip inline-hidden
/// subtrees, append visible text node data.
fn filtered_text(doc: &Document, root: NodeId) -> (String, usize, usize) {
    let mut out = String::new();
    let mut stack: Vec<NodeId> = vec![root];
    let mut visible_elements = 0usize;
    let mut visible_texts = 0usize;
    while let Some(id) = stack.pop() {
        match doc.node(id).map(|n| &n.data) {
            Some(dom::arena::NodeData::Text(t)) => {
                out.push_str(t);
                visible_texts += 1;
            }
            Some(dom::arena::NodeData::Element(_)) => {
                if doc.is_inline_hidden_subtree(id) {
                    continue;
                }
                visible_elements += 1;
                if let Some(ch) = doc.children(id) {
                    stack.extend(ch.iter().rev().copied());
                }
            }
            Some(dom::arena::NodeData::DocumentFragment) => {
                if let Some(ch) = doc.children(id) {
                    stack.extend(ch.iter().rev().copied());
                }
            }
            _ => {}
        }
    }
    (out, visible_elements, visible_texts)
}

fn main() {
    let html = load_hn();
    let doc = parse_html(&html);
    let els = element_ids(&doc);
    let all_nodes = doc.arena.len();
    let text_nodes = (0..all_nodes as u32)
        .map(NodeId)
        .filter(|&id| doc.node(id).map(|n| n.is_text()).unwrap_or(false))
        .count();
    let style_attrs = els
        .iter()
        .filter(|&&id| doc.node(id).and_then(|n| n.get_attr("style")).is_some())
        .count();
    let hidden_nodes = els
        .iter()
        .filter(|&&id| doc.is_inline_hidden_subtree(id))
        .count();

    println!("W410A HN fixture: {} bytes, {} slots, {} elements, {} text, {} style attrs, {} inline-hidden subtrees",
        html.len(), all_nodes, els.len(), text_nodes, style_attrs, hidden_nodes);

    // --- per-call inline_visibility: cold parse vs cached ---
    let n_els = els.len().max(1);
    let mut cold_best = f64::INFINITY;
    for _ in 0..RUNS {
        let fresh = parse_html(&html);
        let fresh_els = element_ids(&fresh);
        let t = Instant::now();
        let mut acc = 0u32;
        for &id in &fresh_els {
            let v = fresh.inline_visibility(id);
            acc += v.visible as u32;
        }
        let ns = t.elapsed().as_secs_f64() * 1e9 / fresh_els.len().max(1) as f64;
        std::hint::black_box(acc);
        if ns < cold_best {
            cold_best = ns;
        }
    }
    // Warm the cache once.
    let mut acc = 0u32;
    for &id in &els {
        let v = doc.inline_visibility(id);
        acc += v.visible as u32;
    }
    std::hint::black_box(acc);
    let warm_ns = best_ns(|| {
        let mut a = 0u32;
        for &id in &els {
            let v = doc.inline_visibility(id);
            a += v.visible as u32;
        }
        std::hint::black_box(a);
    }) / n_els as f64;

    // --- subtree helper (warm) ---
    let subtree_ns = best_ns(|| {
        let mut a = 0usize;
        for &id in &els {
            if doc.is_inline_hidden_subtree(id) {
                a += 1;
            }
        }
        std::hint::black_box(a);
    }) / n_els as f64;

    // --- extraction: current text_content vs inline-only filtered ---
    let body = doc.body().expect("HN body");
    let current_text = doc.text_content(body);
    let current_ns = best_ns(|| {
        let s = doc.text_content(body);
        std::hint::black_box(s.len());
    });
    let (filt_text, vis_el, vis_tx) = filtered_text(&doc, body);
    assert_eq!(
        filt_text, current_text,
        "HN fixture has no hidden text; filtered text must equal current text"
    );
    let filtered_ns = best_ns(|| {
        let (s, _, _) = filtered_text(&doc, body);
        std::hint::black_box(s.len());
    });

    println!("\n| metric | value |");
    println!("|---|---:|");
    println!("| inline_visibility cold (parse, ns/element) | {:.1} |", cold_best);
    println!("| inline_visibility cached (ns/call) | {:.1} |", warm_ns);
    println!("| is_inline_hidden_subtree cached (ns/call) | {:.1} |", subtree_ns);
    println!("| current text_content HN (us total) | {:.2} |", current_ns / 1000.0);
    println!("| inline-only filtered extraction HN (us total) | {:.2} |", filtered_ns / 1000.0);
    println!("| filtered extraction ns/node ({} slots) | {:.1} |", all_nodes, filtered_ns / all_nodes as f64);
    println!("| visible elements / text nodes / chars | {} / {} / {} |", vis_el, vis_tx, filt_text.len());
}
