//! KYVELIX-W472A: layout memory footprint regression pins.
use dom::node::NodeId;
use layout::stub::{StubGeometryCache, StubGeometryConfig};
use layout::{layout_with_viewport, BoxMeta, LayoutBox};
use std::mem::size_of;

#[test]
fn w472a_struct_sizes_compact() {
    assert!(size_of::<LayoutBox>() <= 96, "LayoutBox={}", size_of::<LayoutBox>());
    assert!(size_of::<BoxMeta>() <= 36, "BoxMeta={}", size_of::<BoxMeta>());
    assert!(
        size_of::<smallvec::SmallVec<[u32; 4]>>() <= 24,
        "SmallVec4={}",
        size_of::<smallvec::SmallVec<[u32; 4]>>()
    );
}

#[test]
fn w472a_layout_tree_capacity_tracks_boxes() {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..200 {
        html.push_str(&format!("<div class=\"c\"><span>item {i}</span>   </div>\n"));
    }
    html.push_str("</body></html>");
    let doc = dom::parse_html(&html);
    let sheet = css::StyleSheet::parse("div { margin: 2px; } span { display: inline; }").unwrap();
    let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let tree = layout_with_viewport(&doc, &styles, 1280.0, 720.0);
    assert!(tree.boxes.len() > 400);
    assert!(
        tree.boxes.capacity() <= tree.boxes.len() + 8,
        "cap={} len={}",
        tree.boxes.capacity(),
        tree.boxes.len()
    );
}

#[test]
fn w472a_box_meta_flags_roundtrip() {
    let doc = dom::parse_html(
        "<html><body><div id='s' style='overflow:hidden'><table><tr><td>x</td></tr></table></div></body></html>",
    );
    let sheet = css::StyleSheet::parse("").unwrap();
    let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let tree = layout_with_viewport(&doc, &styles, 800.0, 600.0);
    let body = tree.boxes.iter().find(|b| b.meta.is_body()).expect("body box");
    assert!(body.meta.is_body());
    assert!(!body.meta.is_table_cell());
    let td = tree
        .boxes
        .iter()
        .find(|b| b.node.and_then(|n| doc.node(n)).and_then(|n| n.tag_name()) == Some("td"))
        .expect("td box");
    assert!(td.meta.is_table_cell());
    let scroll = tree
        .boxes
        .iter()
        .find(|b| b.node.and_then(|n| doc.node(n)).and_then(|n| n.tag_name()) == Some("div"))
        .expect("div box");
    assert!(scroll.meta.is_scroll_container());
    assert!(scroll.meta.clips_overflow());
}

#[test]
fn w472a_stub_cache_batch_exact_and_deterministic() {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..300 {
        html.push_str(&format!("<div style='width:{}px'>x{i}</div>", 10 + i % 50));
    }
    html.push_str("</body></html>");
    let doc = dom::parse_html(&html);
    let elems: Vec<NodeId> = (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect();
    let cfg = StubGeometryConfig::default();
    let mut cache = StubGeometryCache::new();
    let a = cache.geometry_batch(&doc, &elems, &cfg);
    assert_eq!(cache.cached_node_count(), elems.len());
    let mut cache2 = StubGeometryCache::new();
    let b = cache2.geometry_batch(&doc, &elems, &cfg);
    assert_eq!(a, b);
    // Re-querying the same cache is a hit and does not grow entries.
    let _ = cache.geometry_batch(&doc, &elems, &cfg);
    assert_eq!(cache.cached_node_count(), elems.len());
}
