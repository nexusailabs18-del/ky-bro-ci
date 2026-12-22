//! used_value — CSS used-value resolution pass (W90A follow-up).
//!
//! The computed-style path (`getComputedStyle`) reports *resolved* values:
//! percentages become used pixel lengths, `auto` margins become their used
//! values, `width: auto` becomes the used width, and math functions fold.
//! This module is the layout crate's home for that resolution so the
//! computed-style path can query it instead of hand-rolling the arithmetic
//! (the prelude's percent/auto-margin logic predates this pass).
//!
//! Scope (readme.md §5.0 seam — no engine types, plain strings + f32):
//!
//! * percentages resolved against the containing block's definite size
//!   (per-axis: inline size for width/margins/paddings, block size for
//!   height/insets — css-box §5.1);
//! * `auto` margins on the inline axis: centering / space distribution per
//!   CSS 2.1 §10.3.3 (block layout) and §10.3.7 (absolutely positioned);
//! * `width: auto` / `height: auto`: fill (in-flow block), shrink-to-fit
//!   (min(max(min-content, available), max-content)) for floats,
//!   inline-block and abs-pos with one inset auto, and inset stretch for
//!   abs-pos with both insets definite;
//! * `min()` / `max()` / `clamp()` / `fit-content()` / `calc()` math
//!   functions (see [`crate::used_value_math`]);
//! * min/max-width/min/max-height clamping of the used width/height
//!   (css-sizing §4).
//!
//! The entry point is [`used_value`], which the prelude owner can call via a
//! host fn: pass the property name, the declared (computed) value and a
//! [`UsedValueContext`]; `Some(serialized)` means "replace the computed
//! value with this used value", `None` means "keep the computed value"
//! (indefinite containing block, unsupported property, or nothing to
//! resolve).

use std::collections::BTreeMap;

use crate::used_value_math::{eval_to_px, is_math_function, MathEnv};
use crate::writing_mode::{logical_to_physical_property, PhysicalSide, WritingMode};

/// The containing-block axis a percentage in `property` resolves against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PercentageAxis {
    /// The containing block's inline size (width in horizontal writing modes).
    Inline,
    /// The containing block's block size (height in horizontal writing modes).
    Block,
}

impl PercentageAxis {
    /// The other axis.
    #[inline]
    pub fn other(self) -> Self {
        match self {
            PercentageAxis::Inline => PercentageAxis::Block,
            PercentageAxis::Block => PercentageAxis::Inline,
        }
    }
}

/// The containing-block axis a percentage in `property` resolves against, or
/// `None` when the property takes no `<length-percentage>` this pass handles.
///
/// Margin/padding/border-width percentages always use the INLINE size, even
/// for the block-axis sides (css-box §5.1). Insets and width/height use
/// their own axis. The caller uses this to pick which containing-block size
/// to measure before calling [`used_value`].
///
/// This table is **writing-mode agnostic**: it answers for the margins,
/// paddings and border widths, whose base is the inline size in every mode.
/// Sizes and insets go through [`axis_property`] instead, because a physical
/// `width` is the inline axis only when the inline axis is horizontal.
pub fn percentage_axis(property: &str) -> Option<PercentageAxis> {
    let p = property.trim().to_ascii_lowercase();
    Some(match p.as_str() {
        // Inline axis. Margins/paddings/border-widths always resolve against
        // the inline size regardless of side (css-box §5.1).
        "width" | "min-width" | "max-width" | "left" | "right" | "inset-inline-start"
        | "inset-inline-end" | "margin-left" | "margin-right" | "margin-top" | "margin-bottom"
        | "margin-inline-start" | "margin-inline-end" | "margin-block-start" | "margin-block-end"
        | "padding-left" | "padding-right" | "padding-top" | "padding-bottom"
        | "padding-inline-start" | "padding-inline-end" | "padding-block-start"
        | "padding-block-end" | "border-left-width" | "border-right-width" | "border-top-width"
        | "border-bottom-width" | "border-inline-start-width" | "border-inline-end-width"
        | "border-block-start-width" | "border-block-end-width" => PercentageAxis::Inline,
        // Block axis.
        "height" | "min-height" | "max-height" | "top" | "bottom" | "inset-block-start"
        | "inset-block-end" => PercentageAxis::Block,
        // W158A: logical size properties (axis-level, no side).
        "inline-size" | "min-inline-size" | "max-inline-size" => PercentageAxis::Inline,
        "block-size" | "min-block-size" | "max-block-size" => PercentageAxis::Block,
        _ => return None,
    })
}

/// The containing-block axis a percentage in a **size or inset** property
/// resolves against, honouring logical spellings and mapping physical ones
/// through `wm` (W158A).
///
/// This is the piece [`percentage_axis`] deliberately leaves out: `width` and
/// `height` are *physical* properties, so `width: 50%` resolves against the
/// containing block's width in every writing mode, while the logical
/// `inline-size: 50%` always resolves against its inline size — which in a
/// vertical mode *is* its height (css-writing-modes-4 §6.1, §7.2).
///
/// It has to be read from the property **as spelled**, before
/// [`UsedValueContext::canonical_property`] rewrites it: `inline-size`
/// canonicalizes to `height` in a vertical mode, and that physical name would
/// otherwise claim the block axis.
fn axis_property(property: &str, wm: WritingMode) -> Option<PercentageAxis> {
    let p = property.trim().to_ascii_lowercase();
    let (axis, logical) = match p.as_str() {
        // Logical spellings carry their own axis.
        "inline-size" | "min-inline-size" | "max-inline-size" | "inset-inline-start"
        | "inset-inline-end" => (PercentageAxis::Inline, true),
        "block-size" | "min-block-size" | "max-block-size" | "inset-block-start"
        | "inset-block-end" => (PercentageAxis::Block, true),
        // Physical spellings are fixed by the writing mode.
        "width" | "min-width" | "max-width" | "left" | "right" => (PercentageAxis::Inline, false),
        "height" | "min-height" | "max-height" | "top" | "bottom" => {
            (PercentageAxis::Block, false)
        }
        _ => return None,
    };
    Some(if logical || wm.inline_axis().is_horizontal() {
        axis
    } else {
        axis.other()
    })
}

/// Everything the resolution pass needs about the box and its environment.
///
/// `own` carries the box's own computed values (property -> value string,
/// kebab-case, e.g. `"margin-left" -> "auto"`); missing entries fall back to
/// the property's initial value. Sizes are `None` when indefinite.
#[derive(Debug, Clone, Default)]
pub struct UsedValueContext {
    /// Containing block inline size (width axis). `None` = indefinite.
    pub containing_width: Option<f32>,
    /// Containing block block size (height axis). `None` = indefinite.
    pub containing_height: Option<f32>,
    /// The box's own computed values, e.g. `("width", "50%")`.
    pub own: BTreeMap<String, String>,
    /// Intrinsic (content) sizes for shrink-to-fit and `fit-content()`.
    pub min_content_width: Option<f32>,
    pub max_content_width: Option<f32>,
    pub min_content_height: Option<f32>,
    pub max_content_height: Option<f32>,
    /// Element font size (em) and root font size (rem) for math functions.
    pub font_size: Option<f32>,
    pub root_font_size: Option<f32>,
    /// Viewport size (vw/vh/vmin/vmax) for math functions.
    pub viewport_width: Option<f32>,
    pub viewport_height: Option<f32>,
    /// False when the box generates no principal box (display:none,
    /// display:contents, non-replaced inline): percentages stay percentages
    /// and used values are not clamped (WPT
    /// getComputedStyle-resolved-min-max-clamping).
    pub generates_box: bool,
    /// The parent's computed `display`, when known. Flex/grid items resolve
    /// `auto` margins and `min-width: auto` differently, so the pass needs it.
    pub parent_display: Option<String>,
    /// The parent flex container's computed `flex-direction`, when the parent
    /// is a flex container. It decides which of the box's axes is the main
    /// axis — and therefore what `flex-basis` percentages resolve against
    /// (css-flexbox-1 §7.1). Absent falls back to `row`, the property's
    /// initial value.
    pub parent_flex_direction: Option<String>,
    /// The box's effective writing mode (W158A). `horizontal-tb` — the default
    /// — makes [`UsedValueContext::axis_size`] return the containing block's
    /// width for the inline axis and its height for the block axis, which is
    /// what every pre-W158A caller assumed.
    pub writing_mode: WritingMode,
}

impl UsedValueContext {
    /// A context that generates a box with an empty own-value map.
    pub fn new() -> Self {
        Self { generates_box: true, ..Default::default() }
    }

    /// Set the containing block sizes (either may be `None` = indefinite).
    pub fn containing(mut self, width: Option<f32>, height: Option<f32>) -> Self {
        self.containing_width = width;
        self.containing_height = height;
        self
    }

    /// Add one own computed value.
    pub fn own(mut self, property: &str, value: impl Into<String>) -> Self {
        self.own.insert(property.to_ascii_lowercase(), value.into());
        self
    }

    /// Set the intrinsic (min/max-content) sizes.
    pub fn intrinsic(
        mut self,
        min_width: Option<f32>,
        max_width: Option<f32>,
        min_height: Option<f32>,
        max_height: Option<f32>,
    ) -> Self {
        self.min_content_width = min_width;
        self.max_content_width = max_width;
        self.min_content_height = min_height;
        self.max_content_height = max_height;
        self
    }

    /// Set the font environment for math functions.
    pub fn font(mut self, size: Option<f32>, root: Option<f32>) -> Self {
        self.font_size = size;
        self.root_font_size = root;
        self
    }

    /// Set the viewport size for math functions.
    pub fn viewport(mut self, width: Option<f32>, height: Option<f32>) -> Self {
        self.viewport_width = width;
        self.viewport_height = height;
        self
    }

    /// An own computed value, if present.
    pub fn own_value(&self, property: &str) -> Option<&str> {
        self.own.get(&property.to_ascii_lowercase()).map(|s| s.as_str())
    }

    /// Set the box's effective writing mode (W158A).
    pub fn writing_mode(mut self, wm: WritingMode) -> Self {
        self.writing_mode = wm;
        self
    }

    /// The physical property a logical property name maps to in this
    /// context's writing mode, or the name itself when it is already physical
    /// (W158A).
    pub fn canonical_property(&self, property: &str) -> String {
        logical_to_physical_property(property, self.writing_mode)
            .unwrap_or_else(|| property.trim().to_ascii_lowercase())
    }

    fn own_lower(&self, property: &str) -> Option<String> {
        self.own_value(property).map(|s| s.trim().to_ascii_lowercase())
    }

    fn own_display(&self) -> String {
        self.own_lower("display").unwrap_or_else(|| "inline".to_string())
    }

    fn own_position(&self) -> String {
        self.own_lower("position").unwrap_or_else(|| "static".to_string())
    }

    fn own_float(&self) -> String {
        self.own_lower("float").unwrap_or_else(|| "none".to_string())
    }

    fn own_is_auto(&self, property: &str) -> bool {
        matches!(self.own_lower(property).as_deref(), Some("auto"))
    }

    /// True when the parent is a flex/grid container (the box is a flex/grid
    /// item, whose `auto` margins and `min-*: auto` follow the flex/grid
    /// algorithms rather than block layout).
    pub fn is_flex_or_grid_item(&self) -> bool {
        let display = self.parent_display.as_deref().map(|d| d.trim().to_ascii_lowercase());
        matches!(display.as_deref(), Some("flex") | Some("inline-flex") | Some("grid") | Some("inline-grid"))
    }

    /// True when the parent is a **flex** container and the box is one of its
    /// in-flow items (css-flexbox-1 §4.1: an out-of-flow child of a flex
    /// container is not a flex item). Grid items are excluded — their
    /// automatic sizes stretch into the grid area instead of sizing from
    /// content (css-grid §12.5).
    pub fn is_flex_item(&self) -> bool {
        if !self.is_flex_or_grid_item() {
            return false;
        }
        if matches!(self.own_position().as_str(), "absolute" | "fixed") {
            return false;
        }
        let display = self.parent_display.as_deref().map(|d| d.trim().to_ascii_lowercase());
        matches!(display.as_deref(), Some("flex") | Some("inline-flex"))
    }

    /// The box's main axis when it is a flex item: the inline axis for a row
    /// flex container, the block axis for a column one (css-flexbox-1 §5.1).
    /// `None` for anything that is not a flex item.
    pub fn flex_main_axis(&self) -> Option<PercentageAxis> {
        if !self.is_flex_item() {
            return None;
        }
        let direction = self
            .parent_flex_direction
            .as_deref()
            .map(|d| d.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "row".to_string());
        Some(match direction.as_str() {
            "column" | "column-reverse" => PercentageAxis::Block,
            _ => PercentageAxis::Inline,
        })
    }

    fn aspect_ratio_non_auto(&self) -> bool {
        matches!(self.own_lower("aspect-ratio").as_deref(), Some(v) if v != "auto" && !v.is_empty())
    }

    /// The containing block's size on `axis`, mapped through the box's
    /// writing mode (W158A).
    ///
    /// `PercentageAxis::Inline` is the containing block's **inline** size —
    /// its width in horizontal writing modes and its height in vertical ones
    /// (css-writing-modes-4 §6.1/§7.2). With the default `horizontal-tb` this
    /// is the pre-W158A `containing_width`/`containing_height` pair.
    fn axis_size(&self, axis: PercentageAxis) -> Option<f32> {
        let horizontal = self.writing_mode.inline_axis().is_horizontal();
        let (inline, block) = if horizontal {
            (self.containing_width, self.containing_height)
        } else {
            (self.containing_height, self.containing_width)
        };
        match axis {
            PercentageAxis::Inline => inline,
            PercentageAxis::Block => block,
        }
    }

    fn math_env(&self, axis: PercentageAxis) -> MathEnv {
        let (min_content, max_content) = match axis {
            PercentageAxis::Inline => (self.min_content_width, self.max_content_width),
            PercentageAxis::Block => (self.min_content_height, self.max_content_height),
        };
        MathEnv {
            percent_base: self.axis_size(axis),
            font_size: self.font_size,
            root_font_size: self.root_font_size,
            viewport: match (self.viewport_width, self.viewport_height) {
                (Some(w), Some(h)) => Some((w, h)),
                _ => None,
            },
            min_content,
            max_content,
        }
    }
}

/// Resolve the used value of `property` given its declared (computed) value
/// `declared` and the layout `context`.
///
/// Returns `Some(serialized used value)` when the used value differs from
/// the computed value (or needs normalizing, e.g. unitless zero -> `0px`),
/// and `None` when the computed value stands (indefinite containing block,
/// unsupported property, or the value is already used/final).
pub fn used_value(property: &str, declared: &str, ctx: &UsedValueContext) -> Option<String> {
    // W158A: resolve the property to its physical spelling first, so a logical
    // declaration (`inline-size`, `inset-block-start`, `margin-inline-start`)
    // runs through exactly the same arithmetic as its physical twin. In
    // `horizontal-tb` — the default — the mapping is the identity.
    let prop = ctx.canonical_property(property);
    let decl = declared.trim();
    if decl.is_empty() {
        return None;
    }
    let decl = decl.to_ascii_lowercase();

    // The percentage axis, read from the property **as spelled** — see
    // [`axis_property`] for why this cannot wait until after the name is
    // canonicalized. Margins/paddings/border widths fall back to
    // [`percentage_axis`], whose base is the inline size in every mode.
    let axis = axis_property(property, ctx.writing_mode).or_else(|| percentage_axis(&prop));

    // 1. `auto` margins (CSS 2.1 §10.3.3 / §10.3.7).
    if is_margin_property(&prop) && decl == "auto" {
        return resolve_auto_margin(&prop, ctx);
    }

    // 2. `min-width: auto` / `min-height: auto` (css-sizing §4.5). This is a
    //    computed-value rule, so it applies even when no box is generated.
    if (prop == "min-width" || prop == "min-height") && decl == "auto" {
        return resolve_min_auto(ctx);
    }

    // 2b. `flex-basis` (css-flexbox-1 §7.1): a definite length or percentage
    //     resolves against the flex container's inner main size; `auto`
    //     stands unless the main size property is definite.
    if prop == "flex-basis" {
        return resolve_flex_basis(&decl, ctx);
    }

    // A box that generates no principal box (display:none / contents,
    // non-replaced inline) has no used value: the computed value stands and
    // width/height are not clamped (WPT
    // getComputedStyle-resolved-min-max-clamping).
    if !ctx.generates_box {
        return None;
    }

    // 3. `width: auto` / `height: auto`: fill, shrink-to-fit or stretch.
    //    (`prop` is the canonical physical name, so a logical `inline-size`
    //    declaration arrives here as `width` or `height` per the writing mode.)
    if prop == "width" || prop == "height" {
        if let Some(axis) = axis {
            if decl == "auto" {
                return used_axis_size(axis, ctx).map(serialize_px);
            }
            // 3b. Intrinsic keywords.
            if let Some(px) = intrinsic_keyword_px(axis, &decl, ctx) {
                return Some(serialize_px(px));
            }
        }
    }

    // 4. Lengths, percentages and math functions.
    let axis = axis?;
    let px = resolve_declared_length(&decl, ctx, axis)?;
    // 5. Used width/height are clamped by min/max (css-sizing §4).
    let px = if prop == "width" || prop == "height" {
        clamp_axis_size(axis, px, ctx)
    } else {
        px
    };
    let serialized = serialize_px(px);
    if serialized == decl { None } else { Some(serialized) }
}

/// Resolve a `<length-percentage>` declaration to px against a
/// containing-block size (W126A out-of-flow positioning).
///
/// This is the layout pass's entry point into the same resolution rules the
/// computed-style path uses, so an inset declared as `50%` or
/// `calc(100% - 40px)` resolves identically in both places:
///
/// * `auto` and empty declarations resolve to `None` (nothing to resolve);
/// * percentages resolve against `base` — the containing block's size on the
///   property's axis (inline size for `left`/`right`/`width`, block size for
///   `top`/`bottom`/`height`, css-box §5.1);
/// * math functions (`calc()`/`min()`/`max()`/`clamp()`/`fit-content()`) are
///   evaluated with `base` as their percentage base;
/// * anything else is parsed as a px length.
///
/// `base` is `None` when the containing block size is indefinite, which makes
/// percentages (and percentage-bearing math functions) indefinite too.
pub fn resolve_length_px(declared: &str, base: Option<f32>) -> Option<f32> {
    let decl = declared.trim();
    // Fast path: a declaration that is already lowercase and free of interior
    // whitespace — every plain length and percentage — is matched in place. The
    // `to_ascii_lowercase` copy is only paid for by mixed-case or padded
    // declarations (`calc( … )` spellings included).
    let lowered;
    let decl: &str = if decl.bytes().any(|b| b.is_ascii_uppercase() || b.is_ascii_whitespace()) {
        lowered = decl.to_ascii_lowercase();
        lowered.as_str()
    } else {
        decl
    };
    if decl.is_empty() || decl == "auto" {
        return None;
    }
    if let Some(base) = base {
        if !base.is_finite() || base < 0.0 {
            return None; // indefinite containing block
        }
    }
    if is_math_function(&decl) {
        let env = MathEnv { percent_base: base, ..Default::default() };
        return eval_to_px(&decl, &env);
    }
    if let Some(pct) = parse_percentage(&decl) {
        return base.map(|b| b * pct / 100.0);
    }
    parse_px(&decl)
}

/// The used inline size (width) of the box, when it can be resolved.
pub fn used_width(ctx: &UsedValueContext) -> Option<f32> {
    used_axis_size(PercentageAxis::Inline, ctx)
}

/// The used block size (height) of the box, when it can be resolved.
pub fn used_height(ctx: &UsedValueContext) -> Option<f32> {
    used_axis_size(PercentageAxis::Block, ctx)
}

// ---------------------------------------------------------------------------
// Resolution internals
// ---------------------------------------------------------------------------

fn is_margin_property(prop: &str) -> bool {
    matches!(
        prop,
        "margin-left"
            | "margin-right"
            | "margin-top"
            | "margin-bottom"
            | "margin-inline-start"
            | "margin-inline-end"
            | "margin-block-start"
            | "margin-block-end"
    )
}

/// Resolve `auto` for a margin property.
///
/// Inline axis (left/right): CSS 2.1 §10.3.3 block layout — with a definite
/// used width the free space is distributed (both auto: centered halves;
/// one auto: all of it), over-constrained or `width: auto` collapses the
/// auto margins to zero. Block axis (top/bottom): the used value is zero for
/// in-flow boxes (CSS 2.1 §10.6.2).
///
/// W158A: which of the two physical axes is "the inline axis" depends on the
/// box's writing mode — `margin-left` is an inline margin in `horizontal-tb`
/// and a block margin in `vertical-rl`. The sibling lookups therefore go
/// through the writing mode, and also accept the logical spelling, because the
/// computed-style path may have stored either.
fn resolve_auto_margin(prop: &str, ctx: &UsedValueContext) -> Option<String> {
    if !ctx.generates_box {
        return None; // no box -> the computed value `auto` stands
    }
    // Flex/grid items: auto margins are absorbed by the flex/grid algorithm.
    if ctx.is_flex_or_grid_item() {
        return None;
    }
    let wm = ctx.writing_mode;
    let inline_axis = prop.starts_with("margin-") && is_inline_side(prop, wm);
    if !inline_axis {
        // Block-axis margins: the used value is zero for in-flow boxes
        // (CSS 2.1 §10.6.2). Logical inline margins map onto a physical side
        // through `wm`, which `canonical_property` already did.
        return Some("0px".to_string());
    }
    // Inline-level boxes keep `auto` (matches the prelude's W90A behavior).
    if is_inline_level(&ctx.own_display()) {
        return None;
    }
    // Floats: auto margins are zero (CSS 2.1 §9.5).
    if ctx.own_float() != "none" {
        return Some("0px".to_string());
    }
    let cb = ctx.axis_size(PercentageAxis::Inline)?;
    if !cb.is_finite() || cb <= 0.0 {
        return None;
    }
    let used = used_width(ctx)?;
    let free = cb - used - fixed_for_axis(ctx, PercentageAxis::Inline);
    if !free.is_finite() || free < 0.0 {
        // Over-constrained: auto margins collapse to zero.
        return Some("0px".to_string());
    }
    let start_auto = own_margin_auto(ctx, wm, PercentageAxis::Inline, true);
    let end_auto = own_margin_auto(ctx, wm, PercentageAxis::Inline, false);
    if start_auto && end_auto {
        Some(serialize_px(free / 2.0))
    } else {
        // Exactly one auto margin takes all the free space.
        Some(serialize_px(free))
    }
}

/// True when `prop` (a physical `margin-<side>`) sits on `wm`'s inline axis.
fn is_inline_side(prop: &str, wm: WritingMode) -> bool {
    let side = match prop.strip_prefix("margin-") {
        Some(s) => s,
        None => return false,
    };
    let physical = match side {
        "top" => PhysicalSide::Top,
        "right" => PhysicalSide::Right,
        "bottom" => PhysicalSide::Bottom,
        "left" => PhysicalSide::Left,
        _ => return false,
    };
    physical.axis() == wm.inline_axis()
}

/// The physical longhand name of `family` on `side` (`("margin", Top)` →
/// `"margin-top"`, `("inset", Top)` → `"top"`, `("border", Top)` →
/// `"border-top-width"`).
///
/// A match rather than `format!` because these run once per edge per box in
/// the used-value pass (readme.md: no allocation in hot paths).
fn physical_prop(family: &str, side: PhysicalSide) -> &'static str {
    match (family, side) {
        ("margin", PhysicalSide::Top) => "margin-top",
        ("margin", PhysicalSide::Right) => "margin-right",
        ("margin", PhysicalSide::Bottom) => "margin-bottom",
        ("margin", PhysicalSide::Left) => "margin-left",
        ("padding", PhysicalSide::Top) => "padding-top",
        ("padding", PhysicalSide::Right) => "padding-right",
        ("padding", PhysicalSide::Bottom) => "padding-bottom",
        ("padding", PhysicalSide::Left) => "padding-left",
        ("border", PhysicalSide::Top) => "border-top-width",
        ("border", PhysicalSide::Right) => "border-right-width",
        ("border", PhysicalSide::Bottom) => "border-bottom-width",
        ("border", PhysicalSide::Left) => "border-left-width",
        ("inset", PhysicalSide::Top) => "top",
        ("inset", PhysicalSide::Right) => "right",
        ("inset", PhysicalSide::Bottom) => "bottom",
        ("inset", PhysicalSide::Left) => "left",
        _ => "",
    }
}

/// The logical longhand names of one axis's start/end edge in `family`
/// (`("margin", Inline)` → `("margin-inline-start", "margin-inline-end")`).
fn logical_pair(family: &str, axis: PercentageAxis) -> (&'static str, &'static str) {
    let inline = axis == PercentageAxis::Inline;
    match family {
        "margin" => {
            if inline {
                ("margin-inline-start", "margin-inline-end")
            } else {
                ("margin-block-start", "margin-block-end")
            }
        }
        "padding" => {
            if inline {
                ("padding-inline-start", "padding-inline-end")
            } else {
                ("padding-block-start", "padding-block-end")
            }
        }
        "border" => {
            if inline {
                ("border-inline-start-width", "border-inline-end-width")
            } else {
                ("border-block-start-width", "border-block-end-width")
            }
        }
        "inset" => {
            if inline {
                ("inset-inline-start", "inset-inline-end")
            } else {
                ("inset-block-start", "inset-block-end")
            }
        }
        _ => ("", ""),
    }
}

/// The `(physical, logical)` property names of one axis's start/end edge in
/// `family`. The physical name comes first because the physical longhand wins
/// when both are declared.
fn edge_pair(family: &str, wm: WritingMode, axis: PercentageAxis, start: bool) -> (&'static str, &'static str) {
    let (p_start, p_end) = if axis == PercentageAxis::Inline {
        (wm.inline_start(), wm.inline_end())
    } else {
        (wm.block_start(), wm.block_end())
    };
    let (l_start, l_end) = logical_pair(family, axis);
    if start {
        (physical_prop(family, p_start), l_start)
    } else {
        (physical_prop(family, p_end), l_end)
    }
}

/// True when the start/end margin on `axis` is declared `auto`, checking the
/// physical spelling first and the logical one as a fallback (the physical
/// longhand wins when both are declared).
fn own_margin_auto(ctx: &UsedValueContext, wm: WritingMode, axis: PercentageAxis, start: bool) -> bool {
    let (phys, logical) = edge_pair("margin", wm, axis, start);
    ctx.own_is_auto(phys) || ctx.own_is_auto(logical)
}

/// True when one axis's start/end inset is declared `auto` (or absent).
fn own_inset_auto(ctx: &UsedValueContext, wm: WritingMode, axis: PercentageAxis, start: bool) -> bool {
    let (phys, logical) = edge_pair("inset", wm, axis, start);
    match ctx.own_lower(phys).or_else(|| ctx.own_lower(logical)).as_deref() {
        None | Some("auto") => true,
        Some(_) => false,
    }
}

/// One axis's start/end inset resolved to px, or `None` when it is `auto` or
/// absent.
fn own_inset_px(ctx: &UsedValueContext, wm: WritingMode, axis: PercentageAxis, start: bool) -> Option<f32> {
    let (phys, logical) = edge_pair("inset", wm, axis, start);
    let decl = ctx.own_lower(phys).or_else(|| ctx.own_lower(logical))?;
    parse_px(&decl)
}

/// `min-width: auto` / `min-height: auto` resolve to zero unless the box is a
/// flex/grid item or has a non-auto aspect ratio (css-sizing §4.5; WPT
/// getComputedStyle-resolved-min-size-auto).
fn resolve_min_auto(ctx: &UsedValueContext) -> Option<String> {
    if !ctx.generates_box {
        return Some("0px".to_string()); // display:none subtree: zero regardless
    }
    if ctx.is_flex_or_grid_item() || ctx.aspect_ratio_non_auto() {
        return None; // keeps `auto`
    }
    Some("0px".to_string())
}

/// The used size of the box on `axis` (W158A: the axis, not the physical
/// property — `width` is the inline axis in every writing mode).
fn used_axis_size(axis: PercentageAxis, ctx: &UsedValueContext) -> Option<f32> {
    let cb = ctx.axis_size(axis)?;
    if !cb.is_finite() || cb < 0.0 {
        return None;
    }
    let decl = own_size_decl(ctx, axis).unwrap_or_else(|| "auto".to_string());

    if let Some(px) = intrinsic_keyword_px(axis, &decl, ctx) {
        return Some(px);
    }
    if decl == "auto" {
        let fixed = fixed_for_axis(ctx, axis);
        let position = ctx.own_position();
        let out_of_flow = position == "absolute" || position == "fixed";
        // A flex item's automatic main size is its flex base size: the
        // declared `flex-basis` when that is definite, else the content size
        // (css-flexbox-1 §9.2). The cross axis falls back to the content
        // size too — the hypothetical cross size (css-flexbox-1 §9.4) —
        // because `align-items: stretch` needs the line's cross size, which
        // this pass cannot know.
        if ctx.is_flex_item() {
            if ctx.flex_main_axis() == Some(axis) {
                if let Some(basis) = own_flex_basis_px(ctx, axis) {
                    return Some(clamp_axis_size(axis, basis, ctx));
                }
            }
            return shrink_to_fit_size(ctx, axis, cb);
        }
        // Shrink-to-fit: floats, inline-level non-replaced boxes, and
        // out-of-flow boxes with one inset auto (CSS 2.1 §10.3.5/§10.3.7).
        if shrink_to_fit_mode(ctx, axis) {
            return shrink_to_fit_size(ctx, axis, cb);
        }
        // Out-of-flow stretch: both insets definite.
        if out_of_flow {
            if !own_inset_auto(ctx, ctx.writing_mode, axis, true)
                && !own_inset_auto(ctx, ctx.writing_mode, axis, false)
            {
                let start = own_inset_px(ctx, ctx.writing_mode, axis, true)?;
                let end = own_inset_px(ctx, ctx.writing_mode, axis, false)?;
                return Some(cb - start - end - fixed);
            }
            return None; // one inset auto with no intrinsics: indefinite
        }
        // In-flow block-level: fill the containing block. Only the inline
        // axis fills — an in-flow block size is content-dependent.
        if axis == PercentageAxis::Inline {
            return Some(cb - fixed);
        }
        return None;
    }

    let px = resolve_declared_length(&decl, ctx, axis)?;
    Some(clamp_axis_size(axis, px, ctx))
}

/// The declared size on `axis`: the physical spelling, or the logical
/// `inline-size` / `block-size` as a fallback (W158A).
fn own_size_decl(ctx: &UsedValueContext, axis: PercentageAxis) -> Option<String> {
    let (phys, logical) = if axis == PercentageAxis::Inline {
        ("width", "inline-size")
    } else {
        ("height", "block-size")
    };
    ctx.own_lower(phys).or_else(|| ctx.own_lower(logical))
}

/// The box's intrinsic (min/max-content) sizes on `axis`.
fn own_intrinsic(ctx: &UsedValueContext, axis: PercentageAxis) -> (Option<f32>, Option<f32>) {
    if axis == PercentageAxis::Inline {
        (ctx.min_content_width, ctx.max_content_width)
    } else {
        (ctx.min_content_height, ctx.max_content_height)
    }
}

/// True when `width: auto` / `height: auto` shrink-to-fits rather than fills.
fn shrink_to_fit_mode(ctx: &UsedValueContext, axis: PercentageAxis) -> bool {
    if ctx.own_float() != "none" {
        return true;
    }
    // Inline-level non-replaced boxes (a plain `inline` box has no used
    // width/height, so it is excluded).
    if matches!(ctx.own_display().as_str(), "inline-block" | "inline-table" | "inline-flex" | "inline-grid" | "table-cell") {
        return true;
    }
    let position = ctx.own_position();
    if position == "absolute" || position == "fixed" {
        // One inset auto on this axis -> shrink-to-fit; both definite -> stretch.
        own_inset_auto(ctx, ctx.writing_mode, axis, true)
            || own_inset_auto(ctx, ctx.writing_mode, axis, false)
    } else {
        false
    }
}

/// The available inline size a shrink-to-fit box is fitted into.
fn shrink_to_fit_available(ctx: &UsedValueContext, cb: f32, axis: PercentageAxis) -> f32 {
    let position = ctx.own_position();
    if position == "absolute" || position == "fixed" {
        let start = if own_inset_auto(ctx, ctx.writing_mode, axis, true) {
            0.0
        } else {
            own_inset_px(ctx, ctx.writing_mode, axis, true).unwrap_or(0.0)
        };
        let end = if own_inset_auto(ctx, ctx.writing_mode, axis, false) {
            0.0
        } else {
            own_inset_px(ctx, ctx.writing_mode, axis, false).unwrap_or(0.0)
        };
        (cb - start - end).max(0.0)
    } else {
        cb
    }
}

/// The shrink-to-fit used size on `axis`: the max-content size clamped into
/// the available space, never below the min-content size (CSS 2.1
/// §10.3.5/§10.3.7).
fn shrink_to_fit_size(ctx: &UsedValueContext, axis: PercentageAxis, cb: f32) -> Option<f32> {
    let available = shrink_to_fit_available(ctx, cb, axis);
    let (min_content, max_content) = own_intrinsic(ctx, axis);
    let min_content = min_content?;
    let max_content = max_content?;
    Some(max_content.min(available.max(min_content)))
}

/// A flex item's declared `flex-basis` resolved to px, when it is definite.
///
/// `auto` and `content` carry no length: the flex base size then falls back
/// to the main size property or the content size (css-flexbox-1 §7.1), which
/// the caller resolves.
fn own_flex_basis_px(ctx: &UsedValueContext, axis: PercentageAxis) -> Option<f32> {
    let decl = ctx.own_lower("flex-basis")?;
    if matches!(decl.as_str(), "auto" | "content" | "min-content" | "max-content" | "fit-content") {
        return None;
    }
    resolve_declared_length(&decl, ctx, axis)
}

/// Resolve `flex-basis` (css-flexbox-1 §7.1).
///
/// Only a flex item has a main axis to resolve against; anything else keeps
/// its computed value. `auto`/`content` stand unless the box's main size
/// property is definite, which is then the flex base size.
fn resolve_flex_basis(decl: &str, ctx: &UsedValueContext) -> Option<String> {
    let axis = ctx.flex_main_axis()?;
    if matches!(decl, "auto" | "content") {
        let (phys, logical) = if axis == PercentageAxis::Inline {
            ("width", "inline-size")
        } else {
            ("height", "block-size")
        };
        let main = ctx.own_lower(phys).or_else(|| ctx.own_lower(logical))?;
        if main == "auto" {
            return None;
        }
        let px = resolve_declared_length(&main, ctx, axis)?;
        return Some(serialize_px(clamp_axis_size(axis, px, ctx)));
    }
    let px = resolve_declared_length(decl, ctx, axis)?;
    Some(serialize_px(px))
}

/// Resolve a declared length / percentage / math function to px.
fn resolve_declared_length(decl: &str, ctx: &UsedValueContext, axis: PercentageAxis) -> Option<f32> {
    if is_math_function(decl) {
        return eval_to_px(decl, &ctx.math_env(axis));
    }
    if let Some(pct) = parse_percentage(decl) {
        let base = ctx.axis_size(axis)?;
        if !base.is_finite() || base < 0.0 {
            return None; // indefinite containing block: percentage stands
        }
        return Some(base * pct / 100.0);
    }
    parse_px(decl)
}

/// Clamp a used size by its min/max constraints (css-sizing §4).
fn clamp_axis_size(axis: PercentageAxis, px: f32, ctx: &UsedValueContext) -> f32 {
    let mut v = px;
    if let Some(min) = ctx.numeric_constraint(axis, true) {
        v = v.max(min);
    }
    if let Some(max) = ctx.numeric_constraint(axis, false) {
        v = v.min(max);
    }
    v
}

impl UsedValueContext {
    /// A min/max-* constraint resolved to px, or `None` for no constraint.
    ///
    /// W158A: the physical and the logical spelling are both accepted, the
    /// physical one winning when both are declared.
    fn numeric_constraint(&self, axis: PercentageAxis, min: bool) -> Option<f32> {
        let (phys, logical) = match (axis, min) {
            (PercentageAxis::Inline, true) => ("min-width", "min-inline-size"),
            (PercentageAxis::Inline, false) => ("max-width", "max-inline-size"),
            (PercentageAxis::Block, true) => ("min-height", "min-block-size"),
            (PercentageAxis::Block, false) => ("max-height", "max-block-size"),
        };
        let decl = self.own_lower(phys).or_else(|| self.own_lower(logical))?;
        if decl == "none" {
            return None; // max-*: none
        }
        if decl == "auto" {
            // min-*: auto -> 0 for non-flex-items; a flex item's automatic
            // minimum size is content-based and unknown here.
            return if min && !self.is_flex_or_grid_item() { Some(0.0) } else { None };
        }
        resolve_declared_length(&decl, self, axis)
    }
}

/// `min-content` / `max-content` / `fit-content` keywords as px.
fn intrinsic_keyword_px(axis: PercentageAxis, decl: &str, ctx: &UsedValueContext) -> Option<f32> {
    let (min_content, max_content) = own_intrinsic(ctx, axis);
    match decl {
        "min-content" => min_content,
        "max-content" => max_content,
        "fit-content" => {
            let min_content = min_content?;
            let max_content = max_content?;
            let available = ctx.axis_size(axis)?;
            Some(max_content.min(available.max(min_content)))
        }
        _ => None,
    }
}

fn is_inline_level(display: &str) -> bool {
    matches!(display, "inline" | "inline-block" | "inline-table" | "inline-flex" | "inline-grid")
}

/// Sum of the margins/paddings/border-widths on `axis` that are not `auto`
/// (W158A: the physical sides come from the writing mode, so in a vertical
/// mode this is the top/bottom edges, not the left/right ones).
fn fixed_for_axis(ctx: &UsedValueContext, axis: PercentageAxis) -> f32 {
    let wm = ctx.writing_mode;
    let mut total = 0.0;
    for start in [true, false] {
        for family in ["margin", "padding", "border"] {
            let (phys, logical) = edge_pair(family, wm, axis, start);
            let v = ctx.own_lower(phys).or_else(|| ctx.own_lower(logical)).unwrap_or_default();
            if v == "auto" {
                continue; // the unknown being solved for
            }
            total += parse_px(&v).unwrap_or(0.0);
        }
    }
    total
}

/// Parse a `<length>` in px; unitless zero is accepted, anything else unitless
/// is not a length.
fn parse_px(value: &str) -> Option<f32> {
    let s = value.trim().to_ascii_lowercase();
    if let Some(body) = s.strip_suffix("px") {
        return body.trim().parse::<f32>().ok();
    }
    if let Ok(n) = s.parse::<f32>() {
        if n == 0.0 {
            return Some(0.0); // unitless zero
        }
    }
    None
}

/// Parse a `<percentage>` on the 0–100 scale (`"50%"` -> `50.0`).
fn parse_percentage(value: &str) -> Option<f32> {
    let s = value.trim();
    // `%` and the digits around it are ASCII; only a mixed-case spelling pays
    // for a lowercased copy.
    let lowered;
    let s: &str = if s.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = s.to_ascii_lowercase();
        lowered.as_str()
    } else {
        s
    };
    let body = s.strip_suffix('%')?;
    body.trim().parse::<f32>().ok()
}

/// Serialize a used px length the way the computed-style path reports it:
/// rounded to 4 decimal places, trailing zeros trimmed, `px` suffix.
pub fn serialize_px(value: f32) -> String {
    let rounded = (value * 10000.0).round() / 10000.0;
    let rounded = if rounded == 0.0 { 0.0 } else { rounded }; // no -0
    let mut s = format!("{rounded:.4}");
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    format!("{s}px")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A box-generating block with a definite containing block.
    fn block_ctx(cb_width: Option<f32>) -> UsedValueContext {
        UsedValueContext::new().containing(cb_width, None).own("display", "block")
    }

    #[test]
    fn percentage_width_against_definite_parent() {
        // WPT css/cssom/computed-style-001: #inside { width: 50% } inside
        // #outside { width: 200px } resolves to 100px.
        let ctx = block_ctx(Some(200.0)).own("width", "50%");
        assert_eq!(used_value("width", "50%", &ctx).as_deref(), Some("100px"));
        assert_eq!(used_width(&ctx), Some(100.0));
    }

    #[test]
    fn percentage_with_indefinite_containing_block_stands() {
        let ctx = block_ctx(None).own("width", "50%");
        assert_eq!(used_value("width", "50%", &ctx), None);
    }

    #[test]
    fn auto_margin_centering_block_layout() {
        // WPT css/cssom/computed-style-005 (#relative): 40px box, margin:
        // auto, 60px containing block -> 10px on both sides.
        let ctx = block_ctx(Some(60.0))
            .own("position", "relative")
            .own("width", "40px")
            .own("margin-left", "auto")
            .own("margin-right", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("10px"));
        assert_eq!(used_value("margin-right", "auto", &ctx).as_deref(), Some("10px"));
    }

    #[test]
    fn auto_margin_centering_absolutely_positioned() {
        // WPT css/cssom/computed-style-005 (#absolute): same numbers, but the
        // containing block is the positioned ancestor's padding box.
        let ctx = block_ctx(Some(60.0))
            .own("position", "absolute")
            .own("left", "0px")
            .own("right", "0px")
            .own("width", "40px")
            .own("margin-left", "auto")
            .own("margin-right", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("10px"));
        assert_eq!(used_value("margin-right", "auto", &ctx).as_deref(), Some("10px"));
    }

    #[test]
    fn auto_margin_one_sided_takes_free_space() {
        let ctx = block_ctx(Some(100.0))
            .own("width", "40px")
            .own("margin-left", "auto")
            .own("margin-right", "10px");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("50px"));
        assert_eq!(used_value("margin-right", "10px", &ctx), None); // already final
    }

    #[test]
    fn auto_margin_with_auto_width_collapses_to_zero() {
        // width:auto fills the containing block, so there is no free space
        // and the auto margins resolve to 0 (CSS 2.1 §10.3.3).
        let ctx = block_ctx(Some(200.0))
            .own("width", "auto")
            .own("margin-left", "auto")
            .own("margin-right", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("0px"));
        assert_eq!(used_value("margin-right", "auto", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn auto_margin_over_constrained_is_zero() {
        let ctx = block_ctx(Some(200.0))
            .own("width", "300px")
            .own("margin-left", "auto")
            .own("margin-right", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn auto_margin_inline_box_keeps_auto() {
        let ctx = UsedValueContext::new()
            .containing(Some(200.0), None)
            .own("display", "inline")
            .own("width", "40px")
            .own("margin-left", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx), None);
    }

    #[test]
    fn auto_margin_block_axis_is_zero() {
        let ctx = block_ctx(Some(200.0)).own("margin-top", "auto");
        assert_eq!(used_value("margin-top", "auto", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn auto_margin_flex_item_keeps_auto() {
        let mut ctx = block_ctx(Some(200.0));
        ctx.parent_display = Some("flex".to_string());
        ctx.own.insert("width".to_string(), "40px".to_string());
        ctx.own.insert("margin-left".to_string(), "auto".to_string());
        assert_eq!(used_value("margin-left", "auto", &ctx), None);
    }

    #[test]
    fn shrink_to_fit_float() {
        // min(max(min-content, available), max-content)
        let ctx = block_ctx(Some(200.0))
            .own("float", "left")
            .own("width", "auto")
            .intrinsic(Some(80.0), Some(300.0), None, None);
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("200px"));
        // Narrower max-content clamps the fit.
        let ctx = block_ctx(Some(200.0))
            .own("float", "left")
            .own("width", "auto")
            .intrinsic(Some(80.0), Some(150.0), None, None);
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("150px"));
        // Wider min-content wins over the available space.
        let ctx = block_ctx(Some(200.0))
            .own("float", "left")
            .own("width", "auto")
            .intrinsic(Some(250.0), Some(300.0), None, None);
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("250px"));
    }

    #[test]
    fn shrink_to_fit_inline_block() {
        let ctx = UsedValueContext::new()
            .containing(Some(200.0), None)
            .own("display", "inline-block")
            .own("width", "auto")
            .intrinsic(Some(80.0), Some(300.0), None, None);
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("200px"));
    }

    #[test]
    fn shrink_to_fit_without_intrinsics_is_indefinite() {
        let ctx = block_ctx(Some(200.0)).own("float", "left").own("width", "auto");
        assert_eq!(used_value("width", "auto", &ctx), None);
    }

    #[test]
    fn width_auto_fills_containing_block() {
        // 200 - (10+10 margins) - (10+10 padding) - (1+1 border) = 158
        let ctx = block_ctx(Some(200.0))
            .own("width", "auto")
            .own("margin-left", "10px")
            .own("margin-right", "10px")
            .own("padding-left", "10px")
            .own("padding-right", "10px")
            .own("border-left-width", "1px")
            .own("border-right-width", "1px");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("158px"));
        assert_eq!(used_width(&ctx), Some(158.0));
    }

    #[test]
    fn abs_pos_auto_width_stretches_between_insets() {
        let ctx = block_ctx(Some(100.0))
            .own("position", "absolute")
            .own("left", "0px")
            .own("right", "0px")
            .own("width", "auto");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("100px"));
        // With auto margins the stretched width leaves no free space.
        let ctx = ctx.own("margin-left", "auto").own("margin-right", "auto");
        assert_eq!(used_value("margin-left", "auto", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn abs_pos_auto_height_shrinks_to_fit_when_one_inset_auto() {
        // top: auto -> the height shrink-to-fits between the intrinsics.
        let ctx = block_ctx(Some(100.0))
            .containing(Some(100.0), Some(400.0))
            .own("position", "absolute")
            .own("top", "auto")
            .own("bottom", "0px")
            .own("height", "auto")
            .intrinsic(None, None, Some(30.0), Some(90.0));
        assert_eq!(used_value("height", "auto", &ctx).as_deref(), Some("90px"));
        assert_eq!(used_height(&ctx), Some(90.0));
        // Both insets definite -> stretch.
        let ctx = block_ctx(Some(100.0))
            .containing(Some(100.0), Some(400.0))
            .own("position", "absolute")
            .own("top", "0px")
            .own("bottom", "0px")
            .own("height", "auto");
        assert_eq!(used_value("height", "auto", &ctx).as_deref(), Some("400px"));
    }

    #[test]
    fn min_max_width_clamping() {
        // css-sizing §4: the used width is clamped by min/max-width.
        let ctx = block_ctx(Some(200.0))
            .own("width", "1px")
            .own("min-width", "10px")
            .own("max-width", "50px");
        assert_eq!(used_value("width", "1px", &ctx).as_deref(), Some("10px"));
        let ctx = block_ctx(Some(200.0))
            .own("width", "60px")
            .own("min-width", "10px")
            .own("max-width", "50px");
        assert_eq!(used_value("width", "60px", &ctx).as_deref(), Some("50px"));
        // In range: nothing to resolve.
        let ctx = block_ctx(Some(200.0))
            .own("width", "30px")
            .own("min-width", "10px")
            .own("max-width", "50px");
        assert_eq!(used_value("width", "30px", &ctx), None);
        // A percentage width is clamped too.
        let ctx = block_ctx(Some(200.0)).own("width", "50%").own("min-width", "150px");
        assert_eq!(used_value("width", "50%", &ctx).as_deref(), Some("150px"));
    }

    #[test]
    fn no_box_is_not_clamped_and_keeps_percentages() {
        // WPT getComputedStyle-resolved-min-max-clamping.
        let mut ctx = block_ctx(Some(200.0));
        ctx.generates_box = false;
        ctx.own.insert("min-width".to_string(), "10px".to_string());
        ctx.own.insert("max-width".to_string(), "50px".to_string());
        assert_eq!(used_value("width", "10%", &ctx), None);
        assert_eq!(used_value("width", "1px", &ctx), None);
        assert_eq!(used_value("width", "60px", &ctx), None);
        // min-width:auto is a computed-value rule and still resolves to 0.
        assert_eq!(used_value("min-width", "auto", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn math_function_width_resolves_against_containing_block() {
        // WPT getComputedStyle-calc: calc(100% - 40px) on a 200px box.
        let ctx = block_ctx(Some(200.0)).own("width", "calc(100% - 40px)");
        assert_eq!(used_value("width", "calc(100% - 40px)", &ctx).as_deref(), Some("160px"));
        // min()/max() pick at used-value time.
        let ctx = block_ctx(Some(200.0)).font(None, Some(16.0)).own("width", "min(20rem, 100%)");
        assert_eq!(used_value("width", "min(20rem, 100%)", &ctx).as_deref(), Some("200px"));
        let ctx = block_ctx(Some(200.0)).font(None, Some(16.0)).own("width", "max(20rem, 100%)");
        assert_eq!(used_value("width", "max(20rem, 100%)", &ctx).as_deref(), Some("320px"));
        // Indefinite containing block: the math value stands.
        let ctx = block_ctx(None).own("width", "calc(100% - 40px)");
        assert_eq!(used_value("width", "calc(100% - 40px)", &ctx), None);
    }

    #[test]
    fn margin_percentage_uses_inline_axis() {
        // css-box §5.1: margin percentages resolve against the inline size,
        // even margin-top/margin-bottom.
        let ctx = block_ctx(Some(200.0)).containing(Some(200.0), Some(100.0));
        assert_eq!(used_value("margin-top", "50%", &ctx).as_deref(), Some("100px"));
        assert_eq!(used_value("margin-left", "25%", &ctx).as_deref(), Some("50px"));
        assert_eq!(used_value("padding-left", "10%", &ctx).as_deref(), Some("20px"));
    }

    #[test]
    fn inset_percentage_uses_its_own_axis() {
        let ctx = block_ctx(Some(200.0)).containing(Some(200.0), Some(100.0));
        assert_eq!(used_value("top", "50%", &ctx).as_deref(), Some("50px"));
        assert_eq!(used_value("left", "50%", &ctx).as_deref(), Some("100px"));
    }

    #[test]
    fn min_width_auto_resolves_to_zero_unless_preserved() {
        let ctx = block_ctx(Some(200.0));
        assert_eq!(used_value("min-width", "auto", &ctx).as_deref(), Some("0px"));
        // Flex/grid item: keeps auto.
        let mut ctx = block_ctx(Some(200.0));
        ctx.parent_display = Some("grid".to_string());
        assert_eq!(used_value("min-width", "auto", &ctx), None);
        // Non-auto aspect-ratio: keeps auto.
        let ctx = block_ctx(Some(200.0)).own("aspect-ratio", "1/1");
        assert_eq!(used_value("min-width", "auto", &ctx), None);
    }

    #[test]
    fn intrinsic_keywords_resolve() {
        let ctx = block_ctx(Some(200.0)).intrinsic(Some(80.0), Some(300.0), Some(40.0), Some(120.0));
        assert_eq!(used_value("width", "min-content", &ctx).as_deref(), Some("80px"));
        assert_eq!(used_value("width", "max-content", &ctx).as_deref(), Some("300px"));
        assert_eq!(used_value("height", "min-content", &ctx).as_deref(), Some("40px"));
        assert_eq!(used_value("width", "fit-content", &ctx).as_deref(), Some("200px"));
        // Without intrinsics the keyword stands.
        let ctx = block_ctx(Some(200.0));
        assert_eq!(used_value("width", "min-content", &ctx), None);
    }

    #[test]
    fn unitless_zero_normalizes_to_px() {
        let ctx = block_ctx(Some(200.0));
        assert_eq!(used_value("width", "0", &ctx).as_deref(), Some("0px"));
        assert_eq!(used_value("margin-left", "0", &ctx).as_deref(), Some("0px"));
    }

    #[test]
    fn unsupported_properties_return_none() {
        let ctx = block_ctx(Some(200.0));
        assert_eq!(used_value("color", "red", &ctx), None);
        assert_eq!(used_value("font-size", "50%", &ctx), None);
        assert_eq!(used_value("display", "block", &ctx), None);
    }

    #[test]
    fn percentage_axis_mapping() {
        assert_eq!(percentage_axis("width"), Some(PercentageAxis::Inline));
        assert_eq!(percentage_axis("min-width"), Some(PercentageAxis::Inline));
        assert_eq!(percentage_axis("max-width"), Some(PercentageAxis::Inline));
        assert_eq!(percentage_axis("left"), Some(PercentageAxis::Inline));
        assert_eq!(percentage_axis("right"), Some(PercentageAxis::Inline));
        assert_eq!(percentage_axis("height"), Some(PercentageAxis::Block));
        assert_eq!(percentage_axis("min-height"), Some(PercentageAxis::Block));
        assert_eq!(percentage_axis("top"), Some(PercentageAxis::Block));
        assert_eq!(percentage_axis("bottom"), Some(PercentageAxis::Block));
        // Margins/paddings/borders always use the inline size (css-box §5.1).
        for p in ["margin-left", "margin-right", "margin-top", "margin-bottom", "padding-top", "padding-bottom", "border-left-width", "border-top-width"] {
            assert_eq!(percentage_axis(p), Some(PercentageAxis::Inline), "{p}");
        }
        assert_eq!(percentage_axis("color"), None);
        assert_eq!(percentage_axis("font-size"), None);
    }

    #[test]
    fn axis_property_maps_physical_names_through_the_writing_mode() {
        use crate::writing_mode::WritingModeKind;
        let htb = WritingMode::horizontal_tb();
        let vrl = WritingMode::new(WritingModeKind::VerticalRl, false);
        // horizontal-tb: `width` is the inline axis, `height` the block axis.
        assert_eq!(axis_property("width", htb), Some(PercentageAxis::Inline));
        assert_eq!(axis_property("height", htb), Some(PercentageAxis::Block));
        assert_eq!(axis_property("left", htb), Some(PercentageAxis::Inline));
        assert_eq!(axis_property("top", htb), Some(PercentageAxis::Block));
        assert_eq!(axis_property("min-width", htb), Some(PercentageAxis::Inline));
        // vertical-rl: the axes swap, so `width` becomes the *block* axis.
        assert_eq!(axis_property("width", vrl), Some(PercentageAxis::Block));
        assert_eq!(axis_property("height", vrl), Some(PercentageAxis::Inline));
        assert_eq!(axis_property("left", vrl), Some(PercentageAxis::Block));
        assert_eq!(axis_property("top", vrl), Some(PercentageAxis::Inline));
        // Logical spellings keep their own axis in every mode.
        for wm in [htb, vrl] {
            assert_eq!(axis_property("inline-size", wm), Some(PercentageAxis::Inline));
            assert_eq!(axis_property("block-size", wm), Some(PercentageAxis::Block));
            assert_eq!(axis_property("inset-inline-start", wm), Some(PercentageAxis::Inline));
            assert_eq!(axis_property("inset-block-end", wm), Some(PercentageAxis::Block));
            assert_eq!(axis_property("max-inline-size", wm), Some(PercentageAxis::Inline));
        }
        // Margins/paddings/borders are not this function's business.
        assert_eq!(axis_property("margin-left", vrl), None);
        assert_eq!(axis_property("color", htb), None);
    }

    #[test]
    fn percentage_axis_follows_the_writing_mode() {
        use crate::writing_mode::WritingModeKind;
        // css-writing-modes-4 §7.2: in a vertical writing mode the inline axis
        // is vertical, so a percentage on `inline-size` resolves against the
        // containing block's **height** and one on `block-size` against its
        // **width** — the opposite of `horizontal-tb`. The physical spellings
        // keep their own physical meaning throughout.
        let vrl = WritingMode::new(WritingModeKind::VerticalRl, false);
        let ctx = UsedValueContext::new()
            .containing(Some(200.0), Some(100.0))
            .own("display", "block")
            .writing_mode(vrl);
        // `inline-size` canonicalizes to `height` in this mode, and 50% of the
        // containing block's inline size (its 100px height) is 50px.
        assert_eq!(ctx.canonical_property("inline-size"), "height");
        assert_eq!(used_value("inline-size", "50%", &ctx).as_deref(), Some("50px"));
        assert_eq!(used_value("block-size", "25%", &ctx).as_deref(), Some("50px"));
        // The physical spellings resolve against the physical dimensions.
        assert_eq!(used_value("height", "50%", &ctx).as_deref(), Some("50px"));
        assert_eq!(used_value("width", "25%", &ctx).as_deref(), Some("50px"));
        // And the same declarations in horizontal-tb resolve the other way.
        let htb = UsedValueContext::new()
            .containing(Some(200.0), Some(100.0))
            .own("display", "block");
        assert_eq!(used_value("inline-size", "50%", &htb).as_deref(), Some("100px"));
        assert_eq!(used_value("block-size", "25%", &htb).as_deref(), Some("25px"));
    }

    #[test]
    fn logical_inset_percentage_uses_the_inline_axis() {
        use crate::writing_mode::WritingModeKind;
        // The getComputedStyle-inset-inline-containing-block-vertical shape: a
        // `vertical-rl` containing block, so `inset-inline-start: 50%` is 50%
        // of its *height*.
        let vrl = WritingMode::new(WritingModeKind::VerticalRl, false);
        let ctx = UsedValueContext::new()
            .containing(Some(200.0), Some(100.0))
            .own("display", "block")
            .own("position", "absolute")
            .writing_mode(vrl);
        assert_eq!(
            used_value("inset-inline-start", "50%", &ctx).as_deref(),
            Some("50px")
        );
        assert_eq!(
            used_value("inset-block-start", "25%", &ctx).as_deref(),
            Some("50px")
        );
    }

    #[test]
    fn serialize_px_rounds_and_trims() {
        assert_eq!(serialize_px(10.0), "10px");
        assert_eq!(serialize_px(0.0), "0px");
        assert_eq!(serialize_px(-0.0), "0px");
        assert_eq!(serialize_px(100.0 / 3.0), "33.3333px");
        assert_eq!(serialize_px(-8.0), "-8px");
        assert_eq!(serialize_px(158.0), "158px");
    }

    /// A flex item in a `direction` flex container, with a 400×300 containing
    /// block and intrinsic sizes 40–120 inline / 20–60 block.
    fn flex_item_ctx(direction: &str) -> UsedValueContext {
        let mut ctx = UsedValueContext::new()
            .containing(Some(400.0), Some(300.0))
            .own("display", "block")
            .intrinsic(Some(40.0), Some(120.0), Some(20.0), Some(60.0));
        ctx.parent_display = Some("flex".to_string());
        ctx.parent_flex_direction = Some(direction.to_string());
        ctx
    }

    #[test]
    fn flex_item_auto_main_size_sizes_from_content() {
        // No definite flex base size: the content size, not the containing
        // block (css-flexbox-1 §9.2).
        let ctx = flex_item_ctx("row").own("width", "auto");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("120px"));
    }

    #[test]
    fn flex_item_definite_flex_basis_sets_the_main_size() {
        let ctx = flex_item_ctx("row").own("width", "auto").own("flex-basis", "100px");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("100px"));
    }

    #[test]
    fn flex_item_auto_cross_size_is_content_based() {
        // The cross axis has no flex base size: the hypothetical cross size
        // is the content size (css-flexbox-1 §9.4). `align-items: stretch`
        // needs the line's cross size, which this pass cannot know.
        let ctx = flex_item_ctx("row").own("height", "auto");
        assert_eq!(used_value("height", "auto", &ctx).as_deref(), Some("60px"));
    }

    #[test]
    fn column_flex_item_main_axis_is_the_block_axis() {
        let ctx = flex_item_ctx("column").own("height", "auto").own("flex-basis", "100px");
        assert_eq!(used_value("height", "auto", &ctx).as_deref(), Some("100px"));
        let ctx = flex_item_ctx("column").own("width", "auto");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("120px"));
    }

    #[test]
    fn flex_basis_percentage_resolves_against_the_main_axis() {
        let row = flex_item_ctx("row").own("flex-basis", "50%");
        assert_eq!(used_value("flex-basis", "50%", &row).as_deref(), Some("200px"));
        let col = flex_item_ctx("column").own("flex-basis", "50%");
        assert_eq!(used_value("flex-basis", "50%", &col).as_deref(), Some("150px"));
    }

    #[test]
    fn flex_basis_auto_falls_back_to_the_main_size_property() {
        let ctx = flex_item_ctx("row").own("width", "80px");
        assert_eq!(used_value("flex-basis", "auto", &ctx).as_deref(), Some("80px"));
        // No definite main size property: `auto` stands.
        let ctx = flex_item_ctx("row");
        assert_eq!(used_value("flex-basis", "auto", &ctx), None);
    }

    #[test]
    fn flex_basis_keeps_computed_value_for_non_flex_items() {
        let ctx = block_ctx(Some(400.0)).own("flex-basis", "50%");
        assert_eq!(used_value("flex-basis", "50%", &ctx), None);
    }

    #[test]
    fn grid_item_auto_size_still_fills_the_area() {
        // Grid items stretch into their area; only flex items size from
        // content (css-grid §12.5).
        let mut ctx = UsedValueContext::new()
            .containing(Some(400.0), Some(300.0))
            .own("display", "block");
        ctx.parent_display = Some("grid".to_string());
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("400px"));
    }

    #[test]
    fn out_of_flow_flex_child_is_not_sized_by_the_flex_algorithm() {
        // An absolutely positioned child of a flex container is not a flex
        // item (css-flexbox-1 §4.1): the flex base size is ignored and CSS
        // 2.1 §10.3.7 sizing applies.
        let ctx = flex_item_ctx("row")
            .own("position", "absolute")
            .own("width", "auto")
            .own("flex-basis", "100px");
        assert_eq!(used_value("width", "auto", &ctx).as_deref(), Some("120px"));
    }
}