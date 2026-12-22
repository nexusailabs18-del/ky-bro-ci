//! W415A: lazy/O(1) per-node stub geometry cache, invalidation, HN-scale
//! first-call latency, fast/batch API parity with the W409A API.

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_with_config, stub_geometry_batch, stub_geometry_for_node,
    stub_geometry_for_node_fast, StubGeometryCache, StubGeometryConfig,
};
use std::time::Instant;

const HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="pos" style="position:relative;width:400px;height:200px">
  <div id="wrap"><div id="child" style="width:100px;height:20px">x</div></div>
  <div id="hidden-parent" style="display:none"><span id="hidden-child">h</span></div>
</div>
<span id="vis" style="visibility:hidden">ghost</span>
<span id="inline">inline</span>
<input id="hinput" type="hidden">
</body></html>"#;

fn node(doc: &Document, id: &str) -> NodeId {
    doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"))
}

fn elements(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

fn hn_like_html(rows: usize) -> String {
    let mut s = String::from("<!DOCTYPE html><html><body><div id=\"root\">");
    for i in 0..rows {
        s.push_str(&format!(
            "<div class=\"row\" style=\"width:{}px;height:24px\"><span class=\"title\">t{}</span><a href=\"#\">a</a><span class=\"meta\">m</span><span class=\"s\">s</span><span class=\"x\">x</span></div>",
            120 + (i % 80),
            i
        ));
    }
    s.push_str("<div id=\"hidden-row\" style=\"display:none\"><span id=\"hidden-leaf\">h</span></div>");
    s.push_str("<div id=\"target-wrap\"><span id=\"target\">target</span></div>");
    s.push_str("</div></body></html>");
    s
}

#[test]
fn w415a_lazy_first_call_does_not_scan_whole_document() {
    let doc = dom::parse_html(&hn_like_html(130));
    let elems = elements(&doc);
    assert!(elems.len() >= 780, "fixture should be HN-scale, got {}", elems.len());

    let target = node(&doc, "target");
    let cfg = StubGeometryConfig::default();
    let mut cache = StubGeometryCache::new();
    assert_eq!(cache.cached_node_count(), 0);

    let t = Instant::now();
    let first = cache.geometry_for_node(&doc, target, &cfg).expect("target geometry");
    let first_ms = t.elapsed().as_secs_f64() * 1e3;
    assert!(!first.display_none);
    assert!(first.geom.offset_width > 0.0 && first.geom.offset_height > 0.0);

    // Only the node + its ancestors may be populated (depth 5 here), never
    // the ~785-element document.
    let cached = cache.cached_node_count();
    assert!(cached <= 16, "first call cached {cached} nodes (walked the doc?)");
    assert!(cached < elems.len() / 10);
    assert!(
        first_ms < 20.0,
        "HN-scale first-call latency {first_ms:.3} ms exceeded lazy bound"
    );

    // Repeat is a cache hit and bit-identical.
    let t = Instant::now();
    let again = cache.geometry_for_node(&doc, target, &cfg).unwrap();
    let repeat_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(first, again);
    assert_eq!(cache.cached_node_count(), cached);
    assert!(repeat_ms <= first_ms.max(0.05) + 5.0);

    // Fast/batch API parity with W409A direct API and probe shape over the
    // whole HN-scale document.
    let (vw, vh) = cfg.effective_viewport();
    let mut visible = 0usize;
    let mut hidden = 0usize;
    let mut visible_zero = 0usize;
    let mut hidden_nonzero = 0usize;
    for &id in &elems {
        let fast = stub_geometry_for_node_fast(&doc, id, (vw, vh), cfg.persona_seed).unwrap();
        let direct = stub_geometry_for_node(&doc, id, &cfg).unwrap();
        assert_eq!(fast, direct, "fast vs direct mismatch for {id:?}");
        if fast.display_none {
            hidden += 1;
            if fast.geom.offset_width != 0.0
                || fast.geom.offset_height != 0.0
                || fast.geom.offset_parent_node.is_some()
            {
                hidden_nonzero += 1;
            }
        } else {
            visible += 1;
            if fast.geom.offset_width == 0.0 && fast.geom.offset_height == 0.0 {
                visible_zero += 1;
            }
        }
    }
    assert!(visible > 700 && hidden >= 2);
    assert_eq!(visible_zero, 0);
    assert_eq!(hidden_nonzero, 0);

    // Batch API equals per-node results.
    let sample: Vec<NodeId> = elems.iter().copied().take(32).collect();
    let batch = stub_geometry_batch(&doc, &sample, (vw, vh), cfg.persona_seed);
    for (i, &id) in sample.iter().enumerate() {
        assert_eq!(
            batch[i],
            stub_geometry_for_node_fast(&doc, id, (vw, vh), cfg.persona_seed)
        );
    }

    // Persona seed / viewport determinism and parity with the W409A API.
    for seed in [0u64, 1, 0x2a, 0xdead_beef] {
        let c = StubGeometryConfig {
            viewport_width: 1280.0,
            viewport_height: 720.0,
            persona_seed: seed,
        };
        for &id in sample.iter().take(12) {
            let a = stub_geometry_for_node_fast(&doc, id, (1280.0, 720.0), seed).unwrap();
            let b = stub_geometry_for_node(&doc, id, &c).unwrap();
            let c2 = stub_geometry_for_node(&doc, id, &c).unwrap();
            assert_eq!(a, b);
            assert_eq!(b, c2);
            assert!(a.rect.x.is_finite() && a.rect.y.is_finite());
            assert_eq!(a.persona_seed, seed);
        }
    }
    let _ = vh;
}

#[test]
fn w415a_cache_invalidates_on_style_hidden_and_structural_mutations() {
    let mut doc = dom::parse_html(HTML);
    let cfg = StubGeometryConfig::default();
    let mut cache = StubGeometryCache::new();
    let pos = node(&doc, "pos");
    let wrap = node(&doc, "wrap");
    let child = node(&doc, "child");
    let hidden_child = node(&doc, "hidden-child");

    let g0 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert_eq!((g0.rect.width, g0.rect.height), (100.0, 20.0));
    assert_eq!(g0.geom.offset_parent_node, Some(pos), "relative parent is offsetParent");

    // Style width/height mutation invalidates the node cache automatically.
    doc.node_mut(child).unwrap().set_attr("style", "width:300px;height:50px");
    let g1 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert_eq!((g1.rect.width, g1.rect.height), (300.0, 50.0));
    assert_eq!(g1, stub_geometry_for_node(&doc, child, &cfg).unwrap());

    // Ancestor display:none prunes the subtree; removing it restores the box.
    doc.node_mut(pos)
        .unwrap()
        .set_attr("style", "position:relative;width:400px;height:200px;display:none");
    let g2 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(g2.display_none);
    assert_eq!((g2.geom.offset_width, g2.geom.offset_height), (0.0, 0.0));
    assert_eq!(g2.geom.offset_parent_node, None);
    // Deep pre-existing hidden subtree too.
    let h0 = cache.geometry_for_node(&doc, hidden_child, &cfg).unwrap();
    assert!(h0.display_none);

    doc.node_mut(pos)
        .unwrap()
        .set_attr("style", "width:400px;height:200px"); // no position, visible
    let g3 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(!g3.display_none);
    assert_eq!((g3.rect.width, g3.rect.height), (300.0, 50.0));
    assert_eq!(
        g3.geom.offset_parent_node,
        doc.body(),
        "removing position:relative moves offsetParent back to body"
    );

    // hidden attribute mutation.
    doc.node_mut(child).unwrap().set_attr("hidden", "");
    let g4 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(g4.display_none);
    doc.node_mut(child).unwrap().remove_attr("hidden");
    let g5 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(!g5.display_none);
    assert_eq!(g5.rect.width, 300.0);

    // Structural mutation: detach -> zero box; reattach -> visible again.
    doc.remove_child(wrap, child).unwrap();
    let g6 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(g6.display_none, "detached element has no layout box");
    assert_eq!(g6.geom.offset_parent_node, None);
    doc.append_child(wrap, child).unwrap();
    let g7 = cache.geometry_for_node(&doc, child, &cfg).unwrap();
    assert!(!g7.display_none);
    assert_eq!(g7.rect.width, 300.0);

    // Explicit style-version bump and manual cache invalidation APIs.
    let v = doc.bump_style_version(child);
    assert!(v > 0);
    assert_eq!(cache.geometry_for_node(&doc, child, &cfg).unwrap(), g7);
    cache.invalidate_node(child);
    assert_eq!(cache.geometry_for_node(&doc, child, &cfg).unwrap(), g7);
    cache.bump_epoch();
    assert_eq!(cache.geometry_for_node(&doc, child, &cfg).unwrap(), g7);

    // The thread-local fast API sees the same mutations.
    doc.node_mut(child).unwrap().set_attr("style", "width:77px;height:11px");
    let fast = stub_geometry_for_node_fast(&doc, child, (1024.0, 768.0), 0).unwrap();
    assert_eq!((fast.rect.width, fast.rect.height), (77.0, 11.0));
}

#[test]
fn w415a_tree_adapter_cache_invalidates_and_matches_direct() {
    let mut doc = dom::parse_html(HTML);
    let cfg = StubGeometryConfig::default();
    let pos = node(&doc, "pos");
    let child = node(&doc, "child");
    let hidden_child = node(&doc, "hidden-child");

    let mut cache = StubGeometryCache::new();
    let tree1 = cache.box_tree(&doc, &cfg);
    assert!(cache.has_cached_tree());
    assert_eq!(tree1.boxes.len(), elements(&doc).len() + 1);

    let t_geom = layout::offset::offset_geometry_for_node(child, &tree1).unwrap();
    let d = stub_geometry_for_node(&doc, child, &cfg).unwrap();
    assert_eq!(t_geom.offset_width, d.geom.offset_width);
    assert_eq!(t_geom.offset_height, d.geom.offset_height);
    assert_eq!(t_geom.offset_parent_node, d.geom.offset_parent_node);

    let t_hidden = layout::offset::offset_geometry_for_node(hidden_child, &tree1).unwrap();
    assert_eq!(t_hidden.offset_width, 0.0);
    assert_eq!(t_hidden.offset_parent_node, None);

    // Style width mutation must invalidate the cached tree snapshot.
    doc.node_mut(child).unwrap().set_attr("style", "width:222px;height:33px");
    let tree2 = cache.box_tree(&doc, &cfg);
    let t2 = layout::offset::offset_geometry_for_node(child, &tree2).unwrap();
    assert_eq!((t2.offset_width, t2.offset_height), (222.0, 33.0));

    // Parent position mutation changes offsetParent in the rebuilt tree.
    doc.node_mut(pos)
        .unwrap()
        .set_attr("style", "width:400px;height:200px"); // drop position
    let tree3 = cache.box_tree(&doc, &cfg);
    let t3 = layout::offset::offset_geometry_for_node(child, &tree3).unwrap();
    assert_eq!(t3.offset_parent_node, doc.body());

    // Ancestor display:none zeroes the subtree in the tree adapter too.
    doc.node_mut(pos)
        .unwrap()
        .set_attr("style", "width:400px;height:200px;display:none");
    let tree4 = cache.box_tree(&doc, &cfg);
    let t4 = layout::offset::offset_geometry_for_node(child, &tree4).unwrap();
    assert_eq!((t4.offset_width, t4.offset_height), (0.0, 0.0));
    assert_eq!(t4.offset_parent_node, None);

    // Public adapter path (thread-local cache) matches after mutation.
    let tree5 = stub_box_tree_with_config(&doc, &cfg);
    let t5 = layout::offset::offset_geometry_for_node(child, &tree5).unwrap();
    assert_eq!((t5.offset_width, t5.offset_height), (0.0, 0.0));
}
