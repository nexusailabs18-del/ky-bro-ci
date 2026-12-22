//! W403A regression tests: flex/grid formatting contexts through the
//! viewport path (`layout_with_viewport`, the entry point used by the geometry
//! bridge) and parity with `layout()`.

use layout::{BoxTree, LayoutCache, QueryKind};
use layout::Rect;

fn build(html: &str, css_text: &str) -> (dom::document::Document, Vec<css::ComputedStyle>) {
    let doc = dom::parse_html(html);
    let sheet = css::StyleSheet::parse(css_text).unwrap();
    let styles = css::compute_document_styles(&doc, &[sheet]);
    (doc, styles)
}

fn rect(tree: &BoxTree, doc: &dom::document::Document, id: &str) -> Rect {
    let node = doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"));
    tree.get_bounding_rect(node).unwrap_or_else(|| panic!("no box for #{id}"))
}

fn assert_near(actual: Rect, x: f32, y: f32, w: f32, h: f32, what: &str) {
    let tol = 0.5;
    assert!(
        (actual.x - x).abs() <= tol
            && (actual.y - y).abs() <= tol
            && (actual.width - w).abs() <= tol
            && (actual.height - h).abs() <= tol,
        "{what}: got ({:.2},{:.2} {:.2}x{:.2}), want ({x:.2},{y:.2} {w:.2}x{h:.2})",
        actual.x,
        actual.y,
        actual.width,
        actual.height
    );
}

fn assert_parity(a: &BoxTree, b: &BoxTree, doc: &dom::document::Document, ids: &[&str], what: &str) {
    for id in ids {
        let ra = rect(a, doc, id);
        let rb = rect(b, doc, id);
        let d = (ra.x - rb.x)
            .abs()
            .max((ra.y - rb.y).abs())
            .max((ra.width - rb.width).abs())
            .max((ra.height - rb.height).abs());
        assert!(d <= 0.5, "{what} #{id}: layout() vs layout_with_viewport() differ by {d}");
    }
}

const FLEX_HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="row"><div id="a"></div><div id="b"></div><div id="d"></div></div>
<div id="col"><div id="c1"></div><div id="c2"></div></div>
</body></html>"#;

const FLEX_CSS: &str = r#"
body{margin:0;font-size:16px;line-height:16px}
#row{display:flex;flex-direction:row;width:300px;padding:10px;gap:10px;height:100px}
#a{width:50%;height:20px}
#b{width:25%;height:30px}
#d{flex:1 1 0;height:40px}
#col{display:flex;flex-direction:column;width:200px;padding:5px;gap:8px;height:100px}
#c1{height:20px}
#c2{height:40px}
"#;

#[test]
fn w403a_flex_row_column_viewport_geometry() {
    let (doc, styles) = build(FLEX_HTML, FLEX_CSS);
    let vp = layout::layout_with_viewport(&doc, &styles, 1280.0, 720.0);
    let full = layout::layout(&doc, &styles, 1280.0);

    // Row: content 300px, padding 10, gap 10.
    // 50% = 150, 25% = 75, flex:1 1 0 fills 300-150-75-20 = 55.
    assert_near(rect(&vp, &doc, "row"), 0.0, 0.0, 320.0, 120.0, "flex row");
    assert_near(rect(&vp, &doc, "a"), 10.0, 10.0, 150.0, 20.0, "flex a");
    assert_near(rect(&vp, &doc, "b"), 170.0, 10.0, 75.0, 30.0, "flex b");
    assert_near(rect(&vp, &doc, "d"), 255.0, 10.0, 55.0, 40.0, "flex d");

    // Column: width 200 + padding 5 (stretch), heights 20/40 with gap 8.
    assert_near(rect(&vp, &doc, "col"), 0.0, 120.0, 210.0, 110.0, "flex col");
    assert_near(rect(&vp, &doc, "c1"), 5.0, 125.0, 200.0, 20.0, "flex c1");
    assert_near(rect(&vp, &doc, "c2"), 5.0, 153.0, 200.0, 40.0, "flex c2");

    assert_parity(&full, &vp, &doc, &["row", "a", "b", "d", "col", "c1", "c2"], "flex");
}

const GRID_HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="g"><div id="i1"></div><div id="i2"></div><div id="i3"></div><div id="i4"></div><div id="i5"></div><div id="i6"></div></div>
<div id="g2"><div id="x"></div><div id="y"></div><div id="z"></div></div>
<div id="g3"><div id="j1"></div><div id="j2"></div><div id="j3"></div><div id="j4"></div></div>
</body></html>"#;

const GRID_CSS: &str = r#"
body{margin:0;font-size:16px;line-height:16px}
#g{display:grid;width:320px;padding:5px;grid-template-columns:repeat(3,1fr);grid-template-rows:50px auto;gap:10px}
#i1,#i2,#i3,#i4,#i5,#i6{height:20px}
#g2{display:grid;width:300px;grid-template-columns:100px minmax(50px,1fr) auto;gap:10px}
#x{width:30px;height:30px}
#y{width:20px;height:30px}
#z{width:40px;height:30px}
#g3{display:grid;width:330px;grid-template-columns:repeat(auto-fill,minmax(100px,1fr));gap:10px;padding:5px}
#j1,#j2,#j3,#j4{height:10px}
"#;

#[test]
fn w403a_grid_fr_auto_repeat_minmax_viewport_geometry() {
    let (doc, styles) = build(GRID_HTML, GRID_CSS);
    let vp = layout::layout_with_viewport(&doc, &styles, 1280.0, 720.0);
    let full = layout::layout(&doc, &styles, 1280.0);

    // repeat(3, 1fr): content 320, gaps 20 -> 100 each. Rows 50 + gap 10 + auto 20.
    assert_near(rect(&vp, &doc, "g"), 0.0, 0.0, 330.0, 90.0, "grid g");
    assert_near(rect(&vp, &doc, "i1"), 5.0, 5.0, 100.0, 20.0, "grid i1");
    assert_near(rect(&vp, &doc, "i2"), 115.0, 5.0, 100.0, 20.0, "grid i2");
    assert_near(rect(&vp, &doc, "i3"), 225.0, 5.0, 100.0, 20.0, "grid i3");
    assert_near(rect(&vp, &doc, "i4"), 5.0, 65.0, 100.0, 20.0, "grid i4");

    // 100px, minmax(50px,1fr), auto(40px from #z); gaps 20; leftover 90 -> 140.
    assert_near(rect(&vp, &doc, "g2"), 0.0, 90.0, 300.0, 30.0, "grid g2");
    assert_near(rect(&vp, &doc, "x"), 0.0, 90.0, 30.0, 30.0, "grid x");
    assert_near(rect(&vp, &doc, "y"), 110.0, 90.0, 20.0, 30.0, "grid y");
    assert_near(rect(&vp, &doc, "z"), 260.0, 90.0, 40.0, 30.0, "grid z");

    // repeat(auto-fill, minmax(100px,1fr)) in 330px -> 3 tracks of 310/3.
    assert_near(rect(&vp, &doc, "g3"), 0.0, 120.0, 340.0, 40.0, "grid g3");
    assert_near(rect(&vp, &doc, "j1"), 5.0, 125.0, 310.0 / 3.0, 10.0, "grid j1");
    assert_near(rect(&vp, &doc, "j2"), 5.0 + 310.0 / 3.0 + 10.0, 125.0, 310.0 / 3.0, 10.0, "grid j2");
    assert_near(rect(&vp, &doc, "j4"), 5.0, 145.0, 310.0 / 3.0, 10.0, "grid j4");

    assert_parity(
        &full,
        &vp,
        &doc,
        &["g", "i1", "i2", "i3", "i4", "i5", "i6", "g2", "x", "y", "z", "g3", "j1", "j2", "j3", "j4"],
        "grid",
    );
}

#[test]
fn w403a_layout_cache_keeps_flex_geometry_and_epoch_semantics() {
    let (doc, styles) = build(FLEX_HTML, FLEX_CSS);
    let mut cache = LayoutCache::new();
    let tree = cache
        .query(QueryKind::Geometry, &doc, &styles, 1280.0, 720.0, 11)
        .expect("geometry runs layout");
    assert_near(rect(tree, &doc, "a"), 10.0, 10.0, 150.0, 20.0, "cached flex a");
    assert_eq!(cache.layout_epoch(), 1);
    assert!(cache.is_clean());

    // Same epoch + viewport: no recompute, same geometry.
    let d_rect = rect(
        cache
            .query(QueryKind::Geometry, &doc, &styles, 1280.0, 720.0, 11)
            .unwrap(),
        &doc,
        "d",
    );
    assert_eq!(cache.layout_epoch(), 1);
    assert_near(d_rect, 255.0, 10.0, 55.0, 40.0, "cached flex d");

    // New epoch recomputes and bumps the generation.
    let b_rect = rect(
        cache
            .query(QueryKind::Geometry, &doc, &styles, 1280.0, 720.0, 12)
            .unwrap(),
        &doc,
        "b",
    );
    assert_eq!(cache.layout_epoch(), 2);
    assert_near(b_rect, 170.0, 10.0, 75.0, 30.0, "recomputed flex b");
}
