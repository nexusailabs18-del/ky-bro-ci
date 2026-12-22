//! KYVELIX-W443A — handle-op contention benchmark (10k ops single-thread and
//! 4 threads) + 100k mint/drop memory plateau with the interior-mutable
//! `Mutex<WrapperTable>` design.

use dom::node::NodeId;
use dom::{parse_html, Document, NodeType, WrapperHandle};
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn elements(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| doc.arena.node_type(id) == Some(NodeType::Element))
        .collect()
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|p| p * 4)
        .unwrap_or(0)
}

fn main() {
    let mut html = String::from("<!doctype html><html><head><title>t</title></head><body>");
    for i in 0..10_000 {
        html.push_str(&format!(
            "<div id=\"n{i}\" class=\"row\"><span>v{i}</span></div>"
        ));
    }
    html.push_str("</body></html>");
    let doc = parse_html(&html);
    let ids: Vec<NodeId> = elements(&doc).into_iter().take(10_000).collect();
    assert_eq!(ids.len(), 10_000);

    // ---- single-thread 10k ops (best of 5 runs) ----
    let mut st_ensure_mint = f64::MAX;
    for _ in 0..5 {
        for &id in &ids {
            if let Some(h) = doc.wrapper_handle(id) {
                doc.release_wrapper_handle(h);
            }
        }
        let t = Instant::now();
        for &id in &ids {
            std::hint::black_box(doc.ensure_wrapper_handle(id));
        }
        let ns = t.elapsed().as_secs_f64() * 1e9 / ids.len() as f64;
        st_ensure_mint = st_ensure_mint.min(ns);
    }
    let handles: Vec<WrapperHandle> = ids
        .iter()
        .map(|&id| doc.ensure_wrapper_handle(id).unwrap())
        .collect();

    let mut best = |mut f: Box<dyn FnMut() -> usize>| -> f64 {
        let mut b = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            let n = f();
            let ns = t.elapsed().as_secs_f64() * 1e9 / n.max(1) as f64;
            b = b.min(ns);
        }
        b
    };
    let st_ensure_cached = best(Box::new(|| {
        for &id in &ids {
            std::hint::black_box(doc.ensure_wrapper_handle(id));
        }
        ids.len()
    }));
    let st_lookup = best(Box::new(|| {
        for &id in &ids {
            std::hint::black_box(doc.wrapper_handle(id));
        }
        ids.len()
    }));
    let st_resolve = best(Box::new(|| {
        for &h in &handles {
            std::hint::black_box(doc.resolve_wrapper_handle(h));
        }
        handles.len()
    }));

    let mut st_release = f64::MAX;
    for _ in 0..5 {
        for &id in &ids {
            std::hint::black_box(doc.ensure_wrapper_handle(id));
        }
        let hs: Vec<WrapperHandle> = ids.iter().filter_map(|&id| doc.wrapper_handle(id)).collect();
        let t = Instant::now();
        for &h in &hs {
            std::hint::black_box(doc.release_wrapper_handle(h));
        }
        let ns = t.elapsed().as_secs_f64() * 1e9 / hs.len() as f64;
        st_release = st_release.min(ns);
    }
    println!(
        "[w443a] single-thread 10k ops: ensure_mint={st_ensure_mint:.1}ns ensure_cached={st_ensure_cached:.1}ns lookup={st_lookup:.1}ns resolve={st_resolve:.1}ns release={st_release:.1}ns"
    );

    // ---- 4 threads, shared Arc<Document> (one Mutex<WrapperTable>) ----
    let shared_doc = Arc::new(doc);
    let shared_ids = Arc::new(ids.clone());
    for &id in shared_ids.iter() {
        shared_doc.ensure_wrapper_handle(id).unwrap();
    }
    let mut mt_wall = f64::MAX;
    let mut mt_ops_ns = f64::MAX;
    for _ in 0..5 {
        let barrier = Arc::new(Barrier::new(4));
        let t0 = Instant::now();
        let mut joins = Vec::new();
        for _ in 0..4 {
            let d = Arc::clone(&shared_doc);
            let ids = Arc::clone(&shared_ids);
            let b = Arc::clone(&barrier);
            joins.push(std::thread::spawn(move || {
                b.wait();
                for &id in ids.iter() {
                    std::hint::black_box(d.ensure_wrapper_handle(id));
                }
                let hs: Vec<WrapperHandle> =
                    ids.iter().filter_map(|&id| d.wrapper_handle(id)).collect();
                for h in hs {
                    std::hint::black_box(d.resolve_wrapper_handle(h));
                }
                ids.len() as u64 * 2
            }));
        }
        let total_ops: u64 = joins.into_iter().map(|j| j.join().unwrap()).sum();
        let wall = t0.elapsed().as_secs_f64() * 1e9;
        mt_wall = mt_wall.min(wall);
        mt_ops_ns = mt_ops_ns.min(wall / total_ops as f64);
    }
    println!(
        "[w443a] 4 threads shared doc (ensure+resolve 4x20k=80k ops, contended): wall={:.3}ms ns_per_op={mt_ops_ns:.1}ns",
        mt_wall / 1e6
    );

    // ---- 4 threads, one own Document per thread (uncontended baseline) ----
    let own_docs: Vec<Document> = (0..4)
        .map(|_| {
            let d = parse_html(&html);
            for &id in elements(&d).iter().take(10_000) {
                d.ensure_wrapper_handle(id).unwrap();
            }
            d
        })
        .collect();
    let mut own_wall = f64::MAX;
    let mut own_ns = f64::MAX;
    for _ in 0..5 {
        let barrier = Arc::new(Barrier::new(4));
        let t0 = Instant::now();
        let total_ops: u64 = std::thread::scope(|s| {
            let mut joins = Vec::new();
            for d in own_docs.iter() {
                let ids = &ids;
                let b = Arc::clone(&barrier);
                joins.push(s.spawn(move || {
                    b.wait();
                    for &id in ids.iter() {
                        std::hint::black_box(d.ensure_wrapper_handle(id));
                    }
                    let hs: Vec<WrapperHandle> =
                        ids.iter().filter_map(|&id| d.wrapper_handle(id)).collect();
                    for h in hs {
                        std::hint::black_box(d.resolve_wrapper_handle(h));
                    }
                    ids.len() as u64 * 2
                }));
            }
            joins.into_iter().map(|j| j.join().unwrap()).sum()
        });
        let wall = t0.elapsed().as_secs_f64() * 1e9;
        own_wall = own_wall.min(wall);
        own_ns = own_ns.min(wall / total_ops as f64);
    }
    println!(
        "[w443a] 4 threads 4 own docs (80k ops, uncontended): wall={:.3}ms ns_per_op={own_ns:.1}ns",
        own_wall / 1e6
    );

    // ---- memory plateau: 100k mint+drop ----
    let d = &*shared_doc;
    for &id in shared_ids.iter() {
        if let Some(h) = d.wrapper_handle(id) {
            d.release_wrapper_handle(h);
        }
    }
    let rss0 = rss_kb();
    let mut rss_warm = 0u64;
    for batch in 0..10 {
        let hs: Vec<WrapperHandle> = shared_ids
            .iter()
            .map(|&id| d.ensure_wrapper_handle(id).unwrap())
            .collect();
        for h in hs {
            d.release_wrapper_handle(h);
        }
        if batch == 1 {
            rss_warm = rss_kb();
        }
    }
    let rss1 = rss_kb();
    let (cap, live, created) = {
        let t = d.wrappers.lock().unwrap();
        (t.capacity(), t.live_count(), t.created_total())
    };
    println!(
        "[w443a] 100k mint+drop (10x10k): table_capacity={cap} live={live} created={created} rss_kb={rss0}->{rss_warm}->{rss1} (delta_after_warm={}KiB)",
        rss1.abs_diff(rss_warm)
    );
}
