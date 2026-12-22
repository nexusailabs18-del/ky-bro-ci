//! W506A: stub tree cache before/after microbench.
//! Usage: w506a_tree_bench <html-path> [iters=10000]
//! Compares the old W415A/W436A warm path (whole-document `doc_state_hash` +
//! full tree clone) against the W506A O(1) key + Arc/borrow views.

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_arc, stub_box_tree_with_config, stub_geometry_for_node,
    with_stub_box_tree, StubGeometryCache, StubGeometryConfig,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}
fn end() -> (u64, u64) {
    ENABLED.store(false, Ordering::Relaxed);
    (A_CALLS.load(Ordering::Relaxed), A_BYTES.load(Ordering::Relaxed))
}

fn fold(mut h: u64, v: u64) -> u64 {
    h ^= v;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    h
}
fn hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Exact copy of the removed W415A/W436A `doc_state_hash` (before path).
fn old_doc_state_hash(
    doc: &Document,
    cfg: &StubGeometryConfig,
    root: Option<NodeId>,
    body: Option<NodeId>,
    epoch: u64,
) -> u64 {
    let (vw, vh) = cfg.effective_viewport();
    let a = &doc.arena;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fold(h, epoch);
    h = fold(h, cfg.persona_seed);
    h = fold(h, vw.to_bits() as u64);
    h = fold(h, vh.to_bits() as u64);
    h = fold(h, a.len() as u64);
    h = fold(h, root.map_or(u32::MAX, |r| r.as_u32()) as u64);
    h = fold(h, body.map_or(u32::MAX, |b| b.as_u32()) as u64);
    let iter = a
        .node_type_array
        .iter()
        .zip(a.parent_index_array.iter())
        .zip(a.child_index_array.iter())
        .zip(a.flags_array.iter())
        .zip(a.style_version_array.iter());
    for (i, ((((&t, &p), &c), &f), &sv)) in iter.enumerate() {
        let v = (p as u64)
            ^ ((c as u64) << 21)
            ^ ((f as u64) << 42)
            ^ ((sv as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
            ^ ((t as u8 as u64) << 63);
        h = (h ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        if t == dom::NodeType::Element {
            let dense = a.archetype_slot_array[i] as usize;
            if let Some(el) = a.element_array.get(dense).and_then(|n| n.data.as_element()) {
                h = hash_bytes(h, el.tag_name.as_bytes());
                h = fold(h, el.tag_name.len() as u64);
                for at in el.attrs.iter() {
                    let n = at.name.as_str();
                    let tag: u64 = match n.len() {
                        4 if n == "type" => 1,
                        5 if n == "style" => 2,
                        5 if n == "width" => 3,
                        6 if n == "hidden" => 4,
                        6 if n == "height" => 5,
                        _ => 0,
                    };
                    if tag != 0 {
                        h = fold(h, tag);
                        h = hash_bytes(h, at.value.as_bytes());
                        h = fold(h, at.value.len() as u64);
                    }
                }
                h = fold(h, 0xdead);
            }
        }
    }
    mix64(h)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html_path = args.get(1).expect("html path");
    let iters: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let html = std::fs::read_to_string(html_path).expect("html");
    let doc = dom::parse_html(&html);
    let cfg = StubGeometryConfig::default();
    let root = doc.document_element();
    let body = doc.body();
    let elems: Vec<NodeId> = (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect();
    let target = elems
        .iter()
        .copied()
        .find(|&id| stub_geometry_for_node(&doc, id, &cfg).is_some_and(|g| !g.display_none))
        .expect("visible element");

    // Cold tree build (fresh cache, cold per-node entries).
    let mut cold = StubGeometryCache::new();
    let t = Instant::now();
    let cold_tree = cold.box_tree(&doc, &cfg);
    let cold_ms = t.elapsed().as_secs_f64() * 1e3;
    let boxes = cold_tree.boxes.len();

    // Warm cache (per-node entries populated).
    let mut cache = StubGeometryCache::new();
    let _ = cache.box_tree(&doc, &cfg);
    let t = Instant::now();
    for _ in 0..iters {
        let _ = cache.box_tree(&doc, &cfg);
    }
    let warm_clone_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;

    let t = Instant::now();
    for _ in 0..iters {
        let _ = cache.box_tree_arc(&doc, &cfg);
    }
    let warm_arc_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;

    let t = Instant::now();
    for _ in 0..iters {
        let _ = cache.box_tree_ref(&doc, &cfg);
    }
    let warm_ref_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;

    // Old warm path: whole-document hash + full clone.
    let t = Instant::now();
    let mut old_sum = 0u64;
    for _ in 0..iters {
        old_sum ^= old_doc_state_hash(&doc, &cfg, root, body, 0);
    }
    let old_hash_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let t = Instant::now();
    for _ in 0..iters {
        old_sum ^= old_doc_state_hash(&doc, &cfg, root, body, 0);
        let _ = cache.box_tree(&doc, &cfg);
    }
    let old_warm_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    assert_ne!(old_sum, u64::MAX);

    // 10k probes: old adapter (clone + query) vs Arc/borrow view + query.
    let probes = iters;
    let t = Instant::now();
    let mut sum = 0.0f64;
    for _ in 0..probes {
        let tree = stub_box_tree_with_config(&doc, &cfg);
        let g = layout::offset::offset_geometry_for_node(target, &tree).unwrap();
        let r = layout::offset::bounding_client_rect_for_node(target, &tree).unwrap();
        sum += g.offset_width as f64 + r.width as f64;
    }
    let probes_clone_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    let t = Instant::now();
    let mut sum2 = 0.0f64;
    for _ in 0..probes {
        let arc = stub_box_tree_arc(&doc, &cfg);
        let g = layout::offset::offset_geometry_for_node(target, &arc).unwrap();
        let r = layout::offset::bounding_client_rect_for_node(target, &arc).unwrap();
        sum2 += g.offset_width as f64 + r.width as f64;
    }
    let probes_arc_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    let t = Instant::now();
    let mut sum3 = 0.0f64;
    for _ in 0..probes {
        sum3 += with_stub_box_tree(&doc, &cfg, |tree| {
            let g = layout::offset::offset_geometry_for_node(target, tree).unwrap();
            let r = layout::offset::bounding_client_rect_for_node(target, tree).unwrap();
            g.offset_width as f64 + r.width as f64
        });
    }
    let probes_borrow_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;
    assert_eq!(sum, sum2);
    assert_eq!(sum, sum3);

    // Allocations on a warm hit.
    begin();
    for _ in 0..100 {
        let _ = cache.box_tree(&doc, &cfg);
    }
    let (clone_calls, clone_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = cache.box_tree_arc(&doc, &cfg);
    }
    let (arc_calls, arc_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = cache.box_tree_ref(&doc, &cfg);
    }
    let (ref_calls, ref_bytes) = end();

    println!(
        "DOC nodes={} elems={} boxes={} iters={} cold_build={:.4}ms",
        doc.arena.len(),
        elems.len(),
        boxes,
        iters,
        cold_ms
    );
    println!(
        "WARM old_hash={:.6}ms old_hash+clone={:.6}ms new_clone={:.6}ms new_arc={:.6}ms new_ref={:.6}ms",
        old_hash_ms, old_warm_ms, warm_clone_ms, warm_arc_ms, warm_ref_ms
    );
    println!(
        "PROBES clone+query={:.6}ms arc+query={:.6}ms borrow+query={:.6}ms",
        probes_clone_ms, probes_arc_ms, probes_borrow_ms
    );
    println!(
        "ALLOCS per100 clone={}calls/{}B arc={}calls/{}B ref={}calls/{}B",
        clone_calls, clone_bytes, arc_calls, arc_bytes, ref_calls, ref_bytes
    );
}
