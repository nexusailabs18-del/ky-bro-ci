//! W531A: zero-clone layout entry points in scrape/stub mode.
//!
//! `layout_with_viewport` keeps its owned `BoxTree` return type (legacy API,
//! clones the cached stub tree on a warm hit). The new
//! `layout_with_viewport_arc` / `with_layout_with_viewport` entry points and
//! `LayoutCache` reuse the cached stub tree behind `Arc` / a borrow with no
//! tree clone.

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_arc, stub_box_tree_with_config, with_stub_box_tree, StubGeometryConfig,
};
use layout::{
    layout_with_viewport, layout_with_viewport_arc, with_layout_with_viewport, BoxTree,
    LayoutCache, QueryKind,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// W561A: layout mode switches via atomic override (cold env snapshot is
/// read once via OnceLock; hot path never mutates process env).
struct ModeGuard {
    old: Option<layout::stub::LayoutMode>,
}

impl ModeGuard {
    fn set(mode: Option<layout::stub::LayoutMode>) -> Self {
        let old = layout::stub::stub_mode_override();
        layout::stub::set_stub_mode_override(mode);
        Self { old }
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        layout::stub::set_stub_mode_override(self.old);
    }
}

const HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="pos" style="position:relative;width:400px;height:200px">
  <div id="wrap"><div id="child" style="width:100px;height:20px">x</div></div>
  <div id="hidden-parent" style="display:none"><span id="hidden-child">h</span></div>
</div>
<span id="inline">inline text</span>
</body></html>"#;

fn node(doc: &Document, id: &str) -> NodeId {
    doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"))
}

fn big_html(n: usize) -> String {
    let mut s = String::from("<!DOCTYPE html><html><body>");
    for i in 0..n {
        s.push_str(&format!(
            "<div id=\"d{i}\" style=\"width:{}px;height:{}px\">item {i}</div>",
            10 + (i % 50),
            10 + (i % 20)
        ));
    }
    s.push_str("</body></html>");
    s
}

#[test]
fn w531a_stub_layout_arc_and_borrow_are_zero_clone() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = ModeGuard::set(Some(layout::stub::LayoutMode::StubGeometry));
    let mut doc = dom::parse_html(HTML);

    let a1 = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    let a2 = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    assert!(Arc::ptr_eq(&a1, &a2), "warm stub layout must reuse the cached Arc");

    let owned = layout_with_viewport(&doc, &[], 1024.0, 768.0);
    assert_eq!(owned.boxes.len(), a1.boxes.len());
    let child = node(&doc, "child");
    let g_owned = layout::offset::offset_geometry_for_node(child, &owned).unwrap();
    let g_arc = layout::offset::offset_geometry_for_node(child, &a1).unwrap();
    let g_borrow = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, |tree| {
        layout::offset::offset_geometry_for_node(child, tree).unwrap()
    });
    assert_eq!(g_owned.offset_width, g_arc.offset_width);
    assert_eq!(g_owned.offset_width, g_borrow.offset_width);
    assert_eq!(g_owned.offset_parent_node, g_borrow.offset_parent_node);

    // Mutation invalidates the cached tree; Arc identity changes.
    doc.node_mut(child).unwrap().set_attr("style", "width:222px;height:33px");
    let b1 = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    assert!(!Arc::ptr_eq(&a1, &b1), "style mutation must rebuild the stub tree");
    let g = layout::offset::offset_geometry_for_node(child, &b1).unwrap();
    assert_eq!((g.offset_width, g.offset_height), (222.0, 33.0));
}

#[test]
fn w531a_layout_cache_stub_recompute_reuses_cached_arc() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = ModeGuard::set(Some(layout::stub::LayoutMode::StubGeometry));
    let doc = dom::parse_html(HTML);
    let mut cache = LayoutCache::new();

    let t1 = cache
        .query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, 1)
        .expect("geometry runs layout");
    let p1 = t1 as *const BoxTree;
    assert_eq!(cache.layout_epoch(), 1);

    // Same epoch: cache hit, same pointer.
    let t2 = cache
        .query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, 1)
        .unwrap();
    assert_eq!(t2 as *const BoxTree, p1);
    assert_eq!(cache.layout_epoch(), 1);

    // New epoch recomputes, but in stub mode the recompute is an Arc clone of
    // the cached stub tree — the BoxTree address is unchanged (no clone).
    let p3 = cache
        .query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, 2)
        .unwrap() as *const BoxTree;
    assert_eq!(cache.layout_epoch(), 2);
    assert_eq!(p3, p1, "stub recompute must not clone the tree");
}

#[test]
fn w531a_full_compat_arc_and_borrow_match_owned() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = ModeGuard::set(Some(layout::stub::LayoutMode::FullCompat));
    let doc = dom::parse_html(HTML);
    let sheet = css::StyleSheet::parse("#wrap { width: 123px; height: 45px; }").unwrap();
    let styles = css::compute_document_styles(&doc, &[sheet]);
    let child = node(&doc, "wrap");

    let owned = layout_with_viewport(&doc, &styles, 1024.0, 768.0);
    let arc = layout_with_viewport_arc(&doc, &styles, 1024.0, 768.0);
    let g_owned = layout::offset::offset_geometry_for_node(child, &owned).unwrap();
    let g_arc = layout::offset::offset_geometry_for_node(child, &arc).unwrap();
    let g_borrow = with_layout_with_viewport(&doc, &styles, 1024.0, 768.0, |tree| {
        layout::offset::offset_geometry_for_node(child, tree).unwrap()
    });
    assert_eq!((g_owned.offset_width, g_owned.offset_height), (123.0, 45.0));
    assert_eq!(g_arc.offset_width, g_owned.offset_width);
    assert_eq!(g_arc.offset_height, g_owned.offset_height);
    assert_eq!(g_borrow.offset_width, g_owned.offset_width);
    assert_eq!(g_borrow.offset_height, g_owned.offset_height);
}

#[test]
fn w531a_warm_stub_arc_and_borrow_allocate_zero() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = ModeGuard::set(Some(layout::stub::LayoutMode::StubGeometry));
    let doc = dom::parse_html(&big_html(300));
    let cfg = StubGeometryConfig::default();

    // Warm the caches.
    let _ = stub_box_tree_with_config(&doc, &cfg);
    let _ = stub_box_tree_arc(&doc, &cfg);
    let _ = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());

    begin();
    for _ in 0..100 {
        let _ = stub_box_tree_arc(&doc, &cfg);
    }
    let (arc_calls, arc_bytes) = end();
    assert_eq!((arc_calls, arc_bytes), (0, 0), "stub_box_tree_arc warm hit must not allocate");

    begin();
    for _ in 0..100 {
        let _ = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());
    }
    let (ref_calls, ref_bytes) = end();
    assert_eq!((ref_calls, ref_bytes), (0, 0), "with_stub_box_tree warm hit must not allocate");

    begin();
    for _ in 0..100 {
        let _ = stub_box_tree_with_config(&doc, &cfg);
    }
    let (clone_calls, clone_bytes) = end();
    assert!(clone_calls > 0 && clone_bytes > 4096, "legacy owned API still clones");

    // Layout entry points: Arc/borrow avoid the tree clone (only the small
    // env-var reads remain); legacy owned entry clones the whole tree.
    let _ = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    let _ = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, |t| t.boxes.len());
    let _ = layout_with_viewport(&doc, &[], 1024.0, 768.0);

    begin();
    for _ in 0..100 {
        let _ = layout_with_viewport_arc(&doc, &[], 1024.0, 768.0);
    }
    let (_, arc_entry_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = with_layout_with_viewport(&doc, &[], 1024.0, 768.0, |t| t.boxes.len());
    }
    let (_, borrow_entry_bytes) = end();
    begin();
    for _ in 0..100 {
        let _ = layout_with_viewport(&doc, &[], 1024.0, 768.0);
    }
    let (_, owned_entry_bytes) = end();
    assert!(
        arc_entry_bytes * 4 < owned_entry_bytes,
        "arc entry must avoid tree clone: arc={arc_entry_bytes} owned={owned_entry_bytes}"
    );
    assert!(
        borrow_entry_bytes * 4 < owned_entry_bytes,
        "borrow entry must avoid tree clone: borrow={borrow_entry_bytes} owned={owned_entry_bytes}"
    );
}
