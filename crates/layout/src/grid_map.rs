//! grid_map — the css → layout grid bridge (W135A).
//!
//! `crates/css` owns the css-grid-1 grammar (`css::grid`); `crates/layout`
//! owns the placement engine (`crate::grid`) and the box-tree shapes it
//! consumes (`crate::box_tree::{GridLine, TrackSize, GridStyle, …}`). css
//! cannot import layout (layout depends on css), so the two sides are typed
//! twins with a documented 1:1 mapping (see the "Layout mapping" notes in
//! `css/src/grid.rs` and the mapping table in the W133A report §2). This
//! module is that mapping, in code: every function here is the single place a
//! css grid value becomes a layout grid value.
//!
//! ## Direction and ownership
//!
//! css → layout only. Nothing here imports `dom`, `jsrt` or `cdp`; the only
//! inputs are css typed values plus a [`UsedValueContext`] (W126A) that
//! supplies the environment unit conversion needs (font sizes, viewport,
//! containing-block sizes). That keeps the readme.md §5.0 seam intact: the
//! bridge is a pure function of typed css values + layout environment.
//!
//! ## What the bridge resolves, and what it leaves symbolic
//!
//! | css value | layout value | why |
//! |---|---|---|
//! | `TrackSize::Length(v, unit)` | `TrackSize::Length(px)` | layout is unit-less; `px` is exact, every other unit goes through `used_value_math::eval_to_px` against the context |
//! | `TrackSize::Percentage(p)` | `TrackSize::Percentage(p)` | **stays symbolic** — layout has a native percentage variant and resolves it against the axis size during track sizing (`grid::resolve_axis_tracks`), which is the correct base; converting here would pin it to a possibly-wrong one |
//! | `TrackSize::Calc(s)` | `TrackSize::Length(px)` | the math evaluator folds it; `None` when the environment is indefinite |
//! | `TrackSize::FitContent(l)` | `TrackSize::FitContent(px)` | same resolution as a bare length |
//! | `TrackSize::MinMax(a, b)` | `TrackSize::MinMax(…)` | recursive; an unresolvable side degrades to `Auto` |
//! | `GapValue` | `f32` | layout's gutter is a plain px number, so `normal` → `0.0` and percentages **must** resolve here |
//! | `GridTemplateAxis::Subgrid` | *(empty tracks)* | css-grid-2 has no layout model — see [`MappedTracks::subgrid`] |
//! | `GridAutoFlow::RowDense` | `GridAutoFlow::Dense` | css never spells a bare `dense` (`dense` ≡ `row dense`), so `Dense` is the bridge's spelling |
//!
//! ## What this module is not
//!
//! It is **not** the cascade wiring. `css::grid::GridStyle` is still a
//! standalone typed parser and `ComputedStyle` has no grid field, so nothing
//! in the engine calls this yet (W133A report §4 items 1–2). The bridge is
//! complete and unit-tested ahead of that wiring; the end-to-end test below
//! (`grid_style_output_drives_the_placement_engine`) proves its output is
//! consumable by `crate::grid::layout_grid` today.
//!
//! ## Degradation policy
//!
//! A value that cannot be resolved against the supplied context (an `em`
//! with no font size, a `cqw`, an indefinite percentage base) degrades to the
//! nearest layout value rather than failing the whole style: track sizes
//! become [`TrackSize::Auto`], `fit-content()` becomes
//! [`TrackSize::MaxContent`], gutters become `0.0`. Callers that need to
//! detect the loss can call [`length_px`] themselves (it returns `Option`).

use css::grid::{
    ContentAlignment as CssContentAlignment, Gap as CssGap, GapValue as CssGapValue,
    GridAutoFlow as CssGridAutoFlow, GridArea as CssGridArea, GridLine as CssGridLine,
    GridLinePair as CssGridLinePair, GridStyle as CssGridStyle,
    GridTemplateAreas as CssGridTemplateAreas, GridTemplateAxis as CssGridTemplateAxis,
    GridLength as CssGridLength, LengthUnit as CssLengthUnit, SelfAlignment as CssSelfAlignment,
    TrackList as CssTrackList, TrackSize as CssTrackSize,
};

use crate::box_tree::{
    AlignContent, AlignItems, GridAutoFlow, GridLine, GridStyle, JustifyContent, TrackSize,
};
use crate::used_value::UsedValueContext;
use crate::used_value_math::{eval_to_px, MathEnv};

// ---------------------------------------------------------------------------
// Axis + environment
// ---------------------------------------------------------------------------

/// Which containing-block axis a `<length-percentage>` resolves against.
///
/// Column tracks, `column-gap` and the inline axis of the grid container use
/// [`GridAxis::Inline`]; row tracks, `row-gap` and the block axis use
/// [`GridAxis::Block`] (css-grid-1 §7.2, css-box-4 §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridAxis {
    /// The grid container's inline size (width in horizontal writing modes).
    Inline,
    /// The grid container's block size (height in horizontal writing modes).
    Block,
}

impl GridAxis {
    /// The containing-block size for this axis, or `None` when indefinite.
    fn base(self, ctx: &UsedValueContext) -> Option<f32> {
        match self {
            GridAxis::Inline => ctx.containing_width,
            GridAxis::Block => ctx.containing_height,
        }
    }

    /// The math environment for this axis: percentage base, font sizes,
    /// viewport and the intrinsic sizes `fit-content()` folds against.
    fn math_env(self, ctx: &UsedValueContext) -> MathEnv {
        let viewport = match (ctx.viewport_width, ctx.viewport_height) {
            (Some(w), Some(h)) => Some((w, h)),
            _ => None,
        };
        let (min_content, max_content) = match self {
            GridAxis::Inline => (ctx.min_content_width, ctx.max_content_width),
            GridAxis::Block => (ctx.min_content_height, ctx.max_content_height),
        };
        MathEnv {
            percent_base: self.base(ctx),
            font_size: ctx.font_size,
            root_font_size: ctx.root_font_size,
            viewport,
            min_content,
            max_content,
        }
    }
}

/// Resolve one css `<length-percentage>` to px against the used-value context.
///
/// Returns `None` when the value needs an environment the context does not
/// supply: a percentage against an indefinite base, an `em` with no font size,
/// a `cqw`/`ex`/`ch` (no container-query or font-metric environment), or a
/// math function that still depends on one of those.
///
/// `px` is exact and short-circuits the evaluator; every other unit is
/// re-serialized and folded by [`eval_to_px`], so the conversion has exactly
/// one implementation of "what is a unit worth" in the crate.
pub fn length_px(len: &CssGridLength, axis: GridAxis, ctx: &UsedValueContext) -> Option<f32> {
    match len {
        CssGridLength::Length(value, CssLengthUnit::Px) => Some(*value),
        CssGridLength::Length(_, _) | CssGridLength::Calc(_) => {
            eval_to_px(&len.to_css(), &axis.math_env(ctx))
        }
        CssGridLength::Percentage(p) => axis.base(ctx).map(|base| base * p / 100.0),
    }
}

/// The `<length-percentage>` a definite track size carries, or `None` for the
/// keyword and functional forms (`auto`, `minmax()`, `fit-content()`, …).
fn as_length(track: &CssTrackSize) -> Option<CssGridLength> {
    match track {
        CssTrackSize::Length(value, unit) => Some(CssGridLength::Length(*value, *unit)),
        CssTrackSize::Calc(expr) => Some(CssGridLength::Calc(expr.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Track sizes and track lists
// ---------------------------------------------------------------------------

/// Map one css `<track-size>` to the layout twin.
///
/// Percentages stay [`TrackSize::Percentage`] (layout resolves them against
/// the axis size at track-sizing time — see the module docs); everything else
/// that carries a length is resolved to px through [`length_px`]. A value the
/// context cannot resolve degrades to [`TrackSize::Auto`], and an
/// unresolvable `fit-content()` limit degrades to [`TrackSize::MaxContent`]
/// (its growth limit when the limit argument is indefinite, css-grid-1 §7.2).
pub fn track_size(track: &CssTrackSize, axis: GridAxis, ctx: &UsedValueContext) -> TrackSize {
    match track {
        CssTrackSize::Auto => TrackSize::Auto,
        CssTrackSize::MinContent => TrackSize::MinContent,
        CssTrackSize::MaxContent => TrackSize::MaxContent,
        CssTrackSize::Length(_, _) | CssTrackSize::Calc(_) => as_length(track)
            .and_then(|len| length_px(&len, axis, ctx))
            .map(TrackSize::Length)
            .unwrap_or(TrackSize::Auto),
        CssTrackSize::Percentage(p) => TrackSize::Percentage(*p),
        CssTrackSize::Fraction(f) => TrackSize::Fraction(*f),
        CssTrackSize::FitContent(limit) => length_px(limit, axis, ctx)
            .map(TrackSize::FitContent)
            .unwrap_or(TrackSize::MaxContent),
        CssTrackSize::MinMax(min, max) => TrackSize::MinMax(
            Box::new(track_size(min, axis, ctx)),
            Box::new(track_size(max, axis, ctx)),
        ),
    }
}

/// One axis of a mapped track list: the flat tracks, the per-line names and
/// the two flags the css side carries that layout's `Vec<TrackSize>` cannot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MappedTracks {
    /// The definite tracks, in order — what `GridStyle::template_columns` /
    /// `template_rows` hold.
    pub tracks: Vec<TrackSize>,
    /// `line_names[i]` are the `<custom-ident>`s attached *before* track `i`;
    /// the final entry holds the trailing names. Always `tracks.len() + 1`
    /// long (mirrors `css::grid::TrackList::line_names`), which is the shape
    /// `GridStyle::column_line_names` / `row_line_names` document.
    pub line_names: Vec<Vec<String>>,
    /// The list contains `repeat(auto-fill|auto-fit, …)`. Those tracks are
    /// **not** in [`MappedTracks::tracks`] — their count is only known once
    /// the available space is, so the layout owner must expand them before
    /// the list is meaningful (W133A report §2/§5).
    pub has_auto_repeat: bool,
    /// The axis was `subgrid` (css-grid-2): there is no layout model, so the
    /// tracks are empty. A caller that wants to lay the box out as a block
    /// instead of a grid can check this flag.
    pub subgrid: bool,
}

/// Map a css `<track-list>` / `<auto-track-list>` to the flat layout form.
///
/// Definite `repeat(<n>, …)` counts are expanded by
/// `css::grid::TrackList::tracks()`; an auto-repeat contributes no tracks and
/// sets [`MappedTracks::has_auto_repeat`] instead. Named lines ride along in
/// source order, so `[a] 1fr [b] 2fr [c]` yields
/// `[[a], [], [b], [c]]` — exactly the index layout's named-line resolution
/// (`grid::axis_line_names`) expects.
pub fn track_list(list: &CssTrackList, axis: GridAxis, ctx: &UsedValueContext) -> MappedTracks {
    MappedTracks {
        tracks: list.tracks().iter().map(|t| track_size(t, axis, ctx)).collect(),
        line_names: list.line_names(),
        has_auto_repeat: list.has_auto_repeat(),
        subgrid: false,
    }
}

/// Map one axis of `grid-template-columns` / `grid-template-rows`.
///
/// `none` maps to the empty initial list and `subgrid` to
/// [`MappedTracks::subgrid`] (no layout model — W133A report §2).
pub fn template_axis(
    axis_value: &CssGridTemplateAxis,
    axis: GridAxis,
    ctx: &UsedValueContext,
) -> MappedTracks {
    match axis_value {
        CssGridTemplateAxis::None => MappedTracks::default(),
        CssGridTemplateAxis::Subgrid => MappedTracks { subgrid: true, ..Default::default() },
        CssGridTemplateAxis::Tracks(list) => track_list(list, axis, ctx),
    }
}

/// Map `grid-auto-columns` / `grid-auto-rows` to layout's single `TrackSize`.
///
/// Layout cannot express a multi-track auto axis, so the first track wins and
/// an empty (or auto-repeat-only) list becomes [`TrackSize::Auto`] — the CSS
/// initial value (W133A report §2).
pub fn auto_track(list: &CssTrackList, axis: GridAxis, ctx: &UsedValueContext) -> TrackSize {
    match list.tracks().first() {
        Some(track) => track_size(track, axis, ctx),
        None => TrackSize::Auto,
    }
}

// ---------------------------------------------------------------------------
// Item placement (grid-line / grid-area)
// ---------------------------------------------------------------------------

/// Map one css `<grid-line>` to the layout twin.
///
/// The two enums have identical variants and payloads, so this is a shape
/// copy — including `LineNamed`, which layout gained for this bridge
/// (W133A report §2 flagged it as the one variant with no counterpart).
pub fn grid_line(line: &CssGridLine) -> GridLine {
    line.into()
}

impl From<&CssGridLine> for GridLine {
    fn from(line: &CssGridLine) -> Self {
        match line {
            CssGridLine::Auto => GridLine::Auto,
            CssGridLine::Line(n) => GridLine::Line(*n),
            CssGridLine::Span(n) => GridLine::Span(*n),
            CssGridLine::LineSpan(line, span) => GridLine::LineSpan(*line, *span),
            CssGridLine::SpanNamed(span, name) => GridLine::SpanNamed(*span, name.clone()),
            CssGridLine::Named(name) => GridLine::Named(name.clone()),
            CssGridLine::LineNamed(line, name) => GridLine::LineNamed(*line, name.clone()),
        }
    }
}

impl From<CssGridLine> for GridLine {
    fn from(line: CssGridLine) -> Self {
        Self::from(&line)
    }
}

/// Map `grid-column` / `grid-row` to the `(start, end)` pair layout stores.
pub fn grid_line_pair(pair: &CssGridLinePair) -> (GridLine, GridLine) {
    (grid_line(&pair.start), grid_line(&pair.end))
}

/// The four placement sides of a css `grid-area`, in the slot order
/// `BoxStyle` stores them (row-start / column-start / row-end / column-end).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MappedGridArea {
    pub row_start: GridLine,
    pub column_start: GridLine,
    pub row_end: GridLine,
    pub column_end: GridLine,
}

/// Map the `grid-area` shorthand to its four layout sides.
pub fn grid_area(area: &CssGridArea) -> MappedGridArea {
    MappedGridArea {
        row_start: grid_line(&area.row_start),
        column_start: grid_line(&area.column_start),
        row_end: grid_line(&area.row_end),
        column_end: grid_line(&area.column_end),
    }
}

// ---------------------------------------------------------------------------
// Auto-placement, gutters, areas
// ---------------------------------------------------------------------------

/// Map `grid-auto-flow`.
///
/// `RowDense` → [`GridAutoFlow::Dense`]: css never emits a bare `dense`
/// (`dense` ≡ `row dense`, css-grid-1 §7.1), so `Dense` is the spelling this
/// bridge produces and the placement engine treats the two identically
/// (`grid::place_grid_items`). `Dense` stays accepted for callers that build
/// styles directly.
pub fn auto_flow(flow: CssGridAutoFlow) -> GridAutoFlow {
    match flow {
        CssGridAutoFlow::Row => GridAutoFlow::Row,
        CssGridAutoFlow::Column => GridAutoFlow::Column,
        CssGridAutoFlow::RowDense => GridAutoFlow::Dense,
        CssGridAutoFlow::ColumnDense => GridAutoFlow::ColumnDense,
    }
}

/// Map one `row-gap` / `column-gap` value to layout's px gutter.
///
/// `normal` → `0.0` (the used value of `normal` gutters). Percentages resolve
/// against the axis base — unlike track sizes they *must* resolve here,
/// because layout's gutter is a plain `f32`.
pub fn gap_value(value: &CssGapValue, axis: GridAxis, ctx: &UsedValueContext) -> f32 {
    match value {
        CssGapValue::Normal => 0.0,
        CssGapValue::LengthPercentage(len) => length_px(len, axis, ctx).unwrap_or(0.0),
    }
}

/// Map the `gap` shorthand to `(row_gap, column_gap)`.
pub fn gap(gap: &CssGap, ctx: &UsedValueContext) -> (f32, f32) {
    (
        gap_value(&gap.row, GridAxis::Block, ctx),
        gap_value(&gap.column, GridAxis::Inline, ctx),
    )
}

/// Map `grid-template-areas` to the row strings layout consumes.
///
/// `named_areas` (`grid::named_areas`) splits them on whitespace at resolve
/// time, so the `.` null-cell tokens ride along unchanged.
pub fn template_areas(areas: &CssGridTemplateAreas) -> Vec<String> {
    areas.to_row_strings()
}

// ---------------------------------------------------------------------------
// Box alignment (css-align-3)
// ---------------------------------------------------------------------------

/// Map `justify-content`.
///
/// Deviations from css, all forced by layout's smaller enum: the
/// `safe`/`unsafe` overflow modifier is dropped (layout has no field for it),
/// `stretch` → `Normal` (not a `<content-distribution>` keyword for the
/// inline axis), `left`/`right` map to themselves, and `baseline` → `Normal`
/// (layout's content alignment has no baseline variant).
pub fn justify_content(alignment: &CssContentAlignment) -> JustifyContent {
    use css::grid::ContentPosition as P;
    match alignment.position {
        P::Normal => JustifyContent::Normal,
        P::Center => JustifyContent::Center,
        P::Start => JustifyContent::Start,
        P::End => JustifyContent::End,
        P::FlexStart => JustifyContent::FlexStart,
        P::FlexEnd => JustifyContent::FlexEnd,
        P::SpaceBetween => JustifyContent::SpaceBetween,
        P::SpaceAround => JustifyContent::SpaceAround,
        P::SpaceEvenly => JustifyContent::SpaceEvenly,
        P::Stretch => JustifyContent::Normal,
        P::Left => JustifyContent::Left,
        P::Right => JustifyContent::Right,
        P::Baseline { .. } => JustifyContent::Normal,
    }
}

/// Map `align-content`.
///
/// Same deviations as [`justify_content`], plus `left`/`right` → `Normal`
/// (layout's `AlignContent` has no physical-direction variants).
pub fn align_content(alignment: &CssContentAlignment) -> AlignContent {
    use css::grid::ContentPosition as P;
    match alignment.position {
        P::Normal => AlignContent::Normal,
        P::Center => AlignContent::Center,
        P::Start => AlignContent::Start,
        P::End => AlignContent::End,
        P::FlexStart => AlignContent::FlexStart,
        P::FlexEnd => AlignContent::FlexEnd,
        P::SpaceBetween => AlignContent::SpaceBetween,
        P::SpaceAround => AlignContent::SpaceAround,
        P::SpaceEvenly => AlignContent::SpaceEvenly,
        P::Stretch => AlignContent::Stretch,
        P::Left | P::Right => AlignContent::Normal,
        P::Baseline { .. } => AlignContent::Normal,
    }
}

/// Map `justify-items` / `align-items` to layout's single `AlignItems`.
///
/// Layout uses one enum for both properties, so the justify-only keywords
/// degrade: `left`/`right` → `Start`/`End` (correct in the common ltr/tb
/// case), `legacy` and `anchor-center` → `Normal`, and `auto` → `Normal`
/// (`auto` on `*-items` means "the used value of `align-items`", which is
/// `normal` here). The overflow modifier is dropped, as everywhere.
pub fn items_alignment(alignment: &CssSelfAlignment) -> AlignItems {
    use css::grid::SelfPosition as P;
    match alignment.position {
        P::Normal | P::Auto | P::Legacy | P::AnchorCenter => AlignItems::Normal,
        P::Stretch => AlignItems::Stretch,
        P::Center => AlignItems::Center,
        P::Start => AlignItems::Start,
        P::End => AlignItems::End,
        P::FlexStart => AlignItems::FlexStart,
        P::FlexEnd => AlignItems::FlexEnd,
        P::SelfStart => AlignItems::SelfStart,
        P::SelfEnd => AlignItems::SelfEnd,
        P::Left => AlignItems::Start,
        P::Right => AlignItems::End,
        P::Baseline { .. } => AlignItems::Baseline,
    }
}

// ---------------------------------------------------------------------------
// The container style
// ---------------------------------------------------------------------------

/// Map a whole css container `GridStyle` to the layout twin.
///
/// This is the one call a css → layout bridge needs: it fills every layout
/// field, including the named-line vectors the placement engine reads
/// (`GridStyle::column_line_names` / `row_line_names`), which the css side
/// carries inside its track lists.
///
/// `GridStyle::gap` (layout's legacy uniform gutter — the grid engine reads
/// `row_gap`/`column_gap`, not `gap`) is kept in sync for callers that do: it
/// carries the gutter when both axes agree and `0.0` when they differ, since
/// no single number describes two different gutters.
pub fn grid_style(style: &CssGridStyle, ctx: &UsedValueContext) -> GridStyle {
    let columns = template_axis(&style.template_columns, GridAxis::Inline, ctx);
    let rows = template_axis(&style.template_rows, GridAxis::Block, ctx);
    let (row_gap, column_gap) = (
        gap_value(&style.row_gap, GridAxis::Block, ctx),
        gap_value(&style.column_gap, GridAxis::Inline, ctx),
    );

    GridStyle {
        template_columns: columns.tracks,
        column_line_names: columns.line_names,
        template_rows: rows.tracks,
        row_line_names: rows.line_names,
        template_areas: template_areas(&style.template_areas),
        auto_columns: auto_track(&style.auto_columns, GridAxis::Inline, ctx),
        auto_rows: auto_track(&style.auto_rows, GridAxis::Block, ctx),
        auto_flow: auto_flow(style.auto_flow),
        gap: if row_gap == column_gap { row_gap } else { 0.0 },
        row_gap,
        column_gap,
        justify_content: justify_content(&style.justify_content),
        align_content: align_content(&style.align_content),
        justify_items: items_alignment(&style.justify_items),
        align_items: items_alignment(&style.align_items),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_tree::{
        BoxStyle, BoxTree, BoxType, DisplayType, GridAutoFlow as LayoutFlow,
        GridStyle as LayoutGridStyle, Height, TrackSize as LayoutTrack, Width,
    };
    use crate::grid::layout_grid;
    use crate::geom::{Point, Rect, Size};
    use css::grid::{
        ContentAlignment, ContentPosition, GridStyle as CssStyle, Overflow, SelfAlignment,
        SelfPosition, TrackSize as CssTrack,
    };

    /// A context with an 800×600 containing block, 16px font and a
    /// 1000×800 viewport — enough to resolve every unit the bridge supports.
    fn ctx() -> UsedValueContext {
        UsedValueContext {
            containing_width: Some(800.0),
            containing_height: Some(600.0),
            font_size: Some(16.0),
            root_font_size: Some(16.0),
            viewport_width: Some(1000.0),
            viewport_height: Some(800.0),
            ..UsedValueContext::new()
        }
    }

    /// A context with no environment at all: every unit that needs one fails.
    fn bare_ctx() -> UsedValueContext {
        UsedValueContext::new()
    }

    fn track(css: &str) -> CssTrack {
        css::grid::parse_track_size(css).expect("valid track size")
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    // -- grid_line ----------------------------------------------------------

    #[test]
    fn grid_line_maps_every_variant() {
        let cases = [
            ("auto", GridLine::Auto),
            ("3", GridLine::Line(3)),
            ("span 2", GridLine::Span(2)),
            ("2 span 3", GridLine::LineSpan(2, 3)),
            ("span 2 header", GridLine::SpanNamed(2, "header".into())),
            ("header", GridLine::Named("header".into())),
            ("2 header", GridLine::LineNamed(2, "header".into())),
        ];
        for (css_value, expected) in cases {
            let parsed = css::grid::parse_grid_line(css_value).expect("valid grid-line");
            assert_eq!(grid_line(&parsed), expected, "grid-line: {css_value}");
            // The by-value `From` agrees with the by-reference one.
            assert_eq!(GridLine::from(parsed.clone()), expected);
        }
    }

    #[test]
    fn grid_line_pair_and_area_keep_their_slots() {
        let pair = css::grid::parse_grid_line_pair("grid-column", "2 / span 3")
            .expect("valid grid-column");
        assert_eq!(
            grid_line_pair(&pair),
            (GridLine::Line(2), GridLine::Span(3))
        );

        // css slot order is row-start / column-start / row-end / column-end.
        let area = css::grid::parse_grid_area("a / b / c / d").expect("valid grid-area");
        let mapped = grid_area(&area);
        assert_eq!(mapped.row_start, GridLine::Named("a".into()));
        assert_eq!(mapped.column_start, GridLine::Named("b".into()));
        assert_eq!(mapped.row_end, GridLine::Named("c".into()));
        assert_eq!(mapped.column_end, GridLine::Named("d".into()));
    }

    // -- track sizes --------------------------------------------------------

    #[test]
    fn track_size_maps_keyword_forms_directly() {
        let c = ctx();
        for (css_value, expected) in [
            ("auto", LayoutTrack::Auto),
            ("min-content", LayoutTrack::MinContent),
            ("max-content", LayoutTrack::MaxContent),
            ("1fr", LayoutTrack::Fraction(1.0)),
            ("50%", LayoutTrack::Percentage(50.0)),
        ] {
            assert_eq!(track_size(&track(css_value), GridAxis::Inline, &c), expected);
        }
    }

    #[test]
    fn track_size_resolves_units_to_px() {
        let c = ctx();
        let cases = [
            ("10px", 10.0),
            ("2em", 32.0),          // font_size 16
            ("2rem", 32.0),         // root_font_size 16
            ("50vw", 500.0),        // viewport 1000 wide
            ("50vh", 400.0),        // viewport 800 tall
            ("10pt", 96.0 / 72.0 * 10.0),
            ("1in", 96.0),
            ("calc(100px + 2em)", 132.0),
            ("min(50vw, 200px)", 200.0),
            ("max(10vw, 50px)", 100.0),
            ("clamp(10px, 5vw, 100px)", 50.0),
        ];
        for (css_value, expected) in cases {
            let mapped = track_size(&track(css_value), GridAxis::Inline, &c);
            match mapped {
                LayoutTrack::Length(px) => assert!(close(px, expected), "{css_value} -> {px}px"),
                other => panic!("{css_value} mapped to {other:?}, expected Length({expected})"),
            }
        }
    }

    #[test]
    fn track_size_keeps_percentages_symbolic() {
        // Layout resolves `Percentage` against the axis size during track
        // sizing, which is the correct base — the bridge must not pin it.
        let c = ctx();
        assert_eq!(
            track_size(&track("50%"), GridAxis::Inline, &c),
            LayoutTrack::Percentage(50.0)
        );
        // A percentage inside a math function *does* resolve (it has to).
        match track_size(&track("calc(100% - 10px)"), GridAxis::Inline, &c) {
            LayoutTrack::Length(px) => assert!(close(px, 790.0), "got {px}"),
            other => panic!("expected Length, got {other:?}"),
        }
    }

    #[test]
    fn track_size_resolves_fit_content_and_minmax() {
        let c = ctx();
        assert_eq!(
            track_size(&track("fit-content(200px)"), GridAxis::Inline, &c),
            LayoutTrack::FitContent(200.0)
        );
        // `fit-content(50%)` resolves against the inline base (800).
        match track_size(&track("fit-content(50%)"), GridAxis::Inline, &c) {
            LayoutTrack::FitContent(px) => assert!(close(px, 400.0), "got {px}"),
            other => panic!("expected FitContent, got {other:?}"),
        }
        assert_eq!(
            track_size(&track("minmax(100px, 1fr)"), GridAxis::Inline, &c),
            LayoutTrack::MinMax(
                Box::new(LayoutTrack::Length(100.0)),
                Box::new(LayoutTrack::Fraction(1.0))
            )
        );
        assert_eq!(
            track_size(&track("minmax(auto, max-content)"), GridAxis::Inline, &c),
            LayoutTrack::MinMax(
                Box::new(LayoutTrack::Auto),
                Box::new(LayoutTrack::MaxContent)
            )
        );
    }

    #[test]
    fn track_size_degrades_when_the_environment_is_missing() {
        let bare = bare_ctx();
        // No font size → `2em` cannot be absolutized → `auto`.
        assert_eq!(
            track_size(&track("2em"), GridAxis::Inline, &bare),
            LayoutTrack::Auto
        );
        // No viewport → `50vw` likewise.
        assert_eq!(
            track_size(&track("50vw"), GridAxis::Inline, &bare),
            LayoutTrack::Auto
        );
        // No containing block → a percentage inside calc() cannot fold.
        assert_eq!(
            track_size(&track("calc(50% - 10px)"), GridAxis::Inline, &bare),
            LayoutTrack::Auto
        );
        // An unresolvable `fit-content()` limit degrades to max-content.
        assert_eq!(
            track_size(&track("fit-content(2em)"), GridAxis::Inline, &bare),
            LayoutTrack::MaxContent
        );
        // `minmax` degrades per side, not as a whole.
        assert_eq!(
            track_size(&track("minmax(2em, 1fr)"), GridAxis::Inline, &bare),
            LayoutTrack::MinMax(Box::new(LayoutTrack::Auto), Box::new(LayoutTrack::Fraction(1.0)))
        );
        // `px` needs no environment at all.
        assert_eq!(
            track_size(&track("10px"), GridAxis::Inline, &bare),
            LayoutTrack::Length(10.0)
        );
    }

    // -- track lists / template axes ---------------------------------------

    #[test]
    fn track_list_expands_repeats_and_carries_line_names() {
        let list = css::grid::parse_grid_template_axis("[full-start] 1fr [full-end]")
            .expect("valid track list");
        let CssGridTemplateAxis::Tracks(list) = list else {
            panic!("expected a track list");
        };
        let mapped = track_list(&list, GridAxis::Inline, &ctx());
        assert_eq!(
            mapped.tracks,
            vec![LayoutTrack::Fraction(1.0)],
            "named lines are not tracks"
        );
        assert_eq!(
            mapped.line_names,
            vec![vec!["full-start".to_string()], vec!["full-end".to_string()]]
        );
        assert!(!mapped.has_auto_repeat);
        assert!(!mapped.subgrid);
    }

    #[test]
    fn track_list_expands_definite_repeat_counts() {
        let value = "repeat(2, [col] 100px) 1fr";
        let CssGridTemplateAxis::Tracks(list) =
            css::grid::parse_grid_template_axis(value).expect("valid track list")
        else {
            panic!("expected a track list");
        };
        let mapped = track_list(&list, GridAxis::Inline, &ctx());
        assert_eq!(
            mapped.tracks,
            vec![
                LayoutTrack::Length(100.0),
                LayoutTrack::Length(100.0),
                LayoutTrack::Fraction(1.0),
            ]
        );
        // One name group per repetition, plus the trailing empty group.
        assert_eq!(
            mapped.line_names,
            vec![
                vec!["col".to_string()],
                vec!["col".to_string()],
                Vec::new(),
                Vec::new(),
            ]
        );
    }

    #[test]
    fn track_list_flags_auto_repeat_without_expanding_it() {
        let CssGridTemplateAxis::Tracks(list) =
            css::grid::parse_grid_template_axis("repeat(auto-fill, minmax(100px, 1fr))")
                .expect("valid track list")
        else {
            panic!("expected a track list");
        };
        let mapped = track_list(&list, GridAxis::Inline, &ctx());
        assert!(mapped.has_auto_repeat);
        assert!(
            mapped.tracks.is_empty(),
            "an auto-repeat's count is space-dependent — it contributes no tracks"
        );
    }

    #[test]
    fn template_axis_maps_none_and_subgrid() {
        let c = ctx();
        assert_eq!(
            template_axis(&CssGridTemplateAxis::None, GridAxis::Inline, &c),
            MappedTracks::default()
        );
        let subgrid = template_axis(&CssGridTemplateAxis::Subgrid, GridAxis::Inline, &c);
        assert!(subgrid.subgrid);
        assert!(subgrid.tracks.is_empty());
        assert!(subgrid.line_names.is_empty());
    }

    #[test]
    fn auto_track_takes_the_first_track_or_auto() {
        let c = ctx();
        let list = |v: &str| css::grid::parse_auto_tracks(v).expect("valid auto track list");
        assert_eq!(
            auto_track(&list("100px 200px"), GridAxis::Inline, &c),
            LayoutTrack::Length(100.0),
            "layout models one auto track per axis"
        );
        assert_eq!(
            auto_track(&list("minmax(50px, 1fr)"), GridAxis::Inline, &c),
            LayoutTrack::MinMax(
                Box::new(LayoutTrack::Length(50.0)),
                Box::new(LayoutTrack::Fraction(1.0))
            )
        );
        assert_eq!(
            auto_track(&css::grid::TrackList::default(), GridAxis::Inline, &c),
            LayoutTrack::Auto,
            "the CSS initial value"
        );
    }

    // -- flow, gaps, areas --------------------------------------------------

    #[test]
    fn auto_flow_maps_row_dense_to_dense() {
        assert_eq!(auto_flow(CssGridAutoFlow::Row), LayoutFlow::Row);
        assert_eq!(auto_flow(CssGridAutoFlow::Column), LayoutFlow::Column);
        assert_eq!(
            auto_flow(CssGridAutoFlow::RowDense),
            LayoutFlow::Dense,
            "`dense` ≡ `row dense` in css, so Dense is the bridge's spelling"
        );
        assert_eq!(auto_flow(CssGridAutoFlow::ColumnDense), LayoutFlow::ColumnDense);
    }

    #[test]
    fn gap_maps_normal_to_zero_and_resolves_percentages() {
        let c = ctx();
        assert_eq!(gap_value(&CssGapValue::Normal, GridAxis::Inline, &c), 0.0);
        // `10px` inline.
        let ten = CssGapValue::LengthPercentage(CssGridLength::Length(10.0, CssLengthUnit::Px));
        assert_eq!(gap_value(&ten, GridAxis::Inline, &c), 10.0);
        // `50%` resolves against the inline base (800) → 400; block base (600) → 300.
        let half = CssGapValue::LengthPercentage(CssGridLength::Percentage(50.0));
        assert_eq!(gap_value(&half, GridAxis::Inline, &c), 400.0);
        assert_eq!(gap_value(&half, GridAxis::Block, &c), 300.0);
        // `2em` against the 16px font.
        let em = CssGapValue::LengthPercentage(CssGridLength::Length(2.0, CssLengthUnit::Em));
        assert_eq!(gap_value(&em, GridAxis::Inline, &c), 32.0);
        // An indefinite base degrades to 0 rather than a wrong number.
        assert_eq!(gap_value(&half, GridAxis::Inline, &bare_ctx()), 0.0);
    }

    #[test]
    fn gap_shorthand_orders_row_before_column() {
        let g = css::grid::parse_gap("10px 20px").expect("valid gap");
        assert_eq!(gap(&g, &ctx()), (10.0, 20.0));
    }

    #[test]
    fn template_areas_produces_the_row_strings_layout_consumes() {
        let areas = css::grid::parse_grid_template_areas(
            "\"head head\" \". side\"",
        )
        .expect("valid grid-template-areas");
        assert_eq!(
            template_areas(&areas),
            vec!["head head".to_string(), ". side".to_string()]
        );
    }

    // -- alignment ----------------------------------------------------------

    #[test]
    fn alignment_maps_keyword_for_keyword() {
        let c = |p| ContentAlignment { overflow: None, position: p };
        assert_eq!(justify_content(&c(ContentPosition::Center)), JustifyContent::Center);
        assert_eq!(
            justify_content(&c(ContentPosition::SpaceBetween)),
            JustifyContent::SpaceBetween
        );
        assert_eq!(justify_content(&c(ContentPosition::Left)), JustifyContent::Left);
        assert_eq!(
            align_content(&c(ContentPosition::Stretch)),
            AlignContent::Stretch
        );
        assert_eq!(align_content(&c(ContentPosition::FlexEnd)), AlignContent::FlexEnd);

        let s = |p| SelfAlignment { overflow: None, position: p };
        assert_eq!(items_alignment(&s(SelfPosition::Stretch)), AlignItems::Stretch);
        assert_eq!(items_alignment(&s(SelfPosition::Center)), AlignItems::Center);
        assert_eq!(items_alignment(&s(SelfPosition::SelfEnd)), AlignItems::SelfEnd);
        assert_eq!(
            items_alignment(&s(SelfPosition::Baseline { first: false, last: false })),
            AlignItems::Baseline
        );
    }

    #[test]
    fn alignment_records_its_deviations() {
        // The overflow modifier is dropped — layout has no field for it.
        let safe = ContentAlignment {
            overflow: Some(Overflow::Safe),
            position: ContentPosition::Center,
        };
        assert_eq!(justify_content(&safe), JustifyContent::Center);
        assert_eq!(align_content(&safe), AlignContent::Center);

        // `stretch` is not a justify-content keyword → Normal.
        assert_eq!(
            justify_content(&ContentAlignment {
                overflow: None,
                position: ContentPosition::Stretch
            }),
            JustifyContent::Normal
        );
        // Baseline content alignment has no layout variant → Normal.
        assert_eq!(
            align_content(&ContentAlignment {
                overflow: None,
                position: ContentPosition::Baseline { first: true, last: false }
            }),
            AlignContent::Normal
        );
        // `left`/`right` on the block axis → Normal; on items → Start/End.
        assert_eq!(
            align_content(&ContentAlignment { overflow: None, position: ContentPosition::Left }),
            AlignContent::Normal
        );
        let item = |p| SelfAlignment { overflow: None, position: p };
        assert_eq!(items_alignment(&item(SelfPosition::Left)), AlignItems::Start);
        assert_eq!(items_alignment(&item(SelfPosition::Right)), AlignItems::End);
        // `auto` / `legacy` / `anchor-center` have no layout variant → Normal.
        assert_eq!(items_alignment(&item(SelfPosition::Auto)), AlignItems::Normal);
        assert_eq!(items_alignment(&item(SelfPosition::Legacy)), AlignItems::Normal);
        assert_eq!(items_alignment(&item(SelfPosition::AnchorCenter)), AlignItems::Normal);
    }

    // -- the whole container style -----------------------------------------

    /// A css container style covering every property the bridge maps.
    fn css_style() -> CssStyle {
        let mut style = CssStyle::new();
        let declarations = [
            ("grid-template-columns", "[full-start] 1fr [full-end] 2fr"),
            ("grid-template-rows", "repeat(2, [row] 100px)"),
            ("grid-template-areas", "\"head head\" \"side main\""),
            ("grid-auto-columns", "50px"),
            ("grid-auto-rows", "minmax(40px, auto)"),
            ("grid-auto-flow", "row dense"),
            ("gap", "10px 20px"),
            ("justify-content", "center"),
            ("align-content", "space-between"),
            ("justify-items", "stretch"),
            ("align-items", "center"),
        ];
        for (property, value) in declarations {
            style.set(property, value).expect("valid declaration");
        }
        style
    }

    #[test]
    fn grid_style_maps_every_field() {
        let mapped = grid_style(&css_style(), &ctx());

        assert_eq!(
            mapped.template_columns,
            vec![LayoutTrack::Fraction(1.0), LayoutTrack::Fraction(2.0)]
        );
        assert_eq!(
            mapped.column_line_names,
            vec![
                vec!["full-start".to_string()],
                vec!["full-end".to_string()],
                Vec::new(),
            ]
        );
        assert_eq!(
            mapped.template_rows,
            vec![LayoutTrack::Length(100.0), LayoutTrack::Length(100.0)]
        );
        assert_eq!(
            mapped.row_line_names,
            vec![
                vec!["row".to_string()],
                vec!["row".to_string()],
                Vec::new(),
            ]
        );
        assert_eq!(
            mapped.template_areas,
            vec!["head head".to_string(), "side main".to_string()]
        );
        assert_eq!(mapped.auto_columns, LayoutTrack::Length(50.0));
        assert_eq!(
            mapped.auto_rows,
            LayoutTrack::MinMax(Box::new(LayoutTrack::Length(40.0)), Box::new(LayoutTrack::Auto))
        );
        assert_eq!(mapped.auto_flow, LayoutFlow::Dense);
        // `gap: 10px 20px` is row 10 / column 20; the legacy uniform `gap`
        // field is 0 because the two axes disagree.
        assert_eq!(mapped.row_gap, 10.0);
        assert_eq!(mapped.column_gap, 20.0);
        assert_eq!(mapped.gap, 0.0);
        assert_eq!(mapped.justify_content, JustifyContent::Center);
        assert_eq!(mapped.align_content, AlignContent::SpaceBetween);
        assert_eq!(mapped.justify_items, AlignItems::Stretch);
        assert_eq!(mapped.align_items, AlignItems::Center);
    }

    #[test]
    fn grid_style_of_the_css_initial_values_is_the_layout_default() {
        let mapped = grid_style(&CssStyle::new(), &ctx());
        let expected = LayoutGridStyle {
            gap: 0.0,
            row_gap: 0.0,
            column_gap: 0.0,
            ..Default::default()
        };
        assert_eq!(mapped, expected);
    }

    #[test]
    fn grid_style_output_drives_the_placement_engine() {
        // End-to-end: a css declaration set → the bridge → `layout_grid`.
        // The named lines and the dense flow both have to survive the trip.
        let mut css = CssStyle::new();
        css.set("grid-template-columns", "[full-start] 100px [full-end] 100px 100px")
            .unwrap();
        css.set("grid-template-rows", "100px 100px")
            .unwrap();
        css.set("grid-auto-flow", "row dense")
            .unwrap();
        css.set("gap", "10px")
            .unwrap();
        let mapped = grid_style(&css, &ctx());

        let mut tree = BoxTree::new();
        let root = tree.root;
        let container = tree.create_node(
            root,
            BoxType::Grid,
            BoxStyle {
                display: DisplayType::Grid,
                grid: mapped,
                width: Width::Length(800.0),
                height: Height::Length(600.0),
                ..Default::default()
            },
        );
        // Item 1 takes the named `full-start` line (column 1) and spans 2
        // columns, so the dense pass must backfill the hole it leaves.
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle {
                grid_column_start: grid_line(&css::grid::parse_grid_line("full-start").unwrap()),
                grid_column_end: GridLine::Span(2),
                ..Default::default()
            },
        );
        for _ in 0..3 {
            tree.create_node(container, BoxType::Block, BoxStyle::default());
        }

        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );

        let child_ids = tree.child_ids(container);
        let boxes: Vec<_> = child_ids
            .iter()
            .map(|&id| tree.get(id).unwrap().layout_box.clone())
            .collect();
        // Item 1: columns 1–2 (100 + 10 + 100 = 210 wide), row 1.
        assert_eq!(boxes[0].origin, Point::new(0.0, 0.0));
        assert!(close(boxes[0].size.width, 210.0));
        // Dense backfill: item 2 takes the hole at column 3, row 1.
        assert_eq!(boxes[1].origin, Point::new(220.0, 0.0));
        // Items 3 and 4 flow onto row 2.
        assert_eq!(boxes[2].origin, Point::new(0.0, 110.0));
        assert_eq!(boxes[3].origin, Point::new(110.0, 110.0));
    }
}