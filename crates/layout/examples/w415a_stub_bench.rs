//! W415A: stub geometry O(1)/lazy path benchmark.
//! Usage: w415a_stub_bench <html-path> [probes=10000]
use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_with_config, stub_geometry_batch, stub_geometry_for_node,
    stub_geometry_for_node_fast, StubGeometryCache, StubGeometryConfig,
};
use std::time::Instant;

fn collect_elements(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId::new)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html_path = args.get(1).expect("html path");
    let probes: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let html = std::fs::read_to_string(html_path).expect("html");
    let doc = dom::parse_html(&html);
    let elems = collect_elements(&doc);
    let cfg = StubGeometryConfig::default();
    let (vw, vh) = cfg.effective_viewport();
    let seed = cfg.persona_seed;

    // Warm probe sample (visible elements).
    let sample: Vec<NodeId> = elems
        .iter()
        .copied()
        .filter(|&id| {
            stub_geometry_for_node(&doc, id, &cfg)
                .map_or(false, |g| !g.display_none)
        })
        .take(64)
        .collect();

    // ---- first-call latency (fresh cache, cold node) -----------------------
    let mut cold = StubGeometryCache::new();
    let t = Instant::now();
    let g0 = cold.geometry_for_node(&doc, sample[0], &cfg).unwrap();
    let first_call_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let g0b = cold.geometry_for_node(&doc, sample[0], &cfg).unwrap();
    let second_call_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(g0, g0b);

    // ---- W409A direct API (thread cache) -----------------------------------
    let first: Vec<_> = sample
        .iter()
        .map(|&id| stub_geometry_for_node(&doc, id, &cfg).unwrap())
        .collect();
    let t = Instant::now();
    let mut checksum = 0u64;
    let mut ok = true;
    for i in 0..probes {
        let idx = i % sample.len();
        let g = stub_geometry_for_node(&doc, sample[idx], &cfg).unwrap();
        if g != first[idx] {
            ok = false;
        }
        checksum = checksum.wrapping_add(g.geom.offset_width.to_bits() as u64);
        checksum = checksum.wrapping_add(g.rect.x.to_bits() as u64);
    }
    let direct_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    // ---- explicit cache first-call over all visible sample nodes -----------
    let mut cache = StubGeometryCache::new();
    let t = Instant::now();
    for &id in &sample {
        let _ = cache.geometry_for_node(&doc, id, &cfg).unwrap();
    }
    let first_all_ms = t.elapsed().as_secs_f64() * 1e3;

    // ---- fast single-node API ----------------------------------------------
    let t = Instant::now();
    for i in 0..probes {
        let idx = i % sample.len();
        let g = stub_geometry_for_node_fast(&doc, sample[idx], (vw, vh), seed).unwrap();
        if g != first[idx] {
            ok = false;
        }
    }
    let fast_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    // ---- batch API (100 batches of 100) ------------------------------------
    let batch_nodes: Vec<NodeId> = (0..100).map(|i| sample[i % sample.len()]).collect();
    let batches = (probes / batch_nodes.len()).max(1);
    let t = Instant::now();
    for _ in 0..batches {
        let out = stub_geometry_batch(&doc, &batch_nodes, (vw, vh), seed);
        assert_eq!(out.len(), batch_nodes.len());
    }
    let batch_total_nodes = batches * batch_nodes.len();
    let batch_ms = t.elapsed().as_secs_f64() * 1e3 / batch_total_nodes as f64;

    // ---- tree adapter: single cold build, single warm build, build+query ---
    let mut tcache = StubGeometryCache::new();
    let t = Instant::now();
    let cold_tree = tcache.box_tree(&doc, &cfg);
    let tree_cold_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(cold_tree.boxes.len(), elems.len() + 1);
    let t = Instant::now();
    let warm_tree = tcache.box_tree(&doc, &cfg);
    let tree_warm_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(warm_tree.boxes.len(), elems.len() + 1);

    // Through the public adapter (thread-local cache) — warm after first call.
    let _ = stub_box_tree_with_config(&doc, &cfg);
    let build_n = probes.min(1000);
    let t = Instant::now();
    let target = sample[0];
    for _ in 0..build_n {
        let tree = stub_box_tree_with_config(&doc, &cfg);
        let _ = layout::offset::offset_geometry_for_node(target, &tree);
        let _ = layout::offset::bounding_client_rect_for_node(target, &tree);
    }
    let tree_adapter_ms = t.elapsed().as_secs_f64() * 1e3 / build_n as f64;

    // Query-only on a prebuilt stub tree.
    let t = Instant::now();
    for _ in 0..probes {
        let _ = layout::offset::offset_geometry_for_node(target, &warm_tree);
        let _ = layout::offset::bounding_client_rect_for_node(target, &warm_tree);
    }
    let tree_query_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    // Materialization floor: push N synthetic LayoutBoxes (no DOM access).
    let n_boxes = elems.len() + 1;
    let t = Instant::now();
    let floor_n = 1000;
    let mut floor_sum = 0usize;
    for _ in 0..floor_n {
        let mut boxes: Vec<layout::LayoutBox> = Vec::with_capacity(n_boxes);
        boxes.push(layout::LayoutBox {
            node: None,
            rect: layout::Rect::default(),
            display: layout::Display::Block,
            parent: None,
            children: smallvec::SmallVec::new(),
            meta: layout::BoxMeta::default(),
        });
        for i in 1..n_boxes {
            boxes.push(layout::LayoutBox {
                node: Some(NodeId::new(i as u32)),
                rect: layout::Rect::default(),
                display: layout::Display::Block,
                parent: Some((i - 1) as u32),
                children: smallvec::SmallVec::new(),
                meta: layout::BoxMeta::default(),
            });
        }
        floor_sum += boxes.len();
    }
    let floor_ms = t.elapsed().as_secs_f64() * 1e3 / floor_n as f64;
    assert_eq!(floor_sum % n_boxes, 0);

    // Fingerprint + tree clone floor.
    fn doc_fp(doc: &Document) -> u64 {
        let a = &doc.arena;
        let mut h = 0xcbf29ce484222325u64;
        let n = a.len();
        for i in 0..n {
            h = (h ^ a.node_type_array[i] as u64).wrapping_mul(0x100000001b3);
            h = (h ^ a.parent_index_array[i] as u64).wrapping_mul(0x100000001b3);
            h = (h ^ a.child_index_array[i] as u64).wrapping_mul(0x100000001b3);
            h = (h ^ a.flags_array[i] as u64).wrapping_mul(0x100000001b3);
            h = (h ^ a.style_version_array[i] as u64).wrapping_mul(0x100000001b3);
            if a.node_type_array[i] == dom::NodeType::Element {
                if let Some(el) = a.element_array[a.archetype_slot_array[i] as usize]
                    .data
                    .as_element()
                {
                    for b in el.tag_name.as_bytes() {
                        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
                    }
                    for at in el.attrs.iter() {
                        for b in at.name.as_bytes() {
                            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
                        }
                        for b in at.value.as_bytes() {
                            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
                        }
                    }
                }
            }
        }
        h
    }
    let t = Instant::now();
    let mut fp_sum = 0u64;
    for _ in 0..1000 {
        fp_sum ^= doc_fp(&doc);
    }
    let fp_ms = t.elapsed().as_secs_f64() * 1e3 / 1000.0;
    assert_ne!(fp_sum, u64::MAX);
    let t = Instant::now();
    let mut clone_sum = 0usize;
    for _ in 0..1000 {
        let b = warm_tree.boxes.clone();
        clone_sum += b.len();
    }
    let clone_ms = t.elapsed().as_secs_f64() * 1e3 / 1000.0;
    assert_eq!(clone_sum % (elems.len() + 1), 0);

    // Determinism across an independent reparse + persona seeds.
    let doc2 = dom::parse_html(&html);
    let mut reparse_ok = true;
    for &id in &sample {
        let a = stub_geometry_for_node(&doc, id, &cfg).unwrap();
        let b = stub_geometry_for_node(&doc2, id, &cfg).unwrap();
        if a != b {
            reparse_ok = false;
        }
    }
    let seed_cfg = StubGeometryConfig { persona_seed: 0x2a, ..cfg };
    let seed_ok = elems.iter().all(|&id| {
        stub_geometry_for_node(&doc, id, &seed_cfg)
            .map_or(true, |g| g.rect.width.is_finite() && g.rect.x.is_finite())
    });

    // Probe shape on the whole doc (both direct API and fast API).
    let mut visible = 0usize;
    let mut hidden = 0usize;
    let mut visible_zero = 0usize;
    let mut hidden_nonzero = 0usize;
    for &id in &elems {
        let g = stub_geometry_for_node_fast(&doc, id, (vw, vh), seed).unwrap();
        if g.display_none {
            hidden += 1;
            if g.geom.offset_width != 0.0 || g.geom.offset_height != 0.0 || g.geom.offset_parent_node.is_some() {
                hidden_nonzero += 1;
            }
        } else {
            visible += 1;
            if g.geom.offset_width == 0.0 && g.geom.offset_height == 0.0 {
                visible_zero += 1;
            }
        }
    }

    println!(
        "HN_DOC nodes={} elems={} boxes_stub={} sample={} checksum={}",
        doc.arena.len(),
        elems.len(),
        stub_box_tree_with_config(&doc, &cfg).boxes.len(),
        sample.len(),
        checksum
    );
    println!(
        "PROBE_SHAPE visible={} display_none={} visible_zero={} hidden_nonzero={}",
        visible, hidden, visible_zero, hidden_nonzero
    );
    println!(
        "DETERMINISM reparse_identical={} repeated_{}={} seed_finite={}",
        reparse_ok, probes, ok, seed_ok
    );
    println!("FIRST_CALL cold_ms={:.6} repeat_ms={:.6} cold_sample_all_ms={:.4}", first_call_ms, second_call_ms, first_all_ms);
    println!("STUB_DIRECT per_probe_ms={:.6}", direct_ms);
    println!("STUB_FAST per_probe_ms={:.6}", fast_ms);
    println!("STUB_BATCH per_node_ms={:.6}", batch_ms);
    println!("STUB_TREE_COLD build_ms={:.4}", tree_cold_ms);
    println!("STUB_TREE_WARM build_ms={:.4}", tree_warm_ms);
    println!("STUB_TREE_ADAPTER per_probe_ms={:.6} (n={})", tree_adapter_ms, build_n);
    println!("STUB_TREE_QUERY per_probe_ms={:.6}", tree_query_ms);
    println!(
        "FLOOR materialize_ms={:.4} boxes={} size_layoutbox={} size_nodeentry_hint={}",
        floor_ms,
        n_boxes,
        std::mem::size_of::<layout::LayoutBox>(),
        std::mem::size_of::<layout::stub::StubGeometry>()
    );
    println!("FLOOR2 doc_fingerprint_ms={:.5} tree_boxes_clone_ms={:.5}", fp_ms, clone_ms);
}
