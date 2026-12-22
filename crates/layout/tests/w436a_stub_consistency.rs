//! W436A: layout-level consistency checks mirroring the W432A extraction
//! self-consistency probe for the layout-owned surfaces:
//! * `offsetWidth/Height == gBCR width/height` for every stub answer;
//! * off-screen honeypots honor negative `left`/`top` (and `right`/`bottom`);
//! * inline boxes size from collapsed text + persona font metrics;
//! * display:none / nested hidden / hidden input zero + null offsetParent,
//!   visibility:hidden keeps its box, explicit hidden flag (class-hidden after
//!   payload sheet fold) zeroes the box;
//! * viewport/root/body and tree-adapter parity, determinism.

use dom::document::Document;
use dom::node::NodeId;
use dom::CharacterData;
use layout::stub::{
    stub_box_tree_with_config, stub_geometry_batch, stub_geometry_for_node,
    stub_geometry_for_node_fast, StubGeometryCache, StubGeometryConfig,
};
use layout::{Display, Rect};

const FIXTURE: &str = r#"<!DOCTYPE html><html><body>
<style>.cls-hidden{display:none}</style>
<div id="visible-block" style="width:300px;height:120px">VISIBLE_BLOCK_TOKEN</div>
<span id="visible-inline">VISIBLE_INLINE_TOKEN</span>
<span id="hidden-inline" style="display:none">HIDDEN_INLINE_TOKEN</span>
<div id="hidden-parent" style="display:none"><span id="hidden-child">CHILD_TOKEN</span></div>
<div id="class-hidden" class="cls-hidden">CHILD_TOKEN</div>
<div id="class-hidden-child" class="cls-hidden"><span>CHILD_TOKEN</span></div>
<div id="override" class="cls-hidden" style="display:block">OVERRIDE_TOKEN</div>
<span id="vis-hidden" style="visibility:hidden">VISIBLE_HIDDEN_TOKEN</span>
<div id="honeypot" style="position:absolute;left:-9999px;top:-9999px;width:200px;height:40px">HONEY_TOKEN</div>
<div id="fixed" style="position:fixed;right:-20px;bottom:-10px;width:100px;height:50px">FIXED</div>
<input id="hidden-input" type="hidden">
<input id="text-input" type="text">
</body></html>"#;

fn node(doc: &Document, id: &str) -> NodeId {
    doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"))
}

fn cfg() -> StubGeometryConfig {
    StubGeometryConfig::default()
}

#[test]
fn w436a_offset_and_gbcr_agree_for_every_stub_answer() {
    let doc = dom::parse_html(FIXTURE);
    let c = cfg();
    for idx in 0..doc.arena.len() as u32 {
        let id = NodeId::new(idx);
        let Some(n) = doc.node(id) else { continue };
        if !n.is_element() {
            continue;
        }
        let g = stub_geometry_for_node(&doc, id, &c).expect("element geometry");
        assert!(g.rect.x.is_finite() && g.rect.y.is_finite());
        assert!(g.rect.width.is_finite() && g.rect.height.is_finite());
        assert!(g.geom.offset_left.is_finite() && g.geom.offset_top.is_finite());
        if g.display_none {
            assert_eq!(g.rect, Rect::default());
            assert_eq!(g.display, Display::None);
            assert_eq!(g.geom.offset_width, 0.0);
            assert_eq!(g.geom.offset_height, 0.0);
            assert_eq!(g.geom.client_width, 0.0);
            assert_eq!(g.geom.client_height, 0.0);
            assert_eq!(g.geom.scroll_width, 0.0);
            assert_eq!(g.geom.scroll_height, 0.0);
            assert_eq!(g.geom.offset_parent_node, None, "display:none offsetParent");
            assert_eq!(g.geom.offset_parent, None);
        } else {
            assert!(g.rect.width > 0.0 && g.rect.height > 0.0, "visible zero box");
            assert_eq!(g.geom.offset_width, g.rect.width, "offsetWidth == gBCR width");
            assert_eq!(g.geom.offset_height, g.rect.height, "offsetHeight == gBCR height");
            assert!(g.geom.scroll_width >= g.geom.offset_width);
            assert!(g.geom.scroll_height >= g.geom.offset_height);
        }
    }

    let visible = stub_geometry_for_node(&doc, node(&doc, "visible-block"), &c).unwrap();
    assert_eq!((visible.rect.width, visible.rect.height), (300.0, 120.0));
    assert_eq!(visible.geom.offset_width, 300.0);
    assert_eq!(visible.geom.offset_parent_node, doc.body());

    // Inline display:none: zero box + null offsetParent.
    let hi = stub_geometry_for_node(&doc, node(&doc, "hidden-inline"), &c).unwrap();
    assert!(hi.display_none);
    assert_eq!(hi.rect, Rect::default());
    assert_eq!(hi.geom.offset_parent_node, None);

    // Nested display:none ancestor zeroes descendants.
    let hc = stub_geometry_for_node(&doc, node(&doc, "hidden-child"), &c).unwrap();
    assert!(hc.display_none);
    assert_eq!(hc.rect, Rect::default());
    assert_eq!(hc.geom.offset_parent_node, None);

    // Hidden input is display:none, text input has a real box.
    let hin = stub_geometry_for_node(&doc, node(&doc, "hidden-input"), &c).unwrap();
    assert!(hin.display_none);
    assert_eq!(hin.geom.offset_width, 0.0);
    assert_eq!(hin.geom.offset_parent_node, None);
    let tin = stub_geometry_for_node(&doc, node(&doc, "text-input"), &c).unwrap();
    assert!(!tin.display_none && tin.rect.width > 0.0 && tin.rect.height > 0.0);
    assert_eq!(tin.geom.offset_width, tin.rect.width);

    // visibility:hidden keeps its box (offsetWidth == gBCR width).
    let vh = stub_geometry_for_node(&doc, node(&doc, "vis-hidden"), &c).unwrap();
    assert!(!vh.display_none && vh.visibility_hidden);
    assert!(vh.rect.width > 0.0 && vh.rect.height > 0.0);
    assert_eq!(vh.geom.offset_width, vh.rect.width);
    assert_eq!(vh.geom.offset_height, vh.rect.height);
}

#[test]
fn w436a_honeypot_negative_offsets_and_right_bottom() {
    let doc = dom::parse_html(FIXTURE);
    let c = cfg();
    let hp = stub_geometry_for_node(&doc, node(&doc, "honeypot"), &c).unwrap();
    assert!(!hp.display_none);
    assert_eq!(hp.rect.x, -9999.0);
    assert_eq!(hp.rect.y, -9999.0);
    assert_eq!(hp.rect.width, 200.0);
    assert_eq!(hp.rect.height, 40.0);
    // offset* is relative to the body offsetParent (body margin 8): the
    // viewport rect is negative and the offset is even further off-screen.
    assert_eq!(hp.geom.offset_parent_node, doc.body());
    assert_eq!(hp.geom.offset_left, -9999.0 - 8.0);
    assert_eq!(hp.geom.offset_top, -9999.0 - 8.0);
    assert_eq!(hp.geom.offset_width, hp.rect.width);
    assert_eq!(hp.geom.offset_height, hp.rect.height);

    // fixed: right/bottom negative offsets resolve against the viewport and
    // offsetParent is null (offset == viewport rect).
    let fx = stub_geometry_for_node(&doc, node(&doc, "fixed"), &c).unwrap();
    assert_eq!(fx.rect.x, 1024.0 - 100.0 + 20.0);
    assert_eq!(fx.rect.y, 768.0 - 50.0 + 10.0);
    assert_eq!(fx.geom.offset_parent_node, None);
    assert_eq!(fx.geom.offset_left, fx.rect.x);
    assert_eq!(fx.geom.offset_top, fx.rect.y);

    // Positive/percentage right/bottom, and left winning over right.
    let html = r#"<!DOCTYPE html><html><body>
    <div id="rb" style="position:absolute;right:10px;bottom:20px;width:100px;height:50px"></div>
    <div id="lr" style="position:absolute;left:30px;right:10px;top:5px;bottom:20px;width:100px;height:50px"></div>
    <div id="rel" style="position:relative;left:-50px;top:25px;width:80px;height:20px"></div>
    </body></html>"#;
    let d2 = dom::parse_html(html);
    let rb = stub_geometry_for_node(&d2, node(&d2, "rb"), &c).unwrap();
    assert_eq!(rb.rect.x, 1024.0 - 100.0 - 10.0);
    assert_eq!(rb.rect.y, 768.0 - 50.0 - 20.0);
    let lr = stub_geometry_for_node(&d2, node(&d2, "lr"), &c).unwrap();
    assert_eq!(lr.rect.x, 30.0, "left wins when both left/right are set");
    assert_eq!(lr.rect.y, 5.0, "top wins when both top/bottom are set");
    let rel = stub_geometry_for_node(&d2, node(&d2, "rel"), &c).unwrap();
    assert_eq!(rel.rect.x, -50.0);
    assert_eq!(rel.rect.y, 25.0);
    assert_eq!(rel.geom.offset_width, rel.rect.width);
    assert_eq!(rel.geom.offset_height, rel.rect.height);
}

#[test]
fn w436a_inline_sizes_follow_text_and_font_metrics() {
    let mut long = String::new();
    for _ in 0..300 {
        long.push('a');
    }
    let html = format!(
        r#"<!DOCTYPE html><html><body>
        <span id="empty"></span>
        <span id="s4">iiii</span>
        <span id="s10">iiiiiiiiii</span>
        <span id="lower">aaaaaaaaaa</span>
        <span id="upper">AAAAAAAAAA</span>
        <span id="wide">MMMMMMMMMM</span>
        <span id="long">{long}</span>
        </body></html>"#
    );
    let mut doc = dom::parse_html(&html);
    let c = cfg();
    let g = |id: &str| stub_geometry_for_node(&doc, node(&doc, id), &c).unwrap();

    let empty = g("empty");
    assert!(empty.rect.width > 0.0 && empty.rect.height == 18.0, "empty span fallback");
    let s4 = g("s4");
    let s10 = g("s10");
    assert_eq!(s4.rect.height, 18.0);
    assert_eq!(s10.rect.height, 18.0);
    assert!(s10.rect.width > s4.rect.width, "width grows with text length");
    // 4 narrow glyphs: 4*0.55*7.2..8.0 = 15.8..17.6; 10 narrow = 39.6..44.
    assert!(s4.rect.width >= 4.0 * 0.55 * 7.2 - 0.01 && s4.rect.width <= 4.0 * 0.55 * 8.0 + 0.01);
    assert!(s10.rect.width > 39.0 && s10.rect.width < 45.0);

    let lower = g("lower");
    let upper = g("upper");
    let wide = g("wide");
    assert!(upper.rect.width > lower.rect.width, "uppercase glyphs wider");
    assert!(wide.rect.width > lower.rect.width, "wide glyphs wider");
    // 10 lowercase = 10 * advance (7.2..8.0) => 72..80.
    assert!(lower.rect.width >= 72.0 - 0.01 && lower.rect.width <= 80.0 + 0.01);
    assert_eq!(lower.rect.height, 18.0);

    // Long text wraps at the body content width (1008) into 18px lines.
    let lg = g("long");
    assert!(lg.rect.width <= 1008.0 && lg.rect.width > 900.0);
    assert!(lg.rect.height >= 36.0 && lg.rect.height % 18.0 == 0.0);
    assert_eq!(lg.geom.offset_width, lg.rect.width);
    assert_eq!(lg.geom.offset_height, lg.rect.height);

    // Inline offsetWidth/Height == gBCR for every span.
    for id in ["empty", "s4", "s10", "lower", "upper", "wide", "long"] {
        let x = g(id);
        assert_eq!(x.geom.offset_width, x.rect.width, "offsetWidth {id}");
        assert_eq!(x.geom.offset_height, x.rect.height, "offsetHeight {id}");
        assert_eq!(x.geom.client_width, 0.0, "inline clientWidth {id}");
        assert_eq!(x.geom.client_height, 0.0, "inline clientHeight {id}");
    }

    // Determinism: repeated + reparse identical; persona seed changes the
    // advance while keeping plausible bounds and non-zero size.
    let doc2 = dom::parse_html(&html);
    for _ in 0..100 {
        assert_eq!(g("lower"), stub_geometry_for_node(&doc, node(&doc, "lower"), &c).unwrap());
    }
    assert_eq!(g("lower").rect, stub_geometry_for_node(&doc2, node(&doc2, "lower"), &c).unwrap().rect);
    let mut saw_seed_diff = false;
    for seed in 0u64..8 {
        let cs = StubGeometryConfig { persona_seed: seed, ..c };
        let ls = stub_geometry_for_node(&doc, node(&doc, "lower"), &cs).unwrap();
        assert!(ls.rect.width >= 72.0 - 0.01 && ls.rect.width <= 80.0 + 0.01);
        if ls.rect.width != lower.rect.width {
            saw_seed_diff = true;
        }
    }
    assert!(saw_seed_diff, "persona seed must perturb font advance");
    // Root/body stay persona-independent.
    let root0 = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &c).unwrap();
    let root1 = stub_geometry_for_node(
        &doc,
        doc.document_element().unwrap(),
        &StubGeometryConfig { persona_seed: 7, ..c },
    )
    .unwrap();
    assert_eq!(root0.rect, root1.rect);

    // Text mutation invalidates the per-node cache (fast API too).
    let lower_id = node(&doc, "lower");
    let before = stub_geometry_for_node_fast(&doc, lower_id, (1024.0, 768.0), 0).unwrap();
    let text_child = doc.children(lower_id).unwrap()[0];
    CharacterData::append_data(doc.node_mut(text_child).unwrap(), "aaaaaaaaaa");
    let after = stub_geometry_for_node_fast(&doc, lower_id, (1024.0, 768.0), 0).unwrap();
    assert!(after.rect.width > before.rect.width, "text append grows inline box");
}

#[test]
fn w436a_class_hidden_via_explicit_flag_and_nested_visibility() {
    let mut doc = dom::parse_html(FIXTURE);
    let c = cfg();
    let ch = node(&doc, "class-hidden");
    let chc = node(&doc, "class-hidden-child");
    let ov = node(&doc, "override");

    // Stub parses no stylesheets: class-hidden alone stays visible...
    let pre = stub_geometry_for_node(&doc, ch, &c).unwrap();
    assert!(!pre.display_none && pre.rect.width > 0.0);
    // ...and explicit inline override wins.
    let ovg = stub_geometry_for_node(&doc, ov, &c).unwrap();
    assert!(!ovg.display_none && ovg.rect.width > 0.0);

    // ...but when the visibility index folds the class rule into the payload
    // as an explicit inline `display:none`, the box becomes zero + null
    // offsetParent, and a class-hidden ancestor zeroes its child subtree.
    doc.node_mut(ch).unwrap().set_attr("style", "display:none");
    doc.node_mut(chc).unwrap().set_attr("style", "display:none");
    let post = stub_geometry_for_node(&doc, ch, &c).unwrap();
    assert!(post.display_none);
    assert_eq!(post.rect, Rect::default());
    assert_eq!(post.geom.offset_width, 0.0);
    assert_eq!(post.geom.offset_height, 0.0);
    assert_eq!(post.geom.offset_parent_node, None);
    let child_post = stub_geometry_for_node(&doc, chc, &c).unwrap();
    assert!(child_post.display_none);
    assert_eq!(child_post.geom.offset_parent_node, None);
    // The inline display:block override on #override keeps its box.
    let ov2 = stub_geometry_for_node(&doc, ov, &c).unwrap();
    assert!(!ov2.display_none && ov2.rect.width > 0.0);
}

#[test]
fn w436a_viewport_dpr_tree_parity_and_determinism() {
    let doc = dom::parse_html(FIXTURE);
    for (vw, vh) in [(1024.0, 768.0), (1280.0, 720.0), (390.0, 844.0), (1920.0, 1080.0)] {
        let c = StubGeometryConfig::default().with_viewport(vw, vh);
        let root = stub_geometry_for_node(&doc, doc.document_element().unwrap(), &c).unwrap();
        assert_eq!(root.rect.x, 0.0);
        assert_eq!(root.rect.y, 0.0);
        assert_eq!(root.rect.width, vw);
        assert!(root.rect.height >= vh);
        assert_eq!(root.geom.client_width, vw);
        assert_eq!(root.geom.client_height, vh);
        let body = stub_geometry_for_node(&doc, doc.body().unwrap(), &c).unwrap();
        assert_eq!(body.rect.x, 8.0);
        assert_eq!(body.rect.y, 8.0);
        assert_eq!(body.rect.width, vw - 16.0);
        assert_eq!(body.geom.offset_parent_node, None);
        // DPR is a JS-surface concern; layout rects stay in CSS px and are
        // identical for any DPR because config carries only CSS viewport.
        assert_eq!(stub_geometry_for_node(&doc, doc.body().unwrap(), &c).unwrap(), body);

        // Tree adapter parity for every element (offset + gBCR).
        let tree = stub_box_tree_with_config(&doc, &c);
        for idx in 0..doc.arena.len() as u32 {
            let id = NodeId::new(idx);
            let Some(n) = doc.node(id) else { continue };
            if !n.is_element() {
                continue;
            }
            let direct = stub_geometry_for_node(&doc, id, &c).unwrap();
            let geom = layout::offset::offset_geometry_for_node(id, &tree).unwrap();
            let rect = layout::offset::bounding_client_rect_for_node(id, &tree).unwrap();
            assert_eq!(rect, direct.rect);
            assert_eq!(geom.offset_width, direct.geom.offset_width);
            assert_eq!(geom.offset_height, direct.geom.offset_height);
            assert_eq!(geom.offset_left, direct.geom.offset_left);
            assert_eq!(geom.offset_top, direct.geom.offset_top);
            assert_eq!(geom.offset_parent_node, direct.geom.offset_parent_node);
        }
    }

    // Explicit cache, batch and fast APIs agree and are deterministic.
    let c = cfg();
    let (vw, vh) = c.effective_viewport();
    let ids: Vec<NodeId> = ["visible-block", "visible-inline", "honeypot", "class-hidden", "vis-hidden"]
        .iter()
        .map(|id| node(&doc, id))
        .collect();
    let mut cache = StubGeometryCache::new();
    let batch = stub_geometry_batch(&doc, &ids, (vw, vh), c.persona_seed);
    for (i, &id) in ids.iter().enumerate() {
        let a = cache.geometry_for_node(&doc, id, &c).unwrap();
        let b = stub_geometry_for_node(&doc, id, &c).unwrap();
        let f = stub_geometry_for_node_fast(&doc, id, (vw, vh), c.persona_seed).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, f);
        assert_eq!(batch[i], Some(a));
        // repeated probes bit-identical
        for _ in 0..200 {
            assert_eq!(stub_geometry_for_node_fast(&doc, id, (vw, vh), c.persona_seed).unwrap(), a);
        }
    }
    // Reparsed fixture gives identical geometry.
    let doc2 = dom::parse_html(FIXTURE);
    for &id in &ids {
        let a = stub_geometry_for_node(&doc, id, &c).unwrap();
        let b = stub_geometry_for_node(&doc2, node(&doc2, &doc.node(id).unwrap().id().unwrap_or("")), &c);
        if let Some(b) = b {
            assert_eq!(a.rect, b.rect);
        }
    }
}
