//! KYVELIX-W583A — thread-local stub cache cross-document alternation bench.
//!
//! Measures the W581A finding: alternating documents on one thread used to
//! reset/reallocate the single thread-local `StubGeometryCache` on every
//! switch. Reports warm single-node probe cost, full-document warm pass cost,
//! allocation counts and retained live bytes for 2-doc and 10-doc alternation.
//!
//! Run: cargo run -p layout --example w583a_bench --release

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    fast_cache_stats, stub_box_tree_arc, stub_geometry_for_node_fast, StubGeometryConfig,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct Track;
static TRACK: AtomicBool = AtomicBool::new(true);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for Track {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            LIVE.fetch_add(l.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if !p.is_null() && TRACK.load(Ordering::Relaxed) {
            LIVE.fetch_sub(l.size() as i64, Ordering::Relaxed);
        }
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            LIVE.fetch_add(new as i64 - l.size() as i64, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Track = Track;

fn build_doc(tag: usize, rows: usize) -> Document {
    let mut html = String::with_capacity(rows * 64 + 128);
    html.push_str("<!doctype html><html><body><div id='root'>");
    for i in 0..rows {
        html.push_str(&format!(
            "<div style='width:{}px;height:20px'><span>t{tag}-{i}</span></div>",
            20 + (i % 70)
        ));
    }
    html.push_str("</div></body></html>");
    dom::parse_html(&html)
}

fn elem_ids(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

fn measure(docs: &[Document], ids: &[Vec<NodeId>]) -> (f64, f64, u64) {
    let cfg = StubGeometryConfig::default();
    let (vw, vh) = cfg.effective_viewport();
    let seed = cfg.persona_seed;

    // Warm every document (populate per-node entries + cached trees).
    for (d, e) in docs.iter().zip(ids.iter()) {
        for &id in e {
            black_box(stub_geometry_for_node_fast(d, id, (vw, vh), seed));
        }
        black_box(stub_box_tree_arc(d, &cfg));
    }

    // ---- warm single-node probe alternating docs ----
    let sample: Vec<NodeId> = ids
        .iter()
        .map(|e| e[e.len() / 2])
        .collect();
    let iters = 20_000usize;
    let a0 = ALLOCS.load(Ordering::Relaxed);
    let live0 = LIVE.load(Ordering::Relaxed);
    let t = Instant::now();
    for i in 0..iters {
        let k = i % docs.len();
        black_box(stub_geometry_for_node_fast(&docs[k], sample[k], (vw, vh), seed));
    }
    let single_ns = t.elapsed().as_nanos() as f64 / iters as f64;
    let single_allocs = ALLOCS.load(Ordering::Relaxed) - a0;
    let single_live = LIVE.load(Ordering::Relaxed) - live0;

    // ---- full-document warm pass alternating docs ----
    let rounds = 8usize;
    let a1 = ALLOCS.load(Ordering::Relaxed);
    let live1 = LIVE.load(Ordering::Relaxed);
    let mut probes = 0u64;
    let t = Instant::now();
    for _ in 0..rounds {
        for (k, (d, e)) in docs.iter().zip(ids.iter()).enumerate() {
            let _ = k;
            for &id in e {
                black_box(stub_geometry_for_node_fast(d, id, (vw, vh), seed));
                probes += 1;
            }
            black_box(stub_box_tree_arc(d, &cfg));
        }
    }
    let pass_ns = t.elapsed().as_nanos() as f64 / probes as f64;
    let pass_allocs = ALLOCS.load(Ordering::Relaxed) - a1;
    let pass_live = LIVE.load(Ordering::Relaxed) - live1;
    let _ = single_live;

    let st = fast_cache_stats();
    println!(
        "docs={} elems/doc={} | single-probe {:.1} ns/op allocs={} | warm-pass {:.1} ns/probe allocs={} live_delta={} | stats slots={} nodes={} bytes={} resets={}",
        docs.len(),
        ids[0].len(),
        single_ns,
        single_allocs,
        pass_ns,
        pass_allocs,
        pass_live,
        st.doc_slots,
        st.cached_nodes,
        st.cached_bytes,
        st.resets
    );
    (single_ns, pass_ns, single_allocs + pass_allocs)
}

fn main() {
    // Warm the process thread-local cache once with unrelated docs.
    let cfg = StubGeometryConfig::default();
    let (vw, vh) = cfg.effective_viewport();
    let warm = build_doc(99, 5);
    let root = warm.document_element().unwrap();
    black_box(stub_geometry_for_node_fast(&warm, root, (vw, vh), cfg.persona_seed));
    drop(warm);

    // 2-doc alternation.
    let docs2: Vec<Document> = (0..2).map(|i| build_doc(i, 120)).collect();
    let ids2: Vec<Vec<NodeId>> = docs2.iter().map(elem_ids).collect();
    let live_before = LIVE.load(Ordering::Relaxed);
    measure(&docs2, &ids2);
    let retained2 = LIVE.load(Ordering::Relaxed) - live_before;
    let st2 = fast_cache_stats();
    println!("2-doc retained live bytes={} slots={} nodes={} bytes={} resets={}", retained2, st2.doc_slots, st2.cached_nodes, st2.cached_bytes, st2.resets);
    drop(docs2);
    drop(ids2);

    // 10-doc alternation (still bounded by the per-thread LRU).
    let docs10: Vec<Document> = (0..10).map(|i| build_doc(10 + i, 120)).collect();
    let ids10: Vec<Vec<NodeId>> = docs10.iter().map(elem_ids).collect();
    let live_before10 = LIVE.load(Ordering::Relaxed);
    measure(&docs10, &ids10);
    let retained10 = LIVE.load(Ordering::Relaxed) - live_before10;
    let st10 = fast_cache_stats();
    println!("10-doc retained live bytes={} slots={} nodes={} bytes={} resets={}", retained10, st10.doc_slots, st10.cached_nodes, st10.cached_bytes, st10.resets);
    drop(docs10);
    drop(ids10);

    // 24-doc churn: must stay bounded by LRU cap (16 docs / 16 MiB).
    let mut max_slots = 0usize;
    let mut max_bytes = 0usize;
    for i in 0..24 {
        let d = build_doc(100 + i, 40);
        let e = elem_ids(&d);
        for &id in &e {
            black_box(stub_geometry_for_node_fast(&d, id, (vw, vh), cfg.persona_seed));
        }
        black_box(stub_box_tree_arc(&d, &cfg));
        let st = fast_cache_stats();
        max_slots = max_slots.max(st.doc_slots);
        max_bytes = max_bytes.max(st.cached_bytes);
    }
    println!("24-doc churn: max_slots={} max_cached_bytes={} (bounded)", max_slots, max_bytes);
}
