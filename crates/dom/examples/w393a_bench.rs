//! KYVELIX-W393A: criterion-free dom micro-benchmarks (release).
//!
//! Measures the per-op cost of the dom crate at 1k/10k/100k node document
//! sizes. Run with:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w393a_bench
//!
//! Every row is best-of-3, reported in microseconds per op. The benchmark
//! builds a fresh document per repetition so creation/appending costs are not
//! amortized across runs.

use dom::mutation::{queue_mutation, MutationObserver, MutationObserverInit, MutationRecord, MutationType};
use dom::{Document, node::NodeId};
use std::time::Instant;

const RUNS: usize = 5;

fn build_doc(n: usize) -> (Document, NodeId, Vec<NodeId>) {
    let html = "<html><body><div id=\"root\"></div></body></html>";
    let mut doc = dom::parse_html(html);
    let root = doc.get_element_by_id("root").unwrap();
    let mut els = Vec::with_capacity(n);
    for i in 0..n {
        let id = doc.create_element("div");
        doc.node_mut(id).unwrap().set_attr("class", "item");
        doc.node_mut(id).unwrap().set_attr("data-i", &i.to_string());
        doc.append_child(root, id).unwrap();
        els.push(id);
    }
    (doc, root, els)
}

/// Best-of-RUNS wall time of `f`, in microseconds total.
fn best_us<F: FnMut()>(mut f: F) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..RUNS {
        let t = Instant::now();
        f();
        let us = t.elapsed().as_secs_f64() * 1e6;
        if us < best {
            best = us;
        }
    }
    best
}

fn row(name: &str, n: usize, us_per_op: f64) {
    println!("| {name} | {n} | {us_per_op:.4} |");
}

fn main() {
    let sizes = [1_000usize, 10_000, 100_000];
    println!("| op | N | us/op |");
    println!("|---|---:|---:|");
    for &n in &sizes {
        // --- createElement ---
        let us = best_us(|| {
            let mut doc = Document::new();
            for _ in 0..n {
                std::hint::black_box(doc.create_element("div"));
            }
        });
        row("create_element", n, us / n as f64);

        // --- setAttribute (update existing attr) ---
        let (mut doc, _root, els) = build_doc(n);
        let us = best_us(|| {
            for id in els.iter() {
                doc.node_mut(*id).unwrap().set_attr("data-i", "1");
            }
        });
        row("set_attribute_update", n, us / n as f64);

        // --- setAttribute (add first attribute; W386A shape) ---
        let mut doc2 = Document::new();
        let els2: Vec<NodeId> = (0..n).map(|_| doc2.create_element("div")).collect();
        let mut add_us = f64::INFINITY;
        for _ in 0..RUNS {
            let t = Instant::now();
            for (i, id) in els2.iter().enumerate() {
                doc2.node_mut(*id).unwrap().set_attr("data-i", &i.to_string());
            }
            let e = t.elapsed().as_secs_f64() * 1e6;
            if e < add_us {
                add_us = e;
            }
            for id in els2.iter() {
                doc2.node_mut(*id).unwrap().remove_attr("data-i");
            }
        }
        row("set_attribute_new", n, add_us / n as f64);

        // --- appendChild (fresh doc per run; only the append loop timed) ---
        let mut append_us = f64::INFINITY;
        for _ in 0..RUNS {
            let mut doc = dom::parse_html("<html><body><div id=\"root\"></div></body></html>");
            let root = doc.get_element_by_id("root").unwrap();
            let detached: Vec<NodeId> = (0..n).map(|_| doc.create_element("div")).collect();
            let t = Instant::now();
            for id in detached {
                doc.append_child(root, id).unwrap();
            }
            let e = t.elapsed().as_secs_f64() * 1e6;
            if e < append_us {
                append_us = e;
            }
        }
        row("append_child", n, append_us / n as f64);

        // --- removeChild (reverse order, fresh build per run) ---
        let mut remove_us = f64::INFINITY;
        for _ in 0..RUNS {
            let (mut doc, root, els) = build_doc(n);
            let t = Instant::now();
            for id in els.iter().rev() {
                let _ = std::hint::black_box(doc.remove_child(root, *id));
            }
            let e = t.elapsed().as_secs_f64() * 1e6;
            if e < remove_us {
                remove_us = e;
            }
        }
        row("remove_child", n, remove_us / n as f64);

        // --- querySelector: unique attribute value (W386A shape) ---
        let (doc, _root, _els) = build_doc(n);
        let qn = (n / 10).max(10).min(100);
        let mut q_us = f64::INFINITY;
        for _ in 0..RUNS {
            let t = Instant::now();
            let mut hits = 0usize;
            for i in 0..qn {
                if !doc.query_selector_all(&format!("[data-i=\"{}\"]", i)).unwrap().is_empty() {
                    hits += 1;
                }
            }
            let e = t.elapsed().as_secs_f64() * 1e6;
            std::hint::black_box(hits);
            let per = e / qn as f64;
            if per < q_us {
                q_us = per;
            }
        }
        row("query_selector(attr)", n, q_us);

        // --- querySelectorAll live walk (div.item) ---
        let us = best_us(|| {
            let v = doc.query_selector_all("div.item").unwrap();
            std::hint::black_box(v.len());
        });
        row("query_selector_all(div.item)", n, us);

        // --- querySelectorAll compound + child + nth ---
        let us = best_us(|| {
            let v = doc.query_selector_all("#root > div.item:nth-child(2n+1)").unwrap();
            std::hint::black_box(v.len());
        });
        row("query_selector_all(complex)", n, us);

        // --- getElementById (1000 lookups) ---
        let us = best_us(|| {
            for i in 0..1000 {
                std::hint::black_box(doc.get_element_by_id(if i == 0 { "root" } else { "nope" }));
            }
        });
        row("get_element_by_id", 1000, us / 1000.0);

        // --- textContent get (whole subtree of n text nodes) ---
        let (text_doc, text_root) = {
            let mut d = dom::parse_html("<html><body><div id=\"root\"></div></body></html>");
            let r = d.get_element_by_id("root").unwrap();
            for i in 0..n {
                let t = d.create_text(&format!("some text {i} "));
                d.append_child(r, t).unwrap();
            }
            (d, r)
        };
        let us = best_us(|| {
            std::hint::black_box(text_doc.text_content(text_root));
        });
        row("text_content_get", n, us / n as f64);

        // --- textContent set (replace text payload on every text node) ---
        let (set_doc, _sr, set_els) = {
            let mut d = dom::parse_html("<html><body><div id=\"root\"></div></body></html>");
            let r = d.get_element_by_id("root").unwrap();
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                let t = d.create_text("initial");
                d.append_child(r, t).unwrap();
                v.push(t);
            }
            (d, r, v)
        };
        let mut set_doc = set_doc;
        let us = best_us(|| {
            for id in set_els.iter() {
                if let Some(t) = set_doc.node_mut(*id).unwrap().data.as_text_mut() {
                    t.clear();
                    t.push_str("x");
                }
            }
        });
        row("text_content_set", n, us / n as f64);

        // --- mutation observer notify path ---
        let (mut mut_doc, mut_root, mut_els) = build_doc(n);
        mut_doc.mutation_observers.push(MutationObserver::new(
            mut_root,
            MutationObserverInit {
                child_list: true,
                attributes: true,
                subtree: true,
                ..Default::default()
            },
        ));
        let us = best_us(|| {
            for id in mut_els.iter() {
                let rec = MutationRecord {
                    mutation_type: MutationType::ChildList,
                    target: *id,
                    added_nodes: Default::default(),
                    removed_nodes: Default::default(),
                    previous_sibling: None,
                    next_sibling: None,
                    attribute_name: None,
                    attribute_namespace: None,
                    old_value: None,
                };
                queue_mutation(&mut mut_doc, rec);
            }
            mut_doc.mutation_observers[0].records.clear();
        });
        row("mutation_notify", n, us / n as f64);
    }
}
