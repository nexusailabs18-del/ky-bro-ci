//! KYVELIX-W445A — mutation journal benchmark + retention/plateau.
//! Measures enqueue ns/op (single-thread & 4-thread), drain cost for 10k ops
//! (attribute and mixed), idle allocation plateau and RSS.

use dom::node::NodeId;
use dom::{
    parse_html, ClassListAction, MutationOp, NodeType, StyleAction, WrapperHandle,
};
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn hn_html() -> String {
    std::fs::read_to_string("/tmp/opencode/w400a-hn.html").unwrap_or_else(|_| {
        let mut s = String::from("<!doctype html><html><body>");
        for i in 0..1200 {
            s.push_str(&format!(
                "<div id=\"n{i}\" class=\"row\"><a href=\"/x{i}\">t{i}</a><span>v</span></div>"
            ));
        }
        s.push_str("</body></html>");
        s
    })
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|p| p * 4)
        .unwrap_or(0)
}

fn main() {
    let html = hn_html();
    let mut doc = parse_html(&html);
    let elements: Vec<NodeId> = (0..doc.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| doc.arena.node_type(id) == Some(NodeType::Element))
        .collect();
    let handles: Vec<WrapperHandle> = elements
        .iter()
        .map(|&id| doc.ensure_wrapper_handle(id).unwrap())
        .collect();
    // Detached pair for structural ops.
    let sp = doc.create_element("div");
    let sc = doc.create_element("span");
    let hp = doc.ensure_wrapper_handle(sp).unwrap();
    let hc = doc.ensure_wrapper_handle(sc).unwrap();
    doc.journal.set_cap(500_000);

    println!("[w445a] fixture bytes={} elements={} handles={}", html.len(), elements.len(), handles.len());

    // ---- enqueue SetAttr 10k (best of 5) ----
    let n = 10_000usize;
    let mut best_enq_attr = f64::MAX;
    let mut best_drain_attr = f64::MAX;
    for run in 0..5 {
        let t = Instant::now();
        for i in 0..n {
            let h = handles[(i + run) % handles.len()];
            let v = format!("v{i}");
            doc.enqueue_set_attribute(h, "data-bench", &v).unwrap();
        }
        let enq = t.elapsed().as_secs_f64() * 1e9 / n as f64;
        best_enq_attr = best_enq_attr.min(enq);
        let t = Instant::now();
        let st = doc.journal_drain_apply();
        let drain = t.elapsed().as_secs_f64() * 1e9 / st.ops.max(1) as f64;
        assert_eq!(st.failed + st.dropped_stale, 0);
        best_drain_attr = best_drain_attr.min(drain);
    }
    println!(
        "[w445a] enqueue_set_attr ns/op={:.1} drain_10k_set_attr total_ms={:.3} ns/op={:.1}",
        best_enq_attr,
        best_drain_attr * n as f64 / 1e6,
        best_drain_attr
    );

    // ---- enqueue ClassList / Style 10k (best of 5) ----
    let mut best_enq_cls = f64::MAX;
    for run in 0..5 {
        let t = Instant::now();
        for i in 0..n {
            let h = handles[(i + run) % handles.len()];
            let tok = format!("c{}", i % 16);
            doc.enqueue_class_list(
                h,
                if i % 2 == 0 {
                    ClassListAction::Add(tok)
                } else {
                    ClassListAction::Remove(tok)
                },
            )
            .unwrap();
        }
        best_enq_cls = best_enq_cls.min(t.elapsed().as_secs_f64() * 1e9 / n as f64);
        let st = doc.journal_drain_apply();
        assert_eq!(st.failed + st.dropped_stale, 0);
    }
    let mut best_enq_style = f64::MAX;
    for run in 0..5 {
        let t = Instant::now();
        for i in 0..n {
            let h = handles[(i + run) % handles.len()];
            let v = format!("{}px", i % 100);
            doc.enqueue_style(
                h,
                StyleAction::SetProperty {
                    property: "width".into(),
                    value: v,
                    priority: None,
                },
            )
            .unwrap();
        }
        best_enq_style = best_enq_style.min(t.elapsed().as_secs_f64() * 1e9 / n as f64);
        let st = doc.journal_drain_apply();
        assert_eq!(st.failed + st.dropped_stale, 0);
    }
    println!(
        "[w445a] enqueue_class_list ns/op={:.1} enqueue_style ns/op={:.1}",
        best_enq_cls, best_enq_style
    );

    // ---- mixed 10k ops: 40% setAttr, 20% classList, 20% style, 10% text, 10% structural ----
    let mut best_enq_mixed = f64::MAX;
    let mut best_drain_mixed = f64::MAX;
    let mut best_drain_mixed_ms = f64::MAX;
    for run in 0..5 {
        let mut ops: Vec<MutationOp> = Vec::with_capacity(n);
        for i in 0..n {
            let h = handles[(i + run) % handles.len()];
            let op = match i % 10 {
                0..=3 => MutationOp::SetAttr {
                    target: h,
                    name: "data-m".into(),
                    value: format!("v{i}"),
                },
                4..=5 => MutationOp::ClassList {
                    target: h,
                    action: if i % 4 == 0 {
                        ClassListAction::Add(format!("m{}", i % 8))
                    } else {
                        ClassListAction::Remove(format!("m{}", i % 8))
                    },
                },
                6..=7 => MutationOp::Style {
                    target: h,
                    action: StyleAction::SetProperty {
                        property: "color".into(),
                        value: format!("c{}", i % 10),
                        priority: None,
                    },
                },
                8 => MutationOp::SetTextContent {
                    target: h,
                    text: format!("t{}", i % 50),
                },
                _ => {
                    if i % 20 == 9 {
                        MutationOp::AppendChild {
                            parent: hp,
                            child: hc,
                        }
                    } else {
                        MutationOp::RemoveChild {
                            parent: hp,
                            child: hc,
                        }
                    }
                }
            };
            ops.push(op);
        }
        let t = Instant::now();
        for op in &ops {
            doc.enqueue_op(op.clone()).unwrap();
        }
        best_enq_mixed = best_enq_mixed.min(t.elapsed().as_secs_f64() * 1e9 / n as f64);
        let t = Instant::now();
        let st = doc.journal_drain_apply();
        let ms = t.elapsed().as_secs_f64() * 1e3;
        best_drain_mixed_ms = best_drain_mixed_ms.min(ms);
        best_drain_mixed = best_drain_mixed.min(ms * 1e6 / st.ops.max(1) as f64);
        assert_eq!(st.dropped_stale, 0);
    }
    println!(
        "[w445a] enqueue_mixed ns/op={:.1} drain_10k_mixed total_ms={:.3} ns/op={:.1}",
        best_enq_mixed, best_drain_mixed_ms, best_drain_mixed
    );

    // ---- enqueue structural 10k & drain ----
    let mut best_enq_struct = f64::MAX;
    let mut best_drain_struct = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for i in 0..n {
            if i % 2 == 0 {
                doc.enqueue_append_child(hp, hc).unwrap();
            } else {
                doc.enqueue_remove_child(hp, hc).unwrap();
            }
        }
        best_enq_struct = best_enq_struct.min(t.elapsed().as_secs_f64() * 1e9 / n as f64);
        let t = Instant::now();
        let st = doc.journal_drain_apply();
        best_drain_struct =
            best_drain_struct.min(t.elapsed().as_secs_f64() * 1e9 / st.ops.max(1) as f64);
        assert_eq!(st.failed + st.dropped_stale, 0);
    }
    println!(
        "[w445a] enqueue_struct ns/op={:.1} drain_struct ns/op={:.1}",
        best_enq_struct, best_drain_struct
    );

    // ---- 4 threads enqueue 10k each on shared Arc<Document>, then one drain ----
    let shared_h = handles[0];
    let shared = Arc::new(doc);
    let barrier = Arc::new(Barrier::new(4));
    let mut threads = Vec::new();
    for t in 0..4usize {
        let d = Arc::clone(&shared);
        let b = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let per = 10_000usize;
            let mut vals = Vec::with_capacity(per);
            for i in 0..per {
                vals.push(format!("t{t}-{i}"));
            }
            b.wait();
            let start = Instant::now();
            for i in 0..per {
                d.enqueue_set_attribute(shared_h, &format!("shared-{t}"), &vals[i])
                    .unwrap();
            }
            start.elapsed().as_secs_f64()
        }));
    }
    let walls: Vec<f64> = threads.into_iter().map(|h| h.join().unwrap()).collect();
    let max_wall = walls.iter().cloned().fold(0.0f64, f64::max);
    let pending = shared.journal_pending_len();
    let mut doc = Arc::try_unwrap(shared).ok().expect("sole owner");
    let t = Instant::now();
    let st = doc.journal_drain_apply();
    let drain_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(st.ops, pending);
    assert_eq!(st.failed + st.dropped_stale, 0);
    println!(
        "[w445a] concurrency 4threads_total_ops={} enqueue_wall_ms={:.3} per_thread_ns/op={:.1} aggregate_ns/op={:.1} drain_ms={:.3}",
        pending,
        max_wall * 1e3,
        max_wall * 1e9 / 10_000.0,
        max_wall * 1e9 / pending as f64,
        drain_ms
    );

    // ---- retention / plateau (fresh doc with 1000-op rounds) ----
    let mut rdoc = parse_html(&html);
    let rhandles: Vec<WrapperHandle> = (0..rdoc.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| rdoc.arena.node_type(id) == Some(NodeType::Element))
        .map(|id| rdoc.ensure_wrapper_handle(id).unwrap())
        .collect();
    rdoc.journal.set_cap(8192);
    let mut caps: Vec<usize> = Vec::new();
    // warm
    for _ in 0..3 {
        for i in 0..1000 {
            let h = rhandles[i % rhandles.len()];
            rdoc.enqueue_set_attribute(h, "data-plateau", &format!("w{i}")).unwrap();
        }
        rdoc.journal_drain_apply();
    }
    let rss0 = rss_kb();
    for _ in 0..50 {
        for i in 0..1000 {
            let h = rhandles[i % rhandles.len()];
            rdoc.enqueue_set_attribute(h, "data-plateau", &format!("p{i}")).unwrap();
        }
        let st = rdoc.journal_drain_apply();
        assert_eq!(st.applied, 1000);
        caps.push(rdoc.journal_snapshot().capacity_entries);
    }
    let rss1 = rss_kb();
    let max_cap = caps.iter().copied().max().unwrap_or(0);
    let first_cap = caps.first().copied().unwrap_or(0);
    let last_cap = *caps.last().unwrap_or(&0);
    let snap = rdoc.journal_snapshot();
    println!(
        "[w445a] retention rounds=50 ops/round=1000 pending={} capacity_entries first={} max={} last={} applied_total={} rss_kb {}->{} delta_kb={}",
        snap.pending, first_cap, max_cap, last_cap, snap.applied_total, rss0, rss1, rss1.saturating_sub(rss0)
    );

    // ---- stale discard/apply counter sanity ----
    let h = handles[1];
    doc.enqueue_set_attribute(h, "x", "1").unwrap();
    doc.release_wrapper_handle(h);
    let ds = doc.journal_discard_stale();
    println!(
        "[w445a] discard_stale scanned={} removed={} retained={} clean={}",
        ds.scanned, ds.removed_stale, ds.retained, doc.journal_drain_apply().is_clean()
    );
}
