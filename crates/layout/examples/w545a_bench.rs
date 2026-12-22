//! KYVELIX-W545A — layout stub cache arena-growth reset benchmark.
//!
//! Measures the W539A P3 finding: `StubGeometryCache::prepare` used to drop
//! (and reallocate) `index`/`entries`/`tree` whenever `doc.arena.len()`
//! changed. Reports warm-path latencies (regression guard for W506A) plus
//! growth-call latency, allocation churn and retained cache memory.
//!
//! Run: cargo run -p layout --example w545a_bench --release

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{StubGeometryCache, StubGeometryConfig};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct Track;
static TRACK: AtomicBool = AtomicBool::new(true);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for Track {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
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
            ALLOC_BYTES.fetch_add(new as u64, Ordering::Relaxed);
            LIVE.fetch_add(new as i64 - l.size() as i64, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Track = Track;

fn live() -> i64 {
    LIVE.load(Ordering::Relaxed)
}

fn build_doc(n: usize) -> Document {
    let mut html = String::with_capacity(n * 56 + 64);
    html.push_str("<!doctype html><html><body>");
    for i in 0..n {
        html.push_str("<div style='width:");
        html.push_str(&(20 + (i % 90)).to_string());
        html.push_str("px;height:20px'>x</div>");
    }
    html.push_str("</body></html>");
    dom::parse_html(&html)
}

fn elem_ids(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

fn main() {
    let cfg = StubGeometryConfig::default();

    // ---- warm paths on a fixed document ----
    let doc = build_doc(200);
    let body = doc.body().unwrap();
    let node = doc.children(body).unwrap()[0];
    let mut cache = StubGeometryCache::new();
    let _ = cache.geometry_for_node(&doc, node, &cfg).unwrap();

    let iters = 200_000usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(cache.geometry_for_node(&doc, node, &cfg));
    }
    let geom_ns = t0.elapsed().as_nanos() as f64 / iters as f64;

    let mut tcache = StubGeometryCache::new();
    let arc0 = tcache.box_tree_arc(&doc, &cfg);
    let titers = 200_000usize;
    let t0 = Instant::now();
    for _ in 0..titers {
        let a = tcache.box_tree_arc(&doc, &cfg);
        black_box(&a);
    }
    let tree_ns = t0.elapsed().as_nanos() as f64 / titers as f64;
    drop(arc0);

    // ---- retained cache memory for a fully populated fixed document ----
    let mdoc = build_doc(1000);
    let mids = elem_ids(&mdoc);
    let live0 = live();
    let mut mcache = StubGeometryCache::new();
    let mout = mcache.geometry_batch(&mdoc, &mids, &cfg);
    let fill_bytes = live() - live0;
    drop(mout);
    let cache_bytes = live() - live0;
    let fill_nodes = mcache.cached_node_count();
    drop(mcache);
    drop(mdoc);
    drop(mids);

    // ---- arena growth with cache queried after each append ----
    const BASE: usize = 1200;
    const GROW: usize = 1200;
    let mut gdoc = build_doc(BASE);
    let ids = elem_ids(&gdoc);
    let mut gcache = StubGeometryCache::new();
    let out = gcache.geometry_batch(&gdoc, &ids, &cfg);
    drop(out);
    let body = gdoc.body().unwrap();
    let mut total = std::time::Duration::ZERO;
    let mut call_allocs = 0u64;
    let mut call_bytes = 0u64;
    let mut last = None;
    for _ in 0..GROW {
        let el = gdoc.create_element("div");
        gdoc.node_mut(el).unwrap().set_attr("style", "width:50px;height:10px");
        gdoc.append_child(body, el).unwrap();
        let a0 = ALLOCS.load(Ordering::Relaxed);
        let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
        let t = Instant::now();
        let g = gcache.geometry_for_node(&gdoc, el, &cfg);
        total += t.elapsed();
        call_allocs += ALLOCS.load(Ordering::Relaxed) - a0;
        call_bytes += ALLOC_BYTES.load(Ordering::Relaxed) - b0;
        assert!(g.is_some());
        black_box(g);
        last = Some(el);
    }
    let _ = last;
    let cached_nodes = gcache.cached_node_count();
    let live_with_cache = live();
    drop(gcache);
    let growth_retained = live_with_cache - live();

    println!("geom_warm_ns={:.1}", geom_ns);
    println!("tree_warm_ns={:.1}", tree_ns);
    println!("fill_cache_nodes={}", fill_nodes);
    println!("fill_cache_alloc_bytes={}", fill_bytes);
    println!("fill_cache_retained_bytes={}", cache_bytes);
    println!("growth_steps={}", GROW);
    println!("growth_total_ms={:.3}", total.as_secs_f64() * 1e3);
    println!("growth_avg_us={:.3}", total.as_secs_f64() * 1e6 / GROW as f64);
    println!("growth_call_allocs={}", call_allocs);
    println!("growth_call_alloc_bytes={}", call_bytes);
    println!("growth_cached_nodes={}", cached_nodes);
    println!("growth_cache_retained_bytes={}", growth_retained);
}
