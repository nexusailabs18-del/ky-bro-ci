//! W409A: HN geometry cost — scrape stub vs exact layout.
//! Usage: w409a_stub_bench <html-path> <css-path> [probes=10000]
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_with_config, stub_geometry_for_node, StubGeometryConfig,
};
use std::time::Instant;

fn collect_visible(doc: &dom::document::Document, cfg: &StubGeometryConfig) -> Vec<NodeId> {
    let mut out = Vec::new();
    for idx in 0..doc.arena.len() as u32 {
        let id = NodeId::new(idx);
        let Some(n) = doc.node(id) else { continue };
        if !n.is_element() {
            continue;
        }
        if let Some(g) = stub_geometry_for_node(doc, id, cfg) {
            if !g.display_none {
                out.push(id);
            }
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html_path = args.get(1).expect("html path");
    let css_path = args.get(2).expect("css path");
    let probes: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let html = std::fs::read_to_string(html_path).expect("html");
    let css_text = std::fs::read_to_string(css_path).unwrap_or_default();

    let doc = dom::parse_html(&html);
    let sheet = css::StyleSheet::parse(&css_text).unwrap();
    let cfg = StubGeometryConfig::default();
    let (vw, vh) = cfg.effective_viewport();

    let elems: usize = (0..doc.arena.len() as u32)
        .filter(|&i| {
            doc.node(NodeId::new(i)).is_some_and(|n| n.is_element())
        })
        .count();

    // Sample of visible elements for O(1) direct probes.
    let sample = collect_visible(&doc, &cfg);
    assert!(!sample.is_empty(), "no visible elements");
    let sample: Vec<NodeId> = sample.into_iter().take(64).collect();

    // Bot-probe shape on the whole document.
    let mut visible_count = 0usize;
    let mut display_none_count = 0usize;
    let mut visible_zero = 0usize;
    let mut hidden_nonzero = 0usize;
    for idx in 0..doc.arena.len() as u32 {
        let id = NodeId::new(idx);
        let Some(n) = doc.node(id) else { continue };
        if !n.is_element() {
            continue;
        }
        if let Some(g) = stub_geometry_for_node(&doc, id, &cfg) {
            if g.display_none {
                display_none_count += 1;
                if g.geom.offset_width != 0.0 || g.geom.offset_height != 0.0 {
                    hidden_nonzero += 1;
                }
            } else {
                visible_count += 1;
                if g.display_none || (g.geom.offset_width == 0.0 && g.geom.offset_height == 0.0) {
                    visible_zero += 1;
                }
            }
        }
    }

    // Determinism across an independent reparse.
    let doc2 = dom::parse_html(&html);
    let mut determinism_ok = true;
    for &id in &sample {
        let a = stub_geometry_for_node(&doc, id, &cfg).unwrap();
        let b = stub_geometry_for_node(&doc2, id, &cfg).unwrap();
        if a != b {
            determinism_ok = false;
        }
    }

    // --- Stub direct O(1) probes (measured over `probes`) -------------------
    let first: Vec<_> = sample
        .iter()
        .map(|&id| stub_geometry_for_node(&doc, id, &cfg).unwrap())
        .collect();
    let t = Instant::now();
    let mut checksum = 0u64;
    let mut repeated_ok = true;
    for i in 0..probes {
        let idx = i % sample.len();
        let g = stub_geometry_for_node(&doc, sample[idx], &cfg).unwrap();
        if g != first[idx] {
            repeated_ok = false;
        }
        checksum = checksum.wrapping_add(g.geom.offset_width.to_bits() as u64);
        checksum = checksum.wrapping_add(g.rect.x.to_bits() as u64);
    }
    let stub_direct_s = t.elapsed().as_secs_f64();
    let stub_direct_ms = stub_direct_s * 1e3 / probes as f64;

    // --- Exact cached-tree geometry query only ------------------------------
    let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let exact_tree = layout::layout_with_viewport(&doc, &styles, vw, vh);
    let target = sample[0];
    let t = Instant::now();
    for _ in 0..probes {
        let _ = layout::offset::offset_geometry_for_node(target, &exact_tree);
        let _ = layout::offset::bounding_client_rect_for_node(target, &exact_tree);
    }
    let exact_query_ms = t.elapsed().as_secs_f64() * 1e3 / probes as f64;

    // --- Stub BoxTree build + query (compat adapter path) -------------------
    let build_n = probes.min(1000);
    let t = Instant::now();
    for _ in 0..build_n {
        let tree = stub_box_tree_with_config(&doc, &cfg);
        let _ = layout::offset::offset_geometry_for_node(target, &tree);
        let _ = layout::offset::bounding_client_rect_for_node(target, &tree);
    }
    let stub_tree_build_query_ms = t.elapsed().as_secs_f64() * 1e3 / build_n as f64;

    // --- Exact full bridge-style path: cascade + layout + offset ------------
    let t = Instant::now();
    for _ in 0..probes {
        let s = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let tr = layout::layout_with_viewport(&doc, &s, vw, vh);
        let _ = layout::offset::offset_geometry_for_node(target, &tr);
        let _ = layout::offset::bounding_client_rect_for_node(target, &tr);
    }
    let exact_full_s = t.elapsed().as_secs_f64();
    let exact_full_ms = exact_full_s * 1e3 / probes as f64;

    println!(
        "HN_DOC nodes={} elems={} boxes_exact={} boxes_stub={} css_rules={}",
        doc.arena.len(),
        elems,
        exact_tree.boxes.len(),
        stub_box_tree_with_config(&doc, &cfg).boxes.len(),
        sheet.rules.len()
    );
    println!(
        "BOT_PROBE visible={} display_none={} visible_zero={} hidden_nonzero={} sample={} checksum={}",
        visible_count,
        display_none_count,
        visible_zero,
        hidden_nonzero,
        sample.len(),
        checksum
    );
    println!(
        "DETERMINISM reparse_identical={} repeated_{}={}",
        determinism_ok, probes, repeated_ok
    );
    println!("PROBES {}", probes);
    println!(
        "STUB_DIRECT per_probe_ms={:.6} total_ms={:.3}",
        stub_direct_ms,
        stub_direct_s * 1e3
    );
    println!("EXACT_CACHED_QUERY per_probe_ms={:.6}", exact_query_ms);
    println!(
        "STUB_TREE_BUILD_QUERY per_probe_ms={:.6} (n={})",
        stub_tree_build_query_ms, build_n
    );
    println!(
        "EXACT_FULL_BRIDGE per_probe_ms={:.6} total_ms={:.1}",
        exact_full_ms,
        exact_full_s * 1e3
    );
    println!(
        "SPEEDUP stub_vs_exact_full={:.0}x",
        if stub_direct_ms > 0.0 { exact_full_ms / stub_direct_ms } else { 0.0 }
    );
}
