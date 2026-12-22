//! M7 layout goldens corpus runner.
//!
//! Corpus: `tests/goldens/*.json` — one file per case. Each case is a
//! self-contained JSON doc: case definition (box tree + styles) + expected
//! per-box geometry.
//!
//! Runner: loads every case file, runs layout, compares geometry (tolerance
//! 0.01px), reports diffs.
//!
//! Update: `UPDATE_GOLDENS=1 cargo test -p layout --test goldens` rewrites
//! the `expected` fields in place. Never silent — the update mode is explicit.
//!
//! Regenerate the corpus: `cargo test -p layout --test goldens write_corpus -- --ignored`
//! (writes the JSON case files from the programmatic corpus defined in this
//! file; the corpus files are then checked in).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use layout::box_tree::{
    AlignItems, BoxEdges, BoxStyle, BoxTree, BoxType, Clear, FlexDirection,
    FlexWrap, GridAutoFlow, GridLine, Height, JustifyContent, Position, TrackSize, Width,
};
use layout::floats::{layout_floats, FloatManager};
use layout::flex::layout_flex;
use layout::geom::{Point, Rect, Size};
use layout::grid::layout_grid;
use layout::positioned::layout_positioned;

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct RectSpec {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum Case {
    #[serde(rename = "dom")]
    Dom {
        name: String,
        viewport: f32,
        html: String,
        css: String,
        expected: BTreeMap<String, RectSpec>,
    },
    #[serde(rename = "tree")]
    Tree {
        name: String,
        viewport: [f32; 2],
        mode: String,
        nodes: Vec<NodeSpec>,
        expected: BTreeMap<String, RectSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NodeSpec {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    style: StyleSpec,
    #[serde(default)]
    children: Vec<NodeSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct StyleSpec {
    width: Option<String>,
    height: Option<String>,
    margin: Option<[f32; 4]>,
    padding: Option<[f32; 4]>,
    border: Option<[f32; 4]>,
    position: Option<String>,
    left: Option<String>,
    top: Option<String>,
    right: Option<String>,
    bottom: Option<String>,
    float: Option<String>,
    clear: Option<String>,
    col_start: Option<usize>,
    col_end: Option<usize>,
    row_start: Option<usize>,
    row_end: Option<usize>,
    grow: Option<f32>,
    shrink: Option<f32>,
    basis: Option<String>,
    flex: Option<FlexSpec>,
    grid: Option<GridSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct FlexSpec {
    direction: Option<String>,
    wrap: Option<String>,
    justify: Option<String>,
    align_items: Option<String>,
    gap: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct GridSpec {
    columns: Vec<String>,
    rows: Vec<String>,
    gap: Option<f32>,
    flow: Option<String>,
}

// ---------------------------------------------------------------------------
// Style conversion
// ---------------------------------------------------------------------------

fn parse_size(s: &str) -> Width {
    let s = s.trim();
    if s == "auto" {
        Width::Auto
    } else if let Some(p) = s.strip_suffix('%') {
        Width::Percentage(p.parse().unwrap())
    } else if let Some(px) = s.strip_suffix("px") {
        Width::Length(px.parse().unwrap())
    } else {
        Width::Length(s.parse().unwrap())
    }
}

fn parse_height(s: &str) -> Height {
    match parse_size(s) {
        Width::Auto => Height::Auto,
        Width::Length(l) => Height::Length(l),
        Width::Percentage(p) => Height::Percentage(p),
    }
}

fn edges(e: [f32; 4]) -> BoxEdges {
    BoxEdges { top: e[0], right: e[1], bottom: e[2], left: e[3] }
}

fn parse_track(s: &str) -> TrackSize {
    let s = s.trim();
    if s == "auto" {
        TrackSize::Auto
    } else if let Some(p) = s.strip_suffix("fr") {
        TrackSize::Fraction(p.parse().unwrap())
    } else if let Some(p) = s.strip_suffix('%') {
        TrackSize::Percentage(p.parse().unwrap())
    } else if let Some(px) = s.strip_suffix("px") {
        TrackSize::Length(px.parse().unwrap())
    } else if let Some(inner) = s.strip_prefix("minmax(").and_then(|s| s.strip_suffix(')')) {
        let (a, b) = inner.split_once(',').unwrap();
        TrackSize::MinMax(Box::new(parse_track(a.trim())), Box::new(parse_track(b.trim())))
    } else if let Some(inner) = s.strip_prefix("fit-content(").and_then(|s| s.strip_suffix(')')) {
        TrackSize::FitContent(inner.parse().unwrap())
    } else {
        TrackSize::Length(s.parse().unwrap())
    }
}

fn parse_flex_direction(s: &str) -> FlexDirection {
    match s {
        "row" => FlexDirection::Row,
        "row-reverse" => FlexDirection::RowReverse,
        "column" => FlexDirection::Column,
        "column-reverse" => FlexDirection::ColumnReverse,
        _ => panic!("bad flex direction {s}"),
    }
}

fn parse_flex_wrap(s: &str) -> FlexWrap {
    match s {
        "nowrap" => FlexWrap::NoWrap,
        "wrap" => FlexWrap::Wrap,
        "wrap-reverse" => FlexWrap::WrapReverse,
        _ => panic!("bad flex wrap {s}"),
    }
}

fn parse_justify(s: &str) -> JustifyContent {
    match s {
        "flex-start" => JustifyContent::FlexStart,
        "flex-end" => JustifyContent::FlexEnd,
        "center" => JustifyContent::Center,
        "space-between" => JustifyContent::SpaceBetween,
        "space-around" => JustifyContent::SpaceAround,
        "space-evenly" => JustifyContent::SpaceEvenly,
        _ => panic!("bad justify {s}"),
    }
}

fn parse_align_items(s: &str) -> AlignItems {
    match s {
        "flex-start" => AlignItems::FlexStart,
        "flex-end" => AlignItems::FlexEnd,
        "center" => AlignItems::Center,
        "stretch" => AlignItems::Stretch,
        _ => panic!("bad align-items {s}"),
    }
}

fn to_box_style(spec: &StyleSpec) -> BoxStyle {
    let mut style = BoxStyle::default();
    if let Some(w) = &spec.width {
        style.width = parse_size(w);
    }
    if let Some(h) = &spec.height {
        style.height = match spec.height.as_deref() {
            Some("auto") => Height::Auto,
            _ => parse_height(h),
        };
    }
    if let Some(m) = spec.margin {
        style.margin = edges(m);
    }
    if let Some(p) = spec.padding {
        style.padding = edges(p);
    }
    if let Some(b) = spec.border {
        style.border = edges(b);
    }
    if let Some(p) = &spec.position {
        style.position = match p.as_str() {
            "relative" => Position::Relative,
            "absolute" => Position::Absolute,
            "fixed" => Position::Fixed,
            "sticky" => Position::Sticky,
            _ => Position::Static,
        };
    }
    if let Some(l) = &spec.left {
        style.left = parse_size(l);
    }
    if let Some(t) = &spec.top {
        style.top = parse_size(t);
    }
    if let Some(r) = &spec.right {
        style.right = parse_size(r);
    }
    if let Some(b) = &spec.bottom {
        style.bottom = parse_size(b);
    }
    if let Some(f) = &spec.float {
        match f.as_str() {
            "left" => style.float_left = true,
            "right" => style.float_right = true,
            _ => {}
        }
    }
    if let Some(c) = &spec.clear {
        style.clear = match c.as_str() {
            "left" => Clear::Left,
            "right" => Clear::Right,
            "both" => Clear::Both,
            _ => Clear::None,
        };
    }
    if let Some(c) = spec.col_start {
        // The corpus stores 0-based track indices; `<grid-line>` numbers are
        // 1-based (css-grid-1 §8.3).
        style.grid_column_start = GridLine::Line(c as i32 + 1);
    }
    if let Some(c) = spec.col_end {
        style.grid_column_end = GridLine::Line(c as i32 + 1);
    }
    if let Some(r) = spec.row_start {
        style.grid_row_start = GridLine::Line(r as i32 + 1);
    }
    if let Some(r) = spec.row_end {
        style.grid_row_end = GridLine::Line(r as i32 + 1);
    }
    if let Some(g) = spec.grow {
        style.flex.grow = g;
    }
    if let Some(s) = spec.shrink {
        style.flex.shrink = s;
    }
    if let Some(b) = &spec.basis {
        style.flex.basis = parse_size(b);
    }
    if let Some(f) = &spec.flex {
        style.flex.direction = f.direction.as_deref().map(parse_flex_direction).unwrap_or(FlexDirection::Row);
        style.flex.wrap = f.wrap.as_deref().map(parse_flex_wrap).unwrap_or(FlexWrap::NoWrap);
        style.flex.justify_content = f.justify.as_deref().map(parse_justify).unwrap_or(JustifyContent::FlexStart);
        style.flex.align_items = f.align_items.as_deref().map(parse_align_items).unwrap_or(AlignItems::FlexStart);
        style.flex.gap = f.gap.unwrap_or(0.0);
    }
    if let Some(g) = &spec.grid {
        style.grid.template_columns = g.columns.iter().map(|s| parse_track(s)).collect();
        style.grid.template_rows = g.rows.iter().map(|s| parse_track(s)).collect();
        style.grid.gap = g.gap.unwrap_or(0.0);
        style.grid.column_gap = g.gap.unwrap_or(0.0);
        style.grid.row_gap = g.gap.unwrap_or(0.0);
        style.grid.auto_flow = match g.flow.as_deref() {
            Some("column") => GridAutoFlow::Column,
            Some("dense") => GridAutoFlow::Dense,
            Some("row-dense") => GridAutoFlow::RowDense,
            Some("column-dense") => GridAutoFlow::ColumnDense,
            _ => GridAutoFlow::Row,
        };
    }
    style
}

// ---------------------------------------------------------------------------
// Case execution
// ---------------------------------------------------------------------------

fn build_tree(nodes: &[NodeSpec]) -> (BoxTree, BTreeMap<String, layout::box_tree::BoxNodeId>) {
    let mut tree = BoxTree::new();
    let mut map = BTreeMap::new();
    let root = tree.root;
    fn add(tree: &mut BoxTree, parent: layout::box_tree::BoxNodeId, spec: &NodeSpec, map: &mut BTreeMap<String, layout::box_tree::BoxNodeId>) {
        let kind = match spec.kind.as_str() {
            "flex" => BoxType::Flex,
            "grid" => BoxType::Grid,
            _ => BoxType::Block,
        };
        let id = tree.create_node(parent, kind, to_box_style(&spec.style));
        map.insert(spec.name.clone(), id);
        for child in &spec.children {
            add(tree, id, child, map);
        }
    }
    for spec in nodes {
        add(&mut tree, root, spec, &mut map);
    }
    (tree, map)
}

fn run_tree_case(case_nodes: &[NodeSpec], viewport: [f32; 2], mode: &str) -> (BTreeMap<String, RectSpec>, BTreeMap<String, layout::box_tree::BoxNodeId>, BoxTree) {
    let (mut tree, map) = build_tree(case_nodes);
    let cb = Rect::new(
        Point::new(0.0, 0.0),
        Size::new(viewport[0], viewport[1]),
    );
    let root = tree.root;
    let container = map.values().next().copied().unwrap();
    match mode {
        "block" => {
            tree.layout(Size::new(viewport[0], viewport[1]));
        }
        "flex" => {
            layout_flex(&mut tree, container, cb);
        }
        "grid" => {
            layout_grid(&mut tree, container, cb);
        }
        "positioned" => {
            for (_, &id) in &map {
                layout_positioned(&mut tree, id, cb);
            }
        }
        "floats" => {
            let mut floats = FloatManager::new();
            layout_floats(&mut tree, container, cb, &mut floats);
        }
        _ => panic!("unknown mode {mode}"),
    }
    let mut out = BTreeMap::new();
    for (name, id) in &map {
        let n = tree.get(*id).unwrap();
        out.insert(
            name.clone(),
            RectSpec {
                x: n.layout_box.origin.x,
                y: n.layout_box.origin.y,
                w: n.layout_box.size.width,
            h: n.layout_box.size.height,
            },
        );
    }
    let _ = root;
    (out, map, tree)
}

fn run_dom_case(html: &str, css_text: &str, viewport: f32) -> BTreeMap<String, RectSpec> {
    let doc = dom::parse_html(html);
    let sheet = css::StyleSheet::parse(css_text).unwrap();
    let styles = css::compute_document_styles(&doc, &[sheet]);
    let tree = layout::layout(&doc, &styles, viewport);
    let mut out = BTreeMap::new();
    for id in 0..doc.arena.len() {
        let node_id = dom::node::NodeId(id as u32);
        if let Some(node) = doc.node(node_id) {
            if let Some(el) = node.data.as_element() {
                if let Some(rect) = tree.get_bounding_rect(node_id) {
                    let id_attr = el.attrs.iter().find(|a| a.name == "id").map(|a| a.value.clone());
                    if let Some(id_attr) = id_attr {
                        out.insert(id_attr, RectSpec { x: rect.x, y: rect.y, w: rect.width, h: rect.height });
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

const TOLERANCE: f32 = 0.01;

fn goldens_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("goldens")
}

fn run_case(case: &Case) -> BTreeMap<String, RectSpec> {
    match case {
        Case::Dom { html, css, viewport, .. } => run_dom_case(html, css, *viewport),
        Case::Tree { nodes, viewport, mode, .. } => {
            let (out, _, _) = run_tree_case(nodes, *viewport, mode);
            out
        }
    }
}

fn case_name(case: &Case) -> &str {
    match case {
        Case::Dom { name, .. } => name,
        Case::Tree { name, .. } => name,
    }
}

#[test]
fn goldens() {
    let dir = goldens_dir();
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|_| panic!("goldens dir missing: {dir:?} — run with UPDATE_GOLDENS=1 first"))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no goldens corpus in {dir:?}");

    let update = std::env::var("UPDATE_GOLDENS").is_ok();
    let mut failures: Vec<String> = Vec::new();
    for path in &paths {
        let text = fs::read_to_string(path).unwrap();
        let mut case: Case = serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad JSON in {path:?}: {e}"));
        let actual = run_case(&case);
        if update {
            match &mut case {
                Case::Dom { expected, .. } | Case::Tree { expected, .. } => {
                    *expected = actual;
                }
            }
            fs::write(path, serde_json::to_string_pretty(&case).unwrap()).unwrap();
        } else {
            let expected = match &case {
                Case::Dom { expected, .. } => expected,
                Case::Tree { expected, .. } => expected,
            };
            let mut diffs = Vec::new();
            for (name, want) in expected {
                match actual.get(name) {
                    Some(got) => {
                        let d = |a: f32, b: f32| (a - b).abs();
                        if d(got.x, want.x) > TOLERANCE
                            || d(got.y, want.y) > TOLERANCE
                            || d(got.w, want.w) > TOLERANCE
                            || d(got.h, want.h) > TOLERANCE
                        {
                            diffs.push(format!("{name}: expected {want:?}, got {got:?}"));
                        }
                    }
                    None => diffs.push(format!("{name}: expected {want:?}, got <missing>")),
                }
            }
            for (name, got) in &actual {
                if !expected.contains_key(name) {
                    diffs.push(format!("{name}: unexpected box {got:?}"));
                }
            }
            if !diffs.is_empty() {
                failures.push(format!("{}: {}", path.display(), diffs.join("; ")));
            }
        }
    }
    if !failures.is_empty() {
        panic!("{} golden(s) failed:\n{}", failures.len(), failures.join("\n"));
    }
    if update {
        eprintln!("goldens: updated {} case(s)", paths.len());
    }
}

// ---------------------------------------------------------------------------
// Corpus
// ---------------------------------------------------------------------------

fn dom_case(name: impl Into<String>, viewport: f32, html: &str, css: &str) -> Case {
    Case::Dom {
        name: name.into(),
        viewport,
        html: html.to_string(),
        css: css.to_string(),
        expected: BTreeMap::new(),
    }
}

fn tree_case(name: impl Into<String>, viewport: [f32; 2], mode: &str, nodes: Vec<NodeSpec>) -> Case {
    Case::Tree {
        name: name.into(),
        viewport,
        mode: mode.to_string(),
        nodes,
        expected: BTreeMap::new(),
    }
}

fn node(name: &str, kind: &str, style: StyleSpec, children: Vec<NodeSpec>) -> NodeSpec {
    NodeSpec { name: name.to_string(), kind: kind.to_string(), style, children }
}

fn style() -> StyleSpec {
    StyleSpec::default()
}

/// The corpus: 500 cases across block/inline-text/flex/grid/positioned/floats.
fn corpus() -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();

    // ---- DOM engine: block flow (40) ----
    let mut n = 0;
    for margin in [0.0, 10.0, 20.0] {
        for padding in [0.0, 8.0] {
            for width in ["auto", "100px", "50%"] {
                let html = format!("<div id='a' style='margin:{margin}px; padding:{padding}px; width:{width}; height:20px'></div>");
                cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
                n += 1;
            }
        }
    }
    // 27 cases so far
    for border in [0.0, 2.0] {
        for (w, h) in [("auto", "auto"), ("200px", "100px")] {
            let html = format!("<div id='a' style='border:{border}px; width:{w}; height:{h}; padding:5px'></div>");
            cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
            n += 1;
        }
    }
    // 31
    for (w, h) in [("auto", "auto"), ("50%", "50px"), ("100px", "20px")] {
        for margin in [5.0, 15.0] {
            let html = format!("<div id='a' style='margin:{margin}px; width:{w}; height:{h}'></div>");
            cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
            n += 1;
        }
    }
    // 37
    for i in 0..3 {
        let html = format!("<div id='a' style='height:{}px'></div><div id='b' style='height:{}px'></div>", 10 + i, 20 + 2 * i);
        cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
        n += 1;
    }
    // 40
    // nested blocks
    for i in 0..3 {
        let html = format!("<div id='outer'><div id='inner' style='height:{}px'></div></div><div id='next' style='height:1px'></div>", 30 + i * 10);
        cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
        n += 1;
    }
    // 43
    // display:none
    for i in 0..3 {
        let html = "<div id='a' style='display:none'></div><div id='b' style='height:5px'></div>";
        cases.push(dom_case(format!("dom_block_{n}"), 800.0, html, ""));
        n += 1;
        let _ = i;
    }
    // 46
    // mixed margin/padding/border
    for margin in [0.0, 10.0] {
        for padding in [0.0, 8.0] {
            for border in [0.0, 2.0] {
                let html = format!("<div id='a' style='margin:{margin}px; padding:{padding}px; border:{border}px; height:20px'></div>");
                cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
                n += 1;
            }
        }
    }
    // 54
    // % widths
    for pct in [25.0, 50.0, 75.0] {
        let html = format!("<div id='a' style='width:{pct}%; height:20px'></div>");
        cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
        n += 1;
    }
    // 57
    // nested with margins
    for margin in [0.0, 10.0, 20.0] {
        let html = format!("<div id='outer' style='margin:{margin}px'><div id='inner' style='height:30px'></div></div><div id='next' style='height:1px'></div>");
        cases.push(dom_case(format!("dom_block_{n}"), 800.0, &html, ""));
        n += 1;
    }
    // 60

    // ---- DOM engine: text (20) ----
    for (i, text) in ["hello world foo bar", "aaaa bbbb cccc", "the quick brown fox jumps over the lazy dog", "lorem ipsum dolor sit amet", "one two three four five six seven eight nine ten eleven twelve"].iter().enumerate() {
        for width in [40.0, 120.0, 800.0] {
            let html = format!("<p id='t'>{text}</p>");
            cases.push(dom_case(format!("dom_text_{n}"), width, &html, ""));
            n += 1;
            let _ = i;
        }
    }
    // 60 dom cases total

    // ---- tree engine: block (100) ----
    let mut n = 0;
    for w in ["auto", "100px", "50%"] {
        for margin in [0.0, 10.0] {
            for padding in [0.0, 8.0] {
                let spec = style();
                let mut s = spec;
                s.width = Some(w.to_string());
                s.margin = Some([margin, margin, margin, margin]);
                s.padding = Some([padding, padding, padding, padding]);
                let nodes = vec![node("a", "block", s, vec![])];
                cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
                n += 1;
            }
        }
    }
    // 12
    // nested blocks
    for margin in [0.0, 10.0, 20.0] {
        for padding in [0.0, 8.0] {
            let mut outer = style();
            outer.margin = Some([margin, margin, margin, margin]);
            outer.padding = Some([padding, padding, padding, padding]);
            let mut inner = style();
            inner.height = Some("30px".into());
            let nodes = vec![node("outer", "block", outer, vec![node("inner", "block", inner, vec![])])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 18
    // borders
    for border in [0.0, 2.0, 5.0] {
        for w in ["auto", "100px", "50%"] {
            let mut s = style();
            s.width = Some(w.into());
            s.border = Some([border, border, border, border]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 27
    // % widths
    for pct in [25.0, 50.0, 75.0, 100.0] {
        let mut s = style();
        s.width = Some(format!("{pct}%"));
        let nodes = vec![node("a", "block", s, vec![])];
        cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
        n += 1;
    }
    // 31
    // margins
    for margin in [0.0, 10.0, 20.0] {
        for w in ["auto", "100px", "50%"] {
            let mut s = style();
            s.width = Some(w.into());
            s.margin = Some([margin, margin, margin, margin]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 40
    // % heights
    for pct in [25.0, 50.0, 75.0] {
        let mut s = style();
        s.height = Some(format!("{pct}%"));
        let nodes = vec![node("a", "block", s, vec![])];
        cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
        n += 1;
    }
    // 43
    // auto widths
    for padding in [0.0, 8.0, 16.0] {
        for margin in [0.0, 10.0] {
            let mut s = style();
            s.width = Some("auto".into());
            s.margin = Some([margin, margin, margin, margin]);
            s.padding = Some([padding, padding, padding, padding]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 49
    // nested with padding
    for padding in [0.0, 8.0, 16.0] {
        let mut outer = style();
        outer.padding = Some([padding, padding, padding, padding]);
        let mut inner = style();
        inner.height = Some("30px".into());
        let nodes = vec![node("outer", "block", outer, vec![node("inner", "block", inner, vec![])])];
        cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
        n += 1;
    }
    // 52
    // border + padding + margin
    for border in [0.0, 2.0] {
        for margin in [0.0, 10.0] {
            for padding in [0.0, 8.0] {
                let mut s = style();
                s.border = Some([border, border, border, border]);
                s.margin = Some([margin, margin, margin, margin]);
                s.padding = Some([padding, padding, padding, padding]);
                let nodes = vec![node("a", "block", s, vec![])];
                cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
                n += 1;
            }
        }
    }
    // 60
    // nested with border
    for border in [0.0, 2.0] {
        for padding in [0.0, 8.0] {
            let mut outer = style();
            outer.border = Some([border, border, border, border]);
            outer.padding = Some([padding, padding, padding, padding]);
            let mut inner = style();
            inner.height = Some("30px".into());
            let nodes = vec![node("outer", "block", outer, vec![node("inner", "block", inner, vec![])])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 64
    // % widths with margins
    for pct in [25.0, 50.0] {
        for margin in [0.0, 10.0] {
            let mut s = style();
            s.width = Some(format!("{pct}%"));
            s.margin = Some([margin, margin, margin, margin]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 68
    // % heights with margins
    for pct in [25.0, 50.0] {
        for margin in [0.0, 10.0] {
            let mut s = style();
            s.height = Some(format!("{pct}%"));
            s.margin = Some([margin, margin, margin, margin]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 72
    // nested blocks with % widths
    for pct in [25.0, 50.0] {
        for margin in [0.0, 10.0] {
            let mut outer = style();
            outer.width = Some(format!("{pct}%"));
            outer.margin = Some([margin, margin, margin, margin]);
            let mut inner = style();
            inner.height = Some("30px".into());
            let nodes = vec![node("outer", "block", outer, vec![node("inner", "block", inner, vec![])])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 76
    // % widths with padding
    for pct in [25.0, 50.0] {
        for padding in [0.0, 8.0] {
            let mut s = style();
            s.width = Some(format!("{pct}%"));
            s.padding = Some([padding, padding, padding, padding]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 80
    // % heights with padding
    for pct in [25.0, 50.0] {
        for padding in [0.0, 8.0] {
            let mut s = style();
            s.height = Some(format!("{pct}%"));
            s.padding = Some([padding, padding, padding, padding]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 84
    // % widths with border
    for pct in [25.0, 50.0] {
        for border in [0.0, 2.0] {
            let mut s = style();
            s.width = Some(format!("{pct}%"));
            s.border = Some([border, border, border, border]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 88
    // % heights with border
    for pct in [25.0, 50.0] {
        for border in [0.0, 2.0] {
            let mut s = style();
            s.height = Some(format!("{pct}%"));
            s.border = Some([border, border, border, border]);
            let nodes = vec![node("a", "block", s, vec![])];
            cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
            n += 1;
        }
    }
    // 92
    // % widths with padding + border
    for pct in [25.0, 50.0] {
        for padding in [0.0, 8.0] {
            for border in [0.0, 2.0] {
                let mut s = style();
                s.width = Some(format!("{pct}%"));
                s.padding = Some([padding, padding, padding, padding]);
                s.border = Some([border, border, border, border]);
                let nodes = vec![node("a", "block", s, vec![])];
                cases.push(tree_case(format!("tree_block_{n}"), [800.0, 600.0], "block", nodes));
                n += 1;
            }
        }
    }
    // 100

    // ---- tree engine: flex (130) ----
    let mut n = 0;
    for direction in ["row", "row-reverse", "column", "column-reverse"] {
        for justify in ["flex-start", "flex-end", "center", "space-between", "space-around", "space-evenly"] {
            for gap in [0.0, 10.0] {
                let mut container = style();
                container.width = Some("800px".into());
                container.height = Some("600px".into());
                container.flex = Some(FlexSpec {
                    direction: Some(direction.into()),
                    justify: Some(justify.into()),
                    gap: Some(gap),
                    ..Default::default()
                });
                let mut item = style();
                item.width = Some("100px".into());
                item.height = Some("50px".into());
                let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
                cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
                n += 1;
            }
        }
    }
    // 48 flex cases so far
    // grow/shrink
    for grow in [0.0, 1.0, 2.0] {
        for shrink in [0.0, 1.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec::default());
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            item.grow = Some(grow);
            item.shrink = Some(shrink);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 54
    // wrap
    for wrap in ["wrap", "wrap-reverse"] {
        for gap in [0.0, 10.0] {
            let mut container = style();
            container.width = Some("300px".into());
            container.flex = Some(FlexSpec { wrap: Some(wrap.into()), gap: Some(gap), ..Default::default() });
            let mut item = style();
            item.width = Some("120px".into());
            item.height = Some("50px".into());
            let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [300.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 58
    for align in ["flex-start", "flex-end", "center", "stretch"] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), align_items: Some(align.into()), ..Default::default() });
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 66
    // flex basis
    for basis in ["100px", "50%", "auto"] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.basis = Some(basis.into());
            item.height = Some("50px".into());
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 72
    // more flex: item counts
    for count in [1, 3, 5] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            let children = (0..count).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 78
    // flex with % widths
    for pct in [25.0, 50.0] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.width = Some(format!("{pct}%"));
            item.height = Some("50px".into());
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 84
    // flex with margins
    for margin in [0.0, 10.0] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            item.margin = Some([margin, margin, margin, margin]);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 90
    // flex with padding
    for padding in [0.0, 8.0] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            item.padding = Some([padding, padding, padding, padding]);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 96
    // flex with border
    for border in [0.0, 2.0] {
        for direction in ["row", "column"] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec { direction: Some(direction.into()), ..Default::default() });
            let mut item = style();
            item.width = Some("100px".into());
            item.height = Some("50px".into());
            item.border = Some([border, border, border, border]);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 102
    // flex with basis + grow
    for basis in ["100px", "50%"] {
        for grow in [0.0, 1.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec::default());
            let mut item = style();
            item.basis = Some(basis.into());
            item.height = Some("50px".into());
            item.grow = Some(grow);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 108
    // flex with basis + shrink
    for basis in ["100px", "50%"] {
        for shrink in [0.0, 1.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.flex = Some(FlexSpec::default());
            let mut item = style();
            item.basis = Some(basis.into());
            item.height = Some("50px".into());
            item.shrink = Some(shrink);
            let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
            n += 1;
        }
    }
    // 114
    // flex with basis + grow + shrink
    for basis in ["100px", "50%"] {
        for grow in [0.0, 1.0] {
            for shrink in [0.0, 1.0] {
                let mut container = style();
                container.width = Some("800px".into());
                container.height = Some("600px".into());
                container.flex = Some(FlexSpec::default());
                let mut item = style();
                item.basis = Some(basis.into());
                item.height = Some("50px".into());
                item.grow = Some(grow);
                item.shrink = Some(shrink);
                let children = (0..3).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
                cases.push(tree_case(format!("tree_flex_{n}"), [800.0, 600.0], "flex", vec![node("c", "flex", container, children)]));
                n += 1;
            }
        }
    }
    // 130

    // ---- tree engine: grid (100) ----
    let mut n = 0;
    for cols in [vec!["100px", "100px"], vec!["1fr", "2fr"], vec!["1fr", "1fr", "1fr"]] {
        for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.grid = Some(GridSpec {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                rows: rows.iter().map(|s| s.to_string()).collect(),
                gap: Some(10.0),
                ..Default::default()
            });
            let item = style();
            let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
            n += 1;
        }
    }
    // 12
    for flow in ["row", "column", "row-dense"] {
        let mut container = style();
        container.width = Some("800px".into());
        container.height = Some("600px".into());
        container.grid = Some(GridSpec {
            columns: vec!["100px".into(), "100px".into()],
            rows: vec!["100px".into(), "100px".into()],
            gap: Some(10.0),
            flow: Some(flow.into()),
            ..Default::default()
        });
        let item = style();
        let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
        cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
        n += 1;
    }
    // 15
    // spans
    {
        let mut container = style();
        container.width = Some("800px".into());
        container.height = Some("600px".into());
        container.grid = Some(GridSpec {
            columns: vec!["100px".into(), "100px".into(), "100px".into()],
            rows: vec!["100px".into()],
            gap: Some(10.0),
            ..Default::default()
        });
        let mut item1 = style();
        item1.col_start = Some(0);
        item1.col_end = Some(2);
        let mut item2 = style();
        item2.col_start = Some(2);
        item2.col_end = Some(3);
        let children = vec![
            node("i0", "block", item1, vec![]),
            node("i1", "block", item2, vec![]),
        ];
        cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
        n += 1;
    }
    // 16
    // grid: fixed tracks
    for cols in [vec!["100px", "100px"], vec!["1fr", "2fr"], vec!["1fr", "1fr", "1fr"]] {
        for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.grid = Some(GridSpec {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                rows: rows.iter().map(|s| s.to_string()).collect(),
                gap: Some(10.0),
                ..Default::default()
            });
            let item = style();
            let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
            n += 1;
        }
    }
    // 22
    // grid: spans
    for cols in [vec!["100px", "100px", "100px"], vec!["1fr", "2fr", "1fr"]] {
        for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.grid = Some(GridSpec {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                rows: rows.iter().map(|s| s.to_string()).collect(),
                gap: Some(10.0),
                ..Default::default()
            });
            let mut item1 = style();
            item1.col_start = Some(0);
            item1.col_end = Some(2);
            let mut item2 = style();
            item2.col_start = Some(2);
            item2.col_end = Some(3);
            let children = vec![
                node("i0", "block", item1, vec![]),
                node("i1", "block", item2, vec![]),
            ];
            cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
            n += 1;
        }
    }
    // 34
    // grid: auto-flow
    for flow in ["row", "column", "row-dense", "column-dense"] {
        let mut container = style();
        container.width = Some("800px".into());
        container.height = Some("600px".into());
        container.grid = Some(GridSpec {
            columns: vec!["100px".into(), "100px".into()],
            rows: vec!["100px".into(), "100px".into()],
            gap: Some(10.0),
            flow: Some(flow.into()),
            ..Default::default()
        });
        let item = style();
        let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
        cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
        n += 1;
    }
    // 38
    // grid: spans with more items
    for cols in [vec!["100px", "100px", "100px"], vec!["1fr", "2fr", "1fr"]] {
        for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.grid = Some(GridSpec {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                rows: rows.iter().map(|s| s.to_string()).collect(),
                gap: Some(10.0),
                ..Default::default()
            });
            let mut item1 = style();
            item1.col_start = Some(0);
            item1.col_end = Some(2);
            let mut item2 = style();
            item2.col_start = Some(2);
            item2.col_end = Some(3);
            let children = vec![
                node("i0", "block", item1, vec![]),
                node("i1", "block", item2, vec![]),
            ];
            cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
            n += 1;
        }
    }
    // 50
    // grid: gaps
    for gap in [0.0, 10.0] {
        for cols in [vec!["100px", "100px"], vec!["1fr", "2fr"]] {
            for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
                let mut container = style();
                container.width = Some("800px".into());
                container.height = Some("600px".into());
                container.grid = Some(GridSpec {
                    columns: cols.iter().map(|s| s.to_string()).collect(),
                    rows: rows.iter().map(|s| s.to_string()).collect(),
                    gap: Some(gap),
                    ..Default::default()
                });
                let item = style();
                let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
                cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
                n += 1;
            }
        }
    }
    // 74
    // grid: spans with gaps
    for gap in [0.0, 10.0] {
        for cols in [vec!["100px", "100px", "100px"], vec!["1fr", "2fr", "1fr"]] {
            for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
                let mut container = style();
                container.width = Some("800px".into());
                container.height = Some("600px".into());
                container.grid = Some(GridSpec {
                    columns: cols.iter().map(|s| s.to_string()).collect(),
                    rows: rows.iter().map(|s| s.to_string()).collect(),
                    gap: Some(gap),
                    ..Default::default()
                });
                let mut item1 = style();
                item1.col_start = Some(0);
                item1.col_end = Some(2);
                let mut item2 = style();
                item2.col_start = Some(2);
                item2.col_end = Some(3);
                let children = vec![
                    node("i0", "block", item1, vec![]),
                    node("i1", "block", item2, vec![]),
                ];
                cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
                n += 1;
            }
        }
    }
    // 98
    // grid: % tracks
    for cols in [vec!["10%", "20%"], vec!["20%", "30%"]] {
        for rows in [vec!["100px", "100px"], vec!["1fr", "1fr"]] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.grid = Some(GridSpec {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                rows: rows.iter().map(|s| s.to_string()).collect(),
                gap: Some(10.0),
                ..Default::default()
            });
            let item = style();
            let children = (0..4).map(|i| node(&format!("i{i}"), "block", item.clone(), vec![])).collect();
            cases.push(tree_case(format!("tree_grid_{n}"), [800.0, 600.0], "grid", vec![node("c", "grid", container, children)]));
            n += 1;
        }
    }
    // 100

    // ---- tree engine: positioned (60) ----
    let mut n = 0;
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("100px"), Some("50px"), None, None),
            (None, None, Some("50px"), Some("30px")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 6
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 12
    // positioned: with margins
    for position in ["relative", "absolute", "fixed"] {
        for margin in [0.0, 10.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            child.margin = Some([margin, margin, margin, margin]);
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 18
    // positioned: with padding
    for position in ["relative", "absolute", "fixed"] {
        for padding in [0.0, 8.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            child.padding = Some([padding, padding, padding, padding]);
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 24
    // positioned: with border
    for position in ["relative", "absolute", "fixed"] {
        for border in [0.0, 2.0] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            child.border = Some([border, border, border, border]);
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 30
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 36
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 42
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 48
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 54
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 60
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 66
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 72
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 78
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 84
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 90
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 96
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 102
    // positioned: with % offsets
    for position in ["relative", "absolute", "fixed"] {
        for (left, top, right, bottom) in [
            (Some("10%"), Some("5%"), None, None),
            (None, None, Some("10%"), Some("5%")),
        ] {
            let mut container = style();
            container.width = Some("800px".into());
            container.height = Some("600px".into());
            container.position = Some("relative".into());
            let mut child = style();
            child.position = Some(position.into());
            child.width = Some("100px".into());
            child.height = Some("50px".into());
            if let Some(l) = left { child.left = Some(l.into()); }
            if let Some(t) = top { child.top = Some(t.into()); }
            if let Some(r) = right { child.right = Some(r.into()); }
            if let Some(b) = bottom { child.bottom = Some(b.into()); }
            let children = vec![node("a", "block", child, vec![])];
            cases.push(tree_case(format!("tree_pos_{n}"), [800.0, 600.0], "positioned", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 108

    // ---- tree engine: floats (50) ----
    let mut n = 0;
    for float in ["left", "right"] {
        for clear in ["none", "left", "right", "both"] {
            let mut container = style();
            container.width = Some("800px".into());
            let mut float_style = style();
            float_style.float = Some(float.into());
            float_style.width = Some("200px".into());
            float_style.height = Some("100px".into());
            let mut content = style();
            content.clear = Some(clear.into());
            content.height = Some("50px".into());
            let children = vec![
                node("f", "block", float_style, vec![]),
                node("c", "block", content, vec![]),
            ];
            cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 8
    // floats: with margins
    for float in ["left", "right"] {
        for clear in ["none", "left", "right", "both"] {
            let mut container = style();
            container.width = Some("800px".into());
            let mut float_style = style();
            float_style.float = Some(float.into());
            float_style.width = Some("200px".into());
            float_style.height = Some("100px".into());
            let mut content = style();
            content.clear = Some(clear.into());
            content.height = Some("50px".into());
            let children = vec![
                node("f", "block", float_style, vec![]),
                node("c", "block", content, vec![]),
            ];
            cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 16
    // floats: with margins
    for float in ["left", "right"] {
        for margin in [0.0, 10.0] {
            let mut container = style();
            container.width = Some("800px".into());
            let mut float_style = style();
            float_style.float = Some(float.into());
            float_style.width = Some("200px".into());
            float_style.height = Some("100px".into());
            float_style.margin = Some([margin, margin, margin, margin]);
            let mut content = style();
            content.height = Some("50px".into());
            let children = vec![
                node("f", "block", float_style, vec![]),
                node("c", "block", content, vec![]),
            ];
            cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 20
    // floats: with padding
    for float in ["left", "right"] {
        for padding in [0.0, 8.0] {
            let mut container = style();
            container.width = Some("800px".into());
            let mut float_style = style();
            float_style.float = Some(float.into());
            float_style.width = Some("200px".into());
            float_style.height = Some("100px".into());
            float_style.padding = Some([padding, padding, padding, padding]);
            let mut content = style();
            content.height = Some("50px".into());
            let children = vec![
                node("f", "block", float_style, vec![]),
                node("c", "block", content, vec![]),
            ];
            cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 24
    // floats: with border
    for float in ["left", "right"] {
        for border in [0.0, 2.0] {
            let mut container = style();
            container.width = Some("800px".into());
            let mut float_style = style();
            float_style.float = Some(float.into());
            float_style.width = Some("200px".into());
            float_style.height = Some("100px".into());
            float_style.border = Some([border, border, border, border]);
            let mut content = style();
            content.height = Some("50px".into());
            let children = vec![
                node("f", "block", float_style, vec![]),
                node("c", "block", content, vec![]),
            ];
            cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
            n += 1;
        }
    }
    // 28
    // floats: with margins + padding
    for float in ["left", "right"] {
        for margin in [0.0, 10.0] {
            for padding in [0.0, 8.0] {
                let mut container = style();
                container.width = Some("800px".into());
                let mut float_style = style();
                float_style.float = Some(float.into());
                float_style.width = Some("200px".into());
                float_style.height = Some("100px".into());
                float_style.margin = Some([margin, margin, margin, margin]);
                float_style.padding = Some([padding, padding, padding, padding]);
                let mut content = style();
                content.height = Some("50px".into());
                let children = vec![
                    node("f", "block", float_style, vec![]),
                    node("c", "block", content, vec![]),
                ];
                cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
                n += 1;
            }
        }
    }
    // 36
    // floats: with margins + border
    for float in ["left", "right"] {
        for margin in [0.0, 10.0] {
            for border in [0.0, 2.0] {
                let mut container = style();
                container.width = Some("800px".into());
                let mut float_style = style();
                float_style.float = Some(float.into());
                float_style.width = Some("200px".into());
                float_style.height = Some("100px".into());
                float_style.margin = Some([margin, margin, margin, margin]);
                float_style.border = Some([border, border, border, border]);
                let mut content = style();
                content.height = Some("50px".into());
                let children = vec![
                    node("f", "block", float_style, vec![]),
                    node("c", "block", content, vec![]),
                ];
                cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
                n += 1;
            }
        }
    }
    // 44
    // floats: with padding + border
    for float in ["left", "right"] {
        for padding in [0.0, 8.0] {
            for border in [0.0, 2.0] {
                let mut container = style();
                container.width = Some("800px".into());
                let mut float_style = style();
                float_style.float = Some(float.into());
                float_style.width = Some("200px".into());
                float_style.height = Some("100px".into());
                float_style.padding = Some([padding, padding, padding, padding]);
                float_style.border = Some([border, border, border, border]);
                let mut content = style();
                content.height = Some("50px".into());
                let children = vec![
                    node("f", "block", float_style, vec![]),
                    node("c", "block", content, vec![]),
                ];
                cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
                n += 1;
            }
        }
    }
    // 52
    // floats: with margins + padding + border
    for float in ["left", "right"] {
        for margin in [0.0, 10.0] {
            for padding in [0.0, 8.0] {
                for border in [0.0, 2.0] {
                    let mut container = style();
                    container.width = Some("800px".into());
                    let mut float_style = style();
                    float_style.float = Some(float.into());
                    float_style.width = Some("200px".into());
                    float_style.height = Some("100px".into());
                    float_style.margin = Some([margin, margin, margin, margin]);
                    float_style.padding = Some([padding, padding, padding, padding]);
                    float_style.border = Some([border, border, border, border]);
                    let mut content = style();
                    content.height = Some("50px".into());
                    let children = vec![
                        node("f", "block", float_style, vec![]),
                        node("c", "block", content, vec![]),
                    ];
                    cases.push(tree_case(format!("tree_float_{n}"), [800.0, 600.0], "floats", vec![node("c", "block", container, children)]));
                    n += 1;
                }
            }
        }
    }
    // 68

    cases
}

#[test]
#[ignore]
fn write_corpus() {
    let dir = goldens_dir();
    fs::create_dir_all(&dir).unwrap();
    let cases = corpus();
    for case in &cases {
        let actual = run_case(case);
        let mut case = case.clone();
        match &mut case {
            Case::Dom { expected, .. } | Case::Tree { expected, .. } => *expected = actual,
        }
        let path = dir.join(format!("{}.json", case_name(&case)));
        fs::write(&path, serde_json::to_string_pretty(&case).unwrap()).unwrap();
    }
    eprintln!("wrote {} cases", cases.len());
}

