//! writing_mode — CSS Writing Modes Level 4 abstract→physical mapping (W158A).
//!
//! The M2 layout pass (and the used-value / CSSOM-View passes that sit on top of
//! it) is written in *physical* coordinates: every box carries a physical
//! `Rect`, every edge is a physical `top`/`right`/`bottom`/`left`. CSS, however,
//! specifies layout in *abstract* (flow-relative) terms — `inline-size`,
//! `margin-inline-start`, `inset-block-end` — whose physical meaning depends on
//! the box's writing mode (css-writing-modes-4 §6.1 "Abstract Dimensions",
//! §6.2 "Flow-relative Directions", §6.4 "Abstract-to-Physical Mappings").
//!
//! This module is the single place that translation lives, so the rest of the
//! crate never has to branch on `writing-mode`:
//!
//! * [`WritingMode`] — the computed `writing-mode` keyword plus the inline base
//!   direction (`direction: rtl`), with the axis/side mapping accessors;
//! * [`FlowFrame`] — a containing block's content box expressed in flow
//!   coordinates, so the layout pass can stack boxes along the *block* axis
//!   without caring which physical axis that is;
//! * [`logical_to_physical_property`] — the property-name mapping the
//!   computed-style path needs to resolve `margin-inline-start` & friends
//!   against the right physical property.
//!
//! Everything here is pure data + arithmetic: no engine types, no allocation in
//! the hot path (readme.md §5.0 seam).
//!
//! ## The mapping table (css-writing-modes-4 §6.4)
//!
//! | writing-mode       | direction | inline-size | block-size | block-start | inline-start |
//! |--------------------|-----------|-------------|------------|-------------|--------------|
//! | `horizontal-tb`    | ltr       | width       | height     | top         | left         |
//! | `horizontal-tb`    | rtl       | width       | height     | top         | right        |
//! | `vertical-rl`      | ltr       | height      | width      | right       | top          |
//! | `vertical-rl`      | rtl       | height      | width      | right       | bottom       |
//! | `vertical-lr`      | ltr       | height      | width      | left        | top          |
//! | `vertical-lr`      | rtl       | height      | width      | left        | bottom       |
//! | `sideways-rl`      | ltr       | height      | width      | right       | top          |
//! | `sideways-rl`      | rtl       | height      | width      | right       | bottom       |
//! | `sideways-lr`      | ltr       | height      | width      | left        | bottom       |
//! | `sideways-lr`      | rtl       | height      | width      | left        | top          |
//!
//! All four non-`horizontal-tb` keywords are *vertical* writing modes (the
//! inline axis is the physical y axis); they differ in block flow direction
//! (`vertical-rl`/`sideways-rl` stack right-to-left, `vertical-lr`/`sideways-lr`
//! left-to-right) and, for the `sideways-*` pair, in glyph orientation — which
//! also flips the inline base direction of `sideways-lr` (its text is rotated
//! 90° counter-clockwise, so an LTR line reads bottom-to-top).

use crate::Rect;

/// A physical axis of a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalAxis {
    /// The physical x axis (`width`).
    Horizontal,
    /// The physical y axis (`height`).
    Vertical,
}

impl PhysicalAxis {
    /// The other axis.
    pub fn other(self) -> Self {
        match self {
            PhysicalAxis::Horizontal => PhysicalAxis::Vertical,
            PhysicalAxis::Vertical => PhysicalAxis::Horizontal,
        }
    }

    /// True for the physical x axis.
    pub fn is_horizontal(self) -> bool {
        matches!(self, PhysicalAxis::Horizontal)
    }
}

/// A physical box side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalSide {
    Top,
    Right,
    Bottom,
    Left,
}

impl PhysicalSide {
    /// The opposite side.
    pub fn opposite(self) -> Self {
        match self {
            PhysicalSide::Top => PhysicalSide::Bottom,
            PhysicalSide::Bottom => PhysicalSide::Top,
            PhysicalSide::Right => PhysicalSide::Left,
            PhysicalSide::Left => PhysicalSide::Right,
        }
    }

    /// The physical axis this side lies on.
    pub fn axis(self) -> PhysicalAxis {
        match self {
            PhysicalSide::Top | PhysicalSide::Bottom => PhysicalAxis::Vertical,
            PhysicalSide::Right | PhysicalSide::Left => PhysicalAxis::Horizontal,
        }
    }

    /// The kebab-case name of this side (`"top"`, `"left"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            PhysicalSide::Top => "top",
            PhysicalSide::Right => "right",
            PhysicalSide::Bottom => "bottom",
            PhysicalSide::Left => "left",
        }
    }

    /// The side's position in the physical order top/right/bottom/left.
    ///
    /// Indexes the compile-time property-name tables in `crate::lib`, so a
    /// per-side property lookup is an index rather than a name join.
    #[inline]
    pub fn index(self) -> usize {
        match self {
            PhysicalSide::Top => 0,
            PhysicalSide::Right => 1,
            PhysicalSide::Bottom => 2,
            PhysicalSide::Left => 3,
        }
    }
}

/// A flow-relative (logical) side: `block-start`, `inline-end`, ….
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalSide {
    BlockStart,
    BlockEnd,
    InlineStart,
    InlineEnd,
}

impl LogicalSide {
    /// The opposite logical side.
    pub fn opposite(self) -> Self {
        match self {
            LogicalSide::BlockStart => LogicalSide::BlockEnd,
            LogicalSide::BlockEnd => LogicalSide::BlockStart,
            LogicalSide::InlineStart => LogicalSide::InlineEnd,
            LogicalSide::InlineEnd => LogicalSide::InlineStart,
        }
    }

    /// The `<axis>` token this side appears as in a logical property name
    /// (`margin-inline-start` → `"inline"`).
    pub fn axis_token(self) -> &'static str {
        match self {
            LogicalSide::BlockStart | LogicalSide::BlockEnd => "block",
            LogicalSide::InlineStart | LogicalSide::InlineEnd => "inline",
        }
    }

    /// The `<side>` token this side appears as in a logical property name
    /// (`margin-inline-start` → `"start"`).
    pub fn side_token(self) -> &'static str {
        match self {
            LogicalSide::BlockStart | LogicalSide::InlineStart => "start",
            LogicalSide::BlockEnd | LogicalSide::InlineEnd => "end",
        }
    }

    /// The axis index of this side: inline = 0, block = 1.
    ///
    /// Indexes the compile-time property-name tables in `crate::lib`.
    #[inline]
    pub fn axis_index(self) -> usize {
        match self {
            LogicalSide::InlineStart | LogicalSide::InlineEnd => 0,
            LogicalSide::BlockStart | LogicalSide::BlockEnd => 1,
        }
    }

    /// The side index within its axis: start = 0, end = 1.
    ///
    /// Indexes the compile-time property-name tables in `crate::lib`.
    #[inline]
    pub fn side_index(self) -> usize {
        match self {
            LogicalSide::InlineStart | LogicalSide::BlockStart => 0,
            LogicalSide::InlineEnd | LogicalSide::BlockEnd => 1,
        }
    }
}

/// The `writing-mode` keyword (css-writing-modes-4 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WritingModeKind {
    /// `horizontal-tb` — horizontal lines, top-to-bottom block flow. The
    /// initial value and the only mode the pre-W158A engine modelled.
    #[default]
    HorizontalTb,
    /// `vertical-rl` — vertical lines, right-to-left block flow.
    VerticalRl,
    /// `vertical-lr` — vertical lines, left-to-right block flow.
    VerticalLr,
    /// `sideways-rl` — vertical writing mode, right-to-left block flow, text
    /// rotated 90° clockwise.
    SidewaysRl,
    /// `sideways-lr` — vertical writing mode, left-to-right block flow, text
    /// rotated 90° counter-clockwise (so an LTR line reads bottom-to-top).
    SidewaysLr,
}

impl WritingModeKind {
    /// Parse a `writing-mode` keyword. `None` for anything else — the cascade
    /// drops unknown values, so the layout pass falls back to the initial
    /// value rather than erroring.
    pub fn from_keyword(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "horizontal-tb" => Some(WritingModeKind::HorizontalTb),
            "vertical-rl" => Some(WritingModeKind::VerticalRl),
            "vertical-lr" => Some(WritingModeKind::VerticalLr),
            "sideways-rl" => Some(WritingModeKind::SidewaysRl),
            "sideways-lr" => Some(WritingModeKind::SidewaysLr),
            _ => None,
        }
    }

    /// The canonical keyword spelling.
    pub fn as_keyword(self) -> &'static str {
        match self {
            WritingModeKind::HorizontalTb => "horizontal-tb",
            WritingModeKind::VerticalRl => "vertical-rl",
            WritingModeKind::VerticalLr => "vertical-lr",
            WritingModeKind::SidewaysRl => "sideways-rl",
            WritingModeKind::SidewaysLr => "sideways-lr",
        }
    }

    /// True for the four vertical writing modes (inline axis = physical y).
    pub fn is_vertical(self) -> bool {
        !matches!(self, WritingModeKind::HorizontalTb)
    }
}

/// The computed writing mode of one box: the `writing-mode` keyword plus the
/// inline base direction (`direction: ltr | rtl`).
///
/// Both parts are inherited, so the layout pass resolves each box's effective
/// mode from its own declarations and its parent's effective mode (the css
/// cascade in this engine stores only declared properties — there is no
/// inheritance step — see `WritingMode::inherited`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WritingMode {
    kind: WritingModeKind,
    /// True when `direction: rtl` (the inline base direction is
    /// line-right-to-line-left).
    rtl: bool,
}

impl WritingMode {
    /// The initial writing mode: `horizontal-tb` with an LTR base direction.
    pub const fn horizontal_tb() -> Self {
        Self { kind: WritingModeKind::HorizontalTb, rtl: false }
    }

    /// A writing mode from an explicit keyword and base direction.
    pub const fn new(kind: WritingModeKind, rtl: bool) -> Self {
        Self { kind, rtl }
    }

    /// The writing mode of a box from its *computed* values, falling back to
    /// `horizontal-tb` for anything unrecognised (the cascade drops invalid
    /// declarations, so an unknown value never reaches here — but a caller
    /// holding a raw string may still pass one).
    pub fn from_computed(mode: &str) -> Self {
        Self {
            kind: WritingModeKind::from_keyword(mode).unwrap_or_default(),
            rtl: false,
        }
    }

    /// The effective writing mode of a box: its own `writing-mode` /
    /// `direction` declarations where present, otherwise the parent's.
    ///
    /// `mode`/`direction` are the raw computed values (`None` = not declared).
    pub fn inherited(mode: Option<&str>, direction: Option<&str>, parent: WritingMode) -> Self {
        let kind = mode
            .and_then(WritingModeKind::from_keyword)
            .unwrap_or_else(|| parent.kind());
        let rtl = match direction.map(|d| d.trim().to_ascii_lowercase()) {
            Some(d) if d == "rtl" => true,
            Some(d) if d == "ltr" => false,
            _ => parent.is_rtl(),
        };
        Self { kind, rtl }
    }

    /// The `writing-mode` keyword.
    pub fn kind(self) -> WritingModeKind {
        self.kind
    }

    /// True when the inline base direction is right-to-left.
    pub fn is_rtl(self) -> bool {
        self.rtl
    }

    /// True for the four vertical writing modes.
    pub fn is_vertical(self) -> bool {
        self.kind.is_vertical()
    }

    /// The canonical keyword spelling.
    pub fn as_keyword(self) -> &'static str {
        self.kind.as_keyword()
    }

    /// The physical axis the **inline** dimension maps to (css-writing-modes-4
    /// §6.1: horizontal in horizontal writing modes, vertical in vertical ones).
    pub fn inline_axis(self) -> PhysicalAxis {
        if self.kind.is_vertical() {
            PhysicalAxis::Vertical
        } else {
            PhysicalAxis::Horizontal
        }
    }

    /// The physical axis the **block** dimension maps to.
    pub fn block_axis(self) -> PhysicalAxis {
        self.inline_axis().other()
    }

    /// The physical side that is `block-start` (§6.2: "the side that comes
    /// earlier in the block flow direction").
    pub fn block_start(self) -> PhysicalSide {
        match self.kind {
            WritingModeKind::HorizontalTb => PhysicalSide::Top,
            WritingModeKind::VerticalRl | WritingModeKind::SidewaysRl => PhysicalSide::Right,
            WritingModeKind::VerticalLr | WritingModeKind::SidewaysLr => PhysicalSide::Left,
        }
    }

    /// The physical side that is `block-end`.
    pub fn block_end(self) -> PhysicalSide {
        self.block_start().opposite()
    }

    /// The physical side that is `inline-start` (§6.2: "the side from which
    /// text of the inline base direction would start" — so it also depends on
    /// `direction`, and on the glyph orientation of the `sideways-*` modes).
    pub fn inline_start(self) -> PhysicalSide {
        match self.kind {
            WritingModeKind::HorizontalTb => {
                if self.rtl {
                    PhysicalSide::Right
                } else {
                    PhysicalSide::Left
                }
            }
            // Vertical CJK-style modes read top-to-bottom when LTR.
            WritingModeKind::VerticalRl | WritingModeKind::VerticalLr => {
                if self.rtl {
                    PhysicalSide::Bottom
                } else {
                    PhysicalSide::Top
                }
            }
            // `sideways-lr` rotates its lines 90° counter-clockwise, so an LTR
            // line reads bottom-to-top (§6.4 mapping table).
            WritingModeKind::SidewaysLr => {
                if self.rtl {
                    PhysicalSide::Top
                } else {
                    PhysicalSide::Bottom
                }
            }
            // `sideways-rl` rotates 90° clockwise: LTR reads top-to-bottom.
            WritingModeKind::SidewaysRl => {
                if self.rtl {
                    PhysicalSide::Bottom
                } else {
                    PhysicalSide::Top
                }
            }
        }
    }

    /// The physical side that is `inline-end`.
    pub fn inline_end(self) -> PhysicalSide {
        self.inline_start().opposite()
    }

    /// The physical side a logical side maps to.
    pub fn physical_side(self, side: LogicalSide) -> PhysicalSide {
        match side {
            LogicalSide::BlockStart => self.block_start(),
            LogicalSide::BlockEnd => self.block_end(),
            LogicalSide::InlineStart => self.inline_start(),
            LogicalSide::InlineEnd => self.inline_end(),
        }
    }

    /// The logical side a physical side maps to on its own axis, or `None`
    /// when `side` is not on `axis`.
    pub fn logical_side_on(self, axis: PhysicalAxis, side: PhysicalSide) -> Option<LogicalSide> {
        if side.axis() != axis {
            return None;
        }
        let on_inline = axis == self.inline_axis();
        let is_start = if on_inline { side == self.inline_start() } else { side == self.block_start() };
        Some(match (on_inline, is_start) {
            (true, true) => LogicalSide::InlineStart,
            (true, false) => LogicalSide::InlineEnd,
            (false, true) => LogicalSide::BlockStart,
            (false, false) => LogicalSide::BlockEnd,
        })
    }

    /// True when the inline base direction runs in the positive physical
    /// direction of the inline axis (left-to-right / top-to-bottom).
    pub fn inline_flows_forward(self) -> bool {
        matches!(self.inline_start(), PhysicalSide::Left | PhysicalSide::Top)
    }

    /// True when the block flow direction runs in the positive physical
    /// direction of the block axis (top-to-bottom / left-to-right).
    pub fn block_flows_forward(self) -> bool {
        matches!(self.block_start(), PhysicalSide::Top | PhysicalSide::Left)
    }
}

/// A containing block's content box, expressed in **flow coordinates**.
///
/// The layout pass stacks boxes along the block axis and measures them along
/// the inline axis; this frame turns those flow coordinates into physical ones,
/// so `layout_node` never has to ask which physical axis it is working on.
///
/// `inline_start`/`block_start` are the *physical coordinates* of the frame's
/// inline-start / block-start edges — not the frame's origin. For a reversed
/// flow (e.g. `vertical-rl`, whose block-start edge is its right edge) that is
/// what makes the arithmetic work without knowing the frame's block size,
/// which is indefinite while an auto-sized container is still being laid out.
#[derive(Debug, Clone, Copy)]
pub struct FlowFrame {
    /// The writing mode the frame's flow coordinates are interpreted in.
    pub wm: WritingMode,
    /// Physical coordinate of the frame's inline-start edge.
    pub inline_start: f32,
    /// Physical coordinate of the frame's block-start edge.
    pub block_start: f32,
    /// The frame's inline size (the space available on the inline axis).
    pub inline_size: f32,
}

impl FlowFrame {
    /// A frame for `wm` whose content box starts at the given physical
    /// coordinates and offers `inline_size` on the inline axis.
    pub fn new(wm: WritingMode, inline_start: f32, block_start: f32, inline_size: f32) -> Self {
        Self { wm, inline_start, block_start, inline_size }
    }

    /// The frame's inline axis.
    pub fn inline_axis(self) -> PhysicalAxis {
        self.wm.inline_axis()
    }

    /// The frame's block axis.
    pub fn block_axis(self) -> PhysicalAxis {
        self.wm.block_axis()
    }

    /// The physical coordinate of the flow-inline position `io` — a distance
    /// from the frame's inline-start edge, measured along the inline flow
    /// direction (so always non-negative).
    ///
    /// This is the coordinate of a *zero-sized* box's inline-start edge; for a
    /// box with an inline size on a reversed inline flow the origin sits
    /// `inline_size` further back (see [`FlowFrame::place`]).
    pub fn inline_edge(&self, io: f32) -> f32 {
        if self.wm.inline_flows_forward() {
            self.inline_start + io
        } else {
            self.inline_start - io
        }
    }

    /// The physical coordinate of the flow-block position `bo` — a distance
    /// from the frame's block-start edge along the block flow direction.
    pub fn block_edge(&self, bo: f32) -> f32 {
        if self.wm.block_flows_forward() {
            self.block_start + bo
        } else {
            self.block_start - bo
        }
    }

    /// Map a flow rect to a physical rect.
    ///
    /// `inline_origin`/`block_origin` are distances from the frame's
    /// inline-start / block-start edges, measured *along the flow direction*
    /// (so they are always non-negative); `inline_size`/`block_size` are the
    /// box's own sizes on those axes.
    pub fn place(
        &self,
        inline_origin: f32,
        block_origin: f32,
        inline_size: f32,
        block_size: f32,
    ) -> Rect {
        // Inline axis → physical x or y.
        let inline_coord = if self.wm.inline_flows_forward() {
            self.inline_start + inline_origin
        } else {
            self.inline_start - inline_origin - inline_size
        };
        // Block axis → the other physical axis.
        let block_coord = if self.wm.block_flows_forward() {
            self.block_start + block_origin
        } else {
            self.block_start - block_origin - block_size
        };
        if self.wm.inline_axis().is_horizontal() {
            Rect { x: inline_coord, y: block_coord, width: inline_size, height: block_size }
        } else {
            Rect { x: block_coord, y: inline_coord, width: block_size, height: inline_size }
        }
    }
}

// ---------------------------------------------------------------------------
// Flow-relative accessors for the physical geometry types
// ---------------------------------------------------------------------------

impl crate::Edges {
    /// The edge on a physical side.
    #[inline]
    pub fn side(self, side: PhysicalSide) -> f32 {
        match side {
            PhysicalSide::Top => self.top,
            PhysicalSide::Right => self.right,
            PhysicalSide::Bottom => self.bottom,
            PhysicalSide::Left => self.left,
        }
    }

    /// Set the edge on a physical side.
    #[inline]
    pub fn set_side(&mut self, side: PhysicalSide, value: f32) {
        match side {
            PhysicalSide::Top => self.top = value,
            PhysicalSide::Right => self.right = value,
            PhysicalSide::Bottom => self.bottom = value,
            PhysicalSide::Left => self.left = value,
        }
    }

    /// The edge on `wm`'s inline-start side.
    #[inline]
    pub fn inline_start(self, wm: WritingMode) -> f32 {
        self.side(wm.inline_start())
    }

    /// The edge on `wm`'s inline-end side.
    #[inline]
    pub fn inline_end(self, wm: WritingMode) -> f32 {
        self.side(wm.inline_end())
    }

    /// The edge on `wm`'s block-start side.
    #[inline]
    pub fn block_start(self, wm: WritingMode) -> f32 {
        self.side(wm.block_start())
    }

    /// The edge on `wm`'s block-end side.
    #[inline]
    pub fn block_end(self, wm: WritingMode) -> f32 {
        self.side(wm.block_end())
    }

    /// The two inline edges summed (the inline contribution to a box's size).
    #[inline]
    pub fn inline_sum(self, wm: WritingMode) -> f32 {
        self.inline_start(wm) + self.inline_end(wm)
    }

    /// The two block edges summed.
    #[inline]
    pub fn block_sum(self, wm: WritingMode) -> f32 {
        self.block_start(wm) + self.block_end(wm)
    }
}

impl crate::Rect {
    /// The rect's size on `wm`'s inline axis.
    #[inline]
    pub fn inline_size(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.width
        } else {
            self.height
        }
    }

    /// The rect's size on `wm`'s block axis.
    #[inline]
    pub fn block_size(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.height
        } else {
            self.width
        }
    }

    /// The rect's origin on `wm`'s inline axis.
    #[inline]
    pub fn inline_origin(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.x
        } else {
            self.y
        }
    }

    /// The rect's origin on `wm`'s block axis.
    #[inline]
    pub fn block_origin(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.y
        } else {
            self.x
        }
    }

    /// The physical coordinate of the rect's edge on `wm`'s **inline-start**
    /// side — the edge a reversed inline flow (`vertical-rl` with
    /// `direction: rtl`) starts its content from.
    #[inline]
    pub fn inline_start_coord(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            if wm.inline_flows_forward() {
                self.x
            } else {
                self.x + self.width
            }
        } else if wm.inline_flows_forward() {
            self.y
        } else {
            self.y + self.height
        }
    }

    /// The physical coordinate of the rect's edge on `wm`'s **block-start**
    /// side — the edge the block flow starts from, i.e. the *right* edge in
    /// `vertical-rl` / `sideways-rl` and the left edge in `vertical-lr` /
    /// `sideways-lr`.
    #[inline]
    pub fn block_start_coord(self, wm: WritingMode) -> f32 {
        if wm.block_axis().is_horizontal() {
            if wm.block_flows_forward() {
                self.x
            } else {
                self.x + self.width
            }
        } else if wm.block_flows_forward() {
            self.y
        } else {
            self.y + self.height
        }
    }
}

/// Re-express a box's own extents — measured on `from`'s flow axes — on
/// `to`'s flow axes.
///
/// A box is positioned in its **parent's** flow but sized in its **own**
/// writing mode, so the two only agree when the modes' axes do. Sizes are
/// unsigned, so the flow *directions* are irrelevant here: comparing the
/// inline axis is enough.
pub fn map_extents(from: WritingMode, to: WritingMode, inline: f32, block: f32) -> (f32, f32) {
    if from.inline_axis() == to.inline_axis() {
        (inline, block)
    } else {
        (block, inline)
    }
}

/// Flow-relative accessors for the euclid `Size` the box tree measures with.
///
/// A trait rather than an inherent `impl` because `geom::Size` is a type alias
/// for euclid's `Size2D` (orphan rules).
pub trait SizeFlow {
    /// The size on `wm`'s inline axis.
    fn inline_size(self, wm: WritingMode) -> f32;
    /// The size on `wm`'s block axis.
    fn block_size(self, wm: WritingMode) -> f32;
}

impl SizeFlow for crate::geom::Size {
    #[inline]
    fn inline_size(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.width
        } else {
            self.height
        }
    }

    #[inline]
    fn block_size(self, wm: WritingMode) -> f32 {
        if wm.inline_axis().is_horizontal() {
            self.height
        } else {
            self.width
        }
    }
}

// ---------------------------------------------------------------------------
// Logical property names
// ---------------------------------------------------------------------------

/// The physical property a logical property maps to, or `None` when the
/// property is not a logical longhand this crate resolves.
///
/// The mapping is per-side (css-writing-modes-4 §6.2): `margin-inline-start` is
/// `margin-left` in `horizontal-tb` LTR, `margin-top` in `vertical-rl`, and so
/// on. Size properties map by axis: `inline-size` is `width` in horizontal
/// writing modes and `height` in vertical ones.
pub fn logical_to_physical_property(property: &str, wm: WritingMode) -> Option<String> {
    let p = property.trim().to_ascii_lowercase();

    // Logical size properties (axis-level, no side).
    if let Some(rest) = p.strip_prefix("min-") {
        if let Some(mapped) = map_logical_size(rest, wm) {
            return Some(format!("min-{mapped}"));
        }
    }
    if let Some(rest) = p.strip_prefix("max-") {
        if let Some(mapped) = map_logical_size(rest, wm) {
            return Some(format!("max-{mapped}"));
        }
    }
    if let Some(mapped) = map_logical_size(&p, wm) {
        return Some(mapped.to_string());
    }

    // Logical side properties: `<family>-<axis>-<side>` (plus the border-width
    // spelling `<family>-<axis>-<side>-width`).
    let (family, axis, side, width_suffix) = split_logical_side(&p)?;
    let physical = wm.physical_side(LogicalSide::from_tokens(axis, side)?);
    let name = physical.as_str();
    Some(match family {
        "inset" => name.to_string(),
        "margin" => format!("margin-{name}"),
        "padding" => format!("padding-{name}"),
        "scroll-margin" => format!("scroll-margin-{name}"),
        "scroll-padding" => format!("scroll-padding-{name}"),
        "border" if width_suffix => format!("border-{name}-width"),
        _ => return None,
    })
}

/// `inline-size` → `width`/`height`, `block-size` → the other one.
fn map_logical_size(property: &str, wm: WritingMode) -> Option<&'static str> {
    let horizontal = wm.inline_axis().is_horizontal();
    match property {
        "inline-size" => Some(if horizontal { "width" } else { "height" }),
        "block-size" => Some(if horizontal { "height" } else { "width" }),
        _ => None,
    }
}

/// Split `margin-inline-start` / `border-block-end-width` into
/// `(family, axis, side, is_width)`. All tokens borrow from `property`.
fn split_logical_side(property: &str) -> Option<(&str, &str, &str, bool)> {
    let (head, tail) = property.rsplit_once('-')?;
    let (head, side) = match tail {
        "start" | "end" => (head, tail),
        // `border-inline-start-width`: the side token is second-to-last.
        "width" => (head.rsplit_once('-')?.0, head.rsplit_once('-')?.1),
        _ => return None,
    };
    if !matches!(side, "start" | "end") {
        return None;
    }
    let (family, axis) = head.rsplit_once('-')?;
    if !matches!(axis, "inline" | "block") {
        return None;
    }
    let family = match family {
        "inset" => "inset",
        "margin" => "margin",
        "padding" => "padding",
        "scroll-margin" => "scroll-margin",
        "scroll-padding" => "scroll-padding",
        "border" => "border",
        _ => return None,
    };
    Some((family, axis, side, tail == "width"))
}

impl LogicalSide {
    /// The logical side named by an `<axis>`/`<side>` token pair.
    fn from_tokens(axis: &str, side: &str) -> Option<Self> {
        match (axis, side) {
            ("block", "start") => Some(LogicalSide::BlockStart),
            ("block", "end") => Some(LogicalSide::BlockEnd),
            ("inline", "start") => Some(LogicalSide::InlineStart),
            ("inline", "end") => Some(LogicalSide::InlineEnd),
            _ => None,
        }
    }
}

/// True when `property` is a logical *shorthand* whose components map to the
/// start/end sides of one axis (`margin-inline`, `inset-block`,
/// `border-inline-width`, …).
///
/// The per-side longhands (`margin-inline-start`, `border-block-end-width`)
/// are **not** shorthands, so the axis token has to be the last one — or the
/// second-to-last one for the border `-width`/`-style`/`-color` spellings.
pub fn is_logical_shorthand(property: &str) -> bool {
    let p = property.trim().to_ascii_lowercase();
    let families = "inset|margin|padding|border|scroll-margin|scroll-padding";
    if let Some((family, axis)) = p.rsplit_once('-') {
        if matches!(axis, "inline" | "block") {
            return families.split('|').any(|f| f == family);
        }
        // `border-inline-width` &c: the axis token is second-to-last.
        if matches!(axis, "width" | "style" | "color") {
            if let Some((family, axis)) = family.rsplit_once('-') {
                return matches!(axis, "inline" | "block") && family == "border";
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn htb() -> WritingMode {
        WritingMode::horizontal_tb()
    }

    #[test]
    fn keyword_parsing_and_fallback() {
        assert_eq!(WritingModeKind::from_keyword("vertical-rl"), Some(WritingModeKind::VerticalRl));
        assert_eq!(WritingModeKind::from_keyword(" VERTICAL-LR "), Some(WritingModeKind::VerticalLr));
        assert_eq!(WritingModeKind::from_keyword("sideways-lr"), Some(WritingModeKind::SidewaysLr));
        // Unknown values fall back to the initial value rather than erroring:
        // the css cascade drops them, so layout must not panic.
        assert_eq!(WritingModeKind::from_keyword("sideways"), None);
        assert_eq!(WritingModeKind::from_keyword("tb-rl"), None);
        assert_eq!(WritingMode::from_computed("nonsense"), htb());
        assert_eq!(WritingMode::from_computed("vertical-rl").kind(), WritingModeKind::VerticalRl);
    }

    /// The css-writing-modes-4 §6.4 abstract-to-physical mapping table.
    #[test]
    fn logical_to_physical_mapping_table() {
        use PhysicalSide::*;
        let cases: &[(WritingModeKind, bool, PhysicalSide, PhysicalSide, PhysicalSide, PhysicalSide)] = &[
            // kind, rtl, block-start, block-end, inline-start, inline-end
            (WritingModeKind::HorizontalTb, false, Top, Bottom, Left, Right),
            (WritingModeKind::HorizontalTb, true, Top, Bottom, Right, Left),
            (WritingModeKind::VerticalRl, false, Right, Left, Top, Bottom),
            (WritingModeKind::VerticalRl, true, Right, Left, Bottom, Top),
            (WritingModeKind::VerticalLr, false, Left, Right, Top, Bottom),
            (WritingModeKind::VerticalLr, true, Left, Right, Bottom, Top),
            (WritingModeKind::SidewaysRl, false, Right, Left, Top, Bottom),
            (WritingModeKind::SidewaysRl, true, Right, Left, Bottom, Top),
            (WritingModeKind::SidewaysLr, false, Left, Right, Bottom, Top),
            (WritingModeKind::SidewaysLr, true, Left, Right, Top, Bottom),
        ];
        for &(kind, rtl, bs, be, is, ie) in cases {
            let wm = WritingMode::new(kind, rtl);
            let label = format!("{} {}", kind.as_keyword(), if rtl { "rtl" } else { "ltr" });
            assert_eq!(wm.block_start(), bs, "block-start of {label}");
            assert_eq!(wm.block_end(), be, "block-end of {label}");
            assert_eq!(wm.inline_start(), is, "inline-start of {label}");
            assert_eq!(wm.inline_end(), ie, "inline-end of {label}");
            // Axes: inline-size is the physical width only in horizontal-tb.
            assert_eq!(
                wm.inline_axis().is_horizontal(),
                kind == WritingModeKind::HorizontalTb,
                "inline axis of {label}"
            );
            assert_eq!(wm.block_axis(), wm.inline_axis().other(), "block axis of {label}");
            // Flow directions.
            assert_eq!(
                wm.inline_flows_forward(),
                matches!(is, Top | Left),
                "inline flow of {label}"
            );
            assert_eq!(
                wm.block_flows_forward(),
                matches!(bs, Top | Left),
                "block flow of {label}"
            );
        }
    }

    #[test]
    fn inheritance_keeps_parent_mode() {
        let parent = WritingMode::new(WritingModeKind::VerticalRl, false);
        // Nothing declared: inherit both parts.
        assert_eq!(WritingMode::inherited(None, None, parent), parent);
        // `direction` alone flips only the base direction.
        assert_eq!(
            WritingMode::inherited(None, Some("rtl"), parent),
            WritingMode::new(WritingModeKind::VerticalRl, true)
        );
        // `writing-mode` alone keeps the inherited base direction.
        assert_eq!(
            WritingMode::inherited(Some("vertical-lr"), None, parent),
            WritingMode::new(WritingModeKind::VerticalLr, false)
        );
        // An invalid keyword is dropped by the cascade; the parent's stands.
        assert_eq!(WritingMode::inherited(Some("bogus"), None, parent), parent);
    }

    #[test]
    fn flow_frame_horizontal_identity() {
        // horizontal-tb LTR is the identity mapping: flow coordinates are
        // physical coordinates. Every pre-W158A golden depends on this.
        let f = FlowFrame::new(htb(), 10.0, 20.0, 300.0);
        let r = f.place(5.0, 7.0, 100.0, 50.0);
        assert_eq!(r, Rect { x: 15.0, y: 27.0, width: 100.0, height: 50.0 });
    }

    #[test]
    fn flow_frame_vertical_rl_stacks_right_to_left() {
        // vertical-rl: the block axis is the physical x axis and flows
        // right-to-left, so the first box hugs the frame's right edge.
        let wm = WritingMode::new(WritingModeKind::VerticalRl, false);
        // Frame content box: x 0..400, y 0..600 → inline (y) start = 0,
        // block (x) start = the right edge, 400.
        let f = FlowFrame::new(wm, 0.0, 400.0, 600.0);
        let first = f.place(0.0, 0.0, 200.0, 100.0);
        assert_eq!(first, Rect { x: 300.0, y: 0.0, width: 100.0, height: 200.0 });
        let second = f.place(0.0, 100.0, 200.0, 100.0);
        assert_eq!(second, Rect { x: 200.0, y: 0.0, width: 100.0, height: 200.0 });
    }

    #[test]
    fn flow_frame_vertical_lr_stacks_left_to_right() {
        let wm = WritingMode::new(WritingModeKind::VerticalLr, false);
        let f = FlowFrame::new(wm, 0.0, 0.0, 600.0);
        let first = f.place(0.0, 0.0, 200.0, 100.0);
        assert_eq!(first, Rect { x: 0.0, y: 0.0, width: 100.0, height: 200.0 });
        let second = f.place(0.0, 100.0, 200.0, 100.0);
        assert_eq!(second, Rect { x: 100.0, y: 0.0, width: 100.0, height: 200.0 });
    }

    #[test]
    fn flow_frame_rtl_inline_axis_is_reversed() {
        // horizontal-tb rtl: the inline-start edge is the right one.
        let wm = WritingMode::new(WritingModeKind::HorizontalTb, true);
        let f = FlowFrame::new(wm, 400.0, 0.0, 400.0);
        let r = f.place(0.0, 0.0, 100.0, 50.0);
        assert_eq!(r, Rect { x: 300.0, y: 0.0, width: 100.0, height: 50.0 });
    }

    #[test]
    fn logical_property_name_mapping() {
        let h = htb();
        assert_eq!(logical_to_physical_property("margin-inline-start", h).as_deref(), Some("margin-left"));
        assert_eq!(logical_to_physical_property("margin-inline-end", h).as_deref(), Some("margin-right"));
        assert_eq!(logical_to_physical_property("margin-block-start", h).as_deref(), Some("margin-top"));
        assert_eq!(logical_to_physical_property("inset-inline-start", h).as_deref(), Some("left"));
        assert_eq!(logical_to_physical_property("inset-block-end", h).as_deref(), Some("bottom"));
        assert_eq!(logical_to_physical_property("padding-inline-start", h).as_deref(), Some("padding-left"));
        assert_eq!(
            logical_to_physical_property("border-inline-start-width", h).as_deref(),
            Some("border-left-width")
        );
        assert_eq!(logical_to_physical_property("inline-size", h).as_deref(), Some("width"));
        assert_eq!(logical_to_physical_property("block-size", h).as_deref(), Some("height"));
        assert_eq!(logical_to_physical_property("min-inline-size", h).as_deref(), Some("min-width"));
        assert_eq!(logical_to_physical_property("max-block-size", h).as_deref(), Some("max-height"));
        // Not a logical longhand.
        assert_eq!(logical_to_physical_property("width", h), None);
        assert_eq!(logical_to_physical_property("margin-inline", h), None);

        // The same names in a vertical mode map onto the other axis.
        let v = WritingMode::new(WritingModeKind::VerticalRl, false);
        assert_eq!(logical_to_physical_property("margin-inline-start", v).as_deref(), Some("margin-top"));
        assert_eq!(logical_to_physical_property("margin-block-start", v).as_deref(), Some("margin-right"));
        assert_eq!(logical_to_physical_property("inset-inline-end", v).as_deref(), Some("bottom"));
        assert_eq!(logical_to_physical_property("inline-size", v).as_deref(), Some("height"));
        assert_eq!(logical_to_physical_property("block-size", v).as_deref(), Some("width"));
    }

    #[test]
    fn logical_shorthand_detection() {
        assert!(is_logical_shorthand("margin-inline"));
        assert!(is_logical_shorthand("inset-block"));
        assert!(is_logical_shorthand("border-inline-width"));
        assert!(is_logical_shorthand("border-block"));
        assert!(is_logical_shorthand("scroll-padding-inline"));
        // Per-side longhands are not shorthands.
        assert!(!is_logical_shorthand("margin-inline-start"));
        assert!(!is_logical_shorthand("border-inline-start-width"));
        assert!(!is_logical_shorthand("border-inline-start"));
        assert!(!is_logical_shorthand("margin"));
        assert!(!is_logical_shorthand("width"));
    }

    #[test]
    fn map_extents_swaps_only_when_the_axes_disagree() {
        let htb = WritingMode::horizontal_tb();
        let vrl = WritingMode::new(WritingModeKind::VerticalRl, false);
        let vlr = WritingMode::new(WritingModeKind::VerticalLr, false);
        // Same axes (any two horizontal modes, or any two vertical ones):
        // the extents pass through untouched, whatever the flow directions.
        assert_eq!(map_extents(htb, htb, 10.0, 20.0), (10.0, 20.0));
        assert_eq!(map_extents(vrl, vlr, 10.0, 20.0), (10.0, 20.0));
        // Divergent axes: a box sized in its own mode has to be re-expressed
        // on its parent's, which swaps the two.
        assert_eq!(map_extents(vrl, htb, 10.0, 20.0), (20.0, 10.0));
        assert_eq!(map_extents(htb, vrl, 10.0, 20.0), (20.0, 10.0));
    }

    #[test]
    fn rect_edge_coordinates_follow_the_flow_directions() {
        let r = crate::Rect { x: 10.0, y: 20.0, width: 100.0, height: 200.0 };
        // horizontal-tb: inline-start = left, block-start = top.
        let htb = WritingMode::horizontal_tb();
        assert_eq!(r.inline_start_coord(htb), 10.0);
        assert_eq!(r.block_start_coord(htb), 20.0);
        // vertical-rl: inline-start = top, block-start = *right*.
        let vrl = WritingMode::new(WritingModeKind::VerticalRl, false);
        assert_eq!(r.inline_start_coord(vrl), 20.0);
        assert_eq!(r.block_start_coord(vrl), 110.0);
        // vertical-lr: block-start = left.
        let vlr = WritingMode::new(WritingModeKind::VerticalLr, false);
        assert_eq!(r.inline_start_coord(vlr), 20.0);
        assert_eq!(r.block_start_coord(vlr), 10.0);
        // rtl horizontal: inline-start = right, block-start still = top.
        let rtl = WritingMode::new(WritingModeKind::HorizontalTb, true);
        assert_eq!(r.inline_start_coord(rtl), 110.0);
        assert_eq!(r.block_start_coord(rtl), 20.0);
    }
}