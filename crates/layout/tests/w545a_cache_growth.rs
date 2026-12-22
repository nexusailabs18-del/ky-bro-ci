//! KYVELIX-W545A: `StubGeometryCache::prepare` must not clear the whole
//! cache when only the arena length changes (same document node append).
use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{StubGeometryCache, StubGeometryConfig};
use std::sync::Arc;

fn build_html(n: usize) -> String {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..n {
        html.push_str(&format!(
            "<div style='width:{}px;height:20px'>x{}</div>",
            20 + (i % 70),
            i
        ));
    }
    html.push_str("</body></html>");
    html
}

fn elem_ids(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

#[test]
fn w545a_growth_resizes_index_without_clearing_validated_entries() {
    let mut doc = dom::parse_html(&build_html(40));
    let cfg = StubGeometryConfig::default();
    let ids = elem_ids(&doc);
    let mut cache = StubGeometryCache::new();
    let before = cache.geometry_batch(&doc, &ids, &cfg);
    let n0 = cache.cached_node_count();
    assert_eq!(n0, ids.len());
    let mut fresh = StubGeometryCache::new();
    for (i, &id) in ids.iter().enumerate() {
        let direct = fresh.geometry_for_node(&doc, id, &cfg).unwrap();
        assert_eq!(before[i].unwrap(), direct);
    }

    // Append changes arena len -> prepare resizes the index only; entries are
    // retained and validated by their stamps (which fold doc_len).
    let body = doc.body().unwrap();
    let el = doc.create_element("div");
    doc.node_mut(el).unwrap().set_attr("style", "width:77px;height:23px");
    doc.append_child(body, el).unwrap();

    let g_new = cache.geometry_for_node(&doc, el, &cfg).unwrap();
    assert_eq!(g_new, fresh.geometry_for_node(&doc, el, &cfg).unwrap());
    for &id in &ids {
        let g = cache.geometry_for_node(&doc, id, &cfg).unwrap();
        assert_eq!(g, fresh.geometry_for_node(&doc, id, &cfg).unwrap());
    }
    assert!(
        cache.cached_node_count() >= n0 + 1,
        "entries were cleared on arena growth: {} < {}",
        cache.cached_node_count(),
        n0 + 1
    );

    // Repeated growth keeps working and never loses the dense entries.
    for _ in 0..5 {
        let e = doc.create_element("div");
        doc.node_mut(e).unwrap().set_attr("style", "width:31px;height:11px");
        doc.append_child(body, e).unwrap();
        let g = cache.geometry_for_node(&doc, e, &cfg).unwrap();
        assert_eq!(g, fresh.geometry_for_node(&doc, e, &cfg).unwrap());
    }
    assert!(cache.cached_node_count() >= n0 + 6);
}

#[test]
fn w545a_growth_invalidates_tree_via_o1_key_and_keeps_warm_hit() {
    let mut doc = dom::parse_html(&build_html(10));
    let cfg = StubGeometryConfig::default();
    let mut cache = StubGeometryCache::new();
    let a1 = cache.box_tree_arc(&doc, &cfg);
    let a2 = cache.box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&a1, &a2));
    let len1 = a1.boxes.len();

    let body = doc.body().unwrap();
    let el = doc.create_element("span");
    doc.node_mut(el).unwrap().set_attr("style", "width:88px;height:19px");
    doc.append_child(body, el).unwrap();

    let b1 = cache.box_tree_arc(&doc, &cfg);
    assert!(!Arc::ptr_eq(&a1, &b1), "tree cache must invalidate on doc_len change");
    assert!(b1.boxes.len() > len1, "grown tree {} vs {}", b1.boxes.len(), len1);
    let b2 = cache.box_tree_arc(&doc, &cfg);
    assert!(Arc::ptr_eq(&b1, &b2), "warm tree hit must stay O(1)");

    let geom = layout::offset::offset_geometry_for_node(el, &b1).unwrap();
    let direct = fresh_geometry(&doc, el, &cfg);
    assert_eq!(geom.offset_width, direct.geom.offset_width);
    assert_eq!(geom.offset_height, direct.geom.offset_height);
}

fn fresh_geometry(
    doc: &Document,
    id: NodeId,
    cfg: &StubGeometryConfig,
) -> layout::stub::StubGeometry {
    StubGeometryCache::new().geometry_for_node(doc, id, cfg).unwrap()
}

#[test]
fn w545a_document_switch_still_releases_previous_entries() {
    let doc_a = dom::parse_html(&build_html(60));
    let cfg = StubGeometryConfig::default();
    let ids_a = elem_ids(&doc_a);
    let mut cache = StubGeometryCache::new();
    let _ = cache.geometry_batch(&doc_a, &ids_a, &cfg);
    assert!(cache.cached_node_count() >= ids_a.len());

    let doc_b = dom::parse_html(&build_html(5));
    let body_b = doc_b.body().unwrap();
    let id_b = doc_b.children(body_b).unwrap()[0];
    let _ = cache.geometry_for_node(&doc_b, id_b, &cfg).unwrap();
    assert!(
        cache.cached_node_count() <= 4,
        "previous document entries retained: {}",
        cache.cached_node_count()
    );
    cache.bump_epoch();
    assert_eq!(cache.cached_node_count(), 0);
}
