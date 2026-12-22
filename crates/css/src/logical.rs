//! logical — logical-property → physical resolution for computed values
//! (KYVELIX-W196A).
//!
//! CSS specifies layout in *abstract* (flow-relative) terms: `inline-size`,
//! `margin-inline-start`, `inset-block-end`. Their physical meaning depends on
//! the box's writing mode (css-writing-modes-4 §6.1 "Abstract Dimensions",
//! §6.2 "Flow-relative Directions", §6.4 "Abstract-to-Physical Mappings") and,
//! on the inline axis, on the inline base direction (`direction: ltr | rtl`,
//! css-logical-1 §2.1). css-logical-1 §4 defines the computed value of a
//! logical property as the computed value of the corresponding **physical**
//! property, so any pass that reports computed values under physical names has
//! to run this mapping first — which is what [`resolve_logical`] does.
//!
//! This module is the css crate's half of that story. The layout crate already
//! resolves logical names for its own box tree (`crates/layout::writing_mode`,
//! W158A), but the css crate cannot depend on layout (layout depends on css),
//! and the computed-style path needs the same table *before* layout runs. The
//! two tables are deliberately identical — see the mapping table below — so a
//! name resolved here and a name resolved there always agree.
//!
//! Scope: the box-model longhands a computed-style pass reports —
//! `inset-inline-*`, `inset-block-*`, `margin-inline-*`, `margin-block-*`,
//! `padding-inline-*`, `padding-block-*`, `border-inline-*-width`,
//! `border-block-*-width`, and the logical sizes `inline-size` / `block-size`
//! (plus their `min-` / `max-` forms). Logical **shorthands** (`margin-inline`,
//! `inset`, `border-inline`, …) are *not* resolved here: expanding them is the
//! cascade's job and this engine's cascade keeps shorthand declarations whole.
//! `scroll-margin-*`, `scroll-padding-*`, `border-*-color` and `border-*-style`
//! are likewise out of scope for W196A.
//!
//! The **value** passes through unchanged: computed values keep percentages,
//! `auto` and math functions. Resolving a percentage against the containing
//! block's inline or block size is the used-value pass's job
//! (`crates/layout::used_value`), which runs after this mapping — that is also
//! why `inline-size: 50%` becomes `height: 50%` (not a pixel length) in a
//! vertical mode.
//!
//! Everything here is pure data + string matching: no engine types, no
//! allocation on the common path (readme.md §5.0 seam).
//!
//! ## The mapping table (css-writing-modes-4 §6.4)
//!
//! | writing-mode    | direction | inline-size | block-size | block-start | inline-start |
//! |-----------------|-----------|-------------|------------|-------------|--------------|
//! | `horizontal-tb` | ltr       | width       | height     | top         | left         |
//! | `horizontal-tb` | rtl       | width       | height     | top         | right        |
//! | `vertical-rl`   | ltr       | height      | width      | right       | top          |
//! | `vertical-rl`   | rtl       | height      | width      | right       | bottom       |
//! | `vertical-lr`   | ltr       | height      | width      | left        | top          |
//! | `vertical-lr`   | rtl       | height      | width      | left        | bottom       |
//! | `sideways-rl`   | ltr       | height      | width      | right       | top          |
//! | `sideways-rl`   | rtl       | height      | width      | right       | bottom       |
//! | `sideways-lr`   | ltr       | height      | width      | left        | bottom       |
//! | `sideways-lr`   | rtl       | height      | width      | left        | top          |
//!
//! All four non-`horizontal-tb` keywords are *vertical* writing modes (the
//! inline axis is the physical y axis); they differ in block flow direction
//! (`vertical-rl`/`sideways-rl` stack right-to-left, `vertical-lr`/`sideways-lr`
//! left-to-right) and, for the `sideways-*` pair, in glyph orientation — which
//! also flips the inline base direction of `sideways-lr` (its lines are rotated
//! 90° counter-clockwise, so an LTR line reads bottom-to-top).
//!
//! Note on the inline axis: `block-start` depends only on the writing mode,
//! while `inline-start` also depends on `direction` — and, for `sideways-lr`,
//! on the glyph rotation. That is why [`WritingMode`] carries both parts.

// ---------------------------------------------------------------------------
// Axes and sides
// ---------------------------------------------------------------------------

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
}

// ---------------------------------------------------------------------------
// Writing mode
// ---------------------------------------------------------------------------

/// The `writing-mode` keyword (css-writing-modes-4 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WritingModeKind {
    /// `horizontal-tb` — horizontal lines, top-to-bottom block flow. The
    /// initial value.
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
    /// Parse a `writing-mode` keyword (case-insensitive, surrounding
    /// whitespace trimmed). `None` for anything else — the cascade drops
    /// unknown values, so a computed value never carries one.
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

/// The inline base direction (`direction: ltr | rtl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BaseDirection {
    /// `ltr` — the initial value.
    #[default]
    Ltr,
    /// `rtl`.
    Rtl,
}

impl BaseDirection {
    /// Parse a `direction` keyword. `None` for anything else.
    pub fn from_keyword(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ltr" => Some(BaseDirection::Ltr),
            "rtl" => Some(BaseDirection::Rtl),
            _ => None,
        }
    }

    /// The canonical keyword spelling.
    pub fn as_keyword(self) -> &'static str {
        match self {
            BaseDirection::Ltr => "ltr",
            BaseDirection::Rtl => "rtl",
        }
    }

    /// True when the inline base direction is right-to-left.
    pub fn is_rtl(self) -> bool {
        matches!(self, BaseDirection::Rtl)
    }
}

/// The computed writing mode of one box: the `writing-mode` keyword plus the
/// inline base direction.
///
/// Both parts are inherited, so the effective mode of a box comes from its own
/// declarations where present and its parent's effective mode otherwise
/// ([`WritingMode::inherited`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WritingMode {
    kind: WritingModeKind,
    direction: BaseDirection,
}

impl WritingMode {
    /// The initial writing mode: `horizontal-tb` with an LTR base direction.
    pub const fn horizontal_tb() -> Self {
        Self {
            kind: WritingModeKind::HorizontalTb,
            direction: BaseDirection::Ltr,
        }
    }

    /// A writing mode from an explicit keyword and base direction.
    pub const fn new(kind: WritingModeKind, direction: BaseDirection) -> Self {
        Self { kind, direction }
    }

    /// A writing mode from raw computed values. Unrecognised parts fall back to
    /// the initial value (`horizontal-tb`, `ltr`); use
    /// [`WritingMode::inherited`] when a parent mode is available.
    pub fn from_computed(mode: &str, direction: &str) -> Self {
        Self {
            kind: WritingModeKind::from_keyword(mode).unwrap_or_default(),
            direction: BaseDirection::from_keyword(direction).unwrap_or_default(),
        }
    }

    /// The effective writing mode of a box: its own `writing-mode` /
    /// `direction` computed values where present, otherwise the parent's.
    ///
    /// `mode`/`direction` are the raw computed values (`None` = not declared).
    /// An own value the cascade could not recognise (it drops invalid
    /// declarations, so this is defensive) inherits rather than resetting.
    pub fn inherited(mode: Option<&str>, direction: Option<&str>, parent: WritingMode) -> Self {
        let kind = mode
            .and_then(WritingModeKind::from_keyword)
            .unwrap_or_else(|| parent.kind());
        let direction = direction
            .and_then(BaseDirection::from_keyword)
            .unwrap_or_else(|| parent.direction());
        Self { kind, direction }
    }

    /// The `writing-mode` keyword.
    pub fn kind(self) -> WritingModeKind {
        self.kind
    }

    /// The inline base direction.
    pub fn direction(self) -> BaseDirection {
        self.direction
    }

    /// True when the inline base direction is right-to-left.
    pub fn is_rtl(self) -> bool {
        self.direction.is_rtl()
    }

    /// True for the four vertical writing modes.
    pub fn is_vertical(self) -> bool {
        self.kind.is_vertical()
    }

    /// The canonical keyword spelling.
    pub fn as_keyword(self) -> &'static str {
        self.kind.as_keyword()
    }

    /// The physical axis the **inline** dimension maps to (§6.1: horizontal in
    /// horizontal writing modes, vertical in vertical ones).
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

    /// The physical side that is `block-start` (§6.2: the side that comes
    /// earlier in the block flow direction).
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

    /// The physical side that is `inline-start` (§6.2: the side from which text
    /// of the inline base direction would start — so it also depends on
    /// `direction`, and on the glyph orientation of the `sideways-*` modes).
    pub fn inline_start(self) -> PhysicalSide {
        match self.kind {
            WritingModeKind::HorizontalTb => {
                if self.direction.is_rtl() {
                    PhysicalSide::Right
                } else {
                    PhysicalSide::Left
                }
            }
            // Vertical CJK-style modes read top-to-bottom when LTR.
            WritingModeKind::VerticalRl | WritingModeKind::VerticalLr => {
                if self.direction.is_rtl() {
                    PhysicalSide::Bottom
                } else {
                    PhysicalSide::Top
                }
            }
            // `sideways-lr` rotates its lines 90° counter-clockwise, so an LTR
            // line reads bottom-to-top (§6.4 mapping table).
            WritingModeKind::SidewaysLr => {
                if self.direction.is_rtl() {
                    PhysicalSide::Top
                } else {
                    PhysicalSide::Bottom
                }
            }
            // `sideways-rl` rotates 90° clockwise: LTR reads top-to-bottom.
            WritingModeKind::SidewaysRl => {
                if self.direction.is_rtl() {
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
}

// ---------------------------------------------------------------------------
// Logical property names
// ---------------------------------------------------------------------------

/// The logical side-property families this table resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    /// `inset-inline-start` → `top` / `right` / `bottom` / `left`.
    Inset,
    /// `margin-inline-start` → `margin-<side>`.
    Margin,
    /// `padding-inline-start` → `padding-<side>`.
    Padding,
    /// `border-inline-start-width` → `border-<side>-width`.
    BorderWidth,
}

/// The physical longhand a `(family, physical side)` pair maps to.
///
/// Written out rather than assembled so every answer is a `&'static str`:
/// the computed-style path calls this per declaration, and the seam rules
/// forbid allocation in hot paths (readme.md §5.0).
fn family_side_property(family: Family, side: PhysicalSide) -> &'static str {
    match family {
        Family::Inset => side.as_str(),
        Family::Margin => match side {
            PhysicalSide::Top => "margin-top",
            PhysicalSide::Right => "margin-right",
            PhysicalSide::Bottom => "margin-bottom",
            PhysicalSide::Left => "margin-left",
        },
        Family::Padding => match side {
            PhysicalSide::Top => "padding-top",
            PhysicalSide::Right => "padding-right",
            PhysicalSide::Bottom => "padding-bottom",
            PhysicalSide::Left => "padding-left",
        },
        Family::BorderWidth => match side {
            PhysicalSide::Top => "border-top-width",
            PhysicalSide::Right => "border-right-width",
            PhysicalSide::Bottom => "border-bottom-width",
            PhysicalSide::Left => "border-left-width",
        },
    }
}

/// Split a logical side longhand into its family and logical side.
///
/// Accepts `margin-inline-start`, `padding-block-end`,
/// `border-inline-start-width` (the only spelling that carries a trailing
/// `-width`) and rejects everything else — physical names, logical shorthands
/// (`margin-inline`, `border-inline`), and the `-color` / `-style` logical
/// longhands, which are out of scope for W196A.
fn split_logical_side(property: &str) -> Option<(Family, LogicalSide)> {
    let (head, tail) = property.rsplit_once('-')?;
    // `border-inline-start-width`: the side token is second-to-last.
    let (head, side_token, width_suffix) = match tail {
        "start" | "end" => (head, tail, false),
        "width" => {
            let (head, side) = head.rsplit_once('-')?;
            (head, side, true)
        }
        _ => return None,
    };
    let (family, axis) = head.rsplit_once('-')?;
    let family = match (family, width_suffix) {
        ("inset", false) => Family::Inset,
        ("margin", false) => Family::Margin,
        ("padding", false) => Family::Padding,
        ("border", true) => Family::BorderWidth,
        _ => return None,
    };
    let side = match (axis, side_token) {
        ("inline", "start") => LogicalSide::InlineStart,
        ("inline", "end") => LogicalSide::InlineEnd,
        ("block", "start") => LogicalSide::BlockStart,
        ("block", "end") => LogicalSide::BlockEnd,
        _ => return None,
    };
    Some((family, side))
}

/// The physical size property a logical size name maps to (axis-level, no
/// side): `inline-size` is `width` in horizontal writing modes and `height` in
/// vertical ones (css-writing-modes-4 §6.1).
fn logical_size_property(property: &str, mode: WritingMode) -> Option<&'static str> {
    let (inline, block) = if mode.inline_axis().is_horizontal() {
        ("width", "height")
    } else {
        ("height", "width")
    };
    match property {
        "inline-size" => Some(inline),
        "block-size" => Some(block),
        "min-inline-size" => Some(if inline == "width" {
            "min-width"
        } else {
            "min-height"
        }),
        "min-block-size" => Some(if block == "width" {
            "min-width"
        } else {
            "min-height"
        }),
        "max-inline-size" => Some(if inline == "width" {
            "max-width"
        } else {
            "max-height"
        }),
        "max-block-size" => Some(if block == "width" {
            "max-width"
        } else {
            "max-height"
        }),
        _ => None,
    }
}

/// Lowercase `property` in place when it carries ASCII uppercase, so callers
/// may pass any casing without forcing an allocation on the common (already
/// lowercase, as the cascade stores it) path.
fn normalized<'p>(property: &'p str) -> Option<String> {
    let trimmed = property.trim();
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// True when `property` is a logical **longhand** this table resolves.
///
/// Logical shorthands (`margin-inline`, `inset`, `border-inline`, …) and
/// physical properties are not longhands, so they answer `false`.
pub fn is_logical_longhand(property: &str) -> bool {
    let lowered = normalized(property);
    let p = lowered.as_deref().unwrap_or_else(|| property.trim());
    split_logical_side(p).is_some()
        || logical_size_property(p, WritingMode::horizontal_tb()).is_some()
}

/// The physical property a logical property maps to under `mode`, or `None`
/// when `property` is not a logical longhand this table resolves.
///
/// The mapping is per-side (css-writing-modes-4 §6.2): `margin-inline-start`
/// is `margin-left` in `horizontal-tb` LTR, `margin-top` in `vertical-rl`, and
/// so on. Size properties map by axis: `inline-size` is `width` in horizontal
/// writing modes and `height` in vertical ones.
pub fn logical_to_physical_property(property: &str, mode: WritingMode) -> Option<&'static str> {
    let lowered = normalized(property);
    let p = lowered.as_deref().unwrap_or_else(|| property.trim());
    if let Some(mapped) = logical_size_property(p, mode) {
        return Some(mapped);
    }
    let (family, side) = split_logical_side(p)?;
    Some(family_side_property(family, mode.physical_side(side)))
}

/// Resolve one computed declaration from its logical spelling to the physical
/// property it denotes under `mode` (css-logical-1 §4).
///
/// Returns `Some((physical_property, value))` for a logical longhand — the
/// value passes through unchanged, because computed values keep percentages,
/// `auto` and math functions (resolving those against the containing block is
/// the used-value pass, `crates/layout::used_value`). Returns `None` when
/// `property` is not a logical longhand this table resolves, in which case the
/// caller keeps the declaration exactly as spelled.
///
/// ```
/// use css::logical::{resolve_logical, WritingMode, WritingModeKind, BaseDirection};
/// let vrl = WritingMode::new(WritingModeKind::VerticalRl, BaseDirection::Ltr);
/// assert_eq!(resolve_logical("inset-inline-start", "10px", vrl), Some(("top", "10px")));
/// assert_eq!(resolve_logical("color", "red", vrl), None);
/// ```
pub fn resolve_logical<'v>(
    property: &str,
    value: &'v str,
    mode: WritingMode,
) -> Option<(&'static str, &'v str)> {
    let physical = logical_to_physical_property(property, mode)?;
    Some((physical, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vrl() -> WritingMode {
        WritingMode::new(WritingModeKind::VerticalRl, BaseDirection::Ltr)
    }

    fn vrl_rtl() -> WritingMode {
        WritingMode::new(WritingModeKind::VerticalRl, BaseDirection::Rtl)
    }

    // ---- KYVELIX-W196A: the vertical-rl mapping table ---------------------

    /// css-writing-modes-4 §6.4 for `vertical-rl`: the inline axis is the
    /// physical y axis (so `inline-start` is `top` when LTR, `bottom` when
    /// RTL) and block flow runs right-to-left (so `block-start` is `right`).
    #[test]
    fn w196a_vertical_rl_mapping_table() {
        let cases: &[(&str, &str, &str)] = &[
            // (logical property, physical under vertical-rl ltr, … rtl)
            ("inset-inline-start", "top", "bottom"),
            ("inset-inline-end", "bottom", "top"),
            ("inset-block-start", "right", "right"),
            ("inset-block-end", "left", "left"),
            ("margin-inline-start", "margin-top", "margin-bottom"),
            ("margin-inline-end", "margin-bottom", "margin-top"),
            ("margin-block-start", "margin-right", "margin-right"),
            ("margin-block-end", "margin-left", "margin-left"),
            ("padding-inline-start", "padding-top", "padding-bottom"),
            ("padding-inline-end", "padding-bottom", "padding-top"),
            ("padding-block-start", "padding-right", "padding-right"),
            ("padding-block-end", "padding-left", "padding-left"),
            (
                "border-inline-start-width",
                "border-top-width",
                "border-bottom-width",
            ),
            (
                "border-inline-end-width",
                "border-bottom-width",
                "border-top-width",
            ),
            (
                "border-block-start-width",
                "border-right-width",
                "border-right-width",
            ),
            (
                "border-block-end-width",
                "border-left-width",
                "border-left-width",
            ),
            // Sizes map by axis, so `direction` does not move them.
            ("inline-size", "height", "height"),
            ("block-size", "width", "width"),
            ("min-inline-size", "min-height", "min-height"),
            ("max-block-size", "max-width", "max-width"),
        ];
        for (prop, ltr, rtl) in cases {
            assert_eq!(
                logical_to_physical_property(prop, vrl()),
                Some(*ltr),
                "{prop} under vertical-rl ltr"
            );
            assert_eq!(
                logical_to_physical_property(prop, vrl_rtl()),
                Some(*rtl),
                "{prop} under vertical-rl rtl"
            );
        }
    }

    /// `vertical-lr` keeps the inline axis vertical but flows blocks
    /// left-to-right, so only the block sides move from the `vertical-rl`
    /// table.
    #[test]
    fn w196a_vertical_lr_mapping_table() {
        let ltr = WritingMode::new(WritingModeKind::VerticalLr, BaseDirection::Ltr);
        let rtl = WritingMode::new(WritingModeKind::VerticalLr, BaseDirection::Rtl);
        for (prop, l, r) in [
            ("inset-inline-start", "top", "bottom"),
            ("inset-inline-end", "bottom", "top"),
            ("inset-block-start", "left", "left"),
            ("inset-block-end", "right", "right"),
            ("margin-block-start", "margin-left", "margin-left"),
            ("padding-block-end", "padding-right", "padding-right"),
            ("inline-size", "height", "height"),
            ("block-size", "width", "width"),
        ] {
            assert_eq!(
                logical_to_physical_property(prop, ltr),
                Some(l),
                "{prop} vertical-lr ltr"
            );
            assert_eq!(
                logical_to_physical_property(prop, rtl),
                Some(r),
                "{prop} vertical-lr rtl"
            );
        }
    }

    // ---- KYVELIX-W196A: horizontal identity -------------------------------

    /// `horizontal-tb` is the identity mapping of the logical model: the
    /// inline axis is the physical x axis (`inline-start` = `left` when LTR,
    /// `right` when RTL) and the block axis is the physical y axis
    /// (`block-start` = `top`, unaffected by `direction`).
    #[test]
    fn w196a_horizontal_tb_identity() {
        let ltr = WritingMode::horizontal_tb();
        for (prop, physical) in [
            ("inset-inline-start", "left"),
            ("inset-inline-end", "right"),
            ("inset-block-start", "top"),
            ("inset-block-end", "bottom"),
            ("margin-inline-start", "margin-left"),
            ("margin-block-end", "margin-bottom"),
            ("padding-inline-end", "padding-right"),
            ("border-inline-start-width", "border-left-width"),
            ("border-block-end-width", "border-bottom-width"),
            ("inline-size", "width"),
            ("block-size", "height"),
            ("min-inline-size", "min-width"),
            ("max-block-size", "max-height"),
        ] {
            assert_eq!(
                logical_to_physical_property(prop, ltr),
                Some(physical),
                "{prop} under horizontal-tb ltr"
            );
        }
        // `direction: rtl` only moves the inline sides.
        let rtl = WritingMode::new(WritingModeKind::HorizontalTb, BaseDirection::Rtl);
        assert_eq!(
            logical_to_physical_property("inset-inline-start", rtl),
            Some("right")
        );
        assert_eq!(
            logical_to_physical_property("margin-inline-start", rtl),
            Some("margin-right")
        );
        assert_eq!(
            logical_to_physical_property("inset-block-start", rtl),
            Some("top")
        );
        assert_eq!(
            logical_to_physical_property("inline-size", rtl),
            Some("width")
        );
    }

    // ---- KYVELIX-W196A: sideways modes ------------------------------------

    /// `sideways-rl` maps like `vertical-rl`; `sideways-lr` maps like
    /// `vertical-lr` for the block axis but flips the inline axis, because its
    /// lines are rotated 90° counter-clockwise (an LTR line reads
    /// bottom-to-top).
    #[test]
    fn w196a_sideways_modes() {
        let sr = WritingMode::new(WritingModeKind::SidewaysRl, BaseDirection::Ltr);
        assert_eq!(
            logical_to_physical_property("inset-inline-start", sr),
            Some("top")
        );
        assert_eq!(
            logical_to_physical_property("inset-block-start", sr),
            Some("right")
        );
        assert_eq!(
            logical_to_physical_property("inline-size", sr),
            Some("height")
        );

        let sl = WritingMode::new(WritingModeKind::SidewaysLr, BaseDirection::Ltr);
        assert_eq!(
            logical_to_physical_property("inset-inline-start", sl),
            Some("bottom")
        );
        assert_eq!(
            logical_to_physical_property("inset-inline-end", sl),
            Some("top")
        );
        assert_eq!(
            logical_to_physical_property("inset-block-start", sl),
            Some("left")
        );
        assert_eq!(
            logical_to_physical_property("margin-inline-start", sl),
            Some("margin-bottom")
        );
        assert_eq!(
            logical_to_physical_property("block-size", sl),
            Some("width")
        );

        let sl_rtl = WritingMode::new(WritingModeKind::SidewaysLr, BaseDirection::Rtl);
        assert_eq!(
            logical_to_physical_property("inset-inline-start", sl_rtl),
            Some("top")
        );
        assert_eq!(
            logical_to_physical_property("inset-block-start", sl_rtl),
            Some("left")
        );
    }

    // ---- KYVELIX-W196A: resolve_logical -----------------------------------

    /// The value passes through unchanged (percentages and `auto` are the
    /// used-value pass's problem), and non-logical declarations answer `None`
    /// so the caller keeps them as spelled.
    #[test]
    fn w196a_resolve_logical_value_passthrough() {
        assert_eq!(
            resolve_logical("inset-inline-start", "10px", vrl()),
            Some(("top", "10px"))
        );
        assert_eq!(
            resolve_logical("margin-inline-start", "auto", vrl()),
            Some(("margin-top", "auto"))
        );
        assert_eq!(
            resolve_logical("padding-block-end", "5%", vrl()),
            Some(("padding-left", "5%"))
        );
        assert_eq!(
            resolve_logical("inline-size", "50%", vrl()),
            Some(("height", "50%"))
        );
        assert_eq!(
            resolve_logical("border-inline-start-width", "thin", vrl()),
            Some(("border-top-width", "thin"))
        );
        // Whitespace and casing are tolerated.
        assert_eq!(
            resolve_logical("  margin-inline-start ", "1px", vrl()),
            Some(("margin-top", "1px"))
        );
        assert_eq!(
            resolve_logical("MARGIN-INLINE-START", "1px", vrl()),
            Some(("margin-top", "1px"))
        );
    }

    /// Physical properties, logical shorthands, custom properties and unknown
    /// names are not resolved by this table.
    #[test]
    fn w196a_resolve_logical_rejections() {
        for prop in [
            "margin-top",
            "width",
            "color",
            "margin-inline",       // logical shorthand
            "inset",               // physical shorthand
            "border-inline",       // logical shorthand
            "border-inline-start", // logical shorthand (no -width)
            "border-inline-start-color",
            "scroll-margin-inline-start",
            "--custom",
            "not-a-property",
        ] {
            assert_eq!(
                resolve_logical(prop, "1px", vrl()),
                None,
                "{prop} must not resolve"
            );
            assert!(
                !is_logical_longhand(prop),
                "{prop} is not a logical longhand"
            );
        }
        for prop in [
            "inset-inline-start",
            "inset-block-end",
            "margin-inline-end",
            "padding-block-start",
            "border-block-end-width",
            "inline-size",
            "max-block-size",
        ] {
            assert!(is_logical_longhand(prop), "{prop} is a logical longhand");
        }
    }

    // ---- KYVELIX-W196A: keyword parsing and accessors ---------------------

    #[test]
    fn w196a_writing_mode_keywords() {
        assert_eq!(
            WritingModeKind::from_keyword("horizontal-tb"),
            Some(WritingModeKind::HorizontalTb)
        );
        assert_eq!(
            WritingModeKind::from_keyword(" VERTICAL-RL "),
            Some(WritingModeKind::VerticalRl)
        );
        assert_eq!(
            WritingModeKind::from_keyword("sideways-lr"),
            Some(WritingModeKind::SidewaysLr)
        );
        assert_eq!(WritingModeKind::from_keyword("sideways"), None);
        assert_eq!(WritingModeKind::from_keyword("10px"), None);
        assert!(!WritingModeKind::HorizontalTb.is_vertical());
        assert!(WritingModeKind::VerticalLr.is_vertical());
        assert!(WritingModeKind::SidewaysRl.is_vertical());
        assert_eq!(WritingModeKind::VerticalRl.as_keyword(), "vertical-rl");

        assert_eq!(BaseDirection::from_keyword("rtl"), Some(BaseDirection::Rtl));
        assert_eq!(
            BaseDirection::from_keyword(" LTR "),
            Some(BaseDirection::Ltr)
        );
        assert_eq!(BaseDirection::from_keyword("up"), None);
        assert!(BaseDirection::Rtl.is_rtl());
        assert_eq!(BaseDirection::Rtl.as_keyword(), "rtl");
    }

    /// `inherited` takes the box's own declarations where present and the
    /// parent's effective mode otherwise; an own value the cascade could not
    /// recognise inherits rather than resetting.
    #[test]
    fn w196a_writing_mode_inheritance() {
        let parent = WritingMode::new(WritingModeKind::VerticalRl, BaseDirection::Rtl);
        let same = WritingMode::inherited(None, None, parent);
        assert_eq!(same.kind(), WritingModeKind::VerticalRl);
        assert!(same.is_rtl());

        let own = WritingMode::inherited(Some("horizontal-tb"), Some("ltr"), parent);
        assert_eq!(own.kind(), WritingModeKind::HorizontalTb);
        assert!(!own.is_rtl());
        assert!(!own.is_vertical());

        // Only one part overridden: the other still inherits.
        let mode_only = WritingMode::inherited(Some("vertical-lr"), None, parent);
        assert_eq!(mode_only.kind(), WritingModeKind::VerticalLr);
        assert!(mode_only.is_rtl());
        let dir_only = WritingMode::inherited(None, Some("ltr"), parent);
        assert_eq!(dir_only.kind(), WritingModeKind::VerticalRl);
        assert!(!dir_only.is_rtl());

        // Unrecognised own values inherit (the cascade drops them anyway).
        let bogus = WritingMode::inherited(Some("10px"), Some("sideways"), parent);
        assert_eq!(bogus.kind(), WritingModeKind::VerticalRl);
        assert!(bogus.is_rtl());

        // `from_computed` is the standalone form for callers without a parent.
        let flat = WritingMode::from_computed("vertical-rl", "rtl");
        assert_eq!(flat.kind(), WritingModeKind::VerticalRl);
        assert!(flat.is_rtl());
        assert_eq!(
            WritingMode::from_computed("bogus", "bogus"),
            WritingMode::horizontal_tb()
        );
    }

    /// Axis and side accessors agree with the §6.4 table.
    #[test]
    fn w196a_axis_and_side_accessors() {
        let h = WritingMode::horizontal_tb();
        assert_eq!(h.inline_axis(), PhysicalAxis::Horizontal);
        assert_eq!(h.block_axis(), PhysicalAxis::Vertical);
        assert_eq!(h.block_start(), PhysicalSide::Top);
        assert_eq!(h.block_end(), PhysicalSide::Bottom);
        assert_eq!(h.inline_start(), PhysicalSide::Left);
        assert_eq!(h.inline_end(), PhysicalSide::Right);

        let v = vrl();
        assert_eq!(v.inline_axis(), PhysicalAxis::Vertical);
        assert_eq!(v.block_axis(), PhysicalAxis::Horizontal);
        assert_eq!(v.block_start(), PhysicalSide::Right);
        assert_eq!(v.block_end(), PhysicalSide::Left);
        assert_eq!(v.inline_start(), PhysicalSide::Top);
        assert_eq!(v.inline_end(), PhysicalSide::Bottom);

        assert_eq!(v.physical_side(LogicalSide::InlineStart), PhysicalSide::Top);
        assert_eq!(
            v.physical_side(LogicalSide::BlockStart),
            PhysicalSide::Right
        );
        assert_eq!(
            vrl_rtl().physical_side(LogicalSide::InlineStart),
            PhysicalSide::Bottom
        );

        assert_eq!(PhysicalSide::Top.opposite(), PhysicalSide::Bottom);
        assert_eq!(PhysicalSide::Left.axis(), PhysicalAxis::Horizontal);
        assert_eq!(PhysicalSide::Bottom.axis(), PhysicalAxis::Vertical);
        assert_eq!(PhysicalSide::Right.as_str(), "right");
        assert_eq!(LogicalSide::InlineEnd.opposite(), LogicalSide::InlineStart);
        assert_eq!(PhysicalAxis::Vertical.other(), PhysicalAxis::Horizontal);
        assert!(PhysicalAxis::Horizontal.is_horizontal());
    }
}
