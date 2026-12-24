//! KYVELIX-W768A: real `@container` geometry from layout.
//!
//! The css crate decides *which* container an element queries (nearest
//! eligible ancestor, `container-name`, no self-matching); these tests pin the
//! layout side: the measured content box it reports, size containment for
//! `container-type: size`, and the two-pass `layout_with_container_queries`
//! entry point that makes full-compat `@container` rules evaluate against real
//! sizes.

use css::{ComputedStyle, StyleSheet};
use dom::document::Document;
use dom::parse_html;
use layout::{layout_with_container_queries, layout_with_viewport};

fn color(styles: &[ComputedStyle], doc: &Document, sel: &str) -> Option<String> {
    let n = doc.query_selector_all(sel).unwrap()[0];
    styles[n.as_u32() as usize].get("color").map(str::to_string)
}

fn styles_and_doc(html: &str, css: &str) -> (Document, Vec<ComputedStyle>, layout::BoxTree) {
    let doc = parse_html(html);
    let sheet = StyleSheet::parse(css).unwrap();
    let (styles, tree) = layout_with_container_queries(&doc, std::slice::from_ref(&sheet), 1280.0, 720.0);
    (doc, styles, tree)
}

#[test]
fn w768a_thresholds_cross_300_600_900() {
    let css = ".card { container-type: inline-size; }\
               @container (min-width: 300px) { .a { color: rgb(1, 0, 0) } }\
               @container (min-width: 600px) { .b { color: rgb(2, 0, 0) } }\
               @container (min-width: 900px) { .c { color: rgb(3, 0, 0) } }";
    let html = "<body><div class='card'><span class='a'>a</span><span class='b'>b</span>\
                <span class='c'>c</span></div></body>";
    for (width, want) in [
        (200.0_f32, [None, None, None]),
        (400.0, [Some("rgb(1, 0, 0)"), None, None]),
        (700.0, [Some("rgb(1, 0, 0)"), Some("rgb(2, 0, 0)"), None]),
        (
            1000.0,
            [
                Some("rgb(1, 0, 0)"),
                Some("rgb(2, 0, 0)"),
                Some("rgb(3, 0, 0)"),
            ],
        ),
    ] {
        let sheet = StyleSheet::parse(&format!(".card {{ width: {width}px }} {css}")).unwrap();
        let doc = parse_html(html);
        let (styles, _tree) =
            layout_with_container_queries(&doc, std::slice::from_ref(&sheet), 1280.0, 720.0);
        for (cls, want) in ["a", "b", "c"].iter().zip(want) {
            assert_eq!(
                color(&styles, &doc, &format!(".{cls}")),
                want.map(str::to_string),
                "width {width} -> .{cls}"
            );
        }
    }
}

#[test]
fn w768a_nested_containers_use_nearest() {
    // Outer 800px, inner 350px: the nearest container (inner) decides, so a
    // 500px query fails even though the outer container is wide enough.
    let (doc, styles, _tree) = styles_and_doc(
        "<body><div class='outer'><div class='inner'><span class='t'>t</span></div></div></body>",
        ".outer { container-type: inline-size; width: 800px }\
         .inner { container-type: inline-size; width: 350px }\
         @container (min-width: 500px) { .t { color: rgb(9, 0, 0) } }\
         @container (min-width: 300px) { .t { background-color: rgb(0, 9, 0) } }",
    );
    assert_eq!(color(&styles, &doc, ".t").as_deref(), None, "500px vs inner 350px");
    let t = doc.query_selector_all(".t").unwrap()[0];
    assert_eq!(
        styles[t.as_u32() as usize].get("background-color"),
        Some("rgb(0, 9, 0)"),
        "300px vs inner 350px"
    );
}

#[test]
fn w768a_named_container_matching() {
    let (doc, styles, _tree) = styles_and_doc(
        "<body><div class='card'><span class='a'>a</span><span class='b'>b</span></div></body>",
        ".card { container-type: inline-size; container-name: card; width: 400px }\
         @container card (min-width: 300px) { .a { color: rgb(4, 0, 0) } }\
         @container other (min-width: 300px) { .b { color: rgb(5, 0, 0) } }",
    );
    assert_eq!(color(&styles, &doc, ".a").as_deref(), Some("rgb(4, 0, 0)"));
    assert_eq!(color(&styles, &doc, ".b").as_deref(), None, "no container named other");
}

#[test]
fn w768a_inline_size_vs_size_block_axis() {
    // A block-axis query is unknown on an `inline-size` container and answered
    // by a `size` container.
    let html = "<body><div class='s'><span class='x'>x</span></div>\
                <div class='i'><span class='y'>y</span></div></body>";
    let css = ".s { container-type: size; width: 500px; height: 400px }\
               .i { container-type: inline-size; width: 500px; height: 400px }\
               @container (min-height: 300px) { .x { color: rgb(6, 0, 0) } .y { color: rgb(7, 0, 0) } }";
    let (doc, styles, _tree) = styles_and_doc(html, css);
    assert_eq!(color(&styles, &doc, ".x").as_deref(), Some("rgb(6, 0, 0)"), "size container");
    assert_eq!(color(&styles, &doc, ".y").as_deref(), None, "inline-size container");
}

#[test]
fn w768a_size_containment_pre_content_block_size() {
    // `container-type: size` with auto height is sized as if it had no
    // contents: height 0, children overflow, and a max-height query matches.
    let (doc, styles, tree) = styles_and_doc(
        "<body><div class='s'><p class='p'>some long content here</p></div></body>",
        ".s { container-type: size; width: 500px }\
         @container (max-height: 1px) { .p { color: rgb(8, 0, 0) } }",
    );
    let s = doc.query_selector_all(".s").unwrap()[0];
    assert_eq!(tree.get_bounding_rect(s).map(|r| r.height), Some(0.0));
    assert_eq!(color(&styles, &doc, ".p").as_deref(), Some("rgb(8, 0, 0)"));
    // Declared height is the pre-content size and is used as-is.
    let (doc2, styles2, tree2) = styles_and_doc(
        "<body><div class='s'><p class='p'>text</p></div></body>",
        ".s { container-type: size; width: 500px; height: 250px }\
         @container (min-height: 200px) { .p { color: rgb(1, 1, 0) } }",
    );
    let s2 = doc2.query_selector_all(".s").unwrap()[0];
    assert_eq!(tree2.get_bounding_rect(s2).map(|r| r.height), Some(250.0));
    assert_eq!(color(&styles2, &doc2, ".p").as_deref(), Some("rgb(1, 1, 0)"));
}

#[test]
fn w768a_no_self_matching_and_no_container() {
    // The element that establishes the container never answers its own query,
    // and an element with no container ancestor never matches.
    let (doc, styles, _tree) = styles_and_doc(
        "<body><div class='self'>s</div><span class='orphan'>o</span></body>",
        ".self { container-type: inline-size; width: 200px }\
         @container (min-width: 100px) { .self { color: rgb(2, 2, 2) } .orphan { color: rgb(3, 3, 3) } }",
    );
    assert_eq!(color(&styles, &doc, ".self").as_deref(), None, "no self-matching");
    assert_eq!(color(&styles, &doc, ".orphan").as_deref(), None, "no container ancestor");
}

#[test]
fn w768a_extraction_stub_is_persona_derived_and_stable() {
    // Extraction lane: no provider ⇒ persona-viewport stub, evaluated for every
    // element, identical across repeated worlds.
    let doc = parse_html("<body><span class='x'>x</span><span class='y'>y</span></body>");
    let sheet = StyleSheet::parse(
        "@container (min-width: 500px) { .x { color: rgb(0, 0, 5) } }\
         @container (min-width: 700px) { .y { color: rgb(0, 0, 7) } }",
    )
    .unwrap();

    css::set_container_stub_viewport(600.0, 400.0);
    assert_eq!(css::container_stub_viewport(), (600.0, 400.0));
    let a = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let b = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    assert_eq!(color(&a, &doc, ".x").as_deref(), Some("rgb(0, 0, 5)"), "600 >= 500");
    assert_eq!(color(&a, &doc, ".y").as_deref(), None, "600 < 700");
    assert_eq!(color(&a, &doc, ".x"), color(&b, &doc, ".x"), "stable");

    // A different persona viewport changes the answer deterministically.
    css::set_container_stub_viewport(900.0, 400.0);
    let c = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    assert_eq!(color(&c, &doc, ".y").as_deref(), Some("rgb(0, 0, 7)"), "900 >= 700");
}

#[test]
fn w771a_orientation_and_aspect_ratio_queries() {
    // A `size` container reports both axes, so `orientation` and the
    // `aspect-ratio` range form are answered from the measured content box.
    let (doc, styles, _tree) = styles_and_doc(
        "<body><div class='land'><span class='a'>a</span></div>\
                <div class='port'><span class='b'>b</span></div></body>",
        ".land { container-type: size; width: 600px; height: 300px }\
         .port { container-type: size; width: 300px; height: 600px }\
         @container (orientation: landscape) { .a { color: rgb(11, 0, 0) } }\
         @container (orientation: portrait) { .b { color: rgb(12, 0, 0) } }\
         @container (aspect-ratio > 1/1) { .a { background-color: rgb(0, 11, 0) } }",
    );
    assert_eq!(color(&styles, &doc, ".a").as_deref(), Some("rgb(11, 0, 0)"), "600x300 landscape");
    assert_eq!(color(&styles, &doc, ".b").as_deref(), Some("rgb(12, 0, 0)"), "300x600 portrait");
    let a = doc.query_selector_all(".a").unwrap()[0];
    assert_eq!(
        styles[a.as_u32() as usize].get("background-color"),
        Some("rgb(0, 11, 0)"),
        "aspect-ratio 2/1 > 1/1"
    );
}

#[test]
fn w771a_stub_viewport_is_per_tab() {
    // W537A gives every tab its own persona viewport; the extraction-lane stub
    // container proxy must follow the tab that published it, never whichever
    // tab published last (W771A thread-local).
    css::set_container_stub_viewport(600.0, 400.0);
    assert_eq!(css::container_stub_viewport(), (600.0, 400.0));
    let other = std::thread::spawn(|| {
        css::set_container_stub_viewport(1600.0, 900.0);
        css::container_stub_viewport()
    })
    .join()
    .unwrap();
    assert_eq!(other, (1600.0, 900.0), "second tab sees its own viewport");
    assert_eq!(
        css::container_stub_viewport(),
        (600.0, 400.0),
        "first tab's stub is untouched"
    );
}

#[test]
fn w768a_no_container_rules_single_pass_geometry_unchanged() {
    // A page without container queries keeps the exact pre-W768A geometry.
    let doc = parse_html("<body><div class='a'>hi</div></body>");
    let sheet = StyleSheet::parse(".a { width: 120px; height: 40px }").unwrap();
    let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
    let tree = layout_with_viewport(&doc, &styles, 1280.0, 720.0);
    let (s2, t2) = layout_with_container_queries(&doc, std::slice::from_ref(&sheet), 1280.0, 720.0);
    let a = doc.query_selector_all(".a").unwrap()[0];
    assert_eq!(tree.get_bounding_rect(a), t2.get_bounding_rect(a));
    assert_eq!(
        styles[a.as_u32() as usize].get("width"),
        s2[a.as_u32() as usize].get("width")
    );
    assert!(!css::has_container_rules(std::slice::from_ref(&sheet)));
}
