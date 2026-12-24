//! layout — Box tree construction, block/inline/flex/grid layout, geometry queries.
//!
//! M7 implementation: flexbox, grid, positioning, floats, Range geometry.
//! Index-based box arena (no Rc/RefCell).

use dom::document::Document;
use dom::node::NodeId;
use dom::ranges::Range;
use smallvec::SmallVec;
use std::sync::Arc;

use css::ComputedStyle;

use crate::used_value::resolve_length_px;
use crate::writing_mode::{
    map_extents, FlowFrame, LogicalSide, PhysicalAxis, PhysicalSide, WritingMode,
};

use crate::inline_layout::{InlineItem, InlineLayout, InlineReport, TextAlign};

pub mod box_tree;
pub mod layout_cache;
pub mod geom;
pub mod flex;
pub mod grid;
// The css → layout grid bridge (W135A): every `css::grid` value becomes a
// `box_tree` grid value here, and nowhere else. Nothing calls it yet — the
// cascade still stores grid declarations as strings — but the placement
// engine consumes its output today (see `grid_map`'s end-to-end test).
pub mod grid_map;
// W403A: the Document-layout flex/grid formatting contexts (one implementation
// shared by `layout` and `layout_with_viewport`, dispatched from `layout_node`).
mod fc;
pub mod positioned;
pub mod floats;
// Inline formatting context (W162A): line box formation, baseline alignment,
// `text-align` and shrink-to-fit for inline-level boxes. `layout_node`
// collects a block container's inline-level children and hands them here.
pub mod inline_layout;
// Used-value resolution pass (W90A follow-up): the computed-style path
// queries `used_value::used_value` for resolved values (percentages against
// the containing block, auto margins, shrink-to-fit, math functions).
pub mod used_value;
pub mod used_value_math;
// CSSOM View offset geometry (W122A): offsetLeft/Top/Width/Height,
// client*/scroll* and getBoundingClientRect answered from a laid-out box
// tree. The entry point for the prelude host-fn wiring.
pub mod offset;
// W409A: scrape-mode deterministic stub geometry (no CSS cascade, no layout
// pass). Gated by `KYVELIX_SCRAPE_STUB_GEOMETRY`; default FullCompat keeps the
// exact W403A layout path unchanged.
pub mod stub;
// CSS Writing Modes Level 4 (W158A): the abstract→physical mapping the layout
// pass, the used-value pass and the offset pass all share, so none of them has
// to branch on `writing-mode`. See `writing_mode` for the mapping table.
pub mod writing_mode;
// KYVELIX-W768A: query-container geometry (`@container`, css-contain-3). The
// css crate asks this module for a container's measured content box through
// `css::ContainerSizeProvider`; the two-pass style+layout entry point lives in
// `lib.rs` (`layout_with_container_queries`).
pub mod container;

pub use offset::{bounding_client_rect, offset_geometry, OffsetGeom};
pub use layout_cache::{query_requires_layout, LayoutCache, QueryKind};
pub use stub::{LayoutMode, StubGeometry, StubGeometryCache, StubGeometryConfig};
// Draft modules (formatting, text, query_api, viewport, scroll, dirty,
// render_cache) remain unwired — they predate the M2 layout engine and do
// not compile; re-enable when revisited per AGENTS.md skeleton caveat.

/// Fixed fallback cell metrics (no font shaping in M2).
pub const CELL_WIDTH: f32 = 8.0;
pub const CELL_HEIGHT: f32 = 16.0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Display {
    #[default]
    Block,
    /// A plain `inline` box: it flows inside its parent's line boxes and its
    /// vertical margins are not applied (CSS 2.1 §10.8.1).
    Inline,
    /// An atomic inline-level box (`inline-block`, `inline-table`,
    /// `inline-flex`, `inline-grid`): it establishes a formatting context of
    /// its own, shrink-to-fits its inline size and keeps its vertical margins.
    InlineBlock,
    None,
}

/// Computed `position` value (CSSOM View / css-position).
/// The M2 pass keeps every box in flow, but the computed value is still
/// recorded per box so offsetParent resolution (W122A) is possible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Position {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

impl Position {
    /// Map a computed `position` value; unknown values fall back to `static`.
    pub fn from_computed(value: &str) -> Self {
        match value.trim() {
            "relative" => Position::Relative,
            "absolute" => Position::Absolute,
            "fixed" => Position::Fixed,
            "sticky" => Position::Sticky,
            _ => Position::Static,
        }
    }

    /// True for any non-`static` value (a "positioned" box).
    pub fn is_positioned(self) -> bool {
        !matches!(self, Position::Static)
    }
}

/// Per-box CSSOM View metadata (W122A). Zeroed for text boxes and the
/// synthetic root box, which never answer offset queries.
#[derive(Debug, Clone, Copy, Default)]
pub struct BoxMeta {
    pub padding: Edges,
    pub border: Edges,
    pub position: Position,
    /// The box's effective writing mode (W158A): its own `writing-mode` /
    /// `direction` declarations, else the inherited ones. Kept per box so the
    /// geometry passes can map a physical rect back onto flow axes without
    /// re-walking the DOM.
    pub writing_mode: WritingMode,
    /// W472A: packed boolean flags (table cell / body / scroll container /
    /// clips overflow) — 1 byte instead of 4 bools, keeping `BoxMeta` at 36 B
    /// and `LayoutBox` at 96 B.
    flags: u8,
}

impl BoxMeta {
    const FLAG_TABLE_CELL: u8 = 1 << 0;
    const FLAG_BODY: u8 = 1 << 1;
    const FLAG_SCROLL_CONTAINER: u8 = 1 << 2;
    const FLAG_CLIPS_OVERFLOW: u8 = 1 << 3;

    /// `td` / `th` — table cells are offsetParents for their descendants.
    #[inline]
    pub fn is_table_cell(&self) -> bool {
        self.flags & Self::FLAG_TABLE_CELL != 0
    }
    /// The `body` element — offsetParent for descendants, `null` for itself.
    #[inline]
    pub fn is_body(&self) -> bool {
        self.flags & Self::FLAG_BODY != 0
    }
    /// True when the box establishes a scroll container — `overflow` set to a
    /// scrollable value (`hidden`/`scroll`/`auto`) on either axis
    /// (css-overflow-3 §3.1; a mixed `visible`/scrollable pair computes the
    /// `visible` axis to `auto`, so either axis being non-`visible`/`clip`
    /// makes the box a scroll container). The box owns the scrollport its
    /// sticky descendants are constrained by.
    #[inline]
    pub fn is_scroll_container(&self) -> bool {
        self.flags & Self::FLAG_SCROLL_CONTAINER != 0
    }
    /// True when the box clips its own overflow to its overflow clip edge —
    /// `overflow` other than `visible` on either axis (css-overflow-3 §3.1).
    /// A superset of [`Self::is_scroll_container`] that also covers
    /// `overflow: clip`, which clips without scrolling.
    ///
    /// This is the predicate the scroll-extent walk in [`crate::offset`] stops
    /// at: css-overflow-3 §3.3 folds each descendant's scrollable overflow
    /// rectangle into its ancestor's "clipped to their overflow clip edge if
    /// overflow is not visible", so a clipped box contributes only its border
    /// box. Without the stop, a nested scroller's inner overflow leaks into
    /// every ancestor's `scrollWidth`/`scrollHeight` — and into the
    /// `scrollTop` clamp derived from it.
    ///
    /// Axis granularity is not modelled: a box that clips on one axis and
    /// overflows visibly on the other (`overflow-x: clip; overflow-y: visible`)
    /// stops the walk on both. The mixed case is rare and the approximation
    /// never over-reports.
    #[inline]
    pub fn clips_overflow(&self) -> bool {
        self.flags & Self::FLAG_CLIPS_OVERFLOW != 0
    }

    #[inline]
    pub(crate) fn set_table_cell(&mut self, v: bool) {
        if v { self.flags |= Self::FLAG_TABLE_CELL; } else { self.flags &= !Self::FLAG_TABLE_CELL; }
    }
    #[inline]
    pub(crate) fn set_body(&mut self, v: bool) {
        if v { self.flags |= Self::FLAG_BODY; } else { self.flags &= !Self::FLAG_BODY; }
    }
    #[inline]
    pub(crate) fn set_scroll_container(&mut self, v: bool) {
        if v { self.flags |= Self::FLAG_SCROLL_CONTAINER; } else { self.flags &= !Self::FLAG_SCROLL_CONTAINER; }
    }
    #[inline]
    pub(crate) fn set_clips_overflow(&mut self, v: bool) {
        if v { self.flags |= Self::FLAG_CLIPS_OVERFLOW; } else { self.flags &= !Self::FLAG_CLIPS_OVERFLOW; }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    pub fn horizontal(&self) -> f32 {
        self.left + self.right
    }

    pub fn vertical(&self) -> f32 {
        self.top + self.bottom
    }
}

/// Margin/padding sides with `auto` kept distinct from a resolved length
/// (W126A: out-of-flow boxes distribute `auto` margins, css-position §4.2).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct EdgesOpt {
    pub top: Option<f32>,
    pub right: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
}

impl EdgesOpt {
    /// The edge on a physical side.
    fn side(self, side: PhysicalSide) -> Option<f32> {
        match side {
            PhysicalSide::Top => self.top,
            PhysicalSide::Right => self.right,
            PhysicalSide::Bottom => self.bottom,
            PhysicalSide::Left => self.left,
        }
    }

    /// Set the edge on a physical side.
    fn set_side(&mut self, side: PhysicalSide, value: Option<f32>) {
        match side {
            PhysicalSide::Top => self.top = value,
            PhysicalSide::Right => self.right = value,
            PhysicalSide::Bottom => self.bottom = value,
            PhysicalSide::Left => self.left = value,
        }
    }

    /// The edge on `wm`'s inline-start side.
    fn inline_start(self, wm: WritingMode) -> Option<f32> {
        self.side(wm.inline_start())
    }

    /// The edge on `wm`'s inline-end side.
    fn inline_end(self, wm: WritingMode) -> Option<f32> {
        self.side(wm.inline_end())
    }

    /// The edge on `wm`'s block-start side.
    fn block_start(self, wm: WritingMode) -> Option<f32> {
        self.side(wm.block_start())
    }

    /// The edge on `wm`'s block-end side.
    fn block_end(self, wm: WritingMode) -> Option<f32> {
        self.side(wm.block_end())
    }
}

/// A laid-out box. `node` is `None` only for the synthetic root box.
///
/// `rect` is the box's **padding box**: the origin is the padding-box origin
/// and the size is `content + padding` (the M2 pass does not reserve space for
/// the border — children start at `rect.x + padding.left`). The border widths
/// live in [`LayoutBox::meta`]; the border box therefore extends
/// `border.left`/`border.top` *before* `rect.x/y`. CSSOM View border-box math
/// is derived in `offset.rs` so the M2 `rect` semantics — and every existing
/// golden — stay untouched.
#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// Child box indices. KYVELIX-W302A: four inline slots — every box on a
    /// typical page has at most that many, so the per-box `Vec::new()` malloc
    /// (one allocation per box, ~1.2k per nav on a 2.5k-node page) is gone;
    /// a wider box spills to the heap exactly as before, and the field is
    /// 8 bytes smaller than the `Vec` it replaces.
    /// W472A: field order puts the 8-byte-aligned `SmallVec` first so the
    /// struct packs to 96 B (was 112 B) with the smallvec `union` feature.
    pub children: SmallVec<[u32; 4]>,
    pub node: Option<NodeId>,
    pub rect: Rect,
    pub parent: Option<u32>,
    /// CSSOM View metadata (W122A).
    pub meta: BoxMeta,
    pub display: Display,
}

#[derive(Debug, Default, Clone)]
pub struct BoxTree {
    pub boxes: Vec<LayoutBox>,
    /// node id (u32) -> box index; `u32::MAX` = no box (display:none / text-less).
    node_to_box: Vec<u32>,
}

impl BoxTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// gBCR (feature #33): border-box rect of the box generated by `node`.
    pub fn get_bounding_rect(&self, node: NodeId) -> Option<Rect> {
        let idx = self.box_index_for_node(node)?;
        Some(self.boxes[idx as usize].rect)
    }

    /// Box index for a DOM node, or `None` when the node generated no box
    /// (`display: none`, non-element, or out of range).
    pub fn box_index_for_node(&self, node: NodeId) -> Option<u32> {
        let idx = *self.node_to_box.get(node.as_u32() as usize)?;
        if idx == u32::MAX {
            return None;
        }
        Some(idx)
    }
}

/// W403A: a sizing override for a flex/grid item. `inline`/`block` are
/// **content-box** sizes, matching how the block pass treats a declared
/// `width`/`height`; `None` keeps the normal rule. Ordinary flow calls pass
/// [`ForcedSize::NONE`], so the pre-W403A geometry is untouched.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ForcedSize {
    pub inline: Option<f32>,
    pub block: Option<f32>,
}

impl ForcedSize {
    pub(crate) const NONE: Self = Self { inline: None, block: None };
}

/// Parse a single CSS length; only px and bare numbers in M2.
fn parse_length(value: Option<&str>) -> Option<f32> {
    let v = value?.trim();
    let v = v.strip_suffix("px").unwrap_or(v);
    v.parse::<f32>().ok()
}

// ---------------------------------------------------------------------------
// Property-name tables
// ---------------------------------------------------------------------------

/// The closed set of property names the layout pass assembles from a family,
/// an axis and a side, pre-built at compile time.
///
/// `parse_edges`, `parse_border` and `inset_declared` resolve one name per side
/// per box — about 35 per box, ~80k on a 2.5k-node page. Joining the tokens at
/// runtime cost a heap allocation per lookup, and then a UTF-8 validation of
/// the joined bytes once the allocation was gone; the name set is closed, so it
/// is built once here and a lookup is an index.
mod prop_names {
    /// `<family>-<side>`: `margin-top`, `padding-left`, …
    pub(super) const EDGE_PHYSICAL: [[&str; 4]; 2] = [
        ["margin-top", "margin-right", "margin-bottom", "margin-left"],
        ["padding-top", "padding-right", "padding-bottom", "padding-left"],
    ];

    /// `<family>-<axis>-<side>`: `margin-inline-start`, `padding-block-end`, …
    /// Indexed `[family][axis][side]` with inline = 0, block = 1, start = 0,
    /// end = 1.
    pub(super) const EDGE_LOGICAL: [[[&str; 2]; 2]; 2] = [
        [
            ["margin-inline-start", "margin-inline-end"],
            ["margin-block-start", "margin-block-end"],
        ],
        [
            ["padding-inline-start", "padding-inline-end"],
            ["padding-block-start", "padding-block-end"],
        ],
    ];

    /// `<family>-<axis>`: `margin-inline`, `padding-block`, …
    pub(super) const AXIS_SHORTHAND: [[&str; 2]; 2] =
        [["margin-inline", "margin-block"], ["padding-inline", "padding-block"]];

    /// `border-<side>` and `border-<axis>-<side>`.
    pub(super) const BORDER_SIDE: [&str; 4] =
        ["border-top", "border-right", "border-bottom", "border-left"];
    pub(super) const BORDER_LOGICAL_SIDE: [[&str; 2]; 2] = [
        ["border-inline-start", "border-inline-end"],
        ["border-block-start", "border-block-end"],
    ];

    /// `border-<side>-width` and `border-<axis>-<side>-width`.
    pub(super) const BORDER_WIDTH: [&str; 4] = [
        "border-top-width",
        "border-right-width",
        "border-bottom-width",
        "border-left-width",
    ];
    pub(super) const BORDER_LOGICAL_WIDTH: [[&str; 2]; 2] = [
        ["border-inline-start-width", "border-inline-end-width"],
        ["border-block-start-width", "border-block-end-width"],
    ];

    /// `inset-<axis>-<side>`.
    pub(super) const INSET: [[&str; 2]; 2] = [
        ["inset-inline-start", "inset-inline-end"],
        ["inset-block-start", "inset-block-end"],
    ];
}

/// Index of an edge `family` in [`prop_names`], or `None` when the family has
/// no table (the pass only ever resolves `margin` and `padding`).
#[inline]
fn family_index(family: &str) -> Option<usize> {
    match family {
        "margin" => Some(0),
        "padding" => Some(1),
        _ => None,
    }
}

/// The logical axis index of `axis` in `wm`: inline = 0, block = 1.
#[inline]
fn logical_axis_index(axis: PhysicalAxis, wm: WritingMode) -> usize {
    if axis == wm.inline_axis() {
        0
    } else {
        1
    }
}

/// Which edge families a node's own declarations touch.
///
/// `parse_edges` / `parse_border` resolve one property name per side per box —
/// about 35 linear scans of the node's declaration list per box. Every name
/// they read begins with the family prefix, so a style that declares no
/// `margin-*` property can skip the family outright: one pass over the
/// declarations replaces eleven scans that would each miss. A prefix hit is
/// only ever a false positive (`border-radius` is not read by `parse_border`),
/// never a false negative, so the skip is exact.
#[derive(Clone, Copy, Default)]
struct EdgeDecls {
    margin: bool,
    padding: bool,
    border: bool,
}

impl EdgeDecls {
    #[inline]
    fn of(style: &ComputedStyle) -> Self {
        let mut d = Self::default();
        for (name, _) in style.iter() {
            if name.starts_with("margin") {
                d.margin = true;
            } else if name.starts_with("padding") {
                d.padding = true;
            } else if name.starts_with("border") {
                d.border = true;
            }
            if d.margin && d.padding && d.border {
                break;
            }
        }
        d
    }

    /// Whether `family` (`"margin"` / `"padding"`) has any declaration.
    #[inline]
    fn has(self, family: &str) -> bool {
        match family_index(family) {
            Some(0) => self.margin,
            Some(1) => self.padding,
            // An unknown family has no table to skip, so it is always scanned.
            _ => true,
        }
    }
}

/// Up to four parsed edge tokens, held inline.
///
/// `expand_edges` and friends collected `split_whitespace` into a `Vec<f32>`
/// — one heap allocation per shorthand per box. A 1–4 value edge shorthand
/// never needs more than four slots, so the parse stays on the stack.
#[derive(Default)]
struct EdgeVals<T> {
    v: [T; 4],
    n: usize,
}

impl<T: Copy> EdgeVals<T> {
    #[inline]
    fn push(&mut self, x: T) {
        if self.n < 4 {
            self.v[self.n] = x;
            self.n += 1;
        }
    }

    #[inline]
    fn as_slice(&self) -> &[T] {
        &self.v[..self.n]
    }
}

impl<T: Copy + Default> EdgeVals<T> {
    #[inline]
    fn collect(raw: &str, mut parse: impl FnMut(&str) -> Option<T>) -> Self {
        let mut out = Self::default();
        for tok in raw.split_whitespace() {
            if let Some(v) = parse(tok) {
                out.push(v);
            }
        }
        out
    }
}

/// The declared value of a physical edge longhand, or of the logical longhand
/// that maps to it in `wm` (W158A).
///
/// The physical longhand wins when both are declared: that is what the
/// last-declared-wins rule gives for the overwhelmingly common
/// physical-then-logical authoring order, and it keeps every pre-W158A golden —
/// which declares only physical properties — resolving exactly as before.
fn edge_declared<'a>(
    style: &'a ComputedStyle,
    family: &str,
    side: PhysicalSide,
    wm: WritingMode,
) -> Option<&'a str> {
    let f = family_index(family)?;
    if let Some(v) = style.get(prop_names::EDGE_PHYSICAL[f][side.index()]) {
        return Some(v);
    }
    let logical = wm.logical_side_on(side.axis(), side)?;
    style.get(prop_names::EDGE_LOGICAL[f][logical.axis_index()][logical.side_index()])
}

/// The declared **logical** axis shorthand covering one physical axis
/// (`margin-inline` / `margin-block`), whichever maps onto `axis` in `wm`.
///
/// The physical `margin` / `padding` shorthand is deliberately *not* a
/// fallback here: it is a two-axis shorthand (`margin: <block> <inline>`), so
/// it is applied once to all four sides by the caller and must not be
/// re-interpreted as a one-axis shorthand.
fn axis_shorthand<'a>(
    style: &'a ComputedStyle,
    family: &str,
    axis: PhysicalAxis,
    wm: WritingMode,
) -> Option<&'a str> {
    let f = family_index(family)?;
    style.get(prop_names::AXIS_SHORTHAND[f][logical_axis_index(axis, wm)])
}

/// Expand a 1–4 value edge shorthand into the four physical sides.
/// Unparseable tokens are dropped (they shift the remaining values, matching
/// the pre-W158A behaviour).
fn expand_edges(raw: &str) -> Edges {
    let vals = EdgeVals::<f32>::collect(raw, |t| parse_length(Some(t)));
    match vals.as_slice() {
        [a] => Edges { top: *a, right: *a, bottom: *a, left: *a },
        [v, h] => Edges { top: *v, right: *h, bottom: *v, left: *h },
        [t, h, b] => Edges { top: *t, right: *h, bottom: *b, left: *h },
        [t, r, b, l, ..] => Edges { top: *t, right: *r, bottom: *b, left: *l },
        _ => Edges::default(),
    }
}

/// Apply a 1–2 value axis shorthand (`margin-inline: 5px 8px`) to the two
/// sides of `axis`.
fn apply_axis_shorthand(e: &mut Edges, axis: PhysicalAxis, raw: &str) {
    let vals = EdgeVals::<f32>::collect(raw, |t| parse_length(Some(t)));
    let (start, end) = match vals.as_slice() {
        [a] => (*a, *a),
        [s, t, ..] => (*s, *t),
        _ => return,
    };
    match axis {
        PhysicalAxis::Horizontal => {
            e.left = start;
            e.right = end;
        }
        PhysicalAxis::Vertical => {
            e.top = start;
            e.bottom = end;
        }
    }
}

/// Parse margin/padding shorthand (1–4 values, px only).
///
/// W158A: the edges are resolved through `wm`, so a logical declaration
/// (`margin-inline-start`, `margin-block`, …) lands on the physical side it
/// maps to. With `horizontal-tb` LTR — every pre-W158A case — the mapping is
/// the identity and the result is unchanged.
fn parse_edges(style: &ComputedStyle, property: &str, wm: WritingMode, decls: EdgeDecls) -> Edges {
    let mut e = Edges::default();
    if !decls.has(property) {
        return e;
    }
    // 1. The physical shorthand covers both axes (lowest priority).
    if let Some(raw) = style.get(property) {
        e = expand_edges(raw);
    }
    // 2. The logical axis shorthands (`margin-inline`, `margin-block`). The
    //    physical shorthand is *not* re-read here: it is a two-axis shorthand
    //    and step 1 already applied it to all four sides.
    for axis in [PhysicalAxis::Horizontal, PhysicalAxis::Vertical] {
        if let Some(raw) = axis_shorthand(style, property, axis, wm) {
            apply_axis_shorthand(&mut e, axis, raw);
        }
    }
    // 3. Longhands, physical first then logical.
    for side in [
        PhysicalSide::Top,
        PhysicalSide::Right,
        PhysicalSide::Bottom,
        PhysicalSide::Left,
    ] {
        if let Some(raw) = edge_declared(style, property, side, wm) {
            if let Some(v) = parse_length(Some(raw)) {
                e.set_side(side, v);
            }
        }
    }
    e
}

/// Expand a 1–4 value edge shorthand keeping `auto` distinct from a length.
fn expand_edges_opt(raw: &str) -> EdgesOpt {
    let vals = EdgeVals::<Option<f32>>::collect(raw, |t| Some(parse_edge_token(t)));
    match vals.as_slice() {
        [a] => EdgesOpt { top: *a, right: *a, bottom: *a, left: *a },
        [v, h] => EdgesOpt { top: *v, right: *h, bottom: *v, left: *h },
        [t, h, b] => EdgesOpt { top: *t, right: *h, bottom: *b, left: *h },
        [t, r, b, l, ..] => EdgesOpt { top: *t, right: *r, bottom: *b, left: *l },
        _ => EdgesOpt::default(),
    }
}

/// Apply a 1–2 value axis shorthand keeping `auto` distinct.
fn apply_axis_shorthand_opt(e: &mut EdgesOpt, axis: PhysicalAxis, raw: &str) {
    let vals = EdgeVals::<Option<f32>>::collect(raw, |t| Some(parse_edge_token(t)));
    let (start, end) = match vals.as_slice() {
        [a] => (*a, *a),
        [s, t, ..] => (*s, *t),
        _ => return,
    };
    match axis {
        PhysicalAxis::Horizontal => {
            e.left = start;
            e.right = end;
        }
        PhysicalAxis::Vertical => {
            e.top = start;
            e.bottom = end;
        }
    }
}

/// Parse margin/padding shorthand keeping `auto` (1–4 values, px only).
///
/// Mirrors [`parse_edges`] but keeps `auto` distinguishable, because the
/// out-of-flow solve treats it as free space rather than as zero. A side that
/// is not declared at all takes its initial value (`0`), *not* `auto` — only an
/// explicitly declared `auto` stays free (css-position §4.2). Logical
/// declarations resolve through `wm` exactly as in [`parse_edges`].
fn parse_edges_opt(
    style: &ComputedStyle,
    property: &str,
    wm: WritingMode,
    decls: EdgeDecls,
) -> EdgesOpt {
    let mut e = EdgesOpt {
        top: Some(0.0),
        right: Some(0.0),
        bottom: Some(0.0),
        left: Some(0.0),
    };
    if !decls.has(property) {
        return e;
    }
    if let Some(raw) = style.get(property) {
        e = expand_edges_opt(raw);
    }
    for axis in [PhysicalAxis::Horizontal, PhysicalAxis::Vertical] {
        if let Some(raw) = axis_shorthand(style, property, axis, wm) {
            apply_axis_shorthand_opt(&mut e, axis, raw);
        }
    }
    for side in [
        PhysicalSide::Top,
        PhysicalSide::Right,
        PhysicalSide::Bottom,
        PhysicalSide::Left,
    ] {
        if let Some(raw) = edge_declared(style, property, side, wm) {
            e.set_side(side, parse_edge_token(raw));
        }
    }
    e
}

/// One edge token: `None` for `auto`, otherwise a px length (M2 resolves
/// lengths in px only, so anything else counts as zero — same as
/// [`parse_edges`]).
fn parse_edge_token(value: &str) -> Option<f32> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("auto") {
        return None;
    }
    Some(parse_length(Some(v)).unwrap_or(0.0))
}

/// Parse a single border-width token: the `thin`/`medium`/`thick` keywords
/// (1/3/5px per css-backgrounds) or a px length.
fn parse_border_token(value: &str) -> Option<f32> {
    match value.trim() {
        "thin" => Some(1.0),
        "medium" => Some(3.0),
        "thick" => Some(5.0),
        other => parse_length(Some(other)),
    }
}

/// The declared logical axis shorthand for border widths
/// (`border-inline-width` / `border-block-width`), whichever covers `axis`.
fn border_axis_width<'a>(
    style: &'a ComputedStyle,
    axis: PhysicalAxis,
    wm: WritingMode,
) -> Option<&'a str> {
    let name = if axis == wm.inline_axis() {
        "border-inline-width"
    } else {
        "border-block-width"
    };
    style.get(name)
}

/// The declared per-side border shorthand for `side`: the physical
/// `border-{side}`, or the logical `border-{axis}-{side}` spelling.
fn border_side_shorthand<'a>(
    style: &'a ComputedStyle,
    side: PhysicalSide,
    wm: WritingMode,
) -> Option<&'a str> {
    if let Some(v) = style.get(prop_names::BORDER_SIDE[side.index()]) {
        return Some(v);
    }
    let logical = wm.logical_side_on(side.axis(), side)?;
    style.get(prop_names::BORDER_LOGICAL_SIDE[logical.axis_index()][logical.side_index()])
}

/// Border widths from the `border-width`, `border`, and per-side shorthands.
/// The cascade stores shorthands verbatim (no expansion), so each source is
/// read directly; per-side longhands win over the `border` shorthand, which
/// wins over `border-width`.
///
/// W158A: the logical spellings (`border-inline-start-width`,
/// `border-block-end`, `border-inline-width`, …) resolve through `wm` onto the
/// physical side they map to. With `horizontal-tb` LTR the mapping is the
/// identity, so the result is unchanged for every pre-W158A case.
fn parse_border(style: &ComputedStyle, wm: WritingMode, decls: EdgeDecls) -> Edges {
    let mut e = Edges::default();
    if !decls.border {
        return e;
    }
    if let Some(raw) = style.get("border-width") {
        let vals = EdgeVals::<f32>::collect(raw, parse_border_token);
        match vals.as_slice() {
            [a] => e = Edges { top: *a, right: *a, bottom: *a, left: *a },
            [v, h] => e = Edges { top: *v, right: *h, bottom: *v, left: *h },
            [t, h, b] => e = Edges { top: *t, right: *h, bottom: *b, left: *h },
            [t, r, b, l, ..] => e = Edges { top: *t, right: *r, bottom: *b, left: *l },
            _ => {}
        }
    }
    // `border: <width> <style> <color>` — the width token (if any) applies to
    // all four sides.
    if let Some(raw) = style.get("border") {
        if let Some(w) = raw.split_whitespace().find_map(parse_border_token) {
            e = Edges { top: w, right: w, bottom: w, left: w };
        }
    }
    // Logical axis shorthands (`border-inline-width`, `border-block-width`).
    for axis in [PhysicalAxis::Horizontal, PhysicalAxis::Vertical] {
        if let Some(raw) = border_axis_width(style, axis, wm) {
            let vals = EdgeVals::<f32>::collect(raw, parse_border_token);
            let (start, end) = match vals.as_slice() {
                [a] => (*a, *a),
                [s, t, ..] => (*s, *t),
                _ => continue,
            };
            match axis {
                PhysicalAxis::Horizontal => {
                    e.left = start;
                    e.right = end;
                }
                PhysicalAxis::Vertical => {
                    e.top = start;
                    e.bottom = end;
                }
            }
        }
    }
    for side in [
        PhysicalSide::Top,
        PhysicalSide::Right,
        PhysicalSide::Bottom,
        PhysicalSide::Left,
    ] {
        let logical = wm.logical_side_on(side.axis(), side);
        // `border-{side}-width`, then the logical `border-{axis}-{side}-width`.
        let mut longhand = style.get(prop_names::BORDER_WIDTH[side.index()]);
        if longhand.is_none() {
            if let Some(l) = logical {
                longhand = style
                    .get(prop_names::BORDER_LOGICAL_WIDTH[l.axis_index()][l.side_index()]);
            }
        }
        if let Some(v) = longhand.and_then(parse_border_token) {
            e.set_side(side, v);
        } else if let Some(raw) = border_side_shorthand(style, side, wm) {
            if let Some(w) = raw.split_whitespace().find_map(parse_border_token) {
                e.set_side(side, w);
            }
        }
    }
    e
}

/// Lay out `doc` with pre-computed `styles` (indexed by NodeId) at the given
/// viewport width. Returns the box tree; box 0 is the synthetic root.
///
/// The viewport *height* is unknown here, so the initial containing block
/// (and therefore the `position: fixed` containing block) falls back to the
/// document height. Callers that know the real viewport height should use
/// [`layout_with_viewport`].
pub fn layout(doc: &Document, styles: &[ComputedStyle], viewport_width: f32) -> BoxTree {
    layout_with_viewport(doc, styles, viewport_width, 0.0)
}

/// Lay out `doc` at a known viewport size (W126A).
///
/// `viewport_height <= 0` means "unknown", in which case the initial
/// containing block is the document height (the pre-W126A behaviour).
///
/// W531A: in scrape/stub mode this legacy owned-return entry point still
/// materializes a clone of the cached stub tree (the return type is an owned
/// `BoxTree`). Hot callers should use [`layout_with_viewport_arc`] (O(1) Arc
/// clone on a warm stub hit) or [`with_layout_with_viewport`] (borrowed view,
/// zero clone) instead.
pub fn layout_with_viewport(
    doc: &Document,
    styles: &[ComputedStyle],
    viewport_width: f32,
    viewport_height: f32,
) -> BoxTree {
    // W409A: scrape-mode gate. No CSS cascade is consulted and no formatting
    // context runs; the stub tree answers offset/gBCR from deterministic
    // persona-seeded geometry. Default (env unset) is the exact path below.
    if stub::stub_mode_active() {
        let cfg = StubGeometryConfig::from_env().with_viewport(viewport_width, viewport_height);
        return stub::stub_box_tree_with_config(doc, &cfg);
    }
    layout_full(doc, styles, viewport_width, viewport_height)
}

/// W531A: shared/owned layout entry point — zero tree clone in stub mode.
///
/// In scrape/stub mode this returns the cached stub tree behind an `Arc`
/// (O(1) warm hit, no `BoxTree` clone); in full-compat mode it runs the exact
/// layout pass and wraps the fresh tree in an `Arc`. Same geometry as
/// [`layout_with_viewport`].
pub fn layout_with_viewport_arc(
    doc: &Document,
    styles: &[ComputedStyle],
    viewport_width: f32,
    viewport_height: f32,
) -> Arc<BoxTree> {
    if stub::stub_mode_active() {
        let cfg = StubGeometryConfig::from_env().with_viewport(viewport_width, viewport_height);
        return stub::stub_box_tree_arc(doc, &cfg);
    }
    Arc::new(layout_full(doc, styles, viewport_width, viewport_height))
}

/// W531A: borrowed layout view — zero tree clone in stub mode.
///
/// Runs `f` with a borrowed `&BoxTree`; in scrape/stub mode the tree is the
/// thread-local cached stub tree (no clone, no allocation on a warm hit), in
/// full-compat mode it is the freshly built tree. Same geometry as
/// [`layout_with_viewport`].
pub fn with_layout_with_viewport<R>(
    doc: &Document,
    styles: &[ComputedStyle],
    viewport_width: f32,
    viewport_height: f32,
    f: impl FnOnce(&BoxTree) -> R,
) -> R {
    if stub::stub_mode_active() {
        let cfg = StubGeometryConfig::from_env().with_viewport(viewport_width, viewport_height);
        return stub::with_stub_box_tree(doc, &cfg, f);
    }
    let tree = layout_full(doc, styles, viewport_width, viewport_height);
    f(&tree)
}

/// W561A: explicit-config layout entry point — passes viewport/seed from the
/// caller's `StubGeometryConfig` instead of reading process env.
///
/// In stub mode the supplied config (viewport width/height + persona seed)
/// answers deterministic geometry; in full-compat mode the effective viewport
/// dimensions feed the exact layout pass. Used by hot callers (e.g. cdp's
/// `stub_config` / per-thread persona viewport) so no process-global env
/// mutation or `getenv` happens on the hot path.
pub fn layout_with_viewport_config(
    doc: &Document,
    styles: &[ComputedStyle],
    cfg: &StubGeometryConfig,
) -> BoxTree {
    if stub::stub_mode_active() {
        return stub::stub_box_tree_with_config(doc, cfg);
    }
    let (w, h) = cfg.effective_viewport();
    layout_full(doc, styles, w, h)
}

/// W561A: shared/owned explicit-config variant (zero tree clone in stub mode).
pub fn layout_with_viewport_arc_config(
    doc: &Document,
    styles: &[ComputedStyle],
    cfg: &StubGeometryConfig,
) -> Arc<BoxTree> {
    if stub::stub_mode_active() {
        return stub::stub_box_tree_arc(doc, cfg);
    }
    let (w, h) = cfg.effective_viewport();
    Arc::new(layout_full(doc, styles, w, h))
}

/// W561A: borrowed explicit-config variant (zero tree clone in stub mode).
pub fn with_layout_with_viewport_config<R>(
    doc: &Document,
    styles: &[ComputedStyle],
    cfg: &StubGeometryConfig,
    f: impl FnOnce(&BoxTree) -> R,
) -> R {
    if stub::stub_mode_active() {
        return stub::with_stub_box_tree(doc, cfg, f);
    }
    let (w, h) = cfg.effective_viewport();
    let tree = layout_full(doc, styles, w, h);
    f(&tree)
}

/// KYVELIX-W768A: cascade + layout with **real** `@container` geometry.
///
/// Container queries are resolved against measured boxes, which do not exist
/// until layout has run — so this entry point does what a browser does, in two
/// passes:
///
/// 1. cascade with the persona stub container proxy + layout ⇒ provisional
///    box tree (this is the only pass on a page with no `@container` rules, and
///    the only pass in extraction/stub mode — no second layout);
/// 2. re-cascade with [`container::ContainerGeometry`] over pass 1's box tree,
///    then re-layout with the final styles.
///
/// Size containment (css-contain-3 §3.1, applied by the box pass) is what makes
/// this converge: a query container never sizes itself from its contents, so
/// its measured size cannot depend on the queries it answers. A container whose
/// *own* size declaration is itself container-query dependent is a cycle the
/// spec breaks by treating the query as unknown; here it settles on the pass-1
/// size (documented limitation).
///
/// Returns the final styles (indexed by `NodeId`) and the final box tree.
pub fn layout_with_container_queries(
    doc: &Document,
    sheets: &[css::StyleSheet],
    viewport_width: f32,
    viewport_height: f32,
) -> (Vec<ComputedStyle>, BoxTree) {
    let styles = css::compute_document_styles(doc, sheets);
    let tree = layout_with_viewport(doc, &styles, viewport_width, viewport_height);
    // No container queries (the overwhelming majority of pages) or no exact
    // geometry to measure: the provisional pass is already the answer.
    if stub::stub_mode_active() || !css::has_container_rules(sheets) {
        return (styles, tree);
    }
    let geo = container::ContainerGeometry::new(&styles, &tree);
    let provider: &dyn css::ContainerSizeProvider = &geo;
    let styles = css::compute_document_styles_with_containers(doc, sheets, Some(provider));
    let tree = layout_full(doc, &styles, viewport_width, viewport_height);
    (styles, tree)
}

/// Full-compat layout pass (W403A path, unchanged).
fn layout_full(
    doc: &Document,
    styles: &[ComputedStyle],
    viewport_width: f32,
    viewport_height: f32,
) -> BoxTree {
    // KYVELIX-W768A: publish the effective viewport as the extraction-lane stub
    // container proxy, so `@container` rules evaluated *without* a layout
    // provider (native-DOM `getComputedStyle`, pass 1 of the container-query
    // two-pass) see the persona viewport instead of a hard-coded 1280×720.
    css::set_container_stub_viewport(viewport_width, viewport_height);
    let mut tree = BoxTree::default();
    tree.node_to_box = vec![u32::MAX; doc.arena.len()];
    let root = LayoutBox {
        node: None,
        rect: Rect { x: 0.0, y: 0.0, width: viewport_width, height: 0.0 },
        display: Display::Block,
        parent: None,
        children: SmallVec::new(),
        meta: BoxMeta::default(),
    };
    tree.boxes.push(root);

    // Phase 1: the in-flow pass. Out-of-flow boxes (`absolute`/`fixed`) are
    // pushed at their static position and queued in `pending`; they do not
    // advance their parent's cursor. `relative`/`sticky` boxes stay in flow
    // and are queued for their offset, which needs final ancestor geometry.
    //
    // The root frame is `horizontal-tb`: the initial containing block is always
    // a horizontal writing mode (css-writing-modes-4 §5.1), so the root box's
    // flow coordinates are its physical ones and the pre-W158A geometry is
    // reproduced exactly.
    let mut pending: Vec<PendingPos<'_>> = Vec::new();
    let root_frame = FlowFrame::new(WritingMode::horizontal_tb(), 0.0, 0.0, viewport_width);
    let mut cursor = 0.0;
    // Inherited text metrics, resolved once for the whole pass (see
    // `compute_text_metrics`): the box count is bounded by the node count, so
    // both vectors are sized up front and the pass never reallocates them.
    let metrics = compute_text_metrics(doc, styles);
    // W472A: reserve only the nodes that can generate a box (elements +
    // non-whitespace text nodes) instead of the whole arena. On GitHub
    // (14.5k elements / 27.8k nodes, 19.1k boxes) this avoids ~0.8 MB of
    // unused `LayoutBox` capacity; the count is one cheap pass over the hot
    // type column plus a trim check on text slots.
    let mut box_est = 1usize;
    for (i, t) in doc.arena.node_type_array.iter().enumerate() {
        match t {
            dom::soa::NodeType::Element => box_est += 1,
            dom::soa::NodeType::Text => {
                if let Some(n) = doc.node(NodeId(i as u32)) {
                    if let Some(text) = n.data.as_text() {
                        if !text.trim().is_empty() {
                            box_est += 1;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    tree.boxes.reserve(box_est);
    if let Some(html) = doc.document_element() {
        // The root element is always block-level, so there is no inline report
        // to collect — the line boxes it forms are resolved inside the call.
        let _report = layout_node(
            doc,
            styles,
            &metrics,
            &mut tree,
            &mut pending,
            html,
            0,
            &root_frame,
            &mut cursor,
            None,
            None,
            ForcedSize::NONE,
        );
    }
    tree.boxes[0].rect.height = cursor;

    // Phase 2: resolve the queued boxes against their (now final) containing
    // blocks. Pre-order queueing guarantees a box's containing block — even
    // when that block is itself out-of-flow — is resolved first.
    let icb = initial_containing_block(&tree, viewport_width, viewport_height);
    resolve_pending(&mut tree, &pending, icb);
    tree
}

/// The initial containing block: the viewport rect at the document origin.
///
/// With a known viewport height this is the real ICB; without one the document
/// height stands in (the M2 approximation, and the pre-W126A behaviour).
fn initial_containing_block(tree: &BoxTree, viewport_width: f32, viewport_height: f32) -> Rect {
    let height = if viewport_height > 0.0 && viewport_height.is_finite() {
        viewport_height
    } else {
        tree.boxes[0].rect.height
    };
    Rect { x: 0.0, y: 0.0, width: viewport_width, height }
}

/// Range geometry (feature #37): getClientRects and getBoundingClientRect for Range objects.
pub fn range_get_client_rects(doc: &Document, styles: &[ComputedStyle], range: &Range, viewport_width: f32) -> Vec<Rect> {
    // W531A: borrowed view — no stub-tree clone in scrape mode.
    with_layout_with_viewport(doc, styles, viewport_width, 0.0, |tree| {
        let mut rects = Vec::new();

        if range.collapsed {
            return rects;
        }

        let start_node = range.start.node;
        let end_node = range.end.node;

        if start_node == end_node {
            if let Some(node) = doc.node(start_node) {
                if node.is_text() {
                    // KYVELIX-W302A: borrow the run's own payload (see the note in
                    // `layout_node`) — a text node has no descendant text.
                    let Some(text) = node.data.as_text() else { return rects };
                    let start_offset = range.start.offset.min(text.len());
                    let end_offset = range.end.offset.min(text.len());
                    if start_offset < end_offset {
                        let selected = &text[start_offset..end_offset];
                        let (w, h) = measure_text(selected, viewport_width);
                        if let Some(rect) = tree.get_bounding_rect(start_node) {
                            rects.push(Rect { x: rect.x, y: rect.y, width: w, height: h });
                        }
                    }
                }
            }
            return rects;
        }

        for &node_id in doc.children(start_node).unwrap_or(&[]) {
            if let Some(rect) = tree.get_bounding_rect(node_id) {
                rects.push(rect);
            }
        }

        rects
    })
}

pub fn range_get_bounding_client_rect(doc: &Document, styles: &[ComputedStyle], range: &Range, viewport_width: f32) -> Option<Rect> {
    let rects = range_get_client_rects(doc, styles, range, viewport_width);
    if rects.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for r in rects {
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x + r.width);
        max_y = max_y.max(r.y + r.height);
    }
    Some(Rect { x: min_x, y: min_y, width: max_x - min_x, height: max_y - min_y })
}

fn style_for<'a>(styles: &'a [ComputedStyle], id: NodeId) -> &'a ComputedStyle {
    static EMPTY: ComputedStyle = ComputedStyle::empty();
    styles.get(id.as_u32() as usize).unwrap_or(&EMPTY)
}

// ---------------------------------------------------------------------------
// Inherited property resolution (W162A)
// ---------------------------------------------------------------------------

/// The nearest declared value of an inherited property, walking up the DOM
/// from `id`.
///
/// The css cascade in this engine stores only *declared* properties — there is
/// no inheritance step — so anything the inline formatting context needs from
/// an ancestor (`font-size`, `line-height`, `text-align`) has to be resolved
/// here, against the initial value when nothing declares it.
///
/// KYVELIX-W302A: the layout pass no longer calls this — `font-size`,
/// `line-height` and `text-align` all ride the [`compute_text_metrics`]
/// pre-pass (W291A/W302A). It stays as the reference the equivalence tests
/// pin those tables against.
#[cfg(test)]
fn inherited_prop<'a>(
    doc: &'a Document,
    styles: &'a [ComputedStyle],
    id: NodeId,
    property: &str,
) -> Option<&'a str> {
    let mut cur = Some(id);
    while let Some(n) = cur {
        if let Some(v) = style_for(styles, n).get(property) {
            return Some(v);
        }
        cur = doc.parent(n);
    }
    None
}

/// The used `font-size` of `id` in px, read from the per-pass table built by
/// [`compute_text_metrics`].
///
/// The table exists because the naive form walks the ancestor chain on every
/// query — once per text run and once per block box — and each step of that
/// walk is a linear scan of the ancestor's declaration list. On a 2.5k-node
/// page that is the single largest owned-crate cost after the property-name
/// joins; one pre-order pass replaces all of it.
///
/// The pass itself only needs the font sizes while the line-height table is
/// being built (a relative line-height scales with its own node's font size),
/// so the accessor is test-only: the equivalence test below pins the table
/// against the walk it replaced.
#[cfg(test)]
#[inline]
fn used_font_size(sizes: &[f32], id: NodeId) -> f32 {
    sizes.get(id.as_u32() as usize).copied().unwrap_or(16.0)
}

/// A node's inherited `font-size` declaration in the form the used value
/// needs: percentages are kept symbolic because they resolve against the
/// *querying* node's parent, not against the node that declared them.
#[derive(Clone, Copy)]
enum FontDecl {
    /// Nothing declared anywhere up the chain — the initial 16px.
    None,
    /// A percentage (0–100 scale).
    Pct(f32),
    /// An absolute size in px (keyword or length).
    Abs(f32),
}

/// Resolve one `font-size` declaration.
fn font_decl_of(raw: &str) -> FontDecl {
    let raw = raw.trim();
    if let Some(pct) = raw.strip_suffix('%') {
        // An unparseable percentage falls back to the initial size, exactly as
        // the per-query walk did.
        return match pct.trim().parse::<f32>() {
            Ok(p) => FontDecl::Pct(p),
            Err(_) => FontDecl::None,
        };
    }
    FontDecl::Abs(font_size_abs(raw))
}

/// The absolute px size a non-percentage `font-size` keyword or length denotes.
fn font_size_abs(raw: &str) -> f32 {
    // The keywords are ASCII; only a mixed-case spelling pays for a copy.
    let lowered;
    let raw: &str = if raw.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = raw.to_ascii_lowercase();
        lowered.as_str()
    } else {
        raw
    };
    // The absolute-size keywords (css-fonts-3 §3.2): the medium=16px scale the
    // fixed cell metrics assume.
    match raw {
        "xx-small" => 10.0,
        "x-small" => 11.0,
        "small" => 13.0,
        "medium" => 16.0,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" | "xxx-large" => 32.0,
        "smaller" | "larger" => 16.0,
        _ => parse_length(Some(raw)).unwrap_or(16.0),
    }
}

/// A node's inherited `line-height` declaration in the form the used value
/// needs: the relative forms stay symbolic because they scale with the
/// *querying* node's own font size.
#[derive(Clone, Copy)]
enum LineDecl {
    /// Nothing declared anywhere up the chain — `normal`.
    None,
    /// `normal`, or an unparseable value: the fixed cell height.
    Cell,
    /// A percentage (0–100 scale).
    Pct(f32),
    /// A unitless multiplier.
    Mult(f32),
    /// An absolute length in px.
    Abs(f32),
}

/// Resolve one `line-height` declaration.
fn line_decl_of(raw: &str) -> LineDecl {
    let raw = raw.trim();
    // `normal` is matched case-insensitively; every other spelling that is not
    // a percentage or a number falls through to the same cell height, so the
    // outcome is unchanged either way.
    let lowered;
    let raw: &str = if raw.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = raw.to_ascii_lowercase();
        lowered.as_str()
    } else {
        raw
    };
    if raw == "normal" {
        return LineDecl::Cell;
    }
    if let Some(pct) = raw.strip_suffix('%') {
        // An unparseable percentage counts as 100%, exactly as before.
        return LineDecl::Pct(pct.trim().parse::<f32>().unwrap_or(100.0));
    }
    if let Ok(n) = raw.parse::<f32>() {
        return LineDecl::Mult(n);
    }
    match parse_length(Some(raw)) {
        Some(a) => LineDecl::Abs(a),
        None => LineDecl::Cell,
    }
}

/// Per-node text metrics resolved once per layout pass.
struct TextMetrics {
    /// Used `font-size` in px, indexed by `NodeId`. Consumed while the table is
    /// built — a relative `line-height` scales with its own node's font size —
    /// and kept for the equivalence tests that pin it against the per-query
    /// ancestor walk it replaced.
    #[allow(dead_code)]
    font_sizes: Vec<f32>,
    /// Used `line-height` in px, indexed by `NodeId`.
    line_heights: Vec<f32>,
    /// Computed `text-align` per node (KYVELIX-W302A): the nearest declared
    /// value up the chain, mapped onto the flow axes. Resolved in this same
    /// pre-order pass — a node is always visited after its parent — so the
    /// per-element ancestor walk `layout_node` used to run (one
    /// `ComputedStyle::get` per ancestor per element; 4.4k calls per nav on a
    /// 2.5k-node page whose `text-align` is declared once at the root) is
    /// gone, replaced by an O(1) table read.
    text_aligns: Vec<TextAlign>,
}

/// Resolve every node's used `font-size` and `line-height` in one pre-order
/// pass.
///
/// The result is indexed by `NodeId` and is exactly what the per-query
/// ancestor walks returned: the nearest declared value up the chain, with a
/// percentage resolved against the querying node's parent used size for
/// `font-size` and against the querying node's own used size for
/// `line-height` — the pre-existing behaviour, kept so no golden moves.
fn compute_text_metrics(doc: &Document, styles: &[ComputedStyle]) -> TextMetrics {
    const INITIAL: f32 = 16.0;
    let len = doc.arena.len();
    let mut font_decls = vec![FontDecl::None; len];
    let mut line_decls = vec![LineDecl::None; len];
    let mut font_sizes = vec![INITIAL; len];
    let mut line_heights = vec![CELL_HEIGHT; len];
    // KYVELIX-W302A: the resolved `text-align` per node. The initial value is
    // `start`; a node that declares any value — `inherit` included, which the
    // per-query walk stopped at — takes its own mapped value, exactly as the
    // walk did.
    let mut text_aligns = vec![TextAlign::Start; len];
    // Seed with every parentless node: each remaining node is reachable from
    // one of them, so a single walk covers the whole arena whatever order the
    // slots were allocated in — and a node is always resolved after its parent.
    let mut stack: Vec<NodeId> = Vec::new();
    for i in 0..len as u32 {
        let id = NodeId(i);
        if doc.node(id).is_some() && doc.parent(id).is_none() {
            stack.push(id);
        }
    }
    while let Some(id) = stack.pop() {
        let slot = id.as_u32() as usize;
        let parent = doc.parent(id);
        let style = style_for(styles, id);
        let font = match style.get("font-size").map(font_decl_of) {
            Some(d) => d,
            None => parent
                .and_then(|p| font_decls.get(p.as_u32() as usize).copied())
                .unwrap_or(FontDecl::None),
        };
        let line = match style.get("line-height").map(line_decl_of) {
            Some(d) => d,
            None => parent
                .and_then(|p| line_decls.get(p.as_u32() as usize).copied())
                .unwrap_or(LineDecl::None),
        };
        font_decls[slot] = font;
        line_decls[slot] = line;
        let font_size = match font {
            FontDecl::None => INITIAL,
            FontDecl::Abs(a) => a,
            FontDecl::Pct(p) => {
                let base = parent
                    .and_then(|p| font_sizes.get(p.as_u32() as usize).copied())
                    .unwrap_or(INITIAL);
                base * p / 100.0
            }
        };
        font_sizes[slot] = font_size;
        line_heights[slot] = match line {
            LineDecl::None | LineDecl::Cell => CELL_HEIGHT,
            LineDecl::Pct(p) => font_size * p / 100.0,
            LineDecl::Mult(n) => n * font_size,
            LineDecl::Abs(a) => a,
        };
        text_aligns[slot] = match style.get("text-align") {
            Some(v) => inline_layout::text_align_from(Some(v)),
            None => parent
                .and_then(|p| text_aligns.get(p.as_u32() as usize).copied())
                .unwrap_or(TextAlign::Start),
        };
        if let Some(children) = doc.children(id) {
            stack.extend_from_slice(children);
        }
    }
    TextMetrics { font_sizes, line_heights, text_aligns }
}

/// The used `line-height` of `id` in px (CSS 2.1 §10.8).
///
/// `normal` resolves to [`crate::CELL_HEIGHT`]: the M2 text metrics are fixed
/// cells, so the "font" is always one cell tall and a normal line box is one
/// cell high — which is also what keeps every pre-W162A golden unchanged.
#[inline]
fn used_line_height(metrics: &TextMetrics, id: NodeId) -> f32 {
    metrics
        .line_heights
        .get(id.as_u32() as usize)
        .copied()
        .unwrap_or(CELL_HEIGHT)
}

/// The computed `text-align` of `id`, read from the per-pass table built by
/// [`compute_text_metrics`] (KYVELIX-W302A).
///
/// The table exists for the same reason the font-size one does: the naive
/// form walks the ancestor chain on every block container — once per element
/// with inline content — and each step is a linear scan of that ancestor's
/// declaration list. The pass already visits every node parent-first, so the
/// resolution rides along for free.
#[inline]
fn used_text_align(metrics: &TextMetrics, id: NodeId) -> TextAlign {
    metrics
        .text_aligns
        .get(id.as_u32() as usize)
        .copied()
        .unwrap_or(TextAlign::Start)
}

/// A declared size on the **inline** axis: the logical `inline-size`, or the
/// physical property the inline axis maps to (`width` in horizontal writing
/// modes, `height` in vertical ones — css-writing-modes-4 §6.1).
fn declared_inline_size<'a>(style: &'a ComputedStyle, wm: WritingMode) -> Option<&'a str> {
    if let Some(v) = style.get("inline-size") {
        return Some(v);
    }
    style.get(if wm.inline_axis().is_horizontal() { "width" } else { "height" })
}

/// A declared size on the **block** axis: `block-size`, or `height`/`width`.
fn declared_block_size<'a>(style: &'a ComputedStyle, wm: WritingMode) -> Option<&'a str> {
    if let Some(v) = style.get("block-size") {
        return Some(v);
    }
    style.get(if wm.inline_axis().is_horizontal() { "height" } else { "width" })
}

/// A declared inset on a logical side: the physical longhand, or the logical
/// `inset-{axis}-{side}` spelling.
fn inset_declared<'a>(
    style: &'a ComputedStyle,
    side: LogicalSide,
    wm: WritingMode,
) -> Option<&'a str> {
    if let Some(v) = style.get(wm.physical_side(side).as_str()) {
        return Some(v);
    }
    style.get(prop_names::INSET[side.axis_index()][side.side_index()])
}

/// Lay out one DOM node into the box tree.
///
/// Returns [`None`] for a node that generated no inline-level content (a
/// block-level element, a `display: none` subtree, an empty text run, a
/// comment); returns [`Some`] with the child's line-box geometry when the node
/// was laid out as inline-level content, so the parent can form line boxes
/// from it (W162A). In-flow **block-level** boxes advance `cursor` — the
/// block-flow position within `frame`; inline-level ones never do, because
/// the line boxes advance it once the whole run is known.
///
/// W158A: the pass is written in **flow coordinates**. `frame` is the
/// containing block's content box expressed in its own writing mode, so
/// stacking boxes along the block axis and measuring them along the inline
/// axis is all this function does; `writing_mode::FlowFrame` turns the result
/// into physical coordinates. With `horizontal-tb` — every pre-W158A case —
/// the mapping is the identity and the geometry is unchanged.
///
/// W126A positioning context:
///
/// * `cb_box` — box index of the nearest *positioned* ancestor, i.e. the
///   containing block for absolutely positioned descendants (`None` = the
///   initial containing block). `relative`/`sticky` boxes resolve their own
///   insets against their parent block container instead, so they override it
///   with `parent_box`.
/// * `scrollport` — box index of the nearest scroll container (the sticky
///   positioning scrollport; `None` = the viewport).
///
/// Both are recorded per queued box and resolved in phase 2, once every
/// containing block has its final geometry.
#[allow(clippy::too_many_arguments)]
fn layout_node<'a>(
    doc: &Document,
    styles: &'a [ComputedStyle],
    metrics: &TextMetrics,
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'a>>,
    id: NodeId,
    parent_box: u32,
    frame: &FlowFrame,
    cursor: &mut f32,
    cb_box: Option<u32>,
    scrollport: Option<u32>,
    forced: ForcedSize,
) -> Option<InlineReport> {
    let node = doc.node(id)?;
    // The frame carries the parent's writing mode; inheritance is resolved
    // from it below (the cascade stores only declared properties).
    let parent_wm = frame.wm;

    if node.is_text() {
        // KYVELIX-W302A: a text node's content is its own payload — borrow it
        // instead of calling `doc.text_content`, which allocates a `String`
        // plus a walk stack for every text run (2 allocations × every text
        // node, per nav; ~2.6k allocations on a 2.5k-node page).
        let Some(text) = node.data.as_text() else { return None };
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        // W395A: one wrap scan supplies both the inline extent (widest
        // line) and the line count — the old code called wrap_text twice.
        let (max_cols, lines_u32) = wrap_text(text, frame.inline_size);
        let inline = max_cols as f32 * CELL_WIDTH;
        let lines = lines_u32 as u32;
        let line_height = used_line_height(metrics, id);
        let block = lines as f32 * line_height;
        let box_idx = push_box(
            tree,
            parent_box,
            Some(id),
            frame.place(0.0, *cursor, inline, block),
            Display::Inline,
            BoxMeta { writing_mode: parent_wm, ..BoxMeta::default() },
        );
        // W162A: report the run as an inline item instead of advancing the
        // parent's block cursor — the line boxes advance it, once every item
        // of the run is known.
        return Some(InlineReport {
            box_idx,
            inline_extent: inline,
            block_extent: block,
            baseline: line_height * inline_layout::ASCENT_RATIO,
            lines,
            prov_inline: 0.0,
            prov_block: *cursor,
        });
    }

    if !node.is_element() {
        return None;
    }

    let style = style_for(styles, id);
    let decls = EdgeDecls::of(style);
    let display_value = style.display();
    let display = match display_value {
        "none" => Display::None,
        "inline" => Display::Inline,
        "inline-block" | "inline-table" | "inline-flex" | "inline-grid" => Display::InlineBlock,
        _ => Display::Block,
    };
    if display == Display::None {
        return None;
    }
    let inline_level = matches!(display, Display::Inline | Display::InlineBlock);

    // KYVELIX-W768A: `container-type` (css-contain-3 §3.1). A query container
    // must be sized without looking at its contents — a `size` container's
    // block size is the pre-content size (declared, else 0) and a
    // shrink-to-fit query container's inline size is 0 unless declared.
    let container_kind = css::container_type(style);

    // Effective writing mode: this box's own `writing-mode` / `direction`
    // declarations, else the parent's.
    let wm = WritingMode::inherited(style.get("writing-mode"), style.get("direction"), parent_wm);

    let margin = parse_edges(style, "margin", wm, decls);
    let padding = parse_edges(style, "padding", wm, decls);
    let border = parse_border(style, wm, decls);
    let position = Position::from_computed(style.get("position").unwrap_or("static"));
    let out_of_flow = matches!(position, Position::Absolute | Position::Fixed);
    // An inline-level box joins its parent's line boxes only while it is in
    // flow: an out-of-flow one (`position: absolute`/`fixed`) is taken out of
    // them entirely and resolved against its containing block in phase 2,
    // exactly as a block-level out-of-flow box is. A *positioned* in-flow one
    // (`relative`/`sticky`) does both — it is reported as an item below and
    // still queued for its offset.
    let joins_line_boxes = inline_level && !out_of_flow;

    // Containing block for this box's own insets and percentages. Out-of-flow
    // boxes use the nearest positioned ancestor's padding box (its inline size
    // is already final; the block size is filled in before phase 2 runs);
    // `relative`/`sticky` boxes use their parent block container's content box,
    // as their formatting context defines.
    let own_cb = match position {
        Position::Relative | Position::Sticky => Some(parent_box),
        _ => cb_box,
    };
    // The containing block's extent on this box's **inline** axis — the base
    // for percentages and for the inset-stretch rule (css-writing-modes-4
    // §7.2: the rules that apply to the horizontal dimension in horizontal
    // writing modes apply to the inline dimension here).
    //
    // The axis is the *containing block's*: a percentage on a logical
    // property resolves against the corresponding logical dimension of the
    // containing block, whose writing mode need not be this box's.
    let cb_inline = own_cb
        .map(|idx| {
            let cb = &tree.boxes[idx as usize];
            cb.rect.inline_size(cb.meta.writing_mode)
        })
        .unwrap_or_else(|| tree.boxes[0].rect.inline_size(WritingMode::horizontal_tb()));

    // Used inline size. In-flow boxes keep the M2 rule (fill the containing
    // inline size); out-of-flow boxes resolve against their containing block,
    // with the inset-stretch rule for an auto inline size (phase 2 refines the
    // shrink-to-fit case from the laid-out children).
    let inline_size = if let Some(w) = forced.inline {
        w
    } else if out_of_flow {
        let start = resolve_length_px(
            inset_declared(style, LogicalSide::InlineStart, wm).unwrap_or("auto"),
            Some(cb_inline),
        );
        let end = resolve_length_px(
            inset_declared(style, LogicalSide::InlineEnd, wm).unwrap_or("auto"),
            Some(cb_inline),
        );
        match resolve_length_px(
            declared_inline_size(style, wm).unwrap_or("auto"),
            Some(cb_inline),
        ) {
            Some(w) => w,
            None => (cb_inline
                - start.unwrap_or(0.0)
                - end.unwrap_or(0.0)
                - margin.inline_sum(wm)
                - padding.inline_sum(wm)
                - border.inline_sum(wm))
            .max(0.0),
        }
    } else if inline_level {
        // W162A: an inline-level box shrink-to-fits — its inline size is the
        // widest line box its own content used (css-inline-3 §5.1, CSS 2.1
        // §10.3.2 for the shrink-to-fit rule). The provisional value is 0: the
        // real one is only known once the children have been laid out, and the
        // box is re-placed below. A *declared* inline size wins, exactly as it
        // does for a block-level box.
        parse_length(declared_inline_size(style, wm)).unwrap_or(0.0)
    } else {
        // NOTE: percentages on an in-flow box's own inline size are not
        // resolved here — the M2 pass keeps the pre-W158A rule of falling
        // back to filling the containing block (the goldens encode it). The
        // percentage *base* mapping lives in `used_value.rs`, which is the
        // pass that answers `getComputedStyle`.
        parse_length(declared_inline_size(style, wm)).unwrap_or_else(|| {
            (frame.inline_size - margin.inline_sum(wm) - padding.inline_sum(wm)).max(0.0)
        })
    };
    let inline_extent = inline_size + padding.inline_sum(wm);
    // Declared block size, if any: `auto` (or absent) resolves from the
    // children once they are laid out. The provisional value only has to be
    // good enough to anchor the child frame — see `block_shift` below.
    let declared_block = forced
        .block
        .or_else(|| parse_length(declared_block_size(style, wm)));
    let provisional_block_extent = declared_block.unwrap_or(0.0) + padding.block_sum(wm);

    // Static (in-flow) position, in the **parent's** flow coordinates:
    // distances from the frame's inline-start / block-start edges along the
    // parent's flow directions.
    //
    // The margins that offset the box are the ones on the parent's
    // inline-start / block-start *physical* sides: a box's margins are laid
    // out as physical edges around its border box, and it is the parent's
    // flow that positions that margin box. Nothing about a box's own writing
    // mode changes how its parent positions it (css-writing-modes-4 §3.1) —
    // so a `vertical-rl` box with `margin-inline-start` (= physical top)
    // inside a `horizontal-tb` parent is offset *down*, not right.
    let inline_origin = margin.side(parent_wm.inline_start());
    let block_origin = *cursor + margin.side(parent_wm.block_start());

    // The box is positioned in its parent's flow but sized in its **own**
    // writing mode, so when the two modes' axes disagree the extents have to
    // be re-expressed on the parent's axes before the box can be placed.
    // (`horizontal-tb` everywhere — every pre-W158A case — is the identity.)
    let (frame_inline_extent, frame_block_extent) =
        map_extents(wm, parent_wm, inline_extent, provisional_block_extent);

    // Resolved once: they feed the scrollport for absolutely positioned
    // descendants and the scroll-extent walk in [`crate::offset`].
    let scroll_container = is_scroll_container(style);
    let clips = clips_overflow(style);

    let mut meta = BoxMeta { padding, border, position, writing_mode: wm, flags: 0 };
    meta.set_table_cell(matches!(node.tag_name(), Some("td") | Some("th")));
    meta.set_body(node.tag_name() == Some("body"));
    meta.set_scroll_container(scroll_container);
    meta.set_clips_overflow(clips);
    let box_idx = push_box(
        tree,
        parent_box,
        Some(id),
        frame.place(inline_origin, block_origin, frame_inline_extent, frame_block_extent),
        display,
        meta,
    );

    // A positioned box establishes the containing block for its absolutely
    // positioned descendants; a scroll container establishes their scrollport.
    let child_cb = if position.is_positioned() { Some(box_idx) } else { cb_box };
    let child_scrollport = if scroll_container { Some(box_idx) } else { scrollport };

    // The frame children lay out in: this box's **content** box, in this
    // box's own writing mode.
    //
    // Both edge coordinates come from the box's own rect rather than from the
    // parent's frame: a box whose axes are swapped relative to its parent's
    // has its block-start edge on the parent's *inline* axis, which the
    // parent's frame knows nothing about. On a reversed block flow
    // (`vertical-rl`, `sideways-rl`) that edge is the far one, so it moves
    // when an auto block extent resolves — `block_shift` below carries the
    // delta to the descendants.
    //
    // W162A: an inline-level box's own inline size is the shrink-to-fit result
    // of its children, so it cannot be the space they lay out in. They get the
    // containing block's inline size instead (the M2 approximation of the
    // shrink-to-fit `available` term, CSS 2.1 §10.3.5) and the box wraps
    // around whatever they used.
    let child_inline_size = if joins_line_boxes {
        (frame.inline_size - margin.inline_sum(wm) - padding.inline_sum(wm)).max(0.0)
    } else {
        inline_size.max(0.0)
    };
    let box_rect = tree.boxes[box_idx as usize].rect;
    let inline_pad = if wm.inline_flows_forward() {
        padding.inline_start(wm)
    } else {
        -padding.inline_start(wm)
    };
    let block_pad = if wm.block_flows_forward() {
        padding.block_start(wm)
    } else {
        -padding.block_start(wm)
    };
    let child_frame = FlowFrame::new(
        wm,
        box_rect.inline_start_coord(wm) + inline_pad,
        box_rect.block_start_coord(wm) + block_pad,
        child_inline_size,
    );
    // W162A: the strut and `text-align` the line boxes are formed with. Both
    // are inherited, so they are resolved by walking up the DOM (the cascade
    // stores only declared properties).
    let strut = inline_layout::strut_for(used_line_height(metrics, id));
    let text_align = used_text_align(metrics, id);
    let first_child_box = tree.boxes.len();
    let first_child_pending = pending.len();
    let mut child_cursor = 0.0;
    // The inline-level children laid out so far, waiting for their line boxes,
    // and what those line boxes added up to.
    let mut items: SmallVec<[InlineItem; 2]> = SmallVec::new();
    let mut inline_out = InlineLayout::default();
    // W403A: flex/grid containers dispatch the shared formatting-context pass
    // instead of stacking children in the block direction. `None` (unsupported
    // writing mode) falls through to the pre-W403A block flow.
    let fc_out = if !out_of_flow && fc::is_flex_or_grid(display_value) {
        if matches!(display_value, "flex" | "inline-flex") {
            fc::layout_flex(
                doc,
                styles,
                metrics,
                tree,
                pending,
                id,
                box_idx,
                &child_frame,
                wm,
                style,
                inline_size.max(0.0),
                declared_block,
                child_cb,
                child_scrollport,
            )
        } else {
            fc::layout_grid(
                doc,
                styles,
                metrics,
                tree,
                pending,
                id,
                box_idx,
                &child_frame,
                wm,
                style,
                inline_size.max(0.0),
                declared_block,
                child_cb,
                child_scrollport,
            )
        }
    } else {
        None
    };
    if let Some(out) = &fc_out {
        child_cursor = out.block;
    }
    for &child in doc.children(id).unwrap_or(&[]) {
        if fc_out.is_some() {
            break;
        }
        if child_is_inline_level(doc, styles, child) {
            let pending_start = pending.len();
            let report = layout_node(
                doc,
                styles,
                metrics,
                tree,
                pending,
                child,
                box_idx,
                &child_frame,
                &mut child_cursor,
                child_cb,
                child_scrollport,
                ForcedSize::NONE,
            );
            if let Some(report) = report {
                items.push(report.item(pending_start, pending.len()));
            }
        } else {
            // A block-level (or out-of-flow) sibling ends the inline run: the
            // line boxes formed so far stack above it, and it — or its static
            // position, when it is out of flow — starts below them. CSS 2.1
            // §9.4.2 wraps the run in an anonymous block box to get the same
            // effect; M2 flushes the run instead, which keeps the box tree
            // free of anonymous boxes.
            flush_inline_items(
                tree,
                pending,
                &child_frame,
                wm,
                &mut items,
                &mut child_cursor,
                &mut inline_out,
                strut,
                text_align,
            );
            layout_node(
                doc,
                styles,
                metrics,
                tree,
                pending,
                child,
                box_idx,
                &child_frame,
                &mut child_cursor,
                child_cb,
                child_scrollport,
                ForcedSize::NONE,
            );
        }
    }
    flush_inline_items(
        tree,
        pending,
        &child_frame,
        wm,
        &mut items,
        &mut child_cursor,
        &mut inline_out,
        strut,
        text_align,
    );

    // W162A: an inline-level box's inline size is the shrink-to-fit result of
    // its own line boxes — the widest line they used — unless it declared one.
    // `inline_extent` above was the provisional (0, or the declared value).
    // KYVELIX-W768A: a shrink-to-fit **query container** keeps the pre-content
    // inline size (0) — inline-size containment.
    let contained_inline = container_kind.is_container()
        && inline_level
        && declared_inline_size(style, wm).is_none();
    let inline_size = if contained_inline {
        0.0
    } else if let Some(out) = &fc_out {
        if inline_level && declared_inline_size(style, wm).is_none() {
            out.inline.max(0.0)
        } else {
            inline_size
        }
    } else if inline_level && declared_inline_size(style, wm).is_none() {
        inline_out.inline_extent.max(0.0)
    } else {
        inline_size
    };
    let inline_extent = inline_size + padding.inline_sum(wm);

    // KYVELIX-W768A: size containment — a `container-type: size` box with an
    // auto block size is sized as if it had no contents (pre-content size 0);
    // its children still lay out and overflow, exactly as Chrome does. A
    // declared (or forced) block size is used as-is.
    let content_block_size = if container_kind == css::ContainerType::Size
        && declared_block.is_none()
    {
        0.0
    } else if let Some(out) = &fc_out {
        out.block
    } else {
        declared_block.unwrap_or_else(|| child_cursor.max(0.0))
    };
    let block_extent = content_block_size + padding.block_sum(wm);
    // Re-place with the final block size: on a reversed block flow
    // (`vertical-rl`, `sideways-rl`) the origin moves back by the block
    // extent, which is why the box is placed twice rather than patched.
    let (frame_inline_extent, frame_block_extent) =
        map_extents(wm, parent_wm, inline_extent, block_extent);
    let final_rect = frame.place(inline_origin, block_origin, frame_inline_extent, frame_block_extent);
    tree.boxes[box_idx as usize].rect = final_rect;

    // The block-start edge the child frame was anchored at was computed from
    // the provisional block extent, so if the real one differs every
    // descendant shifts with it. This is zero unless the box's axes are
    // swapped relative to its parent's *and* its block flow is reversed —
    // otherwise the block-start edge does not depend on the block size.
    let block_shift = final_rect.block_start_coord(wm) - box_rect.block_start_coord(wm);
    // The same holds on the inline axis for an inline-level box whose
    // shrink-to-fit inline size replaced the provisional one: on a reversed
    // inline flow (`direction: rtl`) the content box's inline-start edge is
    // the far one, so it moves when the inline size resolves.
    let inline_shift = if joins_line_boxes {
        final_rect.inline_start_coord(wm) - box_rect.inline_start_coord(wm)
    } else {
        0.0
    };
    if block_shift != 0.0 || inline_shift != 0.0 {
        let (b_dx, b_dy) = if wm.block_axis().is_horizontal() {
            (block_shift, 0.0)
        } else {
            (0.0, block_shift)
        };
        let (i_dx, i_dy) = if wm.inline_axis().is_horizontal() {
            (inline_shift, 0.0)
        } else {
            (0.0, inline_shift)
        };
        let (dx, dy) = (b_dx + i_dx, b_dy + i_dy);
        if dx != 0.0 || dy != 0.0 {
            for b in &mut tree.boxes[first_child_box..] {
                b.rect.x += dx;
                b.rect.y += dy;
            }
            for p in &mut pending[first_child_pending..] {
                p.static_x += dx;
                p.static_y += dy;
            }
        }
    }

    if out_of_flow {
        // Taken out of flow: it has no impact on the size or position of its
        // siblings or ancestors (css-position §2).
        *cursor = block_origin - margin.side(parent_wm.block_start());
    } else if !joins_line_boxes {
        *cursor = block_origin + frame_block_extent + margin.side(parent_wm.block_end());
    }
    // An inline-level box that joins the line boxes never advances the cursor
    // itself: the line boxes advance it, once the whole run is known.

    if position != Position::Static {
        pending.push(PendingPos {
            box_idx,
            kind: position,
            static_x: final_rect.x,
            static_y: final_rect.y,
            left: inset_declared(style, LogicalSide::InlineStart, wm),
            right: inset_declared(style, LogicalSide::InlineEnd, wm),
            top: inset_declared(style, LogicalSide::BlockStart, wm),
            bottom: inset_declared(style, LogicalSide::BlockEnd, wm),
            width: declared_inline_size(style, wm),
            height: declared_block_size(style, wm),
            margin: parse_edges_opt(style, "margin", wm, decls),
            wm,
            cb_box: own_cb,
            scrollport,
        });
    }

    if joins_line_boxes {
        // W162A: report the box as an inline item so the parent can form line
        // boxes from it. Its line box is its margin box on the parent's flow
        // axes, minus the block margins, which do not apply to a plain
        // `inline` box (CSS 2.1 §10.8.1).
        let (own_inline, own_block) = map_extents(wm, parent_wm, inline_extent, block_extent);
        let line_inline = own_inline + margin.inline_sum(parent_wm);
        let line_block = own_block
            + if display == Display::Inline {
                0.0
            } else {
                margin.block_sum(parent_wm)
            };
        // The item's baseline, measured from its line box's block-start edge
        // (its margin box's block-start edge). An inline-block's own baseline
        // is its first line box's (css-inline-3 §5.1), or its bottom margin
        // edge when it formed none.
        let content_baseline = inline_out.first_baseline.unwrap_or_else(|| {
            content_block_size + padding.block_sum(wm) + border.block_sum(wm)
        });
        let baseline = if wm.kind() == parent_wm.kind() {
            margin.block_start(parent_wm) + border.block_start(wm) + content_baseline
        } else {
            // Divergent axes: the box's own baseline runs along the parent's
            // *inline* axis, so it cannot align on the parent's block axis at
            // all. M2 falls back to the replaced-inline rule (css-inline-3
            // §5.2: the baseline is the bottom margin edge), which at least
            // seats the box on the line's baseline.
            line_block
        };
        return Some(InlineReport {
            box_idx,
            inline_extent: line_inline,
            block_extent: line_block,
            baseline,
            lines: inline_out.lines.max(1),
            // The provisional origin of the item's **margin box**: `frame.place`
            // was called with the margins already added, so the box's own rect
            // starts one margin in from where its margin box does.
            prov_inline: 0.0,
            prov_block: block_origin - margin.side(parent_wm.block_start()),
        });
    }

    // A block-level box, or an out-of-flow one: no inline report.
    None
}

/// True when `id` generates inline-level content: a text run, or an element
/// whose computed `display` is one of the inline-level values (W162A).
///
/// Everything else — block-level elements, `display: none`, comments and other
/// non-element non-text nodes — is laid out by the block flow and ends the
/// inline run it interrupts.
fn child_is_inline_level(doc: &Document, styles: &[ComputedStyle], id: NodeId) -> bool {
    match doc.node(id) {
        Some(node) if node.is_text() => true,
        Some(node) if node.is_element() => {
            matches!(
                style_for(styles, id).display(),
                "inline" | "inline-block" | "inline-table" | "inline-flex" | "inline-grid"
            )
        }
        _ => false,
    }
}

/// Form the line boxes for the inline-level children collected so far, place
/// every item's box in them, and advance `cursor` past them (W162A).
///
/// A no-op when `items` is empty, so a container with no inline-level content
/// — and the trailing call after the children loop — costs nothing.
#[allow(clippy::too_many_arguments)]
fn flush_inline_items(
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'_>>,
    frame: &FlowFrame,
    wm: WritingMode,
    items: &mut SmallVec<[InlineItem; 2]>,
    cursor: &mut f32,
    out: &mut InlineLayout,
    strut: (f32, f32),
    align: TextAlign,
) {
    if items.is_empty() {
        return;
    }
    let formed = inline_layout::place_lines(tree, pending, frame, wm, items, strut, align);
    *cursor += formed.block_extent;
    out.block_extent += formed.block_extent;
    out.inline_extent = out.inline_extent.max(formed.inline_extent);
    out.lines += formed.lines;
    if out.first_baseline.is_none() {
        out.first_baseline = formed.first_baseline;
    }
    items.clear();
}

/// A box whose final position is resolved after the in-flow pass (W126A).
///
/// `absolute`/`fixed` boxes are taken out of flow and positioned against
/// their containing block; `relative` boxes stay in flow and are offset from
/// their static position; `sticky` boxes stay in flow and are offset to stay
/// inside their scrollport. All of them need the *final* geometry of an
/// ancestor box (the containing block's block size, the scrollport's block
/// size), which is only known once the whole in-flow pass has run — hence the
/// deferred queue, processed in pre-order so a box's containing block is
/// always resolved before the box itself.
///
/// W158A: the inset/size/margin declarations are stored **per logical side**
/// (`left` = inline-start, `top` = block-start, …) together with the box's
/// writing mode, so phase 2 maps them onto the right physical axis. With
/// `horizontal-tb` the mapping is the identity and the fields mean what their
/// names say.
#[derive(Debug, Clone)]
pub(crate) struct PendingPos<'a> {
    /// Box index in the tree.
    box_idx: u32,
    /// Computed `position` value.
    kind: Position,
    /// Padding-box origin of the box's static (in-flow) position.
    static_x: f32,
    static_y: f32,
    /// Raw inset declarations (`None` = `auto`), resolved in phase 2.
    /// `left`/`right` are the inline-start/end insets, `top`/`bottom` the
    /// block-start/end ones. W472A: borrowed from the immutable `styles`
    /// slice instead of cloned into six `String`s per positioned box.
    left: Option<&'a str>,
    right: Option<&'a str>,
    top: Option<&'a str>,
    bottom: Option<&'a str>,
    /// Raw size declarations (`None` = `auto`): `width` on the inline axis,
    /// `height` on the block axis.
    width: Option<&'a str>,
    height: Option<&'a str>,
    /// Declared margins, with `auto` kept distinct from a resolved length.
    margin: EdgesOpt,
    /// The box's effective writing mode (W158A).
    wm: WritingMode,
    /// Containing-block box for this box's insets (`None` = the ICB).
    cb_box: Option<u32>,
    /// Scrollport box (sticky only; `None` = the viewport).
    scrollport: Option<u32>,
}

/// Phase 2 of the layout pass: resolve every queued positioned box against
/// its (now final) containing block.
///
/// W158A: the solve runs once per **logical axis** — inline and block — and
/// the results are mapped back onto the physical axes by the box's writing
/// mode. With `horizontal-tb` that is the identity, so the pre-W158A
/// arithmetic is reproduced term for term.
fn resolve_pending(tree: &mut BoxTree, pending: &[PendingPos<'_>], icb: Rect) {
    for p in pending {
        let meta = tree.boxes[p.box_idx as usize].meta;
        let cur = tree.boxes[p.box_idx as usize].rect;
        let wm = p.wm;
        let inline_horizontal = wm.inline_axis().is_horizontal();

        // The box's containing block: the viewport for `fixed`, the nearest
        // positioned ancestor's padding box for `absolute`, and the parent
        // block container's content box for `relative`/`sticky`.
        let cb = match p.kind {
            Position::Fixed => icb,
            Position::Absolute => match p.cb_box {
                Some(idx) => tree.boxes[idx as usize].rect,
                None => icb,
            },
            Position::Relative | Position::Sticky | Position::Static => match p.cb_box {
                Some(idx) => content_box(tree, idx),
                None => icb,
            },
        };
        // The containing block's origin/size on each logical axis.
        let (cb_i_origin, cb_i_size) = if inline_horizontal {
            (cb.x, cb.width)
        } else {
            (cb.y, cb.height)
        };
        let (cb_b_origin, cb_b_size) = if inline_horizontal {
            (cb.y, cb.height)
        } else {
            (cb.x, cb.width)
        };
        // The box's static origin on each logical axis.
        let (static_i, static_b) = if inline_horizontal {
            (p.static_x, p.static_y)
        } else {
            (p.static_y, p.static_x)
        };

        let (next_i, next_b, next_i_size, next_b_size) = match p.kind {
            // Out of flow: sized and positioned into the inset-modified
            // containing block (css-position §3.5 / §4).
            Position::Absolute | Position::Fixed => {
                let (extent_w, extent_h) = offset::descendant_extent(&tree.boxes[p.box_idx as usize], tree);
                // M2 has no real intrinsic sizing: min-content and max-content
                // are both the laid-out extent of the children.
                let (min_i, max_i) = if inline_horizontal {
                    (extent_w, extent_w)
                } else {
                    (extent_h, extent_h)
                };
                let (min_b, max_b) = if inline_horizontal {
                    (extent_h, extent_h)
                } else {
                    (extent_w, extent_w)
                };
                let inline = solve_axis(&AxisInput {
                    cb_origin: cb_i_origin,
                    cb_size: cb_i_size,
                    start: resolve_length_px(p.left.as_deref().unwrap_or("auto"), Some(cb_i_size)),
                    end: resolve_length_px(p.right.as_deref().unwrap_or("auto"), Some(cb_i_size)),
                    declared: resolve_length_px(p.width.as_deref().unwrap_or("auto"), Some(cb_i_size)),
                    margin_start: p.margin.inline_start(wm),
                    margin_end: p.margin.inline_end(wm),
                    border_start: meta.border.inline_start(wm),
                    border_end: meta.border.inline_end(wm),
                    padding_start: meta.padding.inline_start(wm),
                    padding_end: meta.padding.inline_end(wm),
                    static_origin: static_i,
                    min_content: min_i,
                    max_content: max_i,
                });
                let block = solve_axis(&AxisInput {
                    cb_origin: cb_b_origin,
                    cb_size: cb_b_size,
                    start: resolve_length_px(p.top.as_deref().unwrap_or("auto"), Some(cb_b_size)),
                    end: resolve_length_px(p.bottom.as_deref().unwrap_or("auto"), Some(cb_b_size)),
                    declared: resolve_length_px(p.height.as_deref().unwrap_or("auto"), Some(cb_b_size)),
                    margin_start: p.margin.block_start(wm),
                    margin_end: p.margin.block_end(wm),
                    border_start: meta.border.block_start(wm),
                    border_end: meta.border.block_end(wm),
                    padding_start: meta.padding.block_start(wm),
                    padding_end: meta.padding.block_end(wm),
                    static_origin: static_b,
                    min_content: min_b,
                    max_content: max_b,
                });
                (inline.origin, block.origin, inline.size, block.size)
            }
            // In flow, offset from the static position by the insets
            // (css-position §3.3).
            Position::Relative => {
                let di = relative_shift(p.left.as_deref(), p.right.as_deref(), cb_i_size);
                let db = relative_shift(p.top.as_deref(), p.bottom.as_deref(), cb_b_size);
                (cur.inline_origin(wm) + di, cur.block_origin(wm) + db, cur.inline_size(wm), cur.block_size(wm))
            }
            // In flow, offset to stay inside the sticky view rectangle
            // (css-position §3.4). Insets resolve against the scrollport.
            Position::Sticky => {
                let sp = match p.scrollport {
                    Some(idx) => tree.boxes[idx as usize].rect,
                    None => icb,
                };
                let (sp_i_origin, sp_i_size) = if inline_horizontal {
                    (sp.x, sp.width)
                } else {
                    (sp.y, sp.height)
                };
                let (sp_b_origin, sp_b_size) = if inline_horizontal {
                    (sp.y, sp.height)
                } else {
                    (sp.x, sp.width)
                };
                let border_i = cur.inline_size(wm) + meta.border.inline_sum(wm);
                let border_b = cur.block_size(wm) + meta.border.block_sum(wm);
                let di = sticky_axis_shift(
                    cur.inline_origin(wm) - meta.border.inline_start(wm),
                    border_i,
                    sp_i_origin,
                    sp_i_size,
                    resolve_length_px(p.left.as_deref().unwrap_or("auto"), Some(sp_i_size)),
                    resolve_length_px(p.right.as_deref().unwrap_or("auto"), Some(sp_i_size)),
                    cb_i_origin,
                    cb_i_size,
                );
                let db = sticky_axis_shift(
                    cur.block_origin(wm) - meta.border.block_start(wm),
                    border_b,
                    sp_b_origin,
                    sp_b_size,
                    resolve_length_px(p.top.as_deref().unwrap_or("auto"), Some(sp_b_size)),
                    resolve_length_px(p.bottom.as_deref().unwrap_or("auto"), Some(sp_b_size)),
                    cb_b_origin,
                    cb_b_size,
                );
                (cur.inline_origin(wm) + di, cur.block_origin(wm) + db, cur.inline_size(wm), cur.block_size(wm))
            }
            Position::Static => {
                (cur.inline_origin(wm), cur.block_origin(wm), cur.inline_size(wm), cur.block_size(wm))
            }
        };

        let b = &mut tree.boxes[p.box_idx as usize];
        // Map the solved logical geometry back onto physical axes.
        let (next_x, next_y, next_w, next_h) = if inline_horizontal {
            (next_i, next_b, next_i_size, next_b_size)
        } else {
            (next_b, next_i, next_b_size, next_i_size)
        };
        let dx = next_x - b.rect.x;
        let dy = next_y - b.rect.y;
        b.rect.x = next_x;
        b.rect.y = next_y;
        b.rect.width = next_w;
        b.rect.height = next_h;
        if dx != 0.0 || dy != 0.0 {
            let idx = p.box_idx;
            translate_descendants(tree, idx, dx, dy);
        }
    }
}

/// One axis of the out-of-flow positioning solve (css-position §3.5/§4,
/// CSS 2.1 §10.3.7 for the legacy terms).
///
/// All sizes are in the M2 box model: `size` is the **padding box** size, and
/// the border is painted outside it, so the margin box is
/// `size + margin_start + margin_end + border_start + border_end`.
#[derive(Debug, Clone, Copy)]
struct AxisInput {
    /// Containing-block origin and size on this axis.
    cb_origin: f32,
    cb_size: f32,
    /// Resolved start/end insets (`None` = `auto`).
    start: Option<f32>,
    end: Option<f32>,
    /// Declared size in px (`None` = `auto`).
    declared: Option<f32>,
    /// Declared margins (`None` = `auto`).
    margin_start: Option<f32>,
    margin_end: Option<f32>,
    /// Border and padding widths on this axis.
    border_start: f32,
    border_end: f32,
    padding_start: f32,
    padding_end: f32,
    /// The box's static (in-flow) origin on this axis.
    static_origin: f32,
    /// Intrinsic (content) sizes for shrink-to-fit.
    min_content: f32,
    max_content: f32,
}

/// The used geometry of one axis.
#[derive(Debug, Clone, Copy)]
struct AxisSolved {
    /// Used origin of the box's padding box.
    origin: f32,
    /// Used size of the box's padding box.
    size: f32,
    /// Used start margin (auto margins are solved here).
    #[allow(dead_code)]
    margin_start: f32,
    #[allow(dead_code)]
    margin_end: f32,
}

/// Solve one axis of an out-of-flow box.
fn solve_axis(ax: &AxisInput) -> AxisSolved {
    let fixed_margins = ax.margin_start.unwrap_or(0.0) + ax.margin_end.unwrap_or(0.0);
    let border = ax.border_start + ax.border_end;
    let padding = ax.padding_start + ax.padding_end;

    // 1. Used size.
    let size = match ax.declared {
        Some(w) => w + padding,
        None => match (ax.start, ax.end) {
            // Both insets definite: stretch into the inset-modified
            // containing block (css-position §4.1).
            (Some(s), Some(e)) => (ax.cb_size - s - e - fixed_margins - border).max(0.0),
            // Otherwise shrink-to-fit, clamped to the space the definite
            // insets leave (CSS 2.1 §10.3.5; `used_value.rs` models the same
            // rule for the computed-style path).
            _ => {
                let avail = (ax.cb_size - ax.start.unwrap_or(0.0) - ax.end.unwrap_or(0.0)
                    - fixed_margins
                    - border
                    - padding)
                    .max(0.0);
                let content = ax.max_content.min(avail.max(ax.min_content));
                content + padding
            }
        },
    };

    // 2. Auto margins (css-position §4.2). With an auto inset the auto
    //    margins resolve to zero; otherwise the remaining space is divided
    //    among them (equally when both are auto).
    let start_auto_margin = ax.margin_start.is_none();
    let end_auto_margin = ax.margin_end.is_none();
    let (mut margin_start, mut margin_end) = (ax.margin_start.unwrap_or(0.0), ax.margin_end.unwrap_or(0.0));
    if (start_auto_margin || end_auto_margin) && (ax.start.is_some() || ax.end.is_some()) {
        let free = (ax.cb_size - ax.start.unwrap_or(0.0) - ax.end.unwrap_or(0.0) - size
            - fixed_margins
            - border)
            .max(0.0);
        match (start_auto_margin, end_auto_margin) {
            (true, true) => {
                margin_start = free / 2.0;
                margin_end = free / 2.0;
            }
            (true, false) => margin_start = free,
            (false, true) => margin_end = free,
            (false, false) => {}
        }
    }

    // 3. Origin. A definite start inset wins over a definite end inset —
    //    over-constrained boxes ignore the end inset (ltr/ttb assumed,
    //    css-position §3.5.2) — and with both insets `auto` the box keeps its
    //    static position.
    let origin = match (ax.start, ax.end) {
        (Some(s), _) => ax.cb_origin + s + margin_start + ax.border_start,
        (None, Some(e)) => ax.cb_origin + ax.cb_size - e - margin_end - ax.border_end - size,
        (None, None) => ax.static_origin,
    };

    AxisSolved { origin, size, margin_start, margin_end }
}

/// The relative-positioning shift on one axis (css-position §3.3).
///
/// `left` moves the box by its own value; with only `right` specified the box
/// moves by the negated value; with both specified the end side is ignored
/// (over-constrained); with neither the box does not move.
fn relative_shift(start: Option<&str>, end: Option<&str>, cb_size: f32) -> f32 {
    let s = resolve_length_px(start.unwrap_or("auto"), Some(cb_size));
    if let Some(s) = s {
        return s;
    }
    let e = resolve_length_px(end.unwrap_or("auto"), Some(cb_size));
    if let Some(e) = e {
        return -e;
    }
    0.0
}

/// The sticky-positioning shift on one axis (css-position §3.4).
///
/// `static_origin`/`box_size` describe the box's **border box** at its static
/// position; `scrollport_*` is the nearest scroll container's scrollport and
/// `cb_*` the box's containing block. M2 models no scrolling, so the scroll
/// offset is always zero.
///
/// The box is shifted just enough to keep its border box inward of the
/// scrollport edges inset by the sticky offsets (the "sticky view
/// rectangle"), and never outside its containing block.
fn sticky_axis_shift(
    static_origin: f32,
    box_size: f32,
    scrollport_origin: f32,
    scrollport_size: f32,
    start: Option<f32>,
    end: Option<f32>,
    cb_origin: f32,
    cb_size: f32,
) -> f32 {
    if start.is_none() && end.is_none() {
        return 0.0; // both insets auto: no offset in this axis
    }
    // An `auto` inset is a zero inset for the view rectangle, and the end
    // inset is reduced (possibly negative) when the view rectangle would be
    // smaller than the box.
    let start_inset = start.unwrap_or(0.0);
    let mut end_inset = end.unwrap_or(0.0);
    let view = scrollport_size - start_inset - end_inset;
    if view < box_size {
        end_inset -= box_size - view;
    }
    let mut shift: f32 = 0.0;
    if start.is_some() {
        shift = shift.max(scrollport_origin + start_inset - static_origin);
    }
    if end.is_some() {
        shift = shift.min(scrollport_origin + scrollport_size - end_inset - box_size - static_origin);
    }
    // The position box stays contained within its containing block.
    let lo = (cb_origin - static_origin).min(cb_origin + cb_size - box_size - static_origin);
    let hi = (cb_origin - static_origin).max(cb_origin + cb_size - box_size - static_origin);
    shift.clamp(lo, hi)
}

/// The content box of a laid-out box: its padding box inset by its padding
/// (the containing block a `relative`/`sticky` box resolves insets against).
fn content_box(tree: &BoxTree, box_idx: u32) -> Rect {
    let b = &tree.boxes[box_idx as usize];
    Rect {
        x: b.rect.x + b.meta.padding.left,
        y: b.rect.y + b.meta.padding.top,
        width: (b.rect.width - b.meta.padding.horizontal()).max(0.0),
        height: (b.rect.height - b.meta.padding.vertical()).max(0.0),
    }
}

/// Translate a box and its whole subtree by (`dx`, `dy`).
pub(crate) fn translate_subtree(tree: &mut BoxTree, box_idx: u32, dx: f32, dy: f32) {
    let children = std::mem::take(&mut tree.boxes[box_idx as usize].children);
    let b = &mut tree.boxes[box_idx as usize];
    b.rect.x += dx;
    b.rect.y += dy;
    for child in &children {
        translate_subtree(tree, *child, dx, dy);
    }
    tree.boxes[box_idx as usize].children = children;
}

/// Translate a box's descendants (but not the box itself, which the caller has
/// already moved) by (`dx`, `dy`).
fn translate_descendants(tree: &mut BoxTree, box_idx: u32, dx: f32, dy: f32) {
    let children = std::mem::take(&mut tree.boxes[box_idx as usize].children);
    for child in &children {
        translate_subtree(tree, *child, dx, dy);
    }
    tree.boxes[box_idx as usize].children = children;
}

/// True when the box establishes a scroll container — the scrollport sticky
/// descendants are constrained by (css-overflow §3). `visible` and `clip` do
/// not scroll.
fn is_scroll_container(style: &ComputedStyle) -> bool {
    overflow_is(style, |v| !matches!(v, "visible" | "clip" | ""))
}

/// True when the box clips its own overflow to its overflow clip edge
/// (css-overflow-3 §3.1): every non-`visible` value, `clip` included. The
/// scroll-extent walk in [`crate::offset`] stops at these boxes.
fn clips_overflow(style: &ComputedStyle) -> bool {
    overflow_is(style, |v| !matches!(v, "visible" | ""))
}

/// Resolve a box's `overflow` longhands in cascade order (`overflow` first,
/// then the axis longhands that override it) and report whether any of them
/// satisfies `predicate`.
fn overflow_is(style: &ComputedStyle, predicate: impl Fn(&str) -> bool) -> bool {
    for prop in ["overflow", "overflow-x", "overflow-y"] {
        if let Some(v) = style.get(prop) {
            let v = v.trim();
            // The values are ASCII keywords, so compare in place: only a
            // mixed-case declaration pays for a lowercased copy.
            if v.bytes().any(|b| b.is_ascii_uppercase()) {
                if predicate(v.to_ascii_lowercase().as_str()) {
                    return true;
                }
            } else if predicate(v) {
                return true;
            }
        }
    }
    false
}

/// Wrap `text` at `max_width` with the fixed cell metrics: the widest line in
/// cells, and the number of line boxes it takes.
fn wrap_text(text: &str, max_width: f32) -> (usize, usize) {
    let chars_per_line = ((max_width / CELL_WIDTH).floor() as usize).max(1);
    let mut lines = 1usize;
    let mut col = 0usize;
    let mut max_cols = 0usize;
    for word in text.split_whitespace() {
        let len = word.chars().count();
        let needed = if col == 0 { len } else { col + 1 + len };
        if needed > chars_per_line && col > 0 {
            lines += 1;
            max_cols = max_cols.max(col);
            col = len.min(chars_per_line);
        } else {
            col = needed;
        }
    }
    max_cols = max_cols.max(col);
    (max_cols, lines)
}

/// Measure text with fixed cell metrics; wraps at `max_width`.
fn measure_text(text: &str, max_width: f32) -> (f32, f32) {
    let (max_cols, lines) = wrap_text(text, max_width);
    (max_cols as f32 * CELL_WIDTH, lines as f32 * CELL_HEIGHT)
}

fn push_box(
    tree: &mut BoxTree,
    parent: u32,
    node: Option<NodeId>,
    rect: Rect,
    display: Display,
    meta: BoxMeta,
) -> u32 {
    let idx = tree.boxes.len() as u32;
    tree.boxes.push(LayoutBox { node, rect, display, parent: Some(parent), children: SmallVec::new(), meta });
    tree.boxes[parent as usize].children.push(idx);
    if let Some(n) = node {
        // W472A: scratch trees (flex/grid intrinsic measurement) leave
        // `node_to_box` empty — skip the per-node map entirely there.
        if !tree.node_to_box.is_empty() {
            let slot = n.as_u32() as usize;
            if slot >= tree.node_to_box.len() {
                tree.node_to_box.resize(slot + 1, u32::MAX);
            }
            tree.node_to_box[slot] = idx;
        }
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writing_mode::WritingModeKind;
    use css::StyleSheet;
    use dom::parse_html;

    fn styled_layout(html: &str, css_text: &str, width: f32) -> (dom::document::Document, BoxTree) {
        let doc = parse_html(html);
        let sheet = StyleSheet::parse(css_text).unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let tree = layout(&doc, &styles, width);
        (doc, tree)
    }

    // -- property-name tables (W291A) ------------------------------------------

    /// The tables in [`prop_names`] must spell exactly the names the `format!`
    /// joins they replaced produced, for every family / axis / side / writing
    /// mode combination. A wrong index would silently change which declaration
    /// a lookup finds, so the whole cross product is pinned here.
    #[test]
    fn prop_name_tables_match_the_joined_spelling() {
        let modes = [
            WritingMode::new(WritingModeKind::HorizontalTb, false),
            WritingMode::new(WritingModeKind::HorizontalTb, true),
            WritingMode::new(WritingModeKind::VerticalRl, false),
            WritingMode::new(WritingModeKind::VerticalLr, false),
            WritingMode::new(WritingModeKind::SidewaysRl, false),
            WritingMode::new(WritingModeKind::SidewaysLr, false),
        ];
        for (f, family) in ["margin", "padding"].into_iter().enumerate() {
            for side in [
                PhysicalSide::Top,
                PhysicalSide::Right,
                PhysicalSide::Bottom,
                PhysicalSide::Left,
            ] {
                assert_eq!(
                    prop_names::EDGE_PHYSICAL[f][side.index()],
                    format!("{family}-{}", side.as_str()),
                    "physical edge longhand"
                );
                for wm in modes {
                    let logical = wm.logical_side_on(side.axis(), side).expect("mapped side");
                    assert_eq!(
                        prop_names::EDGE_LOGICAL[f][logical.axis_index()][logical.side_index()],
                        format!(
                            "{family}-{}-{}",
                            logical.axis_token(),
                            logical.side_token()
                        ),
                        "logical edge longhand"
                    );
                }
            }
            for axis in [PhysicalAxis::Horizontal, PhysicalAxis::Vertical] {
                for wm in modes {
                    let token = if axis == wm.inline_axis() { "inline" } else { "block" };
                    assert_eq!(
                        prop_names::AXIS_SHORTHAND[f][logical_axis_index(axis, wm)],
                        format!("{family}-{token}"),
                        "axis shorthand"
                    );
                }
            }
        }
        for side in [
            PhysicalSide::Top,
            PhysicalSide::Right,
            PhysicalSide::Bottom,
            PhysicalSide::Left,
        ] {
            assert_eq!(
                prop_names::BORDER_SIDE[side.index()],
                format!("border-{}", side.as_str())
            );
            assert_eq!(
                prop_names::BORDER_WIDTH[side.index()],
                format!("border-{}-width", side.as_str())
            );
            for wm in modes {
                let logical = wm.logical_side_on(side.axis(), side).expect("mapped side");
                assert_eq!(
                    prop_names::BORDER_LOGICAL_SIDE[logical.axis_index()][logical.side_index()],
                    format!("border-{}-{}", logical.axis_token(), logical.side_token())
                );
                assert_eq!(
                    prop_names::BORDER_LOGICAL_WIDTH[logical.axis_index()][logical.side_index()],
                    format!(
                        "border-{}-{}-width",
                        logical.axis_token(),
                        logical.side_token()
                    )
                );
            }
        }
        for side in [
            LogicalSide::InlineStart,
            LogicalSide::InlineEnd,
            LogicalSide::BlockStart,
            LogicalSide::BlockEnd,
        ] {
            assert_eq!(
                prop_names::INSET[side.axis_index()][side.side_index()],
                format!("inset-{}-{}", side.axis_token(), side.side_token())
            );
        }
    }

    /// An edge shorthand's tokens are collected inline: a 1–4 value shorthand
    /// never needs more than four slots, and unparseable tokens are dropped
    /// (they shift the remaining values, as before).
    #[test]
    fn edge_vals_collect_is_bounded_and_drops_junk() {
        let v = EdgeVals::<f32>::collect("1px 2px 3px 4px 5px", |t| parse_length(Some(t)));
        assert_eq!(v.as_slice(), &[1.0, 2.0, 3.0, 4.0]);
        let v = EdgeVals::<f32>::collect("1px oops 3px", |t| parse_length(Some(t)));
        assert_eq!(v.as_slice(), &[1.0, 3.0]);
        let v = EdgeVals::<f32>::collect("auto", |t| parse_length(Some(t)));
        assert!(v.as_slice().is_empty());
        let v = EdgeVals::<Option<f32>>::collect("auto 4px", |t| Some(parse_edge_token(t)));
        assert_eq!(v.as_slice(), &[None, Some(4.0)]);
    }

    /// The pre-computed font-size table must agree with the per-query ancestor
    /// walk it replaced, for every node of a document that exercises
    /// inheritance, keywords, percentages, lengths and the initial value.
    ///
    /// The reference walk below is the original function, reproduced verbatim
    /// and independently of the table — including its quirk that a percentage
    /// declared on an ancestor resolves against the *querying* node's parent,
    /// so an inherited percentage is applied once per level of inheritance.
    #[test]
    fn font_size_table_matches_the_ancestor_walk() {
        fn walk(doc: &dom::document::Document, styles: &[ComputedStyle], id: NodeId) -> f32 {
            const INITIAL: f32 = 16.0;
            let Some(raw) = inherited_prop(doc, styles, id, "font-size") else {
                return INITIAL;
            };
            let raw = raw.trim();
            if let Some(pct) = raw.strip_suffix('%') {
                if let Ok(pct) = pct.trim().parse::<f32>() {
                    let parent = doc.parent(id).map(|p| walk(doc, styles, p)).unwrap_or(INITIAL);
                    return parent * pct / 100.0;
                }
                return INITIAL;
            }
            match raw.to_ascii_lowercase().as_str() {
                "xx-small" => 10.0,
                "x-small" => 11.0,
                "small" => 13.0,
                "medium" => 16.0,
                "large" => 18.0,
                "x-large" => 24.0,
                "xx-large" | "xxx-large" => 32.0,
                "smaller" | "larger" => INITIAL,
                _ => parse_length(Some(raw)).unwrap_or(INITIAL),
            }
        }

        let html = "<div id='a' style='font-size: 20px'><span id='b'><i id='c'>x</i></span>\
                    <span id='d' style='font-size: 150%'>y</span></div>\
                    <p id='e' style='font-size: large'>z</p><p id='f'>w</p>\
                    <div id='g' style='font-size: 50%'><b id='h'>q</b></div>";
        let doc = parse_html(html);
        let sheet = StyleSheet::parse("").unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let metrics = compute_text_metrics(&doc, &styles);
        let sizes = &metrics.font_sizes;
        for i in 0..doc.arena.len() as u32 {
            let id = NodeId(i);
            if doc.node(id).is_none() {
                continue;
            }
            assert_eq!(
                used_font_size(sizes, id),
                walk(&doc, &styles, id),
                "font-size mismatch at node {id:?}"
            );
        }
        // Spot-check the interesting nodes.
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let d = doc.get_element_by_id("d").unwrap();
        let g = doc.get_element_by_id("g").unwrap();
        let h = doc.get_element_by_id("h").unwrap();
        assert_eq!(used_font_size(sizes, a), 20.0);
        assert_eq!(used_font_size(sizes, b), 20.0); // inherited
        assert_eq!(used_font_size(sizes, d), 30.0); // 150% of 20px
        assert_eq!(used_font_size(sizes, g), 8.0); // 50% of the root 16px
        // `h` inherits `g`'s 50%, which resolves against `h`'s parent (`g`,
        // already 8px) — the pre-existing per-level application, pinned here.
        assert_eq!(used_font_size(sizes, h), 4.0);
    }

    /// The pre-computed line-height table must agree with the per-query
    /// ancestor walk it replaced, for every node of a document that exercises
    /// `normal`, unitless multipliers, percentages, lengths and inheritance.
    #[test]
    fn line_height_table_matches_the_ancestor_walk() {
        fn walk(doc: &dom::document::Document, styles: &[ComputedStyle], id: NodeId) -> f32 {
            let font_size = used_font_size(&compute_text_metrics(doc, styles).font_sizes, id);
            match inherited_prop(doc, styles, id, "line-height").map(str::trim) {
                Some("normal") | None => CELL_HEIGHT,
                Some(raw) => {
                    if let Some(pct) = raw.strip_suffix('%') {
                        font_size * pct.trim().parse::<f32>().unwrap_or(100.0) / 100.0
                    } else if let Ok(n) = raw.parse::<f32>() {
                        n * font_size
                    } else {
                        parse_length(Some(raw)).unwrap_or(CELL_HEIGHT)
                    }
                }
            }
        }

        let html = "<div id='a' style='line-height: 1.5; font-size: 20px'>                    <span id='b'><i id='c'>x</i></span>                    <span id='d' style='line-height: 200%'>y</span></div>                    <p id='e' style='line-height: 30px'>z</p><p id='f'>w</p>                    <div id='g' style='line-height: normal'><b id='h'>q</b></div>";
        let doc = parse_html(html);
        let sheet = StyleSheet::parse("").unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let metrics = compute_text_metrics(&doc, &styles);
        for i in 0..doc.arena.len() as u32 {
            let id = NodeId(i);
            if doc.node(id).is_none() {
                continue;
            }
            assert_eq!(
                used_line_height(&metrics, id),
                walk(&doc, &styles, id),
                "line-height mismatch at node {id:?}"
            );
        }
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let d = doc.get_element_by_id("d").unwrap();
        let e = doc.get_element_by_id("e").unwrap();
        assert_eq!(used_line_height(&metrics, a), 30.0); // 1.5 × 20px
        assert_eq!(used_line_height(&metrics, b), 30.0); // inherited
        assert_eq!(used_line_height(&metrics, d), 40.0); // 200% of 20px
        assert_eq!(used_line_height(&metrics, e), 30.0); // absolute
    }

    /// The pre-computed `text-align` table must agree with the per-query
    /// ancestor walk it replaced (KYVELIX-W302A), for every node of a
    /// document that exercises inheritance, a mid-chain override, a
    /// declaration that stops the walk (`inherit` maps to `start` — it does
    /// not reach the ancestor) and case-insensitive matching.
    #[test]
    fn text_align_table_matches_the_ancestor_walk() {
        fn walk(doc: &dom::document::Document, styles: &[ComputedStyle], id: NodeId) -> TextAlign {
            inline_layout::text_align_from(inherited_prop(doc, styles, id, "text-align"))
        }

        let html = "<div id='a' style='text-align: right'>\
                    <span id='b'><i id='c'>x</i></span>\
                    <span id='d' style='text-align: center'>y</span></div>\
                    <p id='e' style='text-align: inherit'>z</p><p id='f'>w</p>\
                    <div id='g' style='text-align: JUSTIFY'><b id='h'>q</b></div>";
        let doc = parse_html(html);
        let sheet = StyleSheet::parse("").unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let metrics = compute_text_metrics(&doc, &styles);
        for i in 0..doc.arena.len() as u32 {
            let id = NodeId(i);
            if doc.node(id).is_none() {
                continue;
            }
            assert_eq!(
                used_text_align(&metrics, id),
                walk(&doc, &styles, id),
                "text-align mismatch at node {id:?}"
            );
        }
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let d = doc.get_element_by_id("d").unwrap();
        let e = doc.get_element_by_id("e").unwrap();
        let g = doc.get_element_by_id("g").unwrap();
        assert_eq!(used_text_align(&metrics, a), TextAlign::Right);
        assert_eq!(used_text_align(&metrics, b), TextAlign::Right); // inherited
        assert_eq!(used_text_align(&metrics, d), TextAlign::Center); // override
        assert_eq!(used_text_align(&metrics, e), TextAlign::Start); // `inherit` stops the walk
        assert_eq!(used_text_align(&metrics, g), TextAlign::Justify); // case-insensitive
    }

    #[test]
    fn block_stacking_vertical() {
        let (doc, tree) = styled_layout(
            "<div id='a' style='height: 10px'></div><div id='b' style='height: 20px'></div>",
            "",
            800.0,
        );
        let a = tree.get_bounding_rect(doc.get_element_by_id("a").unwrap()).unwrap();
        let b = tree.get_bounding_rect(doc.get_element_by_id("b").unwrap()).unwrap();
        assert_eq!(a.height, 10.0);
        assert_eq!(b.y, 10.0);
        assert_eq!(b.height, 20.0);
        assert_eq!(a.width, 800.0); // fills containing width
    }

    // -- writing modes (W158A) -------------------------------------------------

    #[test]
    fn vertical_rl_block_flows_right_to_left() {
        // css-writing-modes-4 §6.4: in `vertical-rl` the block flow is
        // right-to-left, so the first line box sits against the container's
        // **right** edge and each following one stacks to its left. The
        // inline axis is vertical, so `height` is the inline size and `width`
        // the block size.
        let (doc, tree) = styled_layout(
            "<div id='v' style='writing-mode: vertical-rl; width: 100px; height: 200px'>\
             <div id='a' style='height: 30px; width: 20px'></div>\
             <div id='b' style='height: 40px; width: 20px'></div></div>",
            "",
            800.0,
        );
        let v = rect_of(&doc, &tree, "v");
        let a = rect_of(&doc, &tree, "a");
        let b = rect_of(&doc, &tree, "b");
        // `width: 100px` is the block size (physical width), `height: 200px`
        // the inline size (physical height) — the physical properties are not
        // swapped by the writing mode.
        assert_eq!((v.width, v.height), (100.0, 200.0));
        assert_eq!((a.width, a.height), (20.0, 30.0));
        assert_eq!((b.width, b.height), (20.0, 40.0));
        // Both children share the container's inline-start edge (its top).
        assert_eq!(a.y, 0.0);
        assert_eq!(b.y, 0.0);
        // ...and stack leftwards from its block-start edge (its right).
        assert_eq!(a.x, 80.0);
        assert_eq!(b.x, 60.0);
    }

    #[test]
    fn vertical_lr_block_flows_left_to_right() {
        // `vertical-lr`: same axis swap, but the block flow runs forwards, so
        // the block-start edge is the container's **left** edge.
        let (doc, tree) = styled_layout(
            "<div id='v' style='writing-mode: vertical-lr; width: 100px; height: 200px'>\
             <div id='a' style='height: 30px; width: 20px'></div>\
             <div id='b' style='height: 40px; width: 20px'></div></div>",
            "",
            800.0,
        );
        let a = rect_of(&doc, &tree, "a");
        let b = rect_of(&doc, &tree, "b");
        assert_eq!((a.width, a.height), (20.0, 30.0));
        assert_eq!(a.x, 0.0);
        assert_eq!(b.x, 20.0);
    }

    #[test]
    fn vertical_mode_swaps_axes_of_a_divergent_child() {
        // A `vertical-rl` box inside a `horizontal-tb` parent keeps its own
        // physical dimensions: `height: 50px` is its inline size (physical
        // height), and its auto block size shrink-wraps the text run.
        let (doc, tree) = styled_layout(
            "<div id='p' style='height: 60px'>\
             <div id='c' style='writing-mode: vertical-rl; height: 50px'>hi</div></div>",
            "",
            800.0,
        );
        let c = rect_of(&doc, &tree, "c");
        assert_eq!(c.height, 50.0);
        assert!(c.width > 0.0 && c.width < 50.0, "shrink-to-fit width: {}", c.width);
        // The parent's flow still positions it: top-left of the parent's
        // content box, no margins.
        assert_eq!((c.x, c.y), (0.0, 0.0));
    }

    #[test]
    fn vertical_mode_auto_block_size_grows_from_the_block_start_edge() {
        // The block-start edge of a reversed block flow is the far edge, and
        // it is not known until the auto block size resolves — so the content
        // has to move with it. Here the text run must end up flush against
        // the container's right edge, not spilling out to the left of it.
        let (doc, tree) = styled_layout(
            "<div id='c' style='writing-mode: vertical-rl; height: 50px'>hi</div>",
            "",
            800.0,
        );
        let c = rect_of(&doc, &tree, "c");
        // The text box is a descendant: find it through the box tree.
        let idx = tree.box_index_for_node(doc.get_element_by_id("c").unwrap()).unwrap();
        let text_idx = *tree.boxes[idx as usize]
            .children
            .first()
            .expect("text run box");
        let text = tree.boxes[text_idx as usize].rect;
        assert_eq!(text.x + text.width, c.x + c.width);
        assert_eq!(text.y, c.y);
    }

    #[test]
    fn vertical_mode_percentage_resolves_on_the_inline_axis() {
        // css-writing-modes-4 §7.2: a percentage on the inline axis resolves
        // against the containing block's **inline** size, which in a vertical
        // mode is its physical height — not its width.
        //
        // Out-of-flow, because the M2 in-flow pass does not resolve
        // percentages on a box's own size (see the note in `layout_node`);
        // the used-value pass owns that, and `used_value.rs` tests the axis
        // mapping directly.
        let (doc, tree) = styled_layout(
            "<div id='v' style='position: relative; writing-mode: vertical-rl; \
             width: 100px; height: 200px'>\
             <div id='a' style='position: absolute; height: 50%; width: 60px'></div></div>",
            "",
            800.0,
        );
        let a = rect_of(&doc, &tree, "a");
        assert_eq!(a.height, 100.0); // 50% of the container's 200px inline size
        assert_eq!(a.width, 60.0); // the declared block size
    }

    #[test]
    fn logical_properties_map_through_the_writing_mode() {
        // `inline-size` / `margin-inline-start` are logical: they follow the
        // box's own writing mode, so in `vertical-rl` `margin-inline-start`
        // is the physical **top** margin and offsets the box downwards inside
        // its (horizontal) parent.
        let (doc, tree) = styled_layout(
            "<div id='p' style='height: 60px'>\
             <div id='c' style='writing-mode: vertical-rl; inline-size: 40px; \
              margin-inline-start: 10px'>hi</div></div>",
            "",
            800.0,
        );
        let c = rect_of(&doc, &tree, "c");
        assert_eq!(c.height, 40.0); // inline-size = physical height
        assert_eq!(c.y, 10.0); // margin-inline-start = physical top
    }

    #[test]
    fn vertical_mode_absolute_box_uses_an_inline_containing_block() {
        // The shape of WPT getComputedStyle-inset-inline-containing-block-
        // vertical: a `vertical-rl` container holding a `position: relative`
        // inline box, which is the containing block of an absolutely
        // positioned child. The child's insets resolve against the inline
        // box's *physical* rect, and its static position is where the
        // right-to-left block flow puts it.
        let (doc, tree) = styled_layout(
            "<div id='container' style='writing-mode: vertical-rl; width: 200px; height: 200px'>             <span id='icb' style='position: relative'>xx             <div id='oof' style='position: absolute; width: 30px; height: 10px'></div></span></div>",
            "",
            800.0,
        );
        let container = rect_of(&doc, &tree, "container");
        let icb = rect_of(&doc, &tree, "icb");
        let oof = rect_of(&doc, &tree, "oof");
        // The container is a plain 200x200 box; the mode does not change its
        // own physical size.
        assert_eq!(container.width, 200.0);
        assert_eq!(container.height, 200.0);
        // W162A: the inline box shrink-wraps. Its inline extent runs down the
        // container's height and is the width of "xx" — and in vertical-rl the
        // block flow starts at the right, so it hugs x = 200 - 16. Before
        // W162A it filled the containing inline size (200) instead, which is
        // what a block-level box does; an inline-level one wraps its content.
        assert_eq!(icb.height, 16.0);
        assert_eq!(icb.width, 16.0);
        assert_eq!(icb.x + icb.width, 200.0);
        // The abspos child keeps its declared physical size and sits at its
        // static position: one block extent to the left of the inline box,
        // sharing its inline-start (top) edge.
        assert_eq!(oof.width, 30.0);
        assert_eq!(oof.height, 10.0);
        assert_eq!(oof.x + oof.width, icb.x);
        assert_eq!(oof.y, icb.y);
        // Which is what makes the resolved `right`/`bottom` the harness
        // asserts come out as the inline box's physical width/height.
        let offset_left = oof.x - icb.x;
        let offset_top = oof.y - icb.y;
        assert_eq!(icb.width - (offset_left + oof.width), 16.0);
        assert_eq!(icb.height - (offset_top + oof.height), 6.0);
    }

    #[test]
    fn horizontal_tb_is_unchanged_by_the_flow_refactor() {
        // The identity case: with no `writing-mode` declaration anywhere the
        // flow-coordinate pass must produce exactly the pre-W158A geometry.
        let (doc, tree) = styled_layout(
            "<div id='a' style='height: 10px'></div><div id='b' style='height: 20px'></div>",
            "",
            800.0,
        );
        let a = rect_of(&doc, &tree, "a");
        let b = rect_of(&doc, &tree, "b");
        assert_eq!((a.x, a.y, a.width, a.height), (0.0, 0.0, 800.0, 10.0));
        assert_eq!((b.x, b.y, b.width, b.height), (0.0, 10.0, 800.0, 20.0));
    }

    #[test]
    fn margin_and_padding() {
        let (doc, tree) = styled_layout(
            "<div id='a' style='margin: 10px; padding: 5px; height: 10px'></div>",
            "",
            800.0,
        );
        let r = tree.get_bounding_rect(doc.get_element_by_id("a").unwrap()).unwrap();
        assert_eq!(r.x, 10.0);
        assert_eq!(r.y, 10.0);
        assert_eq!(r.width, 800.0 - 20.0); // margins subtracted
        assert_eq!(r.height, 20.0); // content 10 + padding 5+5
    }

    #[test]
    fn stylesheet_drives_layout() {
        let (doc, tree) = styled_layout(
            "<div id='a'></div>",
            "#a { width: 100px; height: 50px; margin-top: 7px }",
            800.0,
        );
        let r = tree.get_bounding_rect(doc.get_element_by_id("a").unwrap()).unwrap();
        assert_eq!(r.y, 7.0);
        assert_eq!(r.width, 100.0);
        assert_eq!(r.height, 50.0);
    }

    #[test]
    fn text_line_breaking_cell_metrics() {
        let (doc, tree) = styled_layout("<p id='t'>hello world foo bar</p>", "", 800.0);
        let r = tree.get_bounding_rect(doc.get_element_by_id("t").unwrap()).unwrap();
        // 19 chars fit on one line at 800px containing width; the block-level
        // <p> fills the containing width (CSS 2.1 block layout).
        assert_eq!(r.height, CELL_HEIGHT);
        assert_eq!(r.width, 800.0);
    }

    #[test]
    fn text_wraps_when_narrow() {
        let (doc, tree) = styled_layout("<p id='t'>aaaa bbbb</p>", "", 40.0);
        let r = tree.get_bounding_rect(doc.get_element_by_id("t").unwrap()).unwrap();
        // 5 chars per line at 40px; "aaaa bbbb" (9 chars + space) wraps to 2 lines
        assert_eq!(r.height, 2.0 * CELL_HEIGHT);
    }

    #[test]
    fn display_none_produces_no_box() {
        let (doc, tree) = styled_layout(
            "<div id='a' style='display: none'></div><div id='b' style='height: 5px'></div>",
            "",
            800.0,
        );
        assert!(tree.get_bounding_rect(doc.get_element_by_id("a").unwrap()).is_none());
        let b = tree.get_bounding_rect(doc.get_element_by_id("b").unwrap()).unwrap();
        assert_eq!(b.y, 0.0);
    }

    #[test]
    fn nested_blocks_accumulate_height() {
        let (doc, tree) = styled_layout(
            "<div id='outer'><div id='inner' style='height: 30px'></div></div><div id='next' style='height: 1px'></div>",
            "",
            800.0,
        );
        let outer = tree.get_bounding_rect(doc.get_element_by_id("outer").unwrap()).unwrap();
        let next = tree.get_bounding_rect(doc.get_element_by_id("next").unwrap()).unwrap();
        assert_eq!(outer.height, 30.0);
        assert_eq!(next.y, 30.0);
    }

    // -- out-of-flow positioning (W126A) ------------------------------------

    fn styled_layout_vp(
        html: &str,
        css_text: &str,
        width: f32,
        height: f32,
    ) -> (dom::document::Document, BoxTree) {
        let doc = parse_html(html);
        let sheet = StyleSheet::parse(css_text).unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let tree = layout_with_viewport(&doc, &styles, width, height);
        (doc, tree)
    }

    fn rect_of(doc: &dom::document::Document, tree: &BoxTree, id: &str) -> Rect {
        tree.get_bounding_rect(doc.get_element_by_id(id).unwrap()).unwrap()
    }

    #[test]
    fn absolute_with_all_insets() {
        // rel's padding box (200x100 content + 10px padding) is abs's
        // containing block; abs declares all four insets *and* a definite
        // size, so it is over-constrained and `right`/`bottom` are ignored.
        let (doc, tree) = styled_layout(
            "<div id='rel'><div id='abs'></div></div><div id='after' style='height: 5px'></div>",
            "#rel { position: relative; margin: 0; padding: 10px; border: 2px solid; \
             width: 200px; height: 100px } \
             #abs { position: absolute; left: 10%; top: 20px; right: 40px; bottom: 50px; \
             width: 50px; height: 60px; border: 3px solid }",
            800.0,
        );
        // The containing block is rel's padding box: 200 + 10 + 10 = 220 wide.
        // `left: 10%` resolves against it (W104A) to 22px, and the inset
        // positions the *margin box* edge, so with a 3px border the padding
        // box starts at 22 + 3 = 25.
        let abs = rect_of(&doc, &tree, "abs");
        assert_eq!(abs.x, 25.0);
        assert_eq!(abs.y, 23.0); // top 20 + border-top 3
        assert_eq!(abs.width, 50.0); // padding box = content + padding
        assert_eq!(abs.height, 60.0);
        // right/bottom are ignored (over-constrained), not subtracted.
        let bb = crate::offset::bounding_client_rect_for_node(
            doc.get_element_by_id("abs").unwrap(),
            &tree,
        )
        .unwrap();
        assert_eq!(bb.x, 22.0);
        assert_eq!(bb.y, 20.0);
        // abs is out of flow: it does not advance rel's height (100 + 20
        // padding = 120), so the following sibling stacks right below rel.
        assert_eq!(rect_of(&doc, &tree, "rel").height, 120.0);
        assert_eq!(rect_of(&doc, &tree, "after").y, 120.0);
    }

    #[test]
    fn absolute_auto_insets_use_static_position() {
        // No insets at all: the box keeps its static (in-flow) position, and
        // being out of flow it does not contribute to its parent's height.
        let (doc, tree) = styled_layout(
            "<div id='wrap' style='padding: 7px; height: 30px'><div id='abs'></div></div>\
             <div id='after' style='height: 5px'></div>",
            "#abs { position: absolute; width: 60px; height: 20px }",
            800.0,
        );
        // Static position = wrap's content origin (padding 7 on both axes).
        let abs = rect_of(&doc, &tree, "abs");
        assert_eq!(abs.x, 7.0);
        assert_eq!(abs.y, 7.0);
        assert_eq!(abs.width, 60.0);
        assert_eq!(abs.height, 20.0);
        // wrap's height is its own content height plus padding, unaffected.
        assert_eq!(rect_of(&doc, &tree, "wrap").height, 30.0 + 14.0);
        assert_eq!(rect_of(&doc, &tree, "after").y, 44.0);
    }

    #[test]
    fn absolute_auto_width_shrinks_to_fit() {
        // `width: auto` with no definite insets: the box shrink-wraps its
        // content instead of filling the containing block (css-position §4.1).
        // M2 has no real intrinsic sizing, so the laid-out extent of the
        // children stands in for the max-content size.
        let (doc, tree) = styled_layout(
            "<div id='abs'>hello</div>",
            "#abs { position: absolute; left: 10px; top: 10px }",
            800.0,
        );
        let abs = rect_of(&doc, &tree, "abs");
        assert_eq!(abs.x, 10.0);
        assert_eq!(abs.y, 10.0);
        assert_eq!(abs.width, 5.0 * CELL_WIDTH); // "hello", not 800px
        assert_eq!(abs.height, CELL_HEIGHT);
    }

    #[test]
    fn fixed_positions_against_viewport() {
        // A known viewport height makes the initial containing block the real
        // viewport, not the document height.
        let (doc, tree) = styled_layout_vp(
            "<div id='rel'><div id='fx'></div><div id='fx2'></div></div>",
            "#rel { position: relative; margin: 30px; width: 100px; height: 50px } \
             #fx { position: fixed; left: 5px; top: 6px; width: 10px; height: 10px } \
             #fx2 { position: fixed; right: 10px; bottom: 20px; width: 30px; height: 40px }",
            800.0,
            600.0,
        );
        // rel's padding box starts at (30,30): an *absolute* box would land
        // there, but a fixed box resolves against the viewport instead.
        let fx = rect_of(&doc, &tree, "fx");
        assert_eq!(fx.x, 5.0);
        assert_eq!(fx.y, 6.0);
        // End insets resolve against the viewport size (800x600), proving the
        // real viewport height is used rather than the document height.
        let fx2 = rect_of(&doc, &tree, "fx2");
        assert_eq!(fx2.x, 800.0 - 10.0 - 30.0);
        assert_eq!(fx2.y, 600.0 - 20.0 - 40.0);
        // Neither fixed box is in flow, so rel keeps its own size.
        assert_eq!(rect_of(&doc, &tree, "rel").height, 50.0);
    }

    #[test]
    fn sticky_offsets_within_scrollport() {
        // M2 models no scrolling, so at scroll 0 a sticky box whose static
        // position sits above the sticky line is pushed down to it.
        let (doc, tree) = styled_layout(
            "<div id='sc'><div id='st'></div></div>",
            "#sc { overflow: hidden; width: 400px; height: 100px } \
             #st { position: sticky; top: 10px; height: 30px }",
            800.0,
        );
        let st = rect_of(&doc, &tree, "st");
        // Static position is (0,0) inside the scrollport; `top: 10px` pulls
        // the box down to 10px from the scrollport's top edge.
        assert_eq!(st.x, 0.0); // no inline inset → no inline shift
        assert_eq!(st.y, 10.0);
        assert_eq!(st.width, 400.0); // stays in flow, fills the container
        assert_eq!(st.height, 30.0);
        // The scroll container itself is untouched by the sticky offset.
        assert_eq!(rect_of(&doc, &tree, "sc").height, 100.0);
    }

    #[test]
    fn offset_parent_chain_through_positioned_ancestor() {
        let (doc, tree) = styled_layout(
            "<div id='outer'><div id='mid'><div id='leaf'></div></div></div>",
            "#outer { position: relative; margin: 0; padding: 5px; width: 200px; height: 100px } \
             #mid { position: absolute; left: 10px; top: 15px; padding: 3px; \
             width: 50px; height: 40px } \
             #leaf { width: 20px; height: 10px }",
            800.0,
        );
        let box_of = |id: &str| tree.box_index_for_node(doc.get_element_by_id(id).unwrap()).unwrap();
        let (outer, mid, leaf) = (box_of("outer"), box_of("mid"), box_of("leaf"));
        let body = tree.boxes.iter().position(|b| b.meta.is_body()).map(|i| i as u32).unwrap();
        // leaf → mid (absolute) → outer (relative) → body → null.
        assert_eq!(crate::offset::offset_parent(leaf, &tree), Some(mid));
        assert_eq!(crate::offset::offset_parent(mid, &tree), Some(outer));
        assert_eq!(crate::offset::offset_parent(outer, &tree), Some(body));
        assert_eq!(crate::offset::offset_parent(body, &tree), None);

        // mid is positioned against outer's padding box (origin (0,0)):
        // padding box at (10,15), 50+6 wide, 40+6 tall.
        assert_eq!(rect_of(&doc, &tree, "mid").x, 10.0);
        assert_eq!(rect_of(&doc, &tree, "mid").y, 15.0);
        // leaf sits at mid's content origin, so its offsets relative to mid's
        // padding edge are exactly mid's padding.
        let g = crate::offset::offset_geometry_for_node(doc.get_element_by_id("leaf").unwrap(), &tree)
            .unwrap();
        assert_eq!(g.offset_parent, Some(mid));
        assert_eq!(g.offset_left, 3.0);
        assert_eq!(g.offset_top, 3.0);
    }

    // -- inline formatting context (W162A) ------------------------------------

    /// Box index of the text-run box generated by `box_idx`'s first text child.
    fn text_box_of(doc: &Document, tree: &BoxTree, box_idx: u32) -> u32 {
        *tree.boxes[box_idx as usize]
            .children
            .iter()
            .find(|&&c| {
                tree.boxes[c as usize]
                    .node
                    .is_some_and(|n| doc.node(n).is_some_and(|n| n.is_text()))
            })
            .expect("text run box")
    }

    #[test]
    fn inline_siblings_share_one_line_box() {
        // CSS 2.1 §9.4.2: inline-level boxes flow along the inline axis of the
        // line boxes their block container forms — they do not stack down the
        // block axis the way block-level boxes do.
        let (doc, tree) =
            styled_layout("<p id='p'>aa<b id='b'>bb</b>cc</p>", "", 800.0);
        let p = tree.box_index_for_node(doc.get_element_by_id("p").unwrap()).unwrap();
        let b = tree.box_index_for_node(doc.get_element_by_id("b").unwrap()).unwrap();
        // Three items on one line box: "aa" (16px), <b>bb</b> (16px), "cc"
        // (16px) — each starting where the previous one ended.
        let kids = tree.boxes[p as usize].children.clone();
        assert_eq!(kids.len(), 3, "one box per inline-level child");
        let rects: Vec<Rect> = kids.iter().map(|&k| tree.boxes[k as usize].rect).collect();
        assert_eq!(rects[0].x, 0.0);
        assert_eq!(rects[1].x, 16.0);
        assert_eq!(rects[2].x, 32.0);
        // The <b> box shrink-wraps its own text run rather than filling the
        // containing inline size.
        assert_eq!(tree.boxes[b as usize].rect.width, 16.0);
        // One line box tall, and the <p> is exactly that tall.
        for r in &rects {
            assert_eq!(r.y, 0.0);
            assert_eq!(r.height, CELL_HEIGHT);
        }
        assert_eq!(rect_of(&doc, &tree, "p").height, CELL_HEIGHT);
    }

    #[test]
    fn inline_run_wraps_at_the_containing_inline_size() {
        // The line boxes break at the container's inline size, and the
        // container grows to hold every one of them.
        let (doc, tree) = styled_layout("<p id='p'>aaaa bbbb cccc</p>", "", 40.0);
        let p = rect_of(&doc, &tree, "p");
        // 5 cells per line at 40px: "aaaa" | "bbbb" | "cccc" — three line boxes.
        assert_eq!(p.height, 3.0 * CELL_HEIGHT);
        assert_eq!(p.width, 40.0);
    }

    #[test]
    fn inline_siblings_after_a_wrapping_run_start_on_a_new_line() {
        // A text run that wraps owns the rest of its own line boxes, so the
        // inline sibling that follows it starts on a fresh one.
        let (doc, tree) = styled_layout("<p id='p'>aaaa bbbb<b id='b'>cc</b></p>", "", 40.0);
        let p = rect_of(&doc, &tree, "p");
        let b = rect_of(&doc, &tree, "b");
        // "aaaa bbbb" wraps to two lines; <b>cc</b> is a third.
        assert_eq!(p.height, 3.0 * CELL_HEIGHT);
        assert_eq!(b.y, 2.0 * CELL_HEIGHT);
        assert_eq!(b.x, 0.0);
    }

    #[test]
    fn text_align_offsets_the_line_box() {
        // `text-align` is inherited, so a declaration on an ancestor reaches
        // the line boxes its descendant forms.
        let (doc, tree) = styled_layout(
            "<div id='d' style='text-align: right'>hi</div>",
            "",
            200.0,
        );
        let d = tree.box_index_for_node(doc.get_element_by_id("d").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, d);
        // "hi" is 16px wide in a 200px container: right-aligned puts it at 184.
        assert_eq!(tree.boxes[text as usize].rect.x, 184.0);

        let (doc, tree) =
            styled_layout("<div id='d' style='text-align: center'>hi</div>", "", 200.0);
        let d = tree.box_index_for_node(doc.get_element_by_id("d").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, d);
        assert_eq!(tree.boxes[text as usize].rect.x, 92.0);
    }

    #[test]
    fn text_align_is_inherited_from_an_ancestor() {
        let (doc, tree) = styled_layout(
            "<div id='outer' style='text-align: right'><p id='p'>hi</p></div>",
            "",
            200.0,
        );
        let p = tree.box_index_for_node(doc.get_element_by_id("p").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, p);
        assert_eq!(tree.boxes[text as usize].rect.x, 184.0);
    }

    #[test]
    fn line_height_strut_floors_the_line_box() {
        // CSS 2.1 §10.8.1: the strut — the container's own line-height — is a
        // floor on every line box it forms, and the text run's own box is as
        // tall as its used line-height.
        let (doc, tree) = styled_layout(
            "<p id='p' style='line-height: 40px'>hi</p>",
            "",
            800.0,
        );
        assert_eq!(rect_of(&doc, &tree, "p").height, 40.0);
        let pidx = tree.box_index_for_node(doc.get_element_by_id("p").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, pidx);
        let t = tree.boxes[text as usize].rect;
        assert_eq!(t.height, 40.0);
        assert_eq!(t.y, 0.0);
    }

    #[test]
    fn strut_floors_a_shorter_inline_item() {
        // The strut is the *container's* line-height, so an inline item with a
        // smaller one of its own is baseline-aligned inside a taller line box
        // rather than stretching it.
        let (doc, tree) = styled_layout(
            "<p id='p' style='line-height: 40px'>\
             <span id='s' style='line-height: 16px'>hi</span></p>",
            "",
            800.0,
        );
        assert_eq!(rect_of(&doc, &tree, "p").height, 40.0);
        let s = rect_of(&doc, &tree, "s");
        // The line's baseline sits 0.8 × 40 = 32 below its top; the span's own
        // baseline is 12.8 below its top, so its top is at 32 - 12.8 = 19.2.
        assert_eq!(s.height, 16.0);
        assert_eq!(s.y, 32.0 - CELL_HEIGHT * 0.8);
    }

    #[test]
    fn line_height_unitless_multiplier_resolves_against_the_font_size() {
        let (doc, tree) = styled_layout(
            "<p id='p' style='font-size: 20px; line-height: 2'>hi</p>",
            "",
            800.0,
        );
        assert_eq!(rect_of(&doc, &tree, "p").height, 40.0);
    }

    #[test]
    fn inline_block_shrinks_to_fit_and_keeps_its_vertical_margins() {
        // An `inline-block` is an atomic inline-level box: it shrink-wraps its
        // content, keeps its vertical margins inside the line box, and does
        // not advance its container's block cursor.
        let (doc, tree) = styled_layout(
            "<p id='p'>x<span id='ib' \
             style='display: inline-block; margin: 4px; padding: 2px'>hi</span></p>",
            "",
            800.0,
        );
        let ib = rect_of(&doc, &tree, "ib");
        // Content 16px + padding 4px; the horizontal margins sit outside the
        // border box and only widen the line box.
        assert_eq!(ib.width, 20.0);
        assert_eq!(ib.height, 20.0);
        // One line box: the strut (16) floored by the inline-block's 20px
        // border box + its 8px of vertical margins = 28.
        assert_eq!(rect_of(&doc, &tree, "p").height, 28.0);
        // "x" (8px) then the inline-block's margin box at inline 8, so its
        // padding box starts 4px further in.
        assert_eq!(ib.x, 12.0);
        // Its baseline is its first line box's (12.8 below its content top),
        // which is 4 + 12.8 = 16.8 below its margin box's top — and that is
        // exactly the line's ascent, so the margin box starts at the line's
        // top and the padding box one margin in.
        assert_eq!(ib.y, 4.0);
    }

    #[test]
    fn inline_block_containing_block_for_absolutely_positioned_children() {
        // The WPT getComputedStyle-insets-relpos-inline shape: a relpos inline
        // box is the containing block of its abspos children, and its
        // shrink-to-fit inline size is what their insets resolve against.
        let (doc, tree) = styled_layout(
            "<div id='ifc' style='width: 400px'><span id='s' \
             style='position: relative'>ipsum dolor\
             <div id='t' style='position: absolute; left: 0; width: 30px; \
              height: 10px'></div></span></div>",
            "",
            800.0,
        );
        let s = rect_of(&doc, &tree, "s");
        let t = rect_of(&doc, &tree, "t");
        // "ipsum dolor" measures 11 cells (the inter-word space is a break
        // opportunity, not a painted column, in the fixed cell metrics).
        assert_eq!(s.width, 88.0);
        assert_eq!(s.height, CELL_HEIGHT);
        // The abspos child's inline-start inset resolves against the inline
        // box's padding box, so it starts at its inline-start edge.
        assert_eq!(t.x, s.x);
        assert_eq!(t.width, 30.0);
    }

    #[test]
    fn block_sibling_stacks_below_the_inline_run() {
        // CSS 2.1 §9.4.2: a block-level sibling of inline content starts below
        // the line boxes the inline content formed.
        let (doc, tree) = styled_layout(
            "<div id='d'>hi<div id='b' style='height: 10px'></div></div>",
            "",
            800.0,
        );
        let d = tree.box_index_for_node(doc.get_element_by_id("d").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, d);
        assert_eq!(tree.boxes[text as usize].rect.y, 0.0);
        assert_eq!(rect_of(&doc, &tree, "b").y, CELL_HEIGHT);
        assert_eq!(rect_of(&doc, &tree, "d").height, CELL_HEIGHT + 10.0);
    }

    #[test]
    fn out_of_flow_sibling_starts_below_the_inline_run() {
        // An out-of-flow sibling does not join the line boxes, but its static
        // position is where the inline content left the block flow.
        let (doc, tree) = styled_layout(
            "<div id='d'>hi<div id='o' style='position: absolute; width: 30px; \
             height: 10px'></div></div>",
            "",
            800.0,
        );
        let o = rect_of(&doc, &tree, "o");
        assert_eq!(o.y, CELL_HEIGHT);
        assert_eq!(o.x, 0.0);
    }

    #[test]
    fn out_of_flow_inline_box_is_taken_out_of_the_line_boxes() {
        // css-position §2: an absolutely positioned inline-level box does not
        // join the line boxes — phase 2 resolves it against its containing
        // block, and the inline content flows as if it were not there.
        let (doc, tree) = styled_layout(
            "<div id='d'>aa<span id='o' style='position: absolute; left: 20px; \
             top: 30px; width: 40px; height: 10px'></span>bb</div>",
            "",
            800.0,
        );
        let o = rect_of(&doc, &tree, "o");
        assert_eq!(o.x, 20.0);
        assert_eq!(o.y, 30.0);
        assert_eq!(o.width, 40.0);
        assert_eq!(o.height, 10.0);
        // "aa" and "bb" still share one line box, 16px apart: the
        // out-of-flow box took no space in it.
        let d = tree.box_index_for_node(doc.get_element_by_id("d").unwrap()).unwrap();
        let runs: Vec<f32> = tree.boxes[d as usize]
            .children
            .iter()
            .filter(|&&c| {
                tree.boxes[c as usize]
                    .node
                    .is_some_and(|n| doc.node(n).is_some_and(|n| n.is_text()))
            })
            .map(|&c| tree.boxes[c as usize].rect.x)
            .collect();
        assert_eq!(runs, vec![0.0, 16.0]);
        assert_eq!(rect_of(&doc, &tree, "d").height, CELL_HEIGHT);
    }

    #[test]
    fn relative_inline_box_joins_the_line_boxes_and_keeps_its_offset() {
        // A `relative` inline box stays in flow: it joins the line boxes like
        // any other inline-level box, and phase 2 offsets it from there.
        let (doc, tree) = styled_layout(
            "<div id='d'>aa<span id='s' style='position: relative; left: 5px; \
             top: 7px'>bb</span></div>",
            "",
            800.0,
        );
        let s = rect_of(&doc, &tree, "s");
        // In flow it sits after "aa" (16px); the offset moves it from there.
        assert_eq!(s.x, 21.0);
        assert_eq!(s.y, 7.0);
        assert_eq!(rect_of(&doc, &tree, "d").height, CELL_HEIGHT);
    }

    #[test]
    fn nested_inline_boxes_share_the_parent_line_box() {
        // An inline box inside an inline box: the inner one's line boxes are
        // formed against the outer one's content box, and the outer one is
        // then placed in its parent's line boxes.
        let (doc, tree) = styled_layout(
            "<p id='p'>a<span id='s'>b<b id='b'>c</b></span></p>",
            "",
            800.0,
        );
        let s = rect_of(&doc, &tree, "s");
        let b = rect_of(&doc, &tree, "b");
        // The span shrink-wraps "bc" (16px) and sits after "a" (8px).
        assert_eq!(s.width, 16.0);
        assert_eq!(s.x, 8.0);
        // Inside the span, "b" takes the first 8px and <b>c</b> the second.
        assert_eq!(b.x, 16.0);
        assert_eq!(b.width, 8.0);
        assert_eq!(rect_of(&doc, &tree, "p").height, CELL_HEIGHT);
    }

    #[test]
    fn rtl_inline_run_aligns_to_the_inline_end_edge() {
        // `direction: rtl` reverses the inline flow, so the line boxes start
        // at the container's right edge — and the shrink-to-fit re-placement
        // has to carry the content with it.
        let (doc, tree) = styled_layout(
            "<div id='d' style='direction: rtl; width: 200px'>hi</div>",
            "",
            800.0,
        );
        let d = tree.box_index_for_node(doc.get_element_by_id("d").unwrap()).unwrap();
        let text = text_box_of(&doc, &tree, d);
        assert_eq!(tree.boxes[text as usize].rect.x, 184.0);
    }

    #[test]
    fn inline_box_in_a_vertical_writing_mode_flows_down_the_container() {
        // The inline axis of `vertical-rl` is physical y, so the line boxes
        // stack horizontally and an inline box's inline extent is its height.
        let (doc, tree) = styled_layout(
            "<div id='v' style='writing-mode: vertical-rl; width: 100px; \
             height: 200px'>a<b id='b'>b</b></div>",
            "",
            800.0,
        );
        let v = rect_of(&doc, &tree, "v");
        let b = rect_of(&doc, &tree, "b");
        // The fixed cell metrics do not rotate with the writing mode: a run's
        // inline extent (8px, one cell) lands on the vertical axis and its
        // block extent (16px, one cell tall) on the horizontal one.
        assert_eq!(v.width, 100.0);
        // The block size is declared, so the line boxes do not grow it.
        assert_eq!(v.height, 200.0);
        assert_eq!(b.height, 8.0);
        assert_eq!(b.width, 16.0);
        // 200px of inline axis fits both runs on one line box, so they stack
        // along it — "a" at inline 0, <b>b</b> at inline 8 — and the block
        // flow runs right-to-left, so the line box hugs the right edge.
        assert_eq!(b.x, 100.0 - CELL_HEIGHT);
        assert_eq!(b.y, 8.0);
    }
}
