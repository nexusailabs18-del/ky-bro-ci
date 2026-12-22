//! KYVELIX-W472A — layout crate memory + startup profile.
//! Run: CARGO_TARGET_DIR=... cargo run --release -p layout --example w472a_profile -- <hn.html> <hn.css> <1mb.html> <1mb.css> <gh.html>

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{stub_geometry_for_node_fast, StubGeometryCache, StubGeometryConfig};
use layout::{BoxTree, LayoutCache};
use std::alloc::{GlobalAlloc, Layout, System};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static PEAK_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed) + layout.size() as i64;
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed) + layout.size() as i64;
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ENABLED.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed)
                + new_size as i64 - layout.size() as i64;
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[derive(Default, Clone, Copy)]
struct Counts {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    retained: i64,
    peak: i64,
}
fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    PEAK_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}
fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
        peak: PEAK_BYTES.load(Ordering::Relaxed),
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}
fn fnv_u(h: &mut u64, v: u64) {
    fnv(h, &v.to_le_bytes());
}
fn fnv_f(h: &mut u64, v: f32) {
    fnv_u(h, v.to_bits() as u64);
}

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

fn stub_digest(doc: &Document, elems: &[NodeId], cfg: &StubGeometryConfig) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    let mut cache = StubGeometryCache::new();
    for &id in elems {
        if let Some(g) = cache.geometry_for_node(doc, id, cfg) {
            fnv_f(&mut h, g.rect.x);
            fnv_f(&mut h, g.rect.y);
            fnv_f(&mut h, g.rect.width);
            fnv_f(&mut h, g.rect.height);
            fnv_f(&mut h, g.geom.offset_left);
            fnv_f(&mut h, g.geom.offset_top);
            fnv_f(&mut h, g.geom.offset_width);
            fnv_f(&mut h, g.geom.offset_height);
            fnv_u(&mut h, g.geom.offset_parent_node.map_or(u64::MAX, |n| n.as_u32() as u64));
            fnv_u(&mut h, g.display_none as u64);
            fnv_u(&mut h, g.visibility_hidden as u64);
        } else {
            fnv_u(&mut h, 0xdead);
        }
    }
    h
}

fn rss_kb() -> i64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: i64 = s.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    pages * 4
}

fn collect_elements(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

fn profile(name: &str, html: &str, css_text: &str) {
    let doc = dom::parse_html(html);
    let sheet = css::StyleSheet::parse(css_text).unwrap_or_else(|_| css::StyleSheet::parse("").unwrap());
    let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let elems = collect_elements(&doc);
    let nodes = doc.arena.len();

    // ---- layout pass (exact path) ----
    let t = Instant::now();
    begin();
    let tree = layout::layout_with_viewport(&doc, &styles, 1280.0, 720.0);
    let lc = end();
    let layout_ms = t.elapsed().as_secs_f64() * 1e3;
    let boxes = tree.boxes.len();
    let spills = tree.boxes.iter().filter(|b| b.children.spilled()).count();
    let child_cap: usize = tree.boxes.iter().map(|b| b.children.capacity()).sum();
    let digest = tree_digest(&tree);
    let mut hist = [0usize; 6];
    for b in &tree.boxes {
        hist[b.children.len().min(5)] += 1;
    }
    println!(
        "[{}] nodes={} elems={} boxes={} spills={} child_cap={} child_hist={:?}",
        name, nodes, elems.len(), boxes, spills, child_cap, hist
    );
    println!(
        "  layout: {:.3}ms allocs={} bytes={} reallocs={} retained={} peak={} B/box={:.1}",
        layout_ms,
        lc.calls,
        lc.bytes,
        lc.reallocs,
        lc.retained,
        lc.peak,
        lc.retained as f64 / boxes.max(1) as f64
    );
    println!(
        "  tree: boxes_cap={} node_to_box_len={} digest={:016x}",
        tree.boxes.capacity(),
        nodes,
        digest
    );
    drop(tree);

    // ---- stub cache (all elements) ----
    let cfg = StubGeometryConfig::default();
    let t = Instant::now();
    begin();
    let mut cache = StubGeometryCache::new();
    let out = cache.geometry_batch(&doc, &elems, &cfg);
    drop(out);
    let sc = end();
    let stub_ms = t.elapsed().as_secs_f64() * 1e3;
    let entries = cache.cached_node_count();
    println!(
        "  stub-cache: {:.3}ms allocs={} bytes={} retained={} entries={} B/entry={:.1} B/slot={:.1}",
        stub_ms,
        sc.calls,
        sc.bytes,
        sc.retained,
        entries,
        sc.retained as f64 / entries.max(1) as f64,
        sc.retained as f64 / nodes.max(1) as f64
    );

    // ---- stub tree build (cold) + warm clone ----
    let t = Instant::now();
    begin();
    let stree = cache.box_tree(&doc, &cfg);
    let tc = end();
    let stub_tree_ms = t.elapsed().as_secs_f64() * 1e3;
    let sdig = tree_digest(&stree);
    println!(
        "  stub-tree cold: {:.3}ms allocs={} retained={} boxes={} B/box={:.1} digest={:016x}",
        stub_tree_ms,
        tc.calls,
        tc.retained,
        stree.boxes.len(),
        tc.retained as f64 / stree.boxes.len().max(1) as f64,
        sdig
    );
    drop(stree);
    let t = Instant::now();
    begin();
    let stree2 = cache.box_tree(&doc, &cfg);
    let wc = end();
    let warm_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "  stub-tree warm: {:.3}ms allocs={} retained={}",
        warm_ms, wc.calls, wc.retained
    );
    drop(stree2);
    drop(cache);

    // ---- stub digest (parity) ----
    let sd = stub_digest(&doc, &elems, &cfg);
    println!("  stub-digest={:016x}", sd);

    // ---- 20-doc marginal RSS for retained layout trees ----
    let rss0 = rss_kb();
    let mut trees = Vec::with_capacity(20);
    for _ in 0..20 {
        trees.push(layout::layout_with_viewport(&doc, &styles, 1280.0, 720.0));
    }
    let rss1 = rss_kb();
    println!("  rss20-trees: {} KB/doc ({} trees)", (rss1 - rss0) / 20, trees.len());
    drop(trees);

    // ---- fast API first call (thread-local cache cold-ish) ----
    let t = Instant::now();
    let _ = stub_geometry_for_node_fast(&doc, elems[0], (1024.0, 768.0), 0);
    let fast_first_us = t.elapsed().as_secs_f64() * 1e6;
    let t = Instant::now();
    for _ in 0..1000 {
        let _ = stub_geometry_for_node_fast(&doc, elems[0], (1024.0, 768.0), 0);
    }
    let fast_warm_us = t.elapsed().as_secs_f64() * 1e6 / 1000.0;
    println!("  fast-api: first={:.2}us warm={:.3}us", fast_first_us, fast_warm_us);
}

fn main() {
    println!(
        "sizes: LayoutBox={} BoxMeta={} BoxTree={} StubGeometry={} OffsetGeom={} LayoutCache={} SmallVec4={} OptNodeId={} OptU32={}",
        size_of::<layout::LayoutBox>(),
        size_of::<layout::BoxMeta>(),
        size_of::<BoxTree>(),
        size_of::<layout::StubGeometry>(),
        size_of::<layout::OffsetGeom>(),
        size_of::<LayoutCache>(),
        size_of::<smallvec::SmallVec<[u32; 4]>>(),
        size_of::<Option<NodeId>>(),
        size_of::<Option<u32>>(),
    );

    // Startup: first-touch costs of layout crate entry points.
    let t = Instant::now();
    let _ = layout::stub::stub_mode_active();
    let env_us = t.elapsed().as_secs_f64() * 1e6;
    let t = Instant::now();
    let _ = StubGeometryConfig::from_env();
    let cfg_us = t.elapsed().as_secs_f64() * 1e6;
    let t = Instant::now();
    let _ = LayoutCache::new();
    let cache_us = t.elapsed().as_secs_f64() * 1e6;
    let t = Instant::now();
    let _ = BoxTree::new();
    let tree_us = t.elapsed().as_secs_f64() * 1e6;
    let t = Instant::now();
    let _ = StubGeometryCache::new();
    let sc_us = t.elapsed().as_secs_f64() * 1e6;
    println!(
        "startup: stub_mode_active={:.2}us from_env={:.2}us LayoutCache::new={:.3}us BoxTree::new={:.3}us StubGeometryCache::new={:.3}us",
        env_us, cfg_us, cache_us, tree_us, sc_us
    );

    let args: Vec<String> = std::env::args().collect();
    let fixtures: [(&str, Option<&str>, Option<&str>); 3] = [
        ("HN", args.get(1).map(|s| s.as_str()), args.get(2).map(|s| s.as_str())),
        ("1MB", args.get(3).map(|s| s.as_str()), args.get(4).map(|s| s.as_str())),
        ("GITHUB", args.get(5).map(|s| s.as_str()), None),
    ];
    for (name, html_p, css_p) in fixtures {
        let Some(html_p) = html_p else { continue };
        let Ok(html) = std::fs::read_to_string(html_p) else { continue };
        let css_text = css_p.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        profile(name, &html, &css_text);
    }
}
