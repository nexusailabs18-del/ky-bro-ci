//! KYVELIX-W575A: before/after bench for dom `replace_children` (dedupe alloc
//! + atomic moves) and bulk child removal (`clear_children` vs per-child
//! `remove_child` loop) on 1k/10k children. Release:
//!   cargo run --release -p dom --example w575a_bench

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use dom::node::NodeId;
use dom::{parse_html, Document};

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
        let p = System.alloc(l);
        if !p.is_null() {
            let cur = LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(cur, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        System.dealloc(p, l);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        let np = System.realloc(p, l, new);
        if !np.is_null() {
            if new >= l.size() {
                let d = new - l.size();
                BYTES.fetch_add(d as u64, Ordering::Relaxed);
                let cur = LIVE.fetch_add(d, Ordering::Relaxed) + d;
                PEAK.fetch_max(cur, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        np
    }
}

#[global_allocator]
static A: Counting = Counting;

fn base_doc() -> Document {
    parse_html("<!doctype html><html><body><div id='root'></div><div id='other'></div></body></html>")
}

fn make_kids(doc: &mut Document, parent: NodeId, n: usize, tag: &str) -> Vec<NodeId> {
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let e = doc.create_element(tag);
        doc.set_attribute(e, "data-i", &i.to_string());
        doc.append_child(parent, e).unwrap();
        v.push(e);
    }
    v
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    for &n in &[1_000usize, 10_000usize] {
        // ---- replace_children: steady replace between two equal-size lists ----
        let mut doc = base_doc();
        let root = doc.get_element_by_id("root").unwrap();
        let a = make_kids(&mut doc, root, n, "span");
        let b: Vec<NodeId> = (0..n).map(|_| doc.create_element("b")).collect();
        let runs = 7usize;
        let mut ms = Vec::new();
        let mut allocs = Vec::new();
        let mut bytes = Vec::new();
        let mut peak_max = 0usize;
        let mut flip = false;
        for _ in 0..runs {
            let target = if flip { &a } else { &b };
            flip = !flip;
            let a0 = ALLOCS.load(Ordering::Relaxed);
            let b0 = BYTES.load(Ordering::Relaxed);
            let live0 = LIVE.load(Ordering::Relaxed);
            PEAK.store(live0, Ordering::Relaxed);
            let t = Instant::now();
            doc.replace_children(root, target).unwrap();
            let elapsed = t.elapsed().as_secs_f64() * 1e3;
            ms.push(elapsed);
            allocs.push(ALLOCS.load(Ordering::Relaxed) - a0);
            bytes.push(BYTES.load(Ordering::Relaxed) - b0);
            peak_max = peak_max.max(PEAK.load(Ordering::Relaxed).saturating_sub(live0));
        }
        let avg_a = allocs.iter().sum::<u64>() as f64 / runs as f64;
        let avg_b = bytes.iter().sum::<u64>() as f64 / runs as f64;
        println!(
            "replace_children n={n:5}: {:7.3} ms | allocs/call {:5.1} | alloc bytes/call {:8.1} | peak_delta {:8} B | arena_nodes {}",
            median(ms),
            avg_a,
            avg_b,
            peak_max,
            doc.node_count()
        );

        // ---- dedupe path: 2n input entries with ~50% duplicates ----
        let mut docd = base_doc();
        let rootd = docd.get_element_by_id("root").unwrap();
        let dk = make_kids(&mut docd, rootd, n, "span");
        let mut wanted = Vec::with_capacity(n * 2);
        for i in 0..n * 2 {
            wanted.push(dk[i % n]);
        }
        let a0 = ALLOCS.load(Ordering::Relaxed);
        let b0 = BYTES.load(Ordering::Relaxed);
        let live0 = LIVE.load(Ordering::Relaxed);
        PEAK.store(live0, Ordering::Relaxed);
        let t = Instant::now();
        docd.replace_children(rootd, &wanted).unwrap();
        let dedup_ms = t.elapsed().as_secs_f64() * 1e3;
        let dedup_a = ALLOCS.load(Ordering::Relaxed) - a0;
        let dedup_b = BYTES.load(Ordering::Relaxed) - b0;
        let dedup_pk = PEAK.load(Ordering::Relaxed).saturating_sub(live0);
        assert_eq!(docd.children(rootd).unwrap().len(), n);
        println!(
            "dedupe path  n_in={:5} -> n_out={:5}: {dedup_ms:7.3} ms | allocs {dedup_a} | alloc bytes {dedup_b} | peak_delta {dedup_pk} B | arena_nodes {}",
            wanted.len(),
            docd.children(rootd).unwrap().len(),
            docd.node_count()
        );

        // ---- bulk remove: clear_children vs per-child front remove loop ----
        let mut doc2 = base_doc();
        let r2 = doc2.get_element_by_id("root").unwrap();
        let _k2 = make_kids(&mut doc2, r2, n, "span");
        let t = Instant::now();
        doc2.clear_children(r2).unwrap();
        let clear_ms = t.elapsed().as_secs_f64() * 1e3;
        assert!(doc2.children(r2).unwrap().is_empty());

        let mut doc3 = base_doc();
        let r3 = doc3.get_element_by_id("root").unwrap();
        let k3 = make_kids(&mut doc3, r3, n, "span");
        let t = Instant::now();
        for &k in &k3 {
            doc3.remove_child(r3, k).unwrap();
        }
        let loop_front_ms = t.elapsed().as_secs_f64() * 1e3;
        assert!(doc3.children(r3).unwrap().is_empty());

        let mut doc4 = base_doc();
        let r4 = doc4.get_element_by_id("root").unwrap();
        let k4 = make_kids(&mut doc4, r4, n, "span");
        let t = Instant::now();
        for &k in k4.iter().rev() {
            doc4.remove_child(r4, k).unwrap();
        }
        let loop_back_ms = t.elapsed().as_secs_f64() * 1e3;
        assert!(doc4.children(r4).unwrap().is_empty());

        println!(
            "bulk remove n={n:5}: clear_children {clear_ms:7.3} ms | per-child front-loop {loop_front_ms:7.3} ms | back-loop {loop_back_ms:7.3} ms"
        );
    }
}
