//! W506A: O(1) stub tree cache key + Arc/borrowed views.
//!
//! The materialized stub `BoxTree` is keyed by an O(1) document/config/
//! mutation key (no whole-document hash walk) and stored behind `Arc`, so a
//! warm call returns the same tree without rebuilding or cloning. Any actual
//! DOM/style/text/config/epoch change invalidates it.

use dom::document::Document;
use dom::node::NodeId;
use dom::CharacterData;
use layout::stub::{
    stub_box_tree_arc, stub_box_tree_with_config, stub_geometry_for_node,
    with_stub_box_tree, StubGeometryCache, StubGeometryConfig,
};
use std::sync::Arc;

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

#[test]
fn w506a_tree_cache_warm_hit_is_shared_and_invalidates_on_change() {
    let mut doc = dom::parse_html(HTML);
    let cfg = StubGeometryConfig::default();
    let mut cache = StubGeometryCache::new();

    let a1 = cache.box_tree_arc(&doc, &cfg);
    assert!(cache.has_cached_tree());
    let a2 = cache.box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&a1, &a2), "warm hit must reuse the cached Arc");

    // Borrowed view is the same tree (zero clone).
    let r = cache.box_tree_ref(&doc, &cfg);
    assert_eq!(r.boxes.len(), a1.boxes.len());
    assert_eq!(r.boxes[1].rect, a1.boxes[1].rect);

    // Legacy owned API returns an equal clone of the same cached tree.
    let owned = cache.box_tree(&doc, &cfg);
    assert_eq!(owned.boxes.len(), a1.boxes.len());
    assert_eq!(owned.boxes[1].rect, a1.boxes[1].rect);
    let a3 = cache.box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&a1, &a3), "owned clone must not rebuild the cache");

    // Style mutation invalidates the key and rebuilds.
    let child = node(&doc, "child");
    doc.node_mut(child).unwrap().set_attr("style", "width:222px;height:33px");
    let b1 = cache.box_tree_arc(&doc, &cfg);
    assert!(!Arc::ptr_eq(&a1, &b1), "style mutation must rebuild the tree");
    let geom = layout::offset::offset_geometry_for_node(child, &b1).unwrap();
    assert_eq!((geom.offset_width, geom.offset_height), (222.0, 33.0));
    let b2 = cache.box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&b1, &b2));

    // Text-only mutation also invalidates (inline width grows).
    let inline = node(&doc, "inline");
    let before = layout::offset::offset_geometry_for_node(inline, &b1).unwrap().offset_width;
    let text_child = doc.children(inline).unwrap()[0];
    CharacterData::append_data(doc.node_mut(text_child).unwrap(), " more words here");
    let c1 = cache.box_tree_arc(&doc, &cfg);
    assert!(!Arc::ptr_eq(&b1, &c1), "text mutation must rebuild the tree");
    let after = layout::offset::offset_geometry_for_node(inline, &c1).unwrap().offset_width;
    assert!(after > before, "inline width should grow after text append");

    // Config/viewport/seed changes invalidate.
    let cfg2 = StubGeometryConfig { viewport_width: 1280.0, ..cfg };
    let d1 = cache.box_tree_arc(&doc, &cfg2);
    assert!(!Arc::ptr_eq(&c1, &d1));
    let cfg3 = StubGeometryConfig { persona_seed: 0x2a, ..cfg };
    let e1 = cache.box_tree_arc(&doc, &cfg3);
    assert!(!Arc::ptr_eq(&d1, &e1));

    // Manual epoch bump invalidates.
    cache.bump_epoch();
    let f1 = cache.box_tree_arc(&doc, &cfg);
    assert!(!Arc::ptr_eq(&c1, &f1));

    // Tree adapter parity with the direct API after all mutations.
    for idx in 0..doc.arena.len() as u32 {
        let id = NodeId::new(idx);
        let Some(n) = doc.node(id) else { continue };
        if !n.is_element() {
            continue;
        }
        let direct = stub_geometry_for_node(&doc, id, &cfg).unwrap();
        let geom = layout::offset::offset_geometry_for_node(id, &f1).unwrap();
        assert_eq!(geom.offset_width, direct.geom.offset_width);
        assert_eq!(geom.offset_height, direct.geom.offset_height);
        assert_eq!(geom.offset_parent_node, direct.geom.offset_parent_node);
    }
}

#[test]
fn w506a_free_arc_and_borrow_views_match_owned_adapter() {
    let doc = dom::parse_html(HTML);
    let cfg = StubGeometryConfig::default();
    let owned = stub_box_tree_with_config(&doc, &cfg);
    let arc1 = stub_box_tree_arc(&doc, &cfg);
    let arc2 = stub_box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&arc1, &arc2));
    assert_eq!(arc1.boxes.len(), owned.boxes.len());
    let borrowed_len = with_stub_box_tree(&doc, &cfg, |t| t.boxes.len());
    assert_eq!(borrowed_len, owned.boxes.len());
    let child = node(&doc, "child");
    let g_owned = layout::offset::offset_geometry_for_node(child, &owned).unwrap();
    let g_arc = layout::offset::offset_geometry_for_node(child, &arc1).unwrap();
    let g_borrow = with_stub_box_tree(&doc, &cfg, |t| {
        layout::offset::offset_geometry_for_node(child, t).unwrap()
    });
    assert_eq!(g_owned.offset_width, g_arc.offset_width);
    assert_eq!(g_owned.offset_width, g_borrow.offset_width);
    assert_eq!(g_owned.offset_parent_node, g_borrow.offset_parent_node);
}
