//! W409A: scrape-mode stub geometry determinism, bot-probe shape, gate.
//!
//! Run with `-- --test-threads=1` (env gate tests mutate the process env).

use dom::document::Document;
use dom::node::NodeId;
use layout::stub::{
    stub_box_tree_with_config, stub_geometry_for_node, stub_mode_active, LayoutMode,
    StubGeometryConfig,
};
use layout::{Display, Rect};
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="visible" style="width:200px;height:40px">hello</div>
<div id="hidden" style="display: none">secret</div>
<div id="hidden-parent" style="display:none"><span id="hidden-child">x</span></div>
<span id="vis-hidden" style="visibility:hidden">ghost</span>
<span id="inline">inline text</span>
<img id="pic" width="120" height="80">
<input id="text" type="text">
<input id="hinput" type="hidden">
<div id="block" style="width:50%;height:100px"></div>
<div id="cssbox">css</div>
</body></html>"#;

fn node(doc: &Document, id: &str) -> NodeId {
    doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"))
}

fn cfg() -> StubGeometryConfig {
    StubGeometryConfig::default()
}

#[test]
fn w409a_stub_probe_shape_visible_vs_display_none() {
    let doc = dom::parse_html(HTML);
    let c = cfg();
    let body = doc.body().unwrap();

    let root = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &c).unwrap();
    assert_eq!(root.rect, Rect { x: 0.0, y: 0.0, width: 1024.0, height: root.rect.height });
    assert!(root.rect.height >= 768.0, "root height {} < viewport", root.rect.height);
    assert_eq!(root.geom.offset_parent_node, None);
    assert_eq!(root.geom.client_width, 1024.0);
    assert_eq!(root.geom.client_height, 768.0);

    let body_g = stub_geometry_for_node(&doc, body, &c).unwrap();
    assert_eq!(body_g.rect.x, 8.0);
    assert_eq!(body_g.rect.y, 8.0);
    assert_eq!(body_g.rect.width, 1008.0);
    assert_eq!(body_g.geom.offset_parent_node, None);

    let visible = stub_geometry_for_node(&doc, node(&doc, "visible"), &c).unwrap();
    assert!(!visible.display_none);
    assert_eq!(visible.rect.width, 200.0);
    assert_eq!(visible.rect.height, 40.0);
    assert_eq!(visible.geom.offset_width, 200.0);
    assert_eq!(visible.geom.offset_height, 40.0);
    assert!(visible.geom.offset_width > 0.0 && visible.geom.offset_height > 0.0);
    assert_eq!(visible.geom.offset_parent_node, Some(body));
    assert_eq!(visible.geom.offset_left, 0.0);

    let hidden = stub_geometry_for_node(&doc, node(&doc, "hidden"), &c).unwrap();
    assert!(hidden.display_none);
    assert_eq!(hidden.display, Display::None);
    assert_eq!(hidden.rect, Rect::default());
    assert_eq!(hidden.geom.offset_width, 0.0);
    assert_eq!(hidden.geom.offset_height, 0.0);
    assert_eq!(hidden.geom.offset_parent, None);
    assert_eq!(hidden.geom.offset_parent_node, None);

    let hidden_child = stub_geometry_for_node(&doc, node(&doc, "hidden-child"), &c).unwrap();
    assert!(hidden_child.display_none, "display:none ancestor removes child box");
    assert_eq!(hidden_child.geom.offset_width, 0.0);
    assert_eq!(hidden_child.geom.offset_parent_node, None);

    let vh = stub_geometry_for_node(&doc, node(&doc, "vis-hidden"), &c).unwrap();
    assert!(!vh.display_none);
    assert!(vh.visibility_hidden);
    assert!(vh.rect.width > 0.0 && vh.rect.height > 0.0);
    assert!(vh.geom.offset_width > 0.0, "visibility:hidden keeps its box");

    let inline = stub_geometry_for_node(&doc, node(&doc, "inline"), &c).unwrap();
    assert_eq!(inline.display, Display::Inline);
    assert!(inline.rect.width > 0.0);
    assert_eq!(inline.rect.height, 18.0);
    // CSSOM View: clientWidth/Height are zero for plain inline boxes.
    assert_eq!(inline.geom.client_width, 0.0);
    assert_eq!(inline.geom.client_height, 0.0);

    let pic = stub_geometry_for_node(&doc, node(&doc, "pic"), &c).unwrap();
    assert_eq!(pic.rect.width, 120.0);
    assert_eq!(pic.rect.height, 80.0);

    let hinput = stub_geometry_for_node(&doc, node(&doc, "hinput"), &c).unwrap();
    assert!(hinput.display_none);
    assert_eq!(hinput.geom.offset_width, 0.0);

    let block = stub_geometry_for_node(&doc, node(&doc, "block"), &c).unwrap();
    assert_eq!(block.rect.width, 504.0, "50% of body content width 1008");
    assert_eq!(block.rect.height, 100.0);

    // Every visible element is non-zero and internally consistent.
    for idx in 0..doc.arena.len() as u32 {
        let id = NodeId::new(idx);
        let Some(n) = doc.node(id) else { continue };
        if !n.is_element() {
            continue;
        }
        let Some(g) = stub_geometry_for_node(&doc, id, &c) else { continue };
        assert!(g.rect.x.is_finite() && g.rect.y.is_finite());
        assert!(g.rect.width.is_finite() && g.rect.height.is_finite());
        assert!(g.geom.offset_left.is_finite() && g.geom.offset_top.is_finite());
        if g.display_none {
            assert_eq!(g.rect, Rect::default());
            assert_eq!(g.geom.offset_width, 0.0);
        } else {
            assert!(g.rect.width > 0.0 && g.rect.height > 0.0, "visible box zero");
            assert_eq!(g.geom.offset_width, g.rect.width);
            assert_eq!(g.geom.offset_height, g.rect.height);
            assert!(g.geom.scroll_width >= g.geom.offset_width);
            assert!(g.geom.scroll_height >= g.geom.offset_height);
        }
    }
}

#[test]
fn w409a_determinism_repeated_and_reparsed() {
    let doc1 = dom::parse_html(HTML);
    let doc2 = dom::parse_html(HTML);
    let c = cfg();
    let ids = [
        "visible", "hidden", "vis-hidden", "inline", "pic", "text", "hinput", "block", "cssbox",
    ];

    for id in ids {
        let first = stub_geometry_for_node(&doc1, node(&doc1, id), &c).unwrap();
        // Repeated calls are bit-identical.
        for _ in 0..1000 {
            let again = stub_geometry_for_node(&doc1, node(&doc1, id), &c).unwrap();
            assert_eq!(first, again, "unstable repeated geometry for #{id}");
        }
        // Independently parsed identical document gives identical rects.
        let other = stub_geometry_for_node(&doc2, node(&doc2, id), &c).unwrap();
        assert_eq!(first.rect, other.rect, "reparse drift for #{id}");
        assert_eq!(first.geom.offset_width, other.geom.offset_width);
        assert_eq!(first.geom.offset_left, other.geom.offset_left);
        assert_eq!(first.geom.offset_top, other.geom.offset_top);
        assert_eq!(first.geom.offset_parent_node.is_some(), other.geom.offset_parent_node.is_some());
    }

    // Persona seed changes perturbed geometry but keeps invariants.
    let doc = dom::parse_html(HTML);
    let a = StubGeometryConfig { persona_seed: 1, ..cfg() };
    let b = StubGeometryConfig { persona_seed: 2, ..cfg() };
    let ra = stub_geometry_for_node(&doc, node(&doc, "inline"), &a).unwrap();
    let rb = stub_geometry_for_node(&doc, node(&doc, "inline"), &b).unwrap();
    assert_ne!((ra.rect.x, ra.rect.width), (rb.rect.x, rb.rect.width));
    assert_eq!(ra.viewport_width, 1024.0);
    assert_eq!(rb.viewport_width, 1024.0);
    // Root/body geometry is persona-independent.
    let root_a = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &a).unwrap();
    let root_b = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &b).unwrap();
    assert_eq!(root_a.rect, root_b.rect);
}

#[test]
fn w409a_viewport_is_configurable_and_defaults_1024x768() {
    let doc = dom::parse_html(HTML);
    let c = StubGeometryConfig::default().with_viewport(1280.0, 720.0);
    let root = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &c).unwrap();
    assert_eq!(root.rect.width, 1280.0);
    assert!(root.rect.height >= 720.0);
    assert_eq!(root.geom.client_height, 720.0);
    let block = stub_geometry_for_node(&doc, node(&doc, "block"), &c).unwrap();
    // body content width = 1280 - 16 = 1264; 50% = 632.
    assert_eq!(block.rect.width, 632.0);

    let fallback = StubGeometryConfig::default().with_viewport(0.0, f32::NAN);
    assert_eq!(fallback.effective_viewport(), (1024.0, 768.0));
}

#[test]
fn w409a_stub_box_tree_matches_direct_api() {
    let doc = dom::parse_html(HTML);
    let c = cfg();
    let tree = stub_box_tree_with_config(&doc, &c);
    for id in ["visible", "hidden", "vis-hidden", "inline", "pic", "block"] {
        let nid = node(&doc, id);
        let direct = stub_geometry_for_node(&doc, nid, &c).unwrap();
        let geom = layout::offset::offset_geometry_for_node(nid, &tree).expect("stub box");
        let rect = layout::offset::bounding_client_rect_for_node(nid, &tree).expect("stub rect");
        assert_eq!(rect, direct.rect, "tree rect mismatch for #{id}");
        assert_eq!(geom.offset_width, direct.geom.offset_width, "offsetWidth #{id}");
        assert_eq!(geom.offset_height, direct.geom.offset_height, "offsetHeight #{id}");
        assert_eq!(geom.offset_left, direct.geom.offset_left, "offsetLeft #{id}");
        assert_eq!(geom.offset_top, direct.geom.offset_top, "offsetTop #{id}");
        assert_eq!(geom.offset_parent_node, direct.geom.offset_parent_node, "offsetParent #{id}");
    }
}

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let old = std::env::var(key).ok();
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

/// W561A: layout mode is a cold OnceLock snapshot; tests switch modes via the
/// atomic override instead of mutating process env on the hot path.
struct ModeGuard {
    old: Option<LayoutMode>,
}

impl ModeGuard {
    fn set(mode: Option<LayoutMode>) -> Self {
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

#[test]
fn w409a_env_gate_off_is_exact_on_is_stub() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let doc = dom::parse_html(HTML);
    let sheet = css::StyleSheet::parse("#cssbox { width: 123px; height: 45px; }").unwrap();
    let styles = css::compute_document_styles(&doc, &[sheet]);
    let cssbox = node(&doc, "cssbox");
    let hidden = node(&doc, "hidden");

    // Cold env gate parser (uncached) still recognizes on/off values.
    {
        let _g = EnvGuard::set(layout::stub::ENV_STUB_GEOMETRY, None);
        assert_eq!(LayoutMode::from_env_uncached(), LayoutMode::FullCompat);
    }
    {
        let _g = EnvGuard::set(layout::stub::ENV_STUB_GEOMETRY, Some("1"));
        assert_eq!(LayoutMode::from_env_uncached(), LayoutMode::StubGeometry);
    }

    // Default: exact full_compat path unchanged.
    {
        let _m = ModeGuard::set(Some(LayoutMode::FullCompat));
        assert!(!stub_mode_active());
        assert_eq!(LayoutMode::from_env(), LayoutMode::FullCompat);
        let tree = layout::layout_with_viewport(&doc, &styles, 1024.0, 768.0);
        let exact = layout::offset::bounding_client_rect_for_node(cssbox, &tree).unwrap();
        assert_eq!((exact.width, exact.height), (123.0, 45.0));
    }

    // Gate on: no CSS cascade/layout; stub answers instead.
    {
        let _m = ModeGuard::set(Some(LayoutMode::StubGeometry));
        assert!(stub_mode_active());
        assert_eq!(LayoutMode::from_env(), LayoutMode::StubGeometry);
        // Pass empty styles: stub mode must not need the cascade result.
        let tree = layout::layout_with_viewport(&doc, &[], 1024.0, 768.0);
        let stub = layout::offset::bounding_client_rect_for_node(cssbox, &tree).unwrap();
        assert_eq!(stub.width, 1008.0, "block stub width, not CSS 123px");
        assert!(stub.height > 0.0 && stub.height != 45.0, "stub height ignores CSS 45px");
        let hg = layout::offset::offset_geometry_for_node(hidden, &tree).unwrap();
        assert_eq!(hg.offset_width, 0.0);
        assert_eq!(hg.offset_parent, None);
    }

    // Removing the gate restores exact layout.
    {
        let _m = ModeGuard::set(Some(LayoutMode::FullCompat));
        let tree = layout::layout_with_viewport(&doc, &styles, 1024.0, 768.0);
        let exact = layout::offset::bounding_client_rect_for_node(cssbox, &tree).unwrap();
        assert_eq!((exact.width, exact.height), (123.0, 45.0));
    }
}

#[test]
fn w409a_env_viewport_and_seed_override() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let doc = dom::parse_html(HTML);
    let _g1 = EnvGuard::set(layout::stub::ENV_VIEWPORT_WIDTH, Some("1280"));
    let _g2 = EnvGuard::set(layout::stub::ENV_VIEWPORT_HEIGHT, Some("720"));
    let _g3 = EnvGuard::set(layout::stub::ENV_PERSONA_SEED, Some("0x2a"));
    // W561A: viewport/seed env is cold config, parsed explicitly here.
    let c = StubGeometryConfig::from_env_uncached();
    assert_eq!(c.effective_viewport(), (1280.0, 720.0));
    assert_eq!(c.persona_seed, 42);
    let root = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &c).unwrap();
    assert_eq!(root.rect.width, 1280.0);
    assert_eq!(root.geom.client_height, 720.0);
}

#[test]
fn w409a_ten_thousand_probes_stable() {
    let doc = dom::parse_html(HTML);
    let c = cfg();
    let ids: Vec<NodeId> = ["visible", "inline", "pic", "block", "hidden"]
        .iter()
        .map(|id| node(&doc, id))
        .collect();
    let first: Vec<_> = ids.iter().map(|&id| stub_geometry_for_node(&doc, id, &c).unwrap()).collect();
    let mut checksum = 0u64;
    for i in 0..10_000u32 {
        let idx = (i as usize) % ids.len();
        let g = stub_geometry_for_node(&doc, ids[idx], &c).unwrap();
        assert_eq!(g, first[idx]);
        checksum = checksum.wrapping_add(g.geom.offset_width.to_bits() as u64);
        checksum = checksum.wrapping_add(g.geom.offset_height.to_bits() as u64);
    }
    assert_ne!(checksum, 0);
}
