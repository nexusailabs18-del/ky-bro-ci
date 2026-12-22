//! KYVELIX-W583A: thread-local multi-document stub cache LRU.
//!
//! Alternating documents on one thread must not reset/reallocate the cache
//! slot on every call, while memory stays bounded (<= 16 docs / 16 MiB) and
//! same-document arena growth keeps W545A incremental index resize.

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    fast_cache_stats, stub_box_tree_arc, stub_geometry_for_node_fast, StubGeometry,
    StubGeometryConfig,
};

fn build_doc(tag: usize, rows: usize) -> Document {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..rows {
        html.push_str(&format!(
            "<div style='width:{}px;height:20px'><span>t{tag}-{i}</span></div>",
            20 + (i % 70)
        ));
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

#[test]
fn w583a_thread_local_cache_alternates_docs_bounded() {
    let cfg = StubGeometryConfig::default();
    let (vw, vh) = cfg.effective_viewport();
    let seed = cfg.persona_seed;

    let s0 = fast_cache_stats();
    assert_eq!(s0.doc_slots, 0);
    assert_eq!(s0.resets, 0);

    // 10 live documents, all warm.
    let docs: Vec<Document> = (0..10).map(|i| build_doc(i, 12)).collect();
    let ids: Vec<Vec<NodeId>> = docs.iter().map(elem_ids).collect();
    let total_elems: usize = ids.iter().map(|e| e.len()).sum();
    let mut baseline: Vec<Vec<StubGeometry>> = Vec::new();
    for (d, e) in docs.iter().zip(ids.iter()) {
        let mut gs = Vec::with_capacity(e.len());
        for &id in e {
            gs.push(stub_geometry_for_node_fast(d, id, (vw, vh), seed).unwrap());
        }
        black_box_tree(d, &cfg);
        baseline.push(gs);
    }
    let s1 = fast_cache_stats();
    assert_eq!(s1.doc_slots, 10, "each doc keeps its own cache slot");
    assert_eq!(s1.cached_nodes, total_elems, "all per-node entries retained");
    assert_eq!(s1.resets, 0, "no doc evicted under the 16-doc cap");

    // Alternate all 10 docs repeatedly: pure warm hits, no resets, stable
    // cached entry count (no thrash/reallocation).
    for _round in 0..4 {
        for (k, (d, e)) in docs.iter().zip(ids.iter()).enumerate() {
            let mut gs = Vec::with_capacity(e.len());
            for &id in e {
                gs.push(stub_geometry_for_node_fast(d, id, (vw, vh), seed).unwrap());
            }
            assert_eq!(gs, baseline[k], "alternating doc geometry changed");
            black_box_tree(d, &cfg);
        }
    }
    let s2 = fast_cache_stats();
    assert_eq!(s2.doc_slots, 10);
    assert_eq!(s2.resets, 0, "alternation must not evict/reset doc caches");
    assert_eq!(s2.cached_nodes, s1.cached_nodes, "warm alternation recomputed entries");
    assert!(s2.cached_bytes >= s1.cached_bytes);

    // Same-document arena growth on the free API keeps entries (W545A).
    let mut grow_docs = vec![build_doc(50, 8)];
    let gdoc = &mut grow_docs[0];
    let gids = elem_ids(gdoc);
    for &id in &gids {
        let _ = stub_geometry_for_node_fast(gdoc, id, (vw, vh), seed).unwrap();
    }
    let before_grow = fast_cache_stats();
    let body = gdoc.body().unwrap();
    let el = gdoc.create_element("div");
    gdoc.node_mut(el).unwrap().set_attr("style", "width:77px;height:23px");
    gdoc.append_child(body, el).unwrap();
    let _ = stub_geometry_for_node_fast(gdoc, el, (vw, vh), seed).unwrap();
    for &id in &gids {
        let _ = stub_geometry_for_node_fast(gdoc, id, (vw, vh), seed).unwrap();
    }
    let after_grow = fast_cache_stats();
    assert_eq!(after_grow.resets, before_grow.resets);
    assert!(
        after_grow.cached_nodes >= before_grow.cached_nodes + 1,
        "arena growth reset entries: {} -> {}",
        before_grow.cached_nodes,
        after_grow.cached_nodes
    );

    // 20 more live documents force LRU eviction at the 16-doc cap; memory
    // stays bounded and geometry remains correct for an evicted doc.
    let extra: Vec<Document> = (0..20).map(|i| build_doc(100 + i, 6)).collect();
    let extra_ids: Vec<Vec<NodeId>> = extra.iter().map(elem_ids).collect();
    for (d, e) in extra.iter().zip(extra_ids.iter()) {
        for &id in e {
            let _ = stub_geometry_for_node_fast(d, id, (vw, vh), seed).unwrap();
        }
        black_box_tree(d, &cfg);
        let st = fast_cache_stats();
        assert!(st.doc_slots <= 16, "slots unbounded: {}", st.doc_slots);
        assert!(
            st.cached_bytes <= 16 * 1024 * 1024,
            "cache bytes unbounded: {}",
            st.cached_bytes
        );
    }
    let s3 = fast_cache_stats();
    assert_eq!(s3.doc_slots, 16);
    assert!(s3.resets >= 4, "LRU must evict after the cap, resets={}", s3.resets);
    // Re-query a doc that may have been evicted: result identical to first.
    let d = &extra[19];
    let e = &extra_ids[19];
    let fresh = StubGeometryConfig::default();
    let got = stub_geometry_for_node_fast(d, e[e.len() / 2], (vw, vh), seed).unwrap();
    let mut fresh_cache = layout::stub::StubGeometryCache::new();
    let want = fresh_cache.geometry_for_node(d, e[e.len() / 2], &fresh).unwrap();
    assert_eq!(got, want);
}

fn black_box_tree(doc: &Document, cfg: &StubGeometryConfig) {
    let a = stub_box_tree_arc(doc, cfg);
    let b = stub_box_tree_arc(doc, cfg);
    assert!(std::sync::Arc::ptr_eq(&a, &b), "warm tree hit must reuse Arc");
}
