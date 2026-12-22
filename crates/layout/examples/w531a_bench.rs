//! W531A: stub tree clone vs zero-clone entry points microbench.
//! Usage: w531a_bench <html-path> [iters=10000]

use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_arc, stub_box_tree_with_config, with_stub_box_tree, StubGeometryCache,
    StubGeometryConfig,
};
use layout::{
    layout_with_viewport, layout_with_viewport_arc, with_layout_with_viewport, BoxTree,
    LayoutCache, QueryKind,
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

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}
fn fnv_u(h: &mut u64, v: u64) {
    fnv(h, &v.to_le_bytes());
}
fn fnv_f(h: &mut u64, v: f32) {
    fnv_u(h, v.to_bits() as u64);
}

/// Same digest as `w472a_profile::tree_digest` (W472A/W506A parity).
fn tree_digest(tree: &BoxTree) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_u(&mut h, tree.boxes.len() as u64);
    for b in &tree.boxes {
        fnv_u(&mut h, b.node.map_or(u64::MAX, |n| n.as_u32() as u64));
        fnv_f(&mut h, b.rect.x);
        fnv_f(&mut h, b.rect.y);
        fnv_f(&mut h, b.rect.width);
        fnv_f(&mut h, b.rect.height);
        fnv_u(&mut h, b.parent.map_or(u64::MAX, |p| p as u64));
        fnv_u(&mut h, b.children.len() as u64);
        for &c in &b.children {
            fnv_u(&mut h, c as u64);
        }
    }
    h
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html_path = args.get(1).expect("html path");
    let iters: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let html = std::fs::read_to_string(html_path).expect("html");
    let doc = dom::parse_html(&html);
    let cfg = StubGeometryConfig::default();
    let elems: Vec<NodeId> = (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect();
    let target = elems
        .iter()
        .copied()
        .find(|&id| layout::stub::stub_geometry_for_node(&doc, id, &cfg).is_some_and(|g| !g.display_none))
        .expect("visible element");

    // ---- direct cache APIs ----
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

    // ---- free stub APIs ----
    let _ = stub_box_tree_with_config(&doc, &cfg);
    let _ = stub_box_tree_arc(&doc, &cfg);
    let _ = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());
    let t = Instant::now();
    for _ in 0..iters {
        let _ = stub_box_tree_with_config(&doc, &cfg);
    }
    let free_clone_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let t = Instant::now();
    for _ in 0..iters {
        let _ = stub_box_tree_arc(&doc, &cfg);
    }
    let free_arc_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let t = Instant::now();
    for _ in 0..iters {
        let _ = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());
    }
    let free_borrow_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;

    begin();
    for _ in 0..100 {
        let _ = stub_box_tree_with_config(&doc, &cfg);
    }
    let (fclone_calls, fclone_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = stub_box_tree_arc(&doc, &cfg);
    }
    let (farc_calls, farc_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());
    }
    let (fborrow_calls, fborrow_bytes) = end();

    // ---- 10k probes ----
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

    // ---- layout entry points in stub mode ----
    std::env::set_var(layout::stub::ENV_STUB_GEOMETRY, "1");
    let owned = layout_with_viewport(&doc, &[], 1024.0, 768.0);
    let arc = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    let borrow_digest = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, tree_digest);
    let d_owned = tree_digest(&owned);
    let d_arc = tree_digest(&arc);
    assert_eq!(d_owned, d_arc);
    assert_eq!(d_owned, borrow_digest);

    let t = Instant::now();
    for _ in 0..iters {
        let _ = layout_with_viewport(&doc, &[], 1024.0, 768.0);
    }
    let entry_clone_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let t = Instant::now();
    for _ in 0..iters {
        let _ = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    }
    let entry_arc_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let t = Instant::now();
    for _ in 0..iters {
        let _ = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, |t| t.boxes.len());
    }
    let entry_borrow_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;

    begin();
    for _ in 0..100 {
        let _ = layout_with_viewport(&doc, &[], 1024.0, 768.0);
    }
    let (eclone_calls, eclone_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    }
    let (earc_calls, earc_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, |t| t.boxes.len());
    }
    let (eborrow_calls, eborrow_bytes) = end();

    // ---- LayoutCache stub recompute (new epoch each call) ----
    let mut lc = LayoutCache::new();
    let t = Instant::now();
    for i in 0..iters as u64 {
        let _ = lc.query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, i);
    }
    let cache_recompute_ms = t.elapsed().as_secs_f64() * 1e3 / iters as f64;
    begin();
    for i in 0..100u64 {
        let _ = lc.query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, 1_000_000 + i);
    }
    let (lc_calls, lc_bytes) = end();

    println!(
        "DOC nodes={} elems={} boxes={} iters={} digest={:016x}",
        doc.arena.len(),
        elems.len(),
        owned.boxes.len(),
        iters,
        d_owned
    );
    println!(
        "CACHE warm clone={:.6}ms arc={:.6}ms ref={:.6}ms | allocs/100 clone={}c/{}B arc={}c/{}B ref={}c/{}B",
        warm_clone_ms, warm_arc_ms, warm_ref_ms,
        clone_calls, clone_bytes, arc_calls, arc_bytes, ref_calls, ref_bytes
    );
    println!(
        "FREE warm clone={:.6}ms arc={:.6}ms borrow={:.6}ms | allocs/100 clone={}c/{}B arc={}c/{}B borrow={}c/{}B",
        free_clone_ms, free_arc_ms, free_borrow_ms,
        fclone_calls, fclone_bytes, farc_calls, farc_bytes, fborrow_calls, fborrow_bytes
    );
    println!(
        "PROBES clone+query={:.6}ms arc+query={:.6}ms borrow+query={:.6}ms",
        probes_clone_ms, probes_arc_ms, probes_borrow_ms
    );
    println!(
        "ENTRY stub clone={:.6}ms arc={:.6}ms borrow={:.6}ms | allocs/100 clone={}c/{}B arc={}c/{}B borrow={}c/{}B",
        entry_clone_ms, entry_arc_ms, entry_borrow_ms,
        eclone_calls, eclone_bytes, earc_calls, earc_bytes, eborrow_calls, eborrow_bytes
    );
    println!(
        "LAYOUT_CACHE stub recompute={:.6}ms | allocs/100={}c/{}B",
        cache_recompute_ms, lc_calls, lc_bytes
    );
}
