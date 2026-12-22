//! css-grid-1 typed value parser — the test-locked reference the prelude
//! (`crates/cdp/src/prelude.js`) ports its computed-value tables from
//! (W88C/W94A pattern: the css crate owns the grammar, the prelude mirrors
//! the answers).
//!
//! Before this module no CSS parser in the engine produced typed grid values:
//! `value_matches_property` answered `CSS.supports` with ad-hoc string
//! scanners (`is_track_list`, `is_grid_line`, …) and nothing downstream ever
//! saw a `GridLine`/`TrackSize`/`GridStyle`. `crates/layout`'s placement
//! engine (`layout/src/grid.rs`) was therefore reachable only from Rust.
//!
//! ## Dependency direction
//!
//! `layout` depends on `css`, never the reverse, so layout's
//! `box_tree::{GridLine, TrackSize, GridStyle}` cannot be imported here. The
//! types below are css-side twins with a documented 1:1 mapping (see the
//! "Layout mapping" note on each type). Where CSS has a value layout's shape
//! cannot express, the css-side type gains a variant and the gap is called
//! out for the layout owner.
//!
//! ## Serialization
//!
//! Every type implements `to_css()` following CSSOM "serializing CSS values":
//! keywords lowercased, numbers without a redundant `+`/trailing zeros, one
//! space between component values, `, ` inside functions, `"` for strings.
//! `parse(to_css(x)) == x` is asserted for every property in the tests below.

use crate::{
    is_integer, is_number, is_percentage, is_quoted_string, is_valid_ident, kw, split_function,
    split_top_level, split_top_level_ws,
};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A rejected grid value. `property` names the property the value was parsed
/// for (used by the error message only — the parsers are value-level).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GridParseError {
    #[error("invalid {property} value: {value:?}")]
    Invalid { property: String, value: String },
}

impl GridParseError {
    fn invalid(property: &str, value: &str) -> Self {
        GridParseError::Invalid {
            property: property.to_string(),
            value: value.to_string(),
        }
    }
}

type GridResult<T> = Result<T, GridParseError>;

// ---------------------------------------------------------------------------
// Lengths
// ---------------------------------------------------------------------------

/// Absolute/relative length units accepted inside grid values
/// (`<length-percentage>`). Case-insensitive on parse (CSS units are ASCII
/// case-insensitive); `as_str` is the canonical lowercase serialization.
///
/// Layout mapping: `layout::box_tree::TrackSize::Length(f32)` is the
/// px-*resolved* form of `TrackSize::Length(v, unit)`; resolution needs the
/// used font size / viewport, so it stays a compute-time step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    Px,
    Em,
    Rem,
    Ex,
    Ch,
    Cap,
    Ic,
    Lh,
    Rlh,
    Vw,
    Vh,
    Vi,
    Vb,
    Vmin,
    Vmax,
    Svw,
    Svh,
    Lvw,
    Lvh,
    Dvw,
    Dvh,
    Cqw,
    Cqh,
    Cqi,
    Cqb,
    Cqmin,
    Cqmax,
    Cm,
    Mm,
    Q,
    In,
    Pt,
    Pc,
}

impl LengthUnit {
    /// Canonical (lowercase) unit serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            LengthUnit::Px => "px",
            LengthUnit::Em => "em",
            LengthUnit::Rem => "rem",
            LengthUnit::Ex => "ex",
            LengthUnit::Ch => "ch",
            LengthUnit::Cap => "cap",
            LengthUnit::Ic => "ic",
            LengthUnit::Lh => "lh",
            LengthUnit::Rlh => "rlh",
            LengthUnit::Vw => "vw",
            LengthUnit::Vh => "vh",
            LengthUnit::Vi => "vi",
            LengthUnit::Vb => "vb",
            LengthUnit::Vmin => "vmin",
            LengthUnit::Vmax => "vmax",
            LengthUnit::Svw => "svw",
            LengthUnit::Svh => "svh",
            LengthUnit::Lvw => "lvw",
            LengthUnit::Lvh => "lvh",
            LengthUnit::Dvw => "dvw",
            LengthUnit::Dvh => "dvh",
            LengthUnit::Cqw => "cqw",
            LengthUnit::Cqh => "cqh",
            LengthUnit::Cqi => "cqi",
            LengthUnit::Cqb => "cqb",
            LengthUnit::Cqmin => "cqmin",
            LengthUnit::Cqmax => "cqmax",
            LengthUnit::Cm => "cm",
            LengthUnit::Mm => "mm",
            LengthUnit::Q => "q",
            LengthUnit::In => "in",
            LengthUnit::Pt => "pt",
            LengthUnit::Pc => "pc",
        }
    }

    /// Parse a unit suffix (ASCII case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "px" => LengthUnit::Px,
            "em" => LengthUnit::Em,
            "rem" => LengthUnit::Rem,
            "ex" => LengthUnit::Ex,
            "ch" => LengthUnit::Ch,
            "cap" => LengthUnit::Cap,
            "ic" => LengthUnit::Ic,
            "lh" => LengthUnit::Lh,
            "rlh" => LengthUnit::Rlh,
            "vw" => LengthUnit::Vw,
            "vh" => LengthUnit::Vh,
            "vi" => LengthUnit::Vi,
            "vb" => LengthUnit::Vb,
            "vmin" => LengthUnit::Vmin,
            "vmax" => LengthUnit::Vmax,
            "svw" => LengthUnit::Svw,
            "svh" => LengthUnit::Svh,
            "lvw" => LengthUnit::Lvw,
            "lvh" => LengthUnit::Lvh,
            "dvw" => LengthUnit::Dvw,
            "dvh" => LengthUnit::Dvh,
            "cqw" => LengthUnit::Cqw,
            "cqh" => LengthUnit::Cqh,
            "cqi" => LengthUnit::Cqi,
            "cqb" => LengthUnit::Cqb,
            "cqmin" => LengthUnit::Cqmin,
            "cqmax" => LengthUnit::Cqmax,
            "cm" => LengthUnit::Cm,
            "mm" => LengthUnit::Mm,
            "q" => LengthUnit::Q,
            "in" => LengthUnit::In,
            "pt" => LengthUnit::Pt,
            "pc" => LengthUnit::Pc,
            _ => return None,
        })
    }
}

/// `<length-percentage>` — a definite length, a percentage, or an unresolved
/// math function (`calc()`, `min()`, `max()`, `clamp()`, …).
///
/// Layout mapping: `Percentage(f32)` maps 1:1 to
/// `TrackSize::Percentage`; `Length`/`Calc` need compute-time resolution
/// before they can become `TrackSize::Length(f32)`.
#[derive(Debug, Clone, PartialEq)]
pub enum GridLength {
    Length(f32, LengthUnit),
    Percentage(f32),
    /// A math function kept verbatim (`calc(100% - 10px)`).
    Calc(String),
}

impl GridLength {
    pub fn to_css(&self) -> String {
        match self {
            GridLength::Length(v, unit) => format!("{}{}", fmt_num(*v), unit.as_str()),
            GridLength::Percentage(p) => format!("{}%", fmt_num(*p)),
            GridLength::Calc(c) => c.clone(),
        }
    }
}

/// CSSOM number serialization: no redundant `+`, no trailing fractional zeros,
/// `-0` loses its sign (mirrors `normalize_number_token` in the crate root).
fn fmt_num(f: f32) -> String {
    if f == 0.0 {
        return "0".to_string();
    }
    format!("{f}")
}

/// `<length>`: a number plus a known unit, or the unitless zero.
fn parse_length(t: &str) -> Option<(f32, LengthUnit)> {
    if t == "0" {
        return Some((0.0, LengthUnit::Px));
    }
    let idx = t.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '+' | '-')))?;
    let (num, unit) = t.split_at(idx);
    if !is_number(num) {
        return None;
    }
    let unit = LengthUnit::parse(unit)?;
    Some((num.parse().ok()?, unit))
}

/// `<length-percentage>` (math functions included).
fn parse_length_percentage(t: &str) -> Option<GridLength> {
    if crate::is_math_function(t) {
        return Some(GridLength::Calc(t.to_string()));
    }
    if is_percentage(t) {
        let n = t.strip_suffix('%')?;
        if !is_number(n) {
            return None;
        }
        return Some(GridLength::Percentage(n.parse().ok()?));
    }
    parse_length(t).map(|(v, unit)| GridLength::Length(v, unit))
}

// ---------------------------------------------------------------------------
// Track sizes and track lists (css-grid-1 §7.2)
// ---------------------------------------------------------------------------

/// `<track-size>` / `<track-breadth>` / `<fixed-size>`.
///
/// Layout mapping (`layout::box_tree::TrackSize`):
/// `Auto`→`Auto`, `MinContent`→`MinContent`, `MaxContent`→`MaxContent`,
/// `Fraction`→`Fraction`, `Percentage`→`Percentage`, `MinMax`→`MinMax`,
/// `Length(v, unit)`→`Length` after unit resolution, `FitContent`→
/// `FitContent(f32)` after unit resolution, `Calc`→ no counterpart (resolve
/// at compute time or extend layout).
#[derive(Debug, Clone, PartialEq)]
pub enum TrackSize {
    Auto,
    MinContent,
    MaxContent,
    Length(f32, LengthUnit),
    Percentage(f32),
    Calc(String),
    /// `<flex>` — a non-negative number of `fr`.
    Fraction(f32),
    /// `fit-content(<length-percentage>)`.
    FitContent(GridLength),
    /// `minmax(<inflexible-breadth>, <track-breadth>)`.
    MinMax(Box<TrackSize>, Box<TrackSize>),
}

impl TrackSize {
    pub fn to_css(&self) -> String {
        match self {
            TrackSize::Auto => "auto".to_string(),
            TrackSize::MinContent => "min-content".to_string(),
            TrackSize::MaxContent => "max-content".to_string(),
            TrackSize::Length(v, unit) => format!("{}{}", fmt_num(*v), unit.as_str()),
            TrackSize::Percentage(p) => format!("{}%", fmt_num(*p)),
            TrackSize::Calc(c) => c.clone(),
            TrackSize::Fraction(f) => format!("{}fr", fmt_num(*f)),
            TrackSize::FitContent(l) => format!("fit-content({})", l.to_css()),
            TrackSize::MinMax(a, b) => format!("minmax({}, {})", a.to_css(), b.to_css()),
        }
    }
}

/// The repetition count of a `repeat()` track item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatCount {
    /// `repeat(<integer [1,∞]>, …)` — expanded eagerly.
    Count(u32),
    /// `repeat(auto-fill, …)` — the count depends on the available space.
    AutoFill,
    /// `repeat(auto-fit, …)`.
    AutoFit,
}

/// One item of a `<track-list>`: a track, a `<line-names>` group, or a
/// `repeat()` (which itself holds a track list).
#[derive(Debug, Clone, PartialEq)]
pub enum TrackItem {
    Track(TrackSize),
    LineNames(Vec<String>),
    Repeat(RepeatCount, Vec<TrackItem>),
}

/// A `<track-list>` / `<auto-track-list>`: tracks, named lines and `repeat()`
/// groups in source order.
///
/// Layout mapping: `tracks()` yields the flat `Vec<TrackSize>` that
/// `GridStyle::template_columns` / `template_rows` want (definite `repeat()`
/// counts expanded; an auto-repeat contributes no tracks because its count is
/// only known at layout time — `has_auto_repeat()` reports that case).
/// `line_names()` yields the per-line `<custom-ident>` groups layout does not
/// model yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackList {
    pub items: Vec<TrackItem>,
}

impl TrackList {
    /// The tracks in order, expanding definite `repeat()` counts. An
    /// auto-repeat contributes nothing (its count is space-dependent).
    pub fn tracks(&self) -> Vec<TrackSize> {
        let mut out = Vec::new();
        self.collect_tracks(&mut out);
        out
    }

    fn collect_tracks(&self, out: &mut Vec<TrackSize>) {
        for item in &self.items {
            match item {
                TrackItem::Track(t) => out.push(t.clone()),
                TrackItem::LineNames(_) => {}
                TrackItem::Repeat(RepeatCount::Count(n), inner) => {
                    for _ in 0..*n {
                        collect_items(inner, out);
                    }
                }
                TrackItem::Repeat(_, _) => {}
            }
        }
    }

    /// Named lines per grid line: `line_names()[i]` are the names attached
    /// *before* track `i`; the final entry holds the trailing names. The
    /// vector is always `tracks().len() + 1` long.
    pub fn line_names(&self) -> Vec<Vec<String>> {
        let mut out: Vec<Vec<String>> = vec![Vec::new()];
        let mut tracks = 0usize;
        for item in &self.items {
            match item {
                TrackItem::Track(_) => {
                    tracks += 1;
                    out.push(Vec::new());
                }
                TrackItem::LineNames(names) => {
                    if let Some(last) = out.last_mut() {
                        last.extend(names.iter().cloned());
                    }
                }
                TrackItem::Repeat(RepeatCount::Count(n), inner) => {
                    for _ in 0..*n {
                        for sub in inner {
                            match sub {
                                TrackItem::Track(_) => {
                                    tracks += 1;
                                    out.push(Vec::new());
                                }
                                TrackItem::LineNames(names) => {
                                    if let Some(last) = out.last_mut() {
                                        last.extend(names.iter().cloned());
                                    }
                                }
                                // Nested repeats are rejected at parse time.
                                TrackItem::Repeat(_, _) => {}
                            }
                        }
                    }
                }
                TrackItem::Repeat(_, _) => {}
            }
        }
        debug_assert_eq!(out.len(), tracks + 1);
        out
    }

    /// True when the list contains `repeat(auto-fill|auto-fit, …)`.
    pub fn has_auto_repeat(&self) -> bool {
        self.items.iter().any(|item| match item {
            TrackItem::Repeat(count, _) => {
                matches!(count, RepeatCount::AutoFill | RepeatCount::AutoFit)
            }
            _ => false,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn to_css(&self) -> String {
        self.items
            .iter()
            .map(TrackItem::to_css)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl TrackItem {
    pub fn to_css(&self) -> String {
        match self {
            TrackItem::Track(t) => t.to_css(),
            TrackItem::LineNames(names) => format!("[{}]", names.join(" ")),
            TrackItem::Repeat(RepeatCount::Count(n), inner) => {
                format!("repeat({}, {})", n, serialize_items(inner))
            }
            TrackItem::Repeat(RepeatCount::AutoFill, inner) => {
                format!("repeat(auto-fill, {})", serialize_items(inner))
            }
            TrackItem::Repeat(RepeatCount::AutoFit, inner) => {
                format!("repeat(auto-fit, {})", serialize_items(inner))
            }
        }
    }
}

fn serialize_items(items: &[TrackItem]) -> String {
    items
        .iter()
        .map(TrackItem::to_css)
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_items(items: &[TrackItem], out: &mut Vec<TrackSize>) {
    for item in items {
        match item {
            TrackItem::Track(t) => out.push(t.clone()),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Grid lines (css-grid-1 §8.1)
// ---------------------------------------------------------------------------

/// One `<grid-line>` value — the placement of one side of a grid item
/// (`grid-row-start` / `grid-column-end` / …).
///
/// Layout mapping (`layout::box_tree::GridLine`): `Auto`, `Line`, `Span`,
/// `LineSpan`, `SpanNamed`, `Named` are 1:1. **`LineNamed` has no layout
/// counterpart** — layout must add a variant (or drop the name) to consume
/// `grid-column-start: 2 header`. `span <ident>` (no count) is normalized to
/// `SpanNamed(1, name)` on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GridLine {
    /// `auto` — placed by the auto-placement algorithm.
    #[default]
    Auto,
    /// A definite line number. 1-based; negative counts from the end (`-1` is
    /// the last line of the explicit grid). `0` is not a valid line.
    Line(i32),
    /// `span <integer [1,∞]>` with no definite line.
    Span(u32),
    /// A definite line plus a span (`<line> span <n>`).
    LineSpan(i32, u32),
    /// `span <n> <custom-ident>` — a span anchored at a named line. Also
    /// carries `span <custom-ident>` (an implicit span of 1).
    SpanNamed(u32, String),
    /// A named line (`<custom-ident>`), or a named grid area.
    Named(String),
    /// A definite line filtered by a name (`<line> <custom-ident>`).
    LineNamed(i32, String),
}

impl GridLine {
    /// True when the placement carries no definite line (`auto`).
    pub fn is_auto(&self) -> bool {
        matches!(self, GridLine::Auto)
    }

    /// The span this placement contributes, if any.
    pub fn span(&self) -> Option<u32> {
        match self {
            GridLine::Span(n) | GridLine::LineSpan(_, n) | GridLine::SpanNamed(n, _) => Some(*n),
            _ => None,
        }
    }

    /// The definite line number this placement carries, if any.
    pub fn line(&self) -> Option<i32> {
        match self {
            GridLine::Line(l) | GridLine::LineSpan(l, _) | GridLine::LineNamed(l, _) => Some(*l),
            _ => None,
        }
    }

    /// The named line / area this placement references, if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            GridLine::Named(n) | GridLine::SpanNamed(_, n) | GridLine::LineNamed(_, n) => Some(n),
            _ => None,
        }
    }

    pub fn to_css(&self) -> String {
        match self {
            GridLine::Auto => "auto".to_string(),
            GridLine::Line(n) => n.to_string(),
            GridLine::Span(n) => format!("span {n}"),
            GridLine::LineSpan(l, n) => format!("{l} span {n}"),
            GridLine::SpanNamed(n, name) => format!("span {n} {name}"),
            GridLine::Named(name) => name.clone(),
            GridLine::LineNamed(l, name) => format!("{l} {name}"),
        }
    }
}

/// The two longhands of `grid-column` / `grid-row`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridLinePair {
    pub start: GridLine,
    pub end: GridLine,
}

impl GridLinePair {
    pub fn to_css(&self) -> String {
        if self.start == self.end {
            self.start.to_css()
        } else {
            format!("{} / {}", self.start.to_css(), self.end.to_css())
        }
    }
}

/// The four longhands of `grid-area`, in the shorthand's slot order:
/// row-start / column-start / row-end / column-end (css-grid-1 §8.4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridArea {
    pub row_start: GridLine,
    pub column_start: GridLine,
    pub row_end: GridLine,
    pub column_end: GridLine,
}

impl GridArea {
    pub fn to_css(&self) -> String {
        format!(
            "{} / {} / {} / {}",
            self.row_start.to_css(),
            self.column_start.to_css(),
            self.row_end.to_css(),
            self.column_end.to_css()
        )
    }
}

/// The omitted-end rule of the placement shorthands (css-grid-1 §8.4): when
/// the end value is omitted it copies the start when the start is a bare
/// `<custom-ident>`, and is `auto` otherwise.
fn omitted_end(start: &GridLine) -> GridLine {
    match start {
        GridLine::Named(name) => GridLine::Named(name.clone()),
        _ => GridLine::Auto,
    }
}

// ---------------------------------------------------------------------------
// Named grid areas (css-grid-1 §8.3)
// ---------------------------------------------------------------------------

/// `grid-template-areas`: one row of cells per `<string>`, `.` for the null
/// cell token. `rows` is empty for `none`.
///
/// Layout mapping: `to_row_strings()` produces the `Vec<String>` that
/// `GridStyle::template_areas` consumes (layout splits them on whitespace at
/// resolve time); `area_rect()` produces the
/// `(row_start, row_end, col_start, col_end)` half-open 0-based rect that
/// `layout::grid::named_areas` builds from those strings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GridTemplateAreas {
    pub rows: Vec<Vec<Option<String>>>,
}

impl GridTemplateAreas {
    /// The `none` value (no named areas).
    pub fn none() -> Self {
        Self { rows: Vec::new() }
    }

    pub fn is_none(&self) -> bool {
        self.rows.is_empty()
    }

    /// All named areas, in first-appearance order.
    pub fn area_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for row in &self.rows {
            for cell in row {
                if let Some(name) = cell {
                    if !out.contains(name) {
                        out.push(name.clone());
                    }
                }
            }
        }
        out
    }

    /// The rectangle an area occupies, as
    /// `(row_start, row_end, col_start, col_end)` (0-based, half-open), or
    /// `None` when no area carries that name.
    pub fn area_rect(&self, name: &str) -> Option<(usize, usize, usize, usize)> {
        let mut rect: Option<(usize, usize, usize, usize)> = None;
        for (r, row) in self.rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                if cell.as_deref() == Some(name) {
                    rect = Some(match rect {
                        None => (r, r + 1, c, c + 1),
                        Some((r0, r1, c0, c1)) => {
                            (r0.min(r), r1.max(r + 1), c0.min(c), c1.max(c + 1))
                        }
                    });
                }
            }
        }
        rect
    }

    /// The raw row strings layout consumes (`.` restored for null cells).
    pub fn to_row_strings(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| cell.clone().unwrap_or_else(|| ".".to_string()))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    pub fn to_css(&self) -> String {
        if self.rows.is_empty() {
            return "none".to_string();
        }
        self.rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| cell.clone().unwrap_or_else(|| ".".to_string()))
                    .collect();
                format!("\"{}\"", cells.join(" "))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// css-grid-1 §8.3 validity: every row has the same number of cells and
    /// every named area occupies a rectangle.
    fn validate(&self) -> GridResult<()> {
        let Some(first) = self.rows.first() else {
            return Ok(());
        };
        let cols = first.len();
        for row in &self.rows {
            if row.len() != cols {
                return Err(GridParseError::invalid(
                    "grid-template-areas",
                    "unequal row lengths",
                ));
            }
        }
        for name in self.area_names() {
            let Some((r0, r1, c0, c1)) = self.area_rect(&name) else {
                continue;
            };
            let cells = (r1 - r0) * (c1 - c0);
            let filled = self
                .rows
                .iter()
                .flatten()
                .filter(|cell| cell.as_deref() == Some(name.as_str()))
                .count();
            if filled != cells {
                return Err(GridParseError::invalid(
                    "grid-template-areas",
                    &format!("non-rectangular area {name:?}"),
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Auto-placement (css-grid-1 §7.1)
// ---------------------------------------------------------------------------

/// `grid-auto-flow`.
///
/// Layout mapping: 1:1 with `layout::box_tree::GridAutoFlow` **minus** its
/// `Dense` variant — `dense` alone is `row dense` per css-grid-1 §7.1 (Chrome
/// agrees), so layout's `Dense` has no distinct CSS source; map `RowDense` →
/// `Dense` if the layout owner prefers that spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridAutoFlow {
    #[default]
    Row,
    Column,
    RowDense,
    ColumnDense,
}

impl GridAutoFlow {
    pub fn to_css(&self) -> String {
        match self {
            GridAutoFlow::Row => "row",
            GridAutoFlow::Column => "column",
            GridAutoFlow::RowDense => "row dense",
            GridAutoFlow::ColumnDense => "column dense",
        }
        .to_string()
    }
}

// ---------------------------------------------------------------------------
// Gutters (css-grid-1 §7.2 / css-box-4)
// ---------------------------------------------------------------------------

/// `row-gap` / `column-gap`: `normal | <length-percentage>`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GapValue {
    #[default]
    Normal,
    LengthPercentage(GridLength),
}

impl GapValue {
    pub fn to_css(&self) -> String {
        match self {
            GapValue::Normal => "normal".to_string(),
            GapValue::LengthPercentage(l) => l.to_css(),
        }
    }
}

/// The `gap` shorthand: `row-gap` first, `column-gap` second.
///
/// Layout mapping: `GridStyle::{row_gap, column_gap}` are px-resolved `f32`s
/// (`normal` → `0.0`); resolve at compute time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gap {
    pub row: GapValue,
    pub column: GapValue,
}

impl Gap {
    pub fn to_css(&self) -> String {
        if self.row == self.column {
            self.row.to_css()
        } else {
            format!("{} {}", self.row.to_css(), self.column.to_css())
        }
    }
}

// ---------------------------------------------------------------------------
// Box alignment (css-align-3) — the container-side keywords
// ---------------------------------------------------------------------------

/// The `safe` / `unsafe` overflow modifier of an alignment value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
    Safe,
    Unsafe,
}

/// `<content-position>` / `<content-distribution>` (+ `<baseline-position>`),
/// used by `justify-content` / `align-content`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContentPosition {
    #[default]
    Normal,
    Center,
    Start,
    End,
    FlexStart,
    FlexEnd,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Stretch,
    Left,
    Right,
    Baseline {
        first: bool,
        last: bool,
    },
}

/// `justify-content` / `align-content` value: an optional overflow modifier
/// plus a position.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContentAlignment {
    pub overflow: Option<Overflow>,
    pub position: ContentPosition,
}

impl ContentAlignment {
    pub fn to_css(&self) -> String {
        let pos = match &self.position {
            ContentPosition::Normal => "normal",
            ContentPosition::Center => "center",
            ContentPosition::Start => "start",
            ContentPosition::End => "end",
            ContentPosition::FlexStart => "flex-start",
            ContentPosition::FlexEnd => "flex-end",
            ContentPosition::SpaceBetween => "space-between",
            ContentPosition::SpaceAround => "space-around",
            ContentPosition::SpaceEvenly => "space-evenly",
            ContentPosition::Stretch => "stretch",
            ContentPosition::Left => "left",
            ContentPosition::Right => "right",
            ContentPosition::Baseline {
                first: false,
                last: false,
            } => "baseline",
            ContentPosition::Baseline {
                first: true,
                last: false,
            } => "first baseline",
            ContentPosition::Baseline {
                first: false,
                last: true,
            } => "last baseline",
            ContentPosition::Baseline {
                first: true,
                last: true,
            } => "first last baseline",
        };
        match self.overflow {
            Some(Overflow::Safe) => format!("safe {pos}"),
            Some(Overflow::Unsafe) => format!("unsafe {pos}"),
            None => pos.to_string(),
        }
    }
}

/// `<self-position>` (+ `<baseline-position>`, `auto`, `legacy`,
/// `anchor-center`), used by the `*-items` / `*-self` properties.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SelfPosition {
    #[default]
    Normal,
    Auto,
    Stretch,
    Center,
    Start,
    End,
    FlexStart,
    FlexEnd,
    SelfStart,
    SelfEnd,
    Left,
    Right,
    /// `legacy` — `justify-items` only (legacy flexbox item alignment).
    Legacy,
    /// `anchor-center` — the `*-self` properties only.
    AnchorCenter,
    Baseline {
        first: bool,
        last: bool,
    },
}

/// `align-items` / `justify-items` / `align-self` / `justify-self` value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelfAlignment {
    pub overflow: Option<Overflow>,
    pub position: SelfPosition,
}

impl SelfAlignment {
    pub fn to_css(&self) -> String {
        let pos = match &self.position {
            SelfPosition::Auto => "auto",
            SelfPosition::Normal => "normal",
            SelfPosition::Stretch => "stretch",
            SelfPosition::Center => "center",
            SelfPosition::Start => "start",
            SelfPosition::End => "end",
            SelfPosition::FlexStart => "flex-start",
            SelfPosition::FlexEnd => "flex-end",
            SelfPosition::SelfStart => "self-start",
            SelfPosition::SelfEnd => "self-end",
            SelfPosition::Left => "left",
            SelfPosition::Right => "right",
            SelfPosition::Legacy => "legacy",
            SelfPosition::AnchorCenter => "anchor-center",
            SelfPosition::Baseline {
                first: false,
                last: false,
            } => "baseline",
            SelfPosition::Baseline {
                first: true,
                last: false,
            } => "first baseline",
            SelfPosition::Baseline {
                first: false,
                last: true,
            } => "last baseline",
            SelfPosition::Baseline {
                first: true,
                last: true,
            } => "first last baseline",
        };
        match self.overflow {
            Some(Overflow::Safe) => format!("safe {pos}"),
            Some(Overflow::Unsafe) => format!("unsafe {pos}"),
            None => pos.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// grid-template (css-grid-1 §8.3)
// ---------------------------------------------------------------------------

/// One axis of `grid-template-columns` / `grid-template-rows`:
/// `none | subgrid | <track-list>`.
///
/// Layout mapping: `Tracks(tl)` → `GridStyle::template_columns` via
/// `tl.tracks()`; `None` → the empty initial `Vec<TrackSize>`; `Subgrid` has
/// no layout counterpart (css-grid-2).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GridTemplateAxis {
    #[default]
    None,
    Subgrid,
    Tracks(TrackList),
}

impl GridTemplateAxis {
    pub fn to_css(&self) -> String {
        match self {
            GridTemplateAxis::None => "none".to_string(),
            GridTemplateAxis::Subgrid => "subgrid".to_string(),
            GridTemplateAxis::Tracks(tl) => tl.to_css(),
        }
    }

    /// The flat track list for layout (empty for `none` / `subgrid`).
    pub fn tracks(&self) -> Vec<TrackSize> {
        match self {
            GridTemplateAxis::Tracks(tl) => tl.tracks(),
            _ => Vec::new(),
        }
    }
}

/// One row of the `grid-template` "areas" form:
/// `[ <line-names>? <string> <track-size>? <line-names>? ]`.
#[derive(Debug, Clone, PartialEq)]
pub struct AreaRow {
    pub leading_names: Vec<String>,
    /// The row's explicit track size; `auto` when omitted.
    pub track: TrackSize,
    pub trailing_names: Vec<String>,
}

/// The `grid-template` shorthand: both axes plus the areas form.
///
/// In the areas form `rows` carries the per-row track sizes (`auto` where the
/// `<track-size>?` was omitted) and `area_rows` keeps the line names needed to
/// re-serialize; `columns` is the `/ <explicit-track-list>` side (`None` when
/// the shorthand had no slash).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GridTemplate {
    pub rows: GridTemplateAxis,
    pub columns: GridTemplateAxis,
    pub areas: GridTemplateAreas,
    pub area_rows: Vec<AreaRow>,
}

impl GridTemplate {
    /// `grid-template: none`.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn to_css(&self) -> String {
        if !self.areas.is_none() {
            let rows: Vec<String> = self
                .area_rows
                .iter()
                .zip(self.areas.rows.iter())
                .map(|(row, cells)| {
                    let cells: Vec<String> = cells
                        .iter()
                        .map(|cell| cell.clone().unwrap_or_else(|| ".".to_string()))
                        .collect();
                    let mut out = String::new();
                    if !row.leading_names.is_empty() {
                        out.push_str(&format!("[{}] ", row.leading_names.join(" ")));
                    }
                    out.push_str(&format!("\"{}\"", cells.join(" ")));
                    // An omitted row size is `auto`; re-emitting it would not
                    // round-trip, so it is dropped.
                    if row.track != TrackSize::Auto {
                        out.push(' ');
                        out.push_str(&row.track.to_css());
                    }
                    if !row.trailing_names.is_empty() {
                        out.push_str(&format!(" [{}]", row.trailing_names.join(" ")));
                    }
                    out
                })
                .collect();
            let mut out = rows.join(" ");
            if !matches!(self.columns, GridTemplateAxis::None) {
                out.push_str(" / ");
                out.push_str(&self.columns.to_css());
            }
            return out;
        }
        if matches!(self.rows, GridTemplateAxis::None)
            && matches!(self.columns, GridTemplateAxis::None)
        {
            return "none".to_string();
        }
        format!("{} / {}", self.rows.to_css(), self.columns.to_css())
    }
}

/// The `grid` shorthand (css-grid-1 §7.3): a `grid-template` plus the
/// auto-placement knobs the shorthand is allowed to set.
///
/// Layout mapping: `template` → the three `GridStyle::template_*` fields,
/// `auto_flow` → `GridStyle::auto_flow`, `auto_rows`/`auto_columns` →
/// `GridStyle::auto_rows`/`auto_columns` (layout models a single `TrackSize`
/// per axis — take `tracks()[0]`, or `auto` when the list is empty).
#[derive(Debug, Clone, PartialEq)]
pub struct GridShorthand {
    pub template: GridTemplate,
    pub auto_flow: GridAutoFlow,
    pub auto_rows: TrackList,
    pub auto_columns: TrackList,
}

// ---------------------------------------------------------------------------
// GridStyle — the container-side typed style layout consumes
// ---------------------------------------------------------------------------

/// The css-side twin of `layout::box_tree::GridStyle`: every container grid
/// property in one struct, initialized to the CSS initial values.
///
/// Field-by-field layout mapping:
///
/// | css (here) | layout `GridStyle` |
/// |---|---|
/// | `template_columns: GridTemplateAxis` | `template_columns: Vec<TrackSize>` (via `.tracks()`) |
/// | `template_rows: GridTemplateAxis` | `template_rows: Vec<TrackSize>` (via `.tracks()`) |
/// | `template_areas: GridTemplateAreas` | `template_areas: Vec<String>` (via `.to_row_strings()`) |
/// | `auto_columns: TrackList` | `auto_columns: TrackSize` (first track, else `auto`) |
/// | `auto_rows: TrackList` | `auto_rows: TrackSize` (first track, else `auto`) |
/// | `auto_flow: GridAutoFlow` | `auto_flow: GridAutoFlow` (see the `Dense` note) |
/// | `row_gap` / `column_gap: GapValue` | `row_gap` / `column_gap: f32` (px-resolved, `normal` → 0) |
/// | `justify_content` / `align_content` | `JustifyContent` / `AlignContent` (keyword-for-keyword) |
/// | `justify_items` / `align_items` | `AlignItems` (keyword-for-keyword; `left`/`right`/`legacy` are justify-only and have no layout variant) |
///
/// Item placement (`grid-column-*` / `grid-row-*` / `grid-area`) is *not*
/// container state — parse those with [`parse_grid_line`] & friends.
#[derive(Debug, Clone, PartialEq)]
pub struct GridStyle {
    pub template_columns: GridTemplateAxis,
    pub template_rows: GridTemplateAxis,
    pub template_areas: GridTemplateAreas,
    pub auto_columns: TrackList,
    pub auto_rows: TrackList,
    pub auto_flow: GridAutoFlow,
    pub row_gap: GapValue,
    pub column_gap: GapValue,
    pub justify_content: ContentAlignment,
    pub align_content: ContentAlignment,
    pub justify_items: SelfAlignment,
    pub align_items: SelfAlignment,
}

impl Default for GridStyle {
    fn default() -> Self {
        Self {
            template_columns: GridTemplateAxis::None,
            template_rows: GridTemplateAxis::None,
            template_areas: GridTemplateAreas::none(),
            auto_columns: TrackList::default(),
            auto_rows: TrackList::default(),
            auto_flow: GridAutoFlow::Row,
            row_gap: GapValue::Normal,
            column_gap: GapValue::Normal,
            justify_content: ContentAlignment::default(),
            align_content: ContentAlignment::default(),
            justify_items: SelfAlignment::default(),
            align_items: SelfAlignment::default(),
        }
    }
}

impl GridStyle {
    /// The CSS initial values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one container grid declaration (`property: value`). Unknown or
    /// item-level properties are an error — this struct only models the
    /// container side.
    pub fn set(&mut self, property: &str, value: &str) -> GridResult<()> {
        match property {
            "grid-template-columns" => self.template_columns = parse_grid_template_axis(value)?,
            "grid-template-rows" => self.template_rows = parse_grid_template_axis(value)?,
            "grid-template-areas" => self.template_areas = parse_grid_template_areas(value)?,
            "grid-template" => {
                let t = parse_grid_template(value)?;
                self.template_rows = t.rows.clone();
                self.template_columns = t.columns.clone();
                self.template_areas = t.areas.clone();
            }
            "grid-auto-columns" => self.auto_columns = parse_auto_tracks(value)?,
            "grid-auto-rows" => self.auto_rows = parse_auto_tracks(value)?,
            "grid-auto-flow" => self.auto_flow = parse_grid_auto_flow(value)?,
            "gap" | "grid-gap" => {
                let g = parse_gap(value)?;
                self.row_gap = g.row;
                self.column_gap = g.column;
            }
            "row-gap" | "grid-row-gap" => self.row_gap = parse_gap_longhand(value)?,
            "column-gap" | "grid-column-gap" => self.column_gap = parse_gap_longhand(value)?,
            "justify-content" => self.justify_content = parse_justify_content(value)?,
            "align-content" => self.align_content = parse_align_content(value)?,
            "justify-items" => self.justify_items = parse_justify_items(value)?,
            "align-items" => self.align_items = parse_align_items(value)?,
            "grid" => {
                let g = parse_grid(value)?;
                self.template_rows = g.template.rows.clone();
                self.template_columns = g.template.columns.clone();
                self.template_areas = g.template.areas.clone();
                self.auto_flow = g.auto_flow;
                self.auto_rows = g.auto_rows;
                self.auto_columns = g.auto_columns;
            }
            _ => {
                return Err(GridParseError::Invalid {
                    property: "grid-style".to_string(),
                    value: format!("{property}: {value}"),
                })
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Parsers
// ---------------------------------------------------------------------------

/// `<custom-ident>` minus the CSS-wide keywords, `span` and `auto` (the grid
/// grammar reserves both; Chrome rejects `grid-column-start: span` and
/// `grid-column-start: auto span 2`).
fn is_custom_ident(s: &str) -> bool {
    is_valid_ident(s)
        && !crate::is_global_keyword(s)
        && !s.eq_ignore_ascii_case("span")
        && !s.eq_ignore_ascii_case("auto")
}

fn err<T>(property: &str, value: &str) -> GridResult<T> {
    Err(GridParseError::invalid(property, value))
}

/// A definite grid line: a non-zero integer (negative counts from the end).
fn parse_line_number(t: &str) -> Option<i32> {
    if !is_integer(t) {
        return None;
    }
    let n: i32 = t.parse().ok()?;
    if n == 0 {
        return None;
    }
    Some(n)
}

/// A span count: a positive integer.
fn parse_span_count(t: &str) -> Option<u32> {
    if !is_integer(t) {
        return None;
    }
    let n: u32 = t.parse().ok()?;
    if n == 0 {
        return None;
    }
    Some(n)
}

/// `<flex>` — a non-negative number of `fr`.
fn parse_flex(t: &str) -> Option<f32> {
    let split = t.len().checked_sub(2)?;
    let (num, unit) = (t.get(..split)?, t.get(split..)?);
    if !unit.eq_ignore_ascii_case("fr") || !is_number(num) {
        return None;
    }
    let v: f32 = num.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v)
}

/// Strip the surrounding quotes of a `<string>` token.
fn unquote(s: &str) -> String {
    let q = s.chars().next().unwrap_or('"');
    let inner = s
        .get(q.len_utf8()..)
        .and_then(|r| r.strip_suffix(q))
        .unwrap_or(s);
    inner.to_string()
}

/// Split a `<string>` body into cells on *unescaped* whitespace, honouring
/// `\ ` escapes (css-grid-1 §8.3).
fn split_area_cells(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(d) = chars.next() {
                cur.push(d);
            }
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// <grid-line> (css-grid-1 §8.1)
// ---------------------------------------------------------------------------

/// Parse one `<grid-line>` value.
pub fn parse_grid_line(v: &str) -> GridResult<GridLine> {
    let t = v.trim();
    if t.is_empty() {
        return err("grid-line", v);
    }
    if t.eq_ignore_ascii_case("auto") {
        return Ok(GridLine::Auto);
    }
    let toks = split_top_level_ws(t);
    if toks.is_empty() {
        return err("grid-line", v);
    }
    let span_at = toks.iter().position(|t| t.eq_ignore_ascii_case("span"));
    match span_at {
        // No `span`: `<integer>`, `<custom-ident>`, or `<id-integer>`.
        None => match toks.len() {
            1 => {
                let tok = toks[0];
                if let Some(n) = parse_line_number(tok) {
                    return Ok(GridLine::Line(n));
                }
                if is_custom_ident(tok) {
                    return Ok(GridLine::Named(tok.to_string()));
                }
                err("grid-line", v)
            }
            2 => {
                let (a, b) = (toks[0], toks[1]);
                let (num, name) = if is_integer(a) && is_custom_ident(b) {
                    (a, b)
                } else if is_custom_ident(a) && is_integer(b) {
                    (b, a)
                } else {
                    return err("grid-line", v);
                };
                let Some(n) = parse_line_number(num) else {
                    return err("grid-line", v);
                };
                Ok(GridLine::LineNamed(n, name.to_string()))
            }
            _ => err("grid-line", v),
        },
        // `span && [ <integer> || <custom-ident> ]`, optionally led by a
        // definite line (Chrome also accepts `2 span 3` / `head span 2`).
        Some(i) => {
            let before = &toks[..i];
            let after = &toks[i + 1..];
            if after.len() > 2 {
                return err("grid-line", v);
            }
            let mut span_n: Option<u32> = None;
            let mut name: Option<&str> = None;
            for tok in after {
                if let Some(n) = parse_span_count(tok) {
                    if span_n.is_some() {
                        return err("grid-line", v);
                    }
                    span_n = Some(n);
                } else if is_custom_ident(tok) {
                    if name.is_some() {
                        return err("grid-line", v);
                    }
                    name = Some(tok);
                } else {
                    return err("grid-line", v);
                }
            }
            if span_n.is_none() && name.is_none() {
                // A bare `span` names no line and spans nothing.
                return err("grid-line", v);
            }
            let n = span_n.unwrap_or(1);
            match before.len() {
                0 => match name {
                    Some(nm) => Ok(GridLine::SpanNamed(n, nm.to_string())),
                    None => Ok(GridLine::Span(n)),
                },
                1 => {
                    let tok = before[0];
                    if let Some(l) = parse_line_number(tok) {
                        if name.is_some() {
                            return err("grid-line", v);
                        }
                        Ok(GridLine::LineSpan(l, n))
                    } else if is_custom_ident(tok) {
                        if name.is_some() {
                            return err("grid-line", v);
                        }
                        Ok(GridLine::SpanNamed(n, tok.to_string()))
                    } else {
                        err("grid-line", v)
                    }
                }
                _ => err("grid-line", v),
            }
        }
    }
}

/// `grid-column` / `grid-row`: `<grid-line> [ / <grid-line> ]?`.
pub fn parse_grid_line_pair(property: &str, v: &str) -> GridResult<GridLinePair> {
    let parts: Vec<&str> = split_top_level(v, '/').iter().map(|s| s.trim()).collect();
    if parts.is_empty() || parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
        return err(property, v);
    }
    let start = parse_grid_line(parts[0])?;
    let end = if parts.len() == 2 {
        parse_grid_line(parts[1])?
    } else {
        omitted_end(&start)
    };
    Ok(GridLinePair { start, end })
}

/// `grid-area`: `<grid-line> [ / <grid-line> ]{0,3}` with the css-grid-1
/// §8.4 omitted-slot rule.
pub fn parse_grid_area(v: &str) -> GridResult<GridArea> {
    let parts: Vec<&str> = split_top_level(v, '/').iter().map(|s| s.trim()).collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty()) {
        return err("grid-area", v);
    }
    let mut lines: Vec<GridLine> = Vec::with_capacity(4);
    for p in &parts {
        lines.push(parse_grid_line(p)?);
    }
    while lines.len() < 4 {
        // column-start and row-end copy row-start; column-end copies
        // column-start (which may itself have been copied).
        let src = match lines.len() {
            1 | 2 => 0,
            3 => 1,
            _ => unreachable!("loop bound keeps len < 4"),
        };
        let source = lines[src].clone();
        lines.push(omitted_end(&source));
    }
    Ok(GridArea {
        row_start: lines[0].clone(),
        column_start: lines[1].clone(),
        row_end: lines[2].clone(),
        column_end: lines[3].clone(),
    })
}

// ---------------------------------------------------------------------------
// <track-size> / <track-list> (css-grid-1 §7.2)
// ---------------------------------------------------------------------------

/// `<track-breadth>`: everything a track can be except a nested function.
fn parse_track_breadth(t: &str) -> Option<TrackSize> {
    let t = t.trim();
    if kw(t, &["auto"]) {
        return Some(TrackSize::Auto);
    }
    if t.eq_ignore_ascii_case("min-content") {
        return Some(TrackSize::MinContent);
    }
    if t.eq_ignore_ascii_case("max-content") {
        return Some(TrackSize::MaxContent);
    }
    if let Some(f) = parse_flex(t) {
        return Some(TrackSize::Fraction(f));
    }
    parse_length_percentage(t).map(|l| match l {
        GridLength::Length(n, u) => TrackSize::Length(n, u),
        GridLength::Percentage(p) => TrackSize::Percentage(p),
        GridLength::Calc(c) => TrackSize::Calc(c),
    })
}

/// `<inflexible-breadth>`: a `<track-breadth>` without `<flex>` (the first
/// argument of `minmax()`).
fn parse_inflexible_breadth(t: &str) -> Option<TrackSize> {
    let ts = parse_track_breadth(t)?;
    if matches!(ts, TrackSize::Fraction(_)) {
        return None;
    }
    Some(ts)
}

/// Parse one `<track-size>` value.
pub fn parse_track_size(v: &str) -> GridResult<TrackSize> {
    let t = v.trim();
    if t.is_empty() {
        return err("track-size", v);
    }
    if let Some(ts) = parse_track_breadth(t) {
        return Ok(ts);
    }
    if let Some((name, args)) = split_function(t) {
        let lname = name.to_ascii_lowercase();
        if lname == "fit-content" {
            let inner = args.trim();
            let l = parse_length_percentage(inner)
                .ok_or_else(|| GridParseError::invalid("track-size", v))?;
            return Ok(TrackSize::FitContent(l));
        }
        if lname == "minmax" {
            let parts: Vec<&str> = split_top_level(args, ',')
                .iter()
                .map(|s| s.trim())
                .collect();
            if parts.len() != 2 {
                return err("track-size", v);
            }
            let min = parse_inflexible_breadth(parts[0])
                .ok_or_else(|| GridParseError::invalid("track-size", v))?;
            let max = parse_track_breadth(parts[1])
                .ok_or_else(|| GridParseError::invalid("track-size", v))?;
            return Ok(TrackSize::MinMax(Box::new(min), Box::new(max)));
        }
    }
    err("track-size", v)
}

/// Parse the body of a `<line-names>` token (`[a b]` without the brackets).
fn parse_line_names(inner: &str) -> Option<Vec<String>> {
    let toks = split_top_level_ws(inner);
    if toks.is_empty() {
        return None;
    }
    let mut out: Vec<String> = Vec::with_capacity(toks.len());
    for t in toks {
        if !is_custom_ident(t) {
            return None;
        }
        out.push(t.to_string());
    }
    Some(out)
}

/// Parse a `[a b]` token including its brackets.
fn parse_line_names_token(tok: &str) -> Option<Vec<String>> {
    if tok.len() < 3 || !tok.starts_with('[') || !tok.ends_with(']') {
        return None;
    }
    parse_line_names(&tok[1..tok.len() - 1])
}

/// Parse the argument list of `repeat()`.
fn parse_repeat(args: &str) -> GridResult<(RepeatCount, Vec<TrackItem>)> {
    let parts: Vec<&str> = split_top_level(args, ',')
        .iter()
        .map(|s| s.trim())
        .collect();
    if parts.len() != 2 {
        return err("repeat", args);
    }
    let count = if parts[0].eq_ignore_ascii_case("auto-fill") {
        RepeatCount::AutoFill
    } else if parts[0].eq_ignore_ascii_case("auto-fit") {
        RepeatCount::AutoFit
    } else {
        let Some(n) = parse_span_count(parts[0]) else {
            return err("repeat", args);
        };
        RepeatCount::Count(n)
    };
    let toks = split_top_level_ws(parts[1]);
    if toks.is_empty() {
        return err("repeat", args);
    }
    let mut items: Vec<TrackItem> = Vec::new();
    let mut tracks = 0usize;
    for tok in toks {
        if tok.starts_with('[') {
            let names = parse_line_names_token(tok)
                .ok_or_else(|| GridParseError::invalid("repeat", args))?;
            items.push(TrackItem::LineNames(names));
            continue;
        }
        if let Some((name, _)) = split_function(tok) {
            // `repeat()` cannot be nested.
            if name.eq_ignore_ascii_case("repeat") {
                return err("repeat", args);
            }
        }
        items.push(TrackItem::Track(parse_track_size(tok)?));
        tracks += 1;
    }
    // The inner list must hold at least one track.
    if tracks == 0 {
        return err("repeat", args);
    }
    Ok((count, items))
}

/// Parse a `<track-list>` / `<auto-track-list>`.
///
/// `allow_repeat` is `false` for `<auto-track-list>` (`grid-auto-columns` /
/// `grid-auto-rows`), where `repeat()` is not part of the grammar.
pub fn parse_track_list(v: &str, allow_repeat: bool) -> GridResult<TrackList> {
    let t = v.trim();
    if t.is_empty() {
        return err("track-list", v);
    }
    let toks = split_top_level_ws(t);
    if toks.is_empty() {
        return err("track-list", v);
    }
    let mut items: Vec<TrackItem> = Vec::new();
    let mut auto_repeats = 0usize;
    for tok in toks {
        if tok.starts_with('[') {
            let names = parse_line_names_token(tok)
                .ok_or_else(|| GridParseError::invalid("track-list", v))?;
            items.push(TrackItem::LineNames(names));
            continue;
        }
        if let Some((name, args)) = split_function(tok) {
            if name.eq_ignore_ascii_case("repeat") {
                if !allow_repeat {
                    return err("track-list", v);
                }
                let (count, inner) = parse_repeat(args)?;
                if matches!(count, RepeatCount::AutoFill | RepeatCount::AutoFit) {
                    auto_repeats += 1;
                    // Only one auto-repeat per track list.
                    if auto_repeats > 1 {
                        return err("track-list", v);
                    }
                }
                items.push(TrackItem::Repeat(count, inner));
                continue;
            }
        }
        items.push(TrackItem::Track(parse_track_size(tok)?));
    }
    // A track list must contain at least one track.
    if !items
        .iter()
        .any(|i| matches!(i, TrackItem::Track(_) | TrackItem::Repeat(_, _)))
    {
        return err("track-list", v);
    }
    Ok(TrackList { items })
}

/// `<auto-track-list>` — `grid-auto-columns` / `grid-auto-rows`.
pub fn parse_auto_tracks(v: &str) -> GridResult<TrackList> {
    parse_track_list(v, false)
}

// ---------------------------------------------------------------------------
// grid-template-areas (css-grid-1 §8.3)
// ---------------------------------------------------------------------------

/// Parse `grid-template-areas`: `none | <string>+`.
pub fn parse_grid_template_areas(v: &str) -> GridResult<GridTemplateAreas> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("none") {
        return Ok(GridTemplateAreas::none());
    }
    let toks = split_top_level_ws(t);
    if toks.is_empty() {
        return err("grid-template-areas", v);
    }
    let mut rows: Vec<Vec<Option<String>>> = Vec::with_capacity(toks.len());
    for tok in toks {
        if !is_quoted_string(tok) {
            return err("grid-template-areas", v);
        }
        let cells = split_area_cells(&unquote(tok));
        if cells.is_empty() {
            return err("grid-template-areas", v);
        }
        let mut row: Vec<Option<String>> = Vec::with_capacity(cells.len());
        for cell in cells {
            // The null-cell token is a run of one or more `.`.
            if cell.chars().all(|c| c == '.') {
                row.push(None);
                continue;
            }
            if !is_custom_ident(&cell) {
                return err("grid-template-areas", v);
            }
            row.push(Some(cell));
        }
        rows.push(row);
    }
    let areas = GridTemplateAreas { rows };
    areas.validate()?;
    Ok(areas)
}

// ---------------------------------------------------------------------------
// grid-template-rows / -columns (css-grid-1 §8.3)
// ---------------------------------------------------------------------------

/// Parse `grid-template-columns` / `grid-template-rows`:
/// `none | subgrid | <track-list>`.
pub fn parse_grid_template_axis(v: &str) -> GridResult<GridTemplateAxis> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("none") {
        return Ok(GridTemplateAxis::None);
    }
    if t.eq_ignore_ascii_case("subgrid") {
        return Ok(GridTemplateAxis::Subgrid);
    }
    Ok(GridTemplateAxis::Tracks(parse_track_list(t, true)?))
}

/// True when the value is the "areas" side of `grid-template` (starts with a
/// `<string>`, optionally after a `<line-names>` group).
fn is_areas_side(s: &str) -> bool {
    let toks = split_top_level_ws(s);
    match toks.first() {
        Some(t) if is_quoted_string(t) => true,
        Some(t) if t.starts_with('[') => toks.get(1).is_some_and(|t| is_quoted_string(t)),
        _ => false,
    }
}

/// Parse the rows side of the areas form:
/// `[ <line-names>? <string> <track-size>? <line-names>? ]+`.
fn parse_area_rows(s: &str) -> GridResult<(Vec<AreaRow>, GridTemplateAreas)> {
    let toks = split_top_level_ws(s);
    let mut rows: Vec<AreaRow> = Vec::new();
    let mut cells_per_row: Vec<Vec<Option<String>>> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let mut leading: Vec<String> = Vec::new();
        while i < toks.len() && toks[i].starts_with('[') {
            let names = parse_line_names_token(toks[i])
                .ok_or_else(|| GridParseError::invalid("grid-template", s))?;
            leading.extend(names);
            i += 1;
        }
        if i >= toks.len() || !is_quoted_string(toks[i]) {
            return err("grid-template", s);
        }
        let cells = split_area_cells(&unquote(toks[i]));
        if cells.is_empty() {
            return err("grid-template", s);
        }
        for cell in &cells {
            if !cell.chars().all(|c| c == '.') && !is_custom_ident(cell) {
                return err("grid-template", s);
            }
        }
        i += 1;
        // Optional <track-size> for this row.
        let mut track = TrackSize::Auto;
        if i < toks.len() && !toks[i].starts_with('[') && !is_quoted_string(toks[i]) {
            track = parse_track_size(toks[i])?;
            i += 1;
        }
        // Optional trailing <line-names>.
        let mut trailing: Vec<String> = Vec::new();
        while i < toks.len() && toks[i].starts_with('[') {
            let names = parse_line_names_token(toks[i])
                .ok_or_else(|| GridParseError::invalid("grid-template", s))?;
            trailing.extend(names);
            i += 1;
        }
        cells_per_row.push(
            cells
                .iter()
                .map(|c| {
                    if c.chars().all(|d| d == '.') {
                        None
                    } else {
                        Some(c.clone())
                    }
                })
                .collect(),
        );
        rows.push(AreaRow {
            leading_names: leading,
            track,
            trailing_names: trailing,
        });
    }
    if rows.is_empty() {
        return err("grid-template", s);
    }
    let areas = GridTemplateAreas {
        rows: cells_per_row,
    };
    areas.validate()?;
    Ok((rows, areas))
}

/// The rows axis of the areas form: the per-row track sizes in order.
fn track_list_from_area_rows(rows: &[AreaRow]) -> TrackList {
    let mut items: Vec<TrackItem> = Vec::new();
    for row in rows {
        if !row.leading_names.is_empty() {
            items.push(TrackItem::LineNames(row.leading_names.clone()));
        }
        items.push(TrackItem::Track(row.track.clone()));
        if !row.trailing_names.is_empty() {
            items.push(TrackItem::LineNames(row.trailing_names.clone()));
        }
    }
    TrackList { items }
}

/// Parse the `grid-template` shorthand.
pub fn parse_grid_template(v: &str) -> GridResult<GridTemplate> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("none") {
        return Ok(GridTemplate::none());
    }
    let parts: Vec<&str> = split_top_level(t, '/').iter().map(|s| s.trim()).collect();
    if parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
        return err("grid-template", v);
    }
    let has_slash = parts.len() == 2;
    let rows_side = parts[0];
    let cols_side = if has_slash { Some(parts[1]) } else { None };
    if is_areas_side(rows_side) {
        let (area_rows, areas) = parse_area_rows(rows_side)?;
        let rows = GridTemplateAxis::Tracks(track_list_from_area_rows(&area_rows));
        let columns = match cols_side {
            Some(c) => parse_grid_template_axis(c)?,
            None => GridTemplateAxis::None,
        };
        return Ok(GridTemplate {
            rows,
            columns,
            areas,
            area_rows,
        });
    }
    let rows = parse_grid_template_axis(rows_side)?;
    // Without the areas form a `/` is mandatory (`grid-template: auto` alone
    // is invalid — Chrome agrees).
    let Some(cols) = cols_side else {
        return err("grid-template", v);
    };
    Ok(GridTemplate {
        rows,
        columns: parse_grid_template_axis(cols)?,
        areas: GridTemplateAreas::none(),
        area_rows: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// grid-auto-flow (css-grid-1 §7.1)
// ---------------------------------------------------------------------------

/// Parse `grid-auto-flow`: `row | column | dense | row dense | column dense`.
pub fn parse_grid_auto_flow(v: &str) -> GridResult<GridAutoFlow> {
    let toks = split_top_level_ws(v.trim());
    if toks.is_empty() {
        return err("grid-auto-flow", v);
    }
    let mut axis: Option<GridAutoFlow> = None;
    let mut dense = false;
    for tok in &toks {
        if tok.eq_ignore_ascii_case("row") {
            if axis.is_some() {
                return err("grid-auto-flow", v);
            }
            axis = Some(GridAutoFlow::Row);
        } else if tok.eq_ignore_ascii_case("column") {
            if axis.is_some() {
                return err("grid-auto-flow", v);
            }
            axis = Some(GridAutoFlow::Column);
        } else if tok.eq_ignore_ascii_case("dense") {
            if dense {
                return err("grid-auto-flow", v);
            }
            dense = true;
        } else {
            return err("grid-auto-flow", v);
        }
    }
    // `dense` alone means `row dense` (css-grid-1 §7.1).
    let axis = axis.unwrap_or(GridAutoFlow::Row);
    if !dense {
        return Ok(axis);
    }
    Ok(match axis {
        GridAutoFlow::Column | GridAutoFlow::ColumnDense => GridAutoFlow::ColumnDense,
        _ => GridAutoFlow::RowDense,
    })
}

// ---------------------------------------------------------------------------
// gap / row-gap / column-gap (css-grid-1 §7.2 / css-box-4)
// ---------------------------------------------------------------------------

/// Parse the `gap` shorthand: `normal | <length-percentage>{1,2}`.
pub fn parse_gap(v: &str) -> GridResult<Gap> {
    let toks = split_top_level_ws(v.trim());
    if toks.is_empty() {
        return err("gap", v);
    }
    if toks.len() == 1 && toks[0].eq_ignore_ascii_case("normal") {
        return Ok(Gap {
            row: GapValue::Normal,
            column: GapValue::Normal,
        });
    }
    match toks.len() {
        1 => {
            let l = parse_length_percentage(toks[0])
                .ok_or_else(|| GridParseError::invalid("gap", v))?;
            Ok(Gap {
                row: GapValue::LengthPercentage(l.clone()),
                column: GapValue::LengthPercentage(l),
            })
        }
        2 => {
            let row = parse_length_percentage(toks[0])
                .ok_or_else(|| GridParseError::invalid("gap", v))?;
            let column = parse_length_percentage(toks[1])
                .ok_or_else(|| GridParseError::invalid("gap", v))?;
            Ok(Gap {
                row: GapValue::LengthPercentage(row),
                column: GapValue::LengthPercentage(column),
            })
        }
        _ => err("gap", v),
    }
}

/// Parse `row-gap` / `column-gap`: `normal | <length-percentage>`.
pub fn parse_gap_longhand(v: &str) -> GridResult<GapValue> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("normal") {
        return Ok(GapValue::Normal);
    }
    parse_length_percentage(t)
        .map(GapValue::LengthPercentage)
        .ok_or_else(|| GridParseError::invalid("gap", v))
}

// ---------------------------------------------------------------------------
// grid shorthand (css-grid-1 §7.3)
// ---------------------------------------------------------------------------

/// Split an `auto-flow && dense?` prefix off a token list, returning the flow
/// it denotes and the remaining (track-size) tokens.
fn split_auto_flow<'a>(toks: &[&'a str]) -> Option<(GridAutoFlow, Vec<&'a str>)> {
    let mut flow: Option<GridAutoFlow> = None;
    let mut dense = false;
    let mut rest: Vec<&str> = Vec::new();
    for tok in toks {
        if tok.eq_ignore_ascii_case("auto-flow") {
            if flow.is_some() {
                return None;
            }
            flow = Some(GridAutoFlow::Row);
        } else if tok.eq_ignore_ascii_case("dense") {
            if dense {
                return None;
            }
            dense = true;
        } else {
            rest.push(tok);
        }
    }
    let flow = flow?;
    Some((if dense { GridAutoFlow::RowDense } else { flow }, rest))
}

/// Parse the `grid` shorthand (css-grid-1 §7.3).
///
/// Three forms: a plain `grid-template`, `<'grid-template-rows'> /
/// [ auto-flow && dense? ] <'grid-auto-columns'>?`, and
/// `[ auto-flow && dense? ] <'grid-auto-rows'>? / <'grid-template-columns'>`.
pub fn parse_grid(v: &str) -> GridResult<GridShorthand> {
    let t = v.trim();
    if let Ok(template) = parse_grid_template(t) {
        return Ok(GridShorthand {
            template,
            auto_flow: GridAutoFlow::Row,
            auto_rows: TrackList::default(),
            auto_columns: TrackList::default(),
        });
    }
    let parts: Vec<&str> = split_top_level(t, '/').iter().map(|s| s.trim()).collect();
    if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        // Form 2: <grid-template-rows> / [auto-flow && dense?] <grid-auto-columns>?
        if let Ok(rows) = parse_grid_template_axis(parts[0]) {
            let toks = split_top_level_ws(parts[1]);
            if let Some((auto_flow, rest)) = split_auto_flow(&toks) {
                let auto_columns = if rest.is_empty() {
                    TrackList::default()
                } else {
                    parse_auto_tracks(&rest.join(" "))?
                };
                return Ok(GridShorthand {
                    template: GridTemplate {
                        rows,
                        columns: GridTemplateAxis::None,
                        areas: GridTemplateAreas::none(),
                        area_rows: Vec::new(),
                    },
                    auto_flow,
                    auto_rows: TrackList::default(),
                    auto_columns,
                });
            }
        }
        // Form 3: [auto-flow && dense?] <grid-auto-rows>? / <grid-template-columns>
        let toks = split_top_level_ws(parts[0]);
        if let Some((auto_flow, rest)) = split_auto_flow(&toks) {
            let auto_rows = if rest.is_empty() {
                TrackList::default()
            } else {
                parse_auto_tracks(&rest.join(" "))?
            };
            return Ok(GridShorthand {
                template: GridTemplate {
                    rows: GridTemplateAxis::None,
                    columns: parse_grid_template_axis(parts[1])?,
                    areas: GridTemplateAreas::none(),
                    area_rows: Vec::new(),
                },
                auto_flow,
                auto_rows,
                auto_columns: TrackList::default(),
            });
        }
    }
    err("grid", v)
}

// ---------------------------------------------------------------------------
// Box alignment (css-align-3)
// ---------------------------------------------------------------------------

/// Split an optional leading `safe` / `unsafe` modifier off a token list.
fn split_overflow<'a, 'b>(toks: &'a [&'b str]) -> (Option<Overflow>, &'a [&'b str]) {
    match toks.first() {
        Some(t) if t.eq_ignore_ascii_case("safe") => (Some(Overflow::Safe), &toks[1..]),
        Some(t) if t.eq_ignore_ascii_case("unsafe") => (Some(Overflow::Unsafe), &toks[1..]),
        _ => (None, toks),
    }
}

/// Match a token list against a table of keyword sequences.
fn match_position<T: Clone>(toks: &[&str], table: &[(&str, T)]) -> Option<T> {
    for (pattern, value) in table {
        let pat: Vec<&str> = pattern.split(' ').collect();
        if toks.len() == pat.len()
            && toks
                .iter()
                .zip(pat.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Some(value.clone());
        }
    }
    None
}

/// `<content-position>` / `<content-distribution>` / `<baseline-position>`.
const CONTENT_POSITIONS: &[(&str, ContentPosition)] = &[
    ("normal", ContentPosition::Normal),
    ("center", ContentPosition::Center),
    ("start", ContentPosition::Start),
    ("end", ContentPosition::End),
    ("flex-start", ContentPosition::FlexStart),
    ("flex-end", ContentPosition::FlexEnd),
    ("space-between", ContentPosition::SpaceBetween),
    ("space-around", ContentPosition::SpaceAround),
    ("space-evenly", ContentPosition::SpaceEvenly),
    ("stretch", ContentPosition::Stretch),
    ("left", ContentPosition::Left),
    ("right", ContentPosition::Right),
    (
        "baseline",
        ContentPosition::Baseline {
            first: false,
            last: false,
        },
    ),
    (
        "first baseline",
        ContentPosition::Baseline {
            first: true,
            last: false,
        },
    ),
    (
        "last baseline",
        ContentPosition::Baseline {
            first: false,
            last: true,
        },
    ),
];

/// `<self-position>` / `<baseline-position>` (the keywords every `*-items` /
/// `*-self` property accepts).
const SELF_POSITIONS: &[(&str, SelfPosition)] = &[
    ("normal", SelfPosition::Normal),
    ("stretch", SelfPosition::Stretch),
    ("center", SelfPosition::Center),
    ("start", SelfPosition::Start),
    ("end", SelfPosition::End),
    ("flex-start", SelfPosition::FlexStart),
    ("flex-end", SelfPosition::FlexEnd),
    ("self-start", SelfPosition::SelfStart),
    ("self-end", SelfPosition::SelfEnd),
    (
        "baseline",
        SelfPosition::Baseline {
            first: false,
            last: false,
        },
    ),
    (
        "first baseline",
        SelfPosition::Baseline {
            first: true,
            last: false,
        },
    ),
    (
        "last baseline",
        SelfPosition::Baseline {
            first: false,
            last: true,
        },
    ),
];

/// True for the keywords that make up `<content-position>` — the only ones
/// `<overflow-position>?` may prefix (css-align-3).
fn is_content_position(pos: &ContentPosition) -> bool {
    matches!(
        pos,
        ContentPosition::Center
            | ContentPosition::Start
            | ContentPosition::End
            | ContentPosition::FlexStart
            | ContentPosition::FlexEnd
            | ContentPosition::Left
            | ContentPosition::Right
    )
}

/// True for the keywords that make up `<self-position>` — the only ones
/// `<overflow-position>?` may prefix.
fn is_self_position(pos: &SelfPosition) -> bool {
    matches!(
        pos,
        SelfPosition::Center
            | SelfPosition::Start
            | SelfPosition::End
            | SelfPosition::FlexStart
            | SelfPosition::FlexEnd
            | SelfPosition::SelfStart
            | SelfPosition::SelfEnd
            | SelfPosition::Left
            | SelfPosition::Right
    )
}

/// Which extra `<self-position>` keywords a property accepts.
#[derive(Debug, Clone, Copy, Default)]
struct SelfSpec {
    auto: bool,
    left_right: bool,
    legacy: bool,
    anchor_center: bool,
}

fn parse_self_alignment(
    v: &str,
    property: &'static str,
    spec: SelfSpec,
) -> GridResult<SelfAlignment> {
    let toks = split_top_level_ws(v.trim());
    if toks.is_empty() {
        return err(property, v);
    }
    let (overflow, rest) = split_overflow(&toks);
    if rest.is_empty() {
        return err(property, v);
    }
    // `legacy` is its own alternative — it never takes an overflow modifier
    // and is valid for `justify-items` only.
    if rest.len() == 1 && rest[0].eq_ignore_ascii_case("legacy") {
        if !spec.legacy || overflow.is_some() {
            return err(property, v);
        }
        return Ok(SelfAlignment {
            overflow: None,
            position: SelfPosition::Legacy,
        });
    }
    let mut table: Vec<(&str, SelfPosition)> = SELF_POSITIONS.to_vec();
    if spec.auto {
        table.push(("auto", SelfPosition::Auto));
    }
    if spec.left_right {
        table.push(("left", SelfPosition::Left));
        table.push(("right", SelfPosition::Right));
    }
    if spec.anchor_center {
        table.push(("anchor-center", SelfPosition::AnchorCenter));
    }
    let Some(pos) = match_position(rest, &table) else {
        return err(property, v);
    };
    if overflow.is_some() && !is_self_position(&pos) {
        return err(property, v);
    }
    Ok(SelfAlignment {
        overflow,
        position: pos,
    })
}

/// `justify-content` / `align-content`.
fn parse_content_alignment(v: &str, property: &str) -> GridResult<ContentAlignment> {
    let toks = split_top_level_ws(v.trim());
    if toks.is_empty() {
        return err(property, v);
    }
    let (overflow, rest) = split_overflow(&toks);
    if rest.is_empty() {
        return err(property, v);
    }
    let Some(pos) = match_position(rest, CONTENT_POSITIONS) else {
        return err(property, v);
    };
    if overflow.is_some() && !is_content_position(&pos) {
        return err(property, v);
    }
    Ok(ContentAlignment {
        overflow,
        position: pos,
    })
}

/// `justify-content`.
pub fn parse_justify_content(v: &str) -> GridResult<ContentAlignment> {
    parse_content_alignment(v, "justify-content")
}

/// `align-content`.
pub fn parse_align_content(v: &str) -> GridResult<ContentAlignment> {
    parse_content_alignment(v, "align-content")
}

/// `justify-items`.
pub fn parse_justify_items(v: &str) -> GridResult<SelfAlignment> {
    parse_self_alignment(
        v,
        "justify-items",
        SelfSpec {
            left_right: true,
            legacy: true,
            ..SelfSpec::default()
        },
    )
}

/// `align-items`.
pub fn parse_align_items(v: &str) -> GridResult<SelfAlignment> {
    parse_self_alignment(v, "align-items", SelfSpec::default())
}

/// `justify-self`.
pub fn parse_justify_self(v: &str) -> GridResult<SelfAlignment> {
    parse_self_alignment(
        v,
        "justify-self",
        SelfSpec {
            auto: true,
            left_right: true,
            anchor_center: true,
            ..SelfSpec::default()
        },
    )
}

/// `align-self`.
pub fn parse_align_self(v: &str) -> GridResult<SelfAlignment> {
    parse_self_alignment(
        v,
        "align-self",
        SelfSpec {
            auto: true,
            anchor_center: true,
            ..SelfSpec::default()
        },
    )
}

/// Parse a `place-*` shorthand: `<first> [ <second> ]?`, where an omitted
/// second value copies the first.
fn parse_place<T: Clone>(
    v: &str,
    property: &'static str,
    first: impl Fn(&str) -> GridResult<T>,
    second: impl Fn(&str) -> GridResult<T>,
) -> GridResult<(T, T)> {
    let toks = split_top_level_ws(v.trim());
    if toks.is_empty() {
        return err(property, v);
    }
    for k in 1..=toks.len() {
        let head = toks[..k].join(" ");
        let Ok(head_val) = first(&head) else {
            continue;
        };
        if k == toks.len() {
            return Ok((head_val.clone(), head_val));
        }
        let tail = toks[k..].join(" ");
        if let Ok(tail_val) = second(&tail) {
            return Ok((head_val, tail_val));
        }
    }
    err(property, v)
}

/// `place-content`: `<align-content> [ <justify-content> ]?`.
pub fn parse_place_content(v: &str) -> GridResult<(ContentAlignment, ContentAlignment)> {
    parse_place(
        v,
        "place-content",
        parse_align_content,
        parse_justify_content,
    )
}

/// `place-items`: `<align-items> [ <justify-items> ]?`.
pub fn parse_place_items(v: &str) -> GridResult<(SelfAlignment, SelfAlignment)> {
    parse_place(v, "place-items", parse_align_items, parse_justify_items)
}

/// `place-self`: `<align-self> [ <justify-self> ]?`.
pub fn parse_place_self(v: &str) -> GridResult<(SelfAlignment, SelfAlignment)> {
    parse_place(v, "place-self", parse_align_self, parse_justify_self)
}

// ---------------------------------------------------------------------------
// Property dispatch
// ---------------------------------------------------------------------------

/// Does `value` parse for `property`? Returns `None` for properties this
/// module does not model (the caller falls back to its own validators).
///
/// This is the single source of truth for the grid / alignment grammar: the
/// `CSS.supports` arms in the crate root route through here.
pub fn grid_property_matches(property: &str, value: &str) -> Option<bool> {
    let ok = match property {
        "grid-template-columns" | "grid-template-rows" => parse_grid_template_axis(value).is_ok(),
        "grid-template-areas" => parse_grid_template_areas(value).is_ok(),
        "grid-template" => parse_grid_template(value).is_ok(),
        "grid" => parse_grid(value).is_ok(),
        "grid-auto-columns" | "grid-auto-rows" => parse_auto_tracks(value).is_ok(),
        "grid-auto-flow" => parse_grid_auto_flow(value).is_ok(),
        "grid-column-start" | "grid-column-end" | "grid-row-start" | "grid-row-end" => {
            parse_grid_line(value).is_ok()
        }
        "grid-column" | "grid-row" => parse_grid_line_pair(property, value).is_ok(),
        "grid-area" => parse_grid_area(value).is_ok(),
        "gap" | "grid-gap" => parse_gap(value).is_ok(),
        "row-gap" | "grid-row-gap" | "column-gap" | "grid-column-gap" => {
            parse_gap_longhand(value).is_ok()
        }
        "justify-content" | "align-content" | "place-content" => match property {
            "place-content" => parse_place_content(value).is_ok(),
            _ => parse_content_alignment(value, property).is_ok(),
        },
        "justify-items" | "align-items" | "justify-self" | "align-self" | "place-items"
        | "place-self" => match property {
            "place-items" => parse_place_items(value).is_ok(),
            "place-self" => parse_place_self(value).is_ok(),
            "justify-items" => parse_justify_items(value).is_ok(),
            "align-items" => parse_align_items(value).is_ok(),
            "justify-self" => parse_justify_self(value).is_ok(),
            _ => parse_align_self(value).is_ok(),
        },
        _ => return None,
    };
    Some(ok)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert a value parses and round-trips through `to_css`.
    fn rt<T: PartialEq + std::fmt::Debug>(
        parse: impl Fn(&str) -> GridResult<T>,
        to_css: impl Fn(&T) -> String,
        value: &str,
    ) {
        let parsed = parse(value).unwrap_or_else(|e| panic!("{value:?} should parse: {e}"));
        let css = to_css(&parsed);
        let reparsed =
            parse(&css).unwrap_or_else(|e| panic!("{css:?} (from {value:?}) should re-parse: {e}"));
        assert_eq!(parsed, reparsed, "round-trip mismatch for {value:?}");
    }

    fn line(v: &str) -> GridResult<GridLine> {
        parse_grid_line(v)
    }

    fn line_css(v: &GridLine) -> String {
        v.to_css()
    }

    // --------------------------------------------------------------- <grid-line>

    #[test]
    fn grid_line_accepts_the_spec_grammar() {
        for v in [
            "auto",
            "1",
            "-1",
            "2",
            "header",
            "2 header",
            "header 2",
            "span 2",
            "span header",
            "span 2 header",
            "span header 2",
            "2 span 3",
            "header span 2",
        ] {
            rt(line, line_css, v);
        }
    }

    #[test]
    fn grid_line_typed_shapes() {
        assert_eq!(line("auto").unwrap(), GridLine::Auto);
        assert_eq!(line("2").unwrap(), GridLine::Line(2));
        assert_eq!(line("-2").unwrap(), GridLine::Line(-2));
        assert_eq!(line("header").unwrap(), GridLine::Named("header".into()));
        assert_eq!(
            line("2 header").unwrap(),
            GridLine::LineNamed(2, "header".into())
        );
        assert_eq!(line("span 2").unwrap(), GridLine::Span(2));
        assert_eq!(
            line("span header").unwrap(),
            GridLine::SpanNamed(1, "header".into())
        );
        assert_eq!(
            line("span 2 header").unwrap(),
            GridLine::SpanNamed(2, "header".into())
        );
        assert_eq!(line("2 span 3").unwrap(), GridLine::LineSpan(2, 3));
        assert_eq!(
            line("header span 2").unwrap(),
            GridLine::SpanNamed(2, "header".into())
        );
    }

    #[test]
    fn grid_line_rejects_invalid_values() {
        for v in [
            "",
            "   ",
            "0",
            "span",
            "auto span 2",
            "1 2",
            "1 header 2",
            "1px",
            "1fr",
            "inherit",
            "initial",
            "unset",
            "revert",
            "span span",
            "span 2 3",
            "2 span 3 header",
            "1 / 2",
        ] {
            assert!(line(v).is_err(), "{v:?} should be rejected");
        }
    }

    #[test]
    fn grid_line_accessors() {
        assert!(GridLine::Auto.is_auto());
        assert_eq!(GridLine::Line(3).line(), Some(3));
        assert_eq!(GridLine::LineSpan(3, 2).span(), Some(2));
        assert_eq!(GridLine::SpanNamed(2, "a".into()).name(), Some("a"));
        assert_eq!(GridLine::Named("a".into()).line(), None);
        assert_eq!(GridLine::Line(3).span(), None);
    }

    // --------------------------------------------------- grid-column / grid-row

    #[test]
    fn grid_line_pair_parses_and_round_trips() {
        let p = |v: &str| parse_grid_line_pair("grid-column", v);
        let c = |p: &GridLinePair| p.to_css();
        for v in [
            "1",
            "-1",
            "auto",
            "header",
            "1 / 2",
            "header / footer",
            "span 2 / 3",
            "1 / span 2",
            "2 span 3 / 4",
        ] {
            rt(p, c, v);
        }
    }

    #[test]
    fn grid_line_pair_omitted_end_rule() {
        // A bare <custom-ident> end copies the start; anything else is auto.
        let p = parse_grid_line_pair("grid-row", "header").unwrap();
        assert_eq!(p.start, GridLine::Named("header".into()));
        assert_eq!(p.end, GridLine::Named("header".into()));
        let p = parse_grid_line_pair("grid-row", "2").unwrap();
        assert_eq!(p.start, GridLine::Line(2));
        assert_eq!(p.end, GridLine::Auto);
        let p = parse_grid_line_pair("grid-row", "span 2").unwrap();
        assert_eq!(p.end, GridLine::Auto);
    }

    #[test]
    fn grid_line_pair_rejects_invalid_values() {
        for v in ["", "1 / 2 / 3", "1 /", "/ 2", "1 / 2 /", "0", "10px"] {
            assert!(
                parse_grid_line_pair("grid-column", v).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    // ----------------------------------------------------------------- grid-area

    #[test]
    fn grid_area_parses_and_round_trips() {
        for v in [
            "1",
            "auto",
            "header",
            "span 2",
            "1 / 2",
            "1 / 2 / 3",
            "1 / 2 / 3 / 4",
            "1 / span 2 / 3",
            "header / footer",
            "2 header / 4 footer / 6",
        ] {
            let a = parse_grid_area(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_grid_area(&a.to_css()).unwrap(), a, "{v:?}");
        }
    }

    #[test]
    fn grid_area_omitted_slots_follow_the_spec_rule() {
        // A single <custom-ident> fills all four slots (css-grid-1 §8.4).
        let a = parse_grid_area("header").unwrap();
        assert_eq!(
            a,
            GridArea {
                row_start: GridLine::Named("header".into()),
                column_start: GridLine::Named("header".into()),
                row_end: GridLine::Named("header".into()),
                column_end: GridLine::Named("header".into()),
            }
        );
        // A definite line leaves the rest auto.
        let a = parse_grid_area("1").unwrap();
        assert_eq!(a.row_start, GridLine::Line(1));
        assert_eq!(a.column_start, GridLine::Auto);
        assert_eq!(a.row_end, GridLine::Auto);
        assert_eq!(a.column_end, GridLine::Auto);
        // Two slots: row-end copies row-start, column-end copies column-start.
        let a = parse_grid_area("header / footer").unwrap();
        assert_eq!(a.row_end, GridLine::Named("header".into()));
        assert_eq!(a.column_end, GridLine::Named("footer".into()));
        let a = parse_grid_area("1 / 2").unwrap();
        assert_eq!(a.row_end, GridLine::Auto);
        assert_eq!(a.column_end, GridLine::Auto);
        // Three slots: only column-end is derived.
        let a = parse_grid_area("1 / span 2 / 3").unwrap();
        assert_eq!(a.row_start, GridLine::Line(1));
        assert_eq!(a.column_start, GridLine::Span(2));
        assert_eq!(a.row_end, GridLine::Line(3));
        assert_eq!(a.column_end, GridLine::Auto);
    }

    #[test]
    fn grid_area_rejects_invalid_values() {
        for v in [
            "",
            "1 / 2 / 3 / 4 / 5",
            "1 / / 3",
            "1 /",
            "/ 1",
            "0 / 1",
            "10px / 2",
        ] {
            assert!(parse_grid_area(v).is_err(), "{v:?} should be rejected");
        }
    }

    // -------------------------------------------------------------- <track-size>

    #[test]
    fn track_size_parses_and_round_trips() {
        for v in [
            "auto",
            "min-content",
            "max-content",
            "0",
            "10px",
            "1.5em",
            "10%",
            "1fr",
            "0.5fr",
            "calc(100% - 10px)",
            "fit-content(20%)",
            "fit-content(300px)",
            "minmax(0, 1fr)",
            "minmax(min-content, max-content)",
            "minmax(10px, 1fr)",
            "minmax(auto, 30%)",
        ] {
            rt(parse_track_size, |t: &TrackSize| t.to_css(), v);
        }
    }

    #[test]
    fn track_size_typed_shapes() {
        assert_eq!(parse_track_size("auto").unwrap(), TrackSize::Auto);
        assert_eq!(
            parse_track_size("min-content").unwrap(),
            TrackSize::MinContent
        );
        assert_eq!(
            parse_track_size("10px").unwrap(),
            TrackSize::Length(10.0, LengthUnit::Px)
        );
        assert_eq!(
            parse_track_size("10%").unwrap(),
            TrackSize::Percentage(10.0)
        );
        assert_eq!(parse_track_size("2fr").unwrap(), TrackSize::Fraction(2.0));
        assert_eq!(
            parse_track_size("fit-content(20%)").unwrap(),
            TrackSize::FitContent(GridLength::Percentage(20.0))
        );
        assert_eq!(
            parse_track_size("minmax(0, 1fr)").unwrap(),
            TrackSize::MinMax(
                Box::new(TrackSize::Length(0.0, LengthUnit::Px)),
                Box::new(TrackSize::Fraction(1.0))
            )
        );
        // Units are ASCII case-insensitive on parse, lowercase on output.
        assert_eq!(
            parse_track_size("10PX").unwrap(),
            TrackSize::Length(10.0, LengthUnit::Px)
        );
    }

    #[test]
    fn track_size_rejects_invalid_values() {
        for v in [
            "",
            "10",
            "1frx",
            "-1fr",
            "minmax(1fr, 2fr)",
            "minmax(0)",
            "minmax(0, 1fr, 2fr)",
            "minmax()",
            "fit-content()",
            "fit-content(10)",
            "repeat(2, 1fr)",
            "none",
            "inherit",
        ] {
            assert!(parse_track_size(v).is_err(), "{v:?} should be rejected");
        }
    }

    // -------------------------------------------------------------- <track-list>

    #[test]
    fn track_list_parses_and_round_trips() {
        for v in [
            "1fr",
            "1fr 1fr",
            "[a] 1fr [b]",
            "[a b] 1fr",
            "repeat(2, 1fr)",
            "repeat(3, [col] 1fr)",
            "repeat(auto-fill, 100px)",
            "repeat(auto-fit, minmax(100px, 1fr))",
            "10px 20% auto min-content",
            "[a] 1fr [b] 2fr [c]",
        ] {
            rt(
                |v| parse_track_list(v, true),
                |tl: &TrackList| tl.to_css(),
                v,
            );
        }
    }

    #[test]
    fn track_list_expands_definite_repeats() {
        let tl = parse_track_list("repeat(2, 1fr) 10px", true).unwrap();
        assert_eq!(
            tl.tracks(),
            vec![
                TrackSize::Fraction(1.0),
                TrackSize::Fraction(1.0),
                TrackSize::Length(10.0, LengthUnit::Px),
            ]
        );
        // An auto-repeat contributes no tracks — its count is space-dependent.
        let tl = parse_track_list("repeat(auto-fill, 1fr) 10px", true).unwrap();
        assert_eq!(tl.tracks(), vec![TrackSize::Length(10.0, LengthUnit::Px)]);
        assert!(tl.has_auto_repeat());
        assert!(!parse_track_list("1fr", true).unwrap().has_auto_repeat());
        // Named lines: one group per grid line, tracks + 1 entries.
        let tl = parse_track_list("[a] 1fr [b c] 2fr", true).unwrap();
        assert_eq!(
            tl.line_names(),
            vec![
                vec!["a".to_string()],
                vec!["b".to_string(), "c".to_string()],
                vec![],
            ]
        );
        let tl = parse_track_list("repeat(2, [a] 1fr)", true).unwrap();
        assert_eq!(
            tl.line_names(),
            vec![vec!["a".to_string()], vec!["a".to_string()], vec![]]
        );
    }

    #[test]
    fn track_list_rejects_invalid_values() {
        for v in [
            "",
            "[a]",
            "[]",
            "[a] 1fr [",
            "repeat(2, 1fr, 2fr)",
            "repeat(0, 1fr)",
            "repeat(-1, 1fr)",
            "repeat(2, [a])",
            "repeat(2, repeat(2, 1fr))",
            "repeat(auto-fill, 1fr) repeat(auto-fit, 1fr)",
            "repeat(2)",
            "1fr 10",
            "masonry",
        ] {
            assert!(
                parse_track_list(v, true).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    #[test]
    fn auto_track_list_rejects_repeat() {
        assert!(parse_auto_tracks("1fr 10px").is_ok());
        assert!(parse_auto_tracks("repeat(2, 1fr)").is_err());
        assert!(parse_auto_tracks("").is_err());
    }

    // ------------------------------------------------------- grid-template-areas

    #[test]
    fn template_areas_parses_and_round_trips() {
        for v in [
            "none",
            "\"a b\"",
            "\"a b\" \"c d\"",
            "\"a . b\"",
            "\"a\" \"a\"",
            "\"a b c\" \"d e f\"",
        ] {
            let a = parse_grid_template_areas(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_grid_template_areas(&a.to_css()).unwrap(), a, "{v:?}");
        }
        assert_eq!(
            parse_grid_template_areas("none").unwrap(),
            GridTemplateAreas::none()
        );
        assert!(parse_grid_template_areas("none").unwrap().is_none());
    }

    #[test]
    fn template_areas_typed_shape() {
        let a = parse_grid_template_areas("\"a . b\"").unwrap();
        assert_eq!(a.rows, vec![vec![Some("a".into()), None, Some("b".into())]]);
        assert_eq!(a.area_names(), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(a.area_rect("a"), Some((0, 1, 0, 1)));
        assert_eq!(a.area_rect("b"), Some((0, 1, 2, 3)));
        assert_eq!(a.area_rect("zzz"), None);
        // The row strings layout consumes keep `.` for null cells.
        assert_eq!(a.to_row_strings(), vec!["a . b".to_string()]);
        let a = parse_grid_template_areas("\"a a\" \"a a\"").unwrap();
        assert_eq!(a.area_rect("a"), Some((0, 2, 0, 2)));
    }

    #[test]
    fn template_areas_rejects_invalid_values() {
        for v in [
            "",
            "a b",
            "\"a\" \"b c\"",
            "\"a a\" \"a\"",
            "\"a\" 1fr",
            "1fr",
            "inherit",
        ] {
            assert!(
                parse_grid_template_areas(v).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    #[test]
    fn template_areas_rejects_non_rectangular_areas() {
        // `a` occupies an L shape, not a rectangle.
        assert!(parse_grid_template_areas("\"a a\" \"a .\"").is_err());
        assert!(parse_grid_template_areas("\"a b a\" \"c c c\"").is_err());
    }

    // ------------------------------------------------- grid-template-rows / -columns

    #[test]
    fn template_axis_parses_and_round_trips() {
        for v in [
            "none",
            "subgrid",
            "1fr",
            "1fr 1fr",
            "[a] 1fr [b]",
            "repeat(2, 1fr)",
            "repeat(auto-fill, minmax(100px, 1fr))",
            "10px 20% auto min-content max-content",
        ] {
            rt(
                parse_grid_template_axis,
                |a: &GridTemplateAxis| a.to_css(),
                v,
            );
        }
    }

    #[test]
    fn template_axis_typed_shapes_and_tracks() {
        assert_eq!(
            parse_grid_template_axis("none").unwrap(),
            GridTemplateAxis::None
        );
        assert_eq!(
            parse_grid_template_axis("subgrid").unwrap(),
            GridTemplateAxis::Subgrid
        );
        assert_eq!(
            parse_grid_template_axis("1fr").unwrap().tracks(),
            vec![TrackSize::Fraction(1.0)]
        );
        // `none` and `subgrid` contribute no tracks to layout.
        assert!(GridTemplateAxis::None.tracks().is_empty());
        assert!(GridTemplateAxis::Subgrid.tracks().is_empty());
    }

    #[test]
    fn template_axis_rejects_invalid_values() {
        for v in ["", "masonry", "10", "1fr 10", "[a]", "inherit"] {
            assert!(
                parse_grid_template_axis(v).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    // --------------------------------------------------------------- grid-template

    #[test]
    fn grid_template_parses_and_round_trips() {
        for v in [
            "none",
            "1fr / auto",
            "1fr 1fr / [a] 100px",
            "\"a b\" 1fr / auto",
            "\"a\" \"b\"",
            "\"a b\" \"c d\" / 1fr 1fr",
            "[a] \"a b\" 1fr / auto",
            "\"a b\" 1fr [c] / auto",
        ] {
            let t = parse_grid_template(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_grid_template(&t.to_css()).unwrap(), t, "{v:?}");
        }
    }

    #[test]
    fn grid_template_typed_shapes() {
        let t = parse_grid_template("1fr / auto").unwrap();
        assert_eq!(
            t.rows,
            GridTemplateAxis::Tracks(parse_track_list("1fr", true).unwrap())
        );
        assert!(t.areas.is_none());
        assert_eq!(parse_grid_template("none").unwrap(), GridTemplate::none());
        // The areas form also yields a rows track list (one track per row).
        let t = parse_grid_template("\"a b\" 1fr / auto").unwrap();
        assert_eq!(t.rows.tracks(), vec![TrackSize::Fraction(1.0)]);
        assert_eq!(t.areas.to_row_strings(), vec!["a b".to_string()]);
        assert_eq!(t.area_rows.len(), 1);
        assert_eq!(t.area_rows[0].track, TrackSize::Fraction(1.0));
        assert_eq!(t.area_rows[0].leading_names, Vec::<String>::new());
        // An omitted row size is `auto` and is not re-emitted.
        let t = parse_grid_template("\"a\" \"b\"").unwrap();
        assert_eq!(t.rows.tracks(), vec![TrackSize::Auto, TrackSize::Auto]);
        assert_eq!(t.to_css(), "\"a\" \"b\"");
    }

    #[test]
    fn grid_template_rejects_invalid_values() {
        for v in [
            "auto",
            "",
            "1fr",
            "1fr / auto / auto",
            "1fr /",
            "/ auto",
            "\"a\" 1fr / auto / auto",
            "\"a\" / 10",
            "1fr / masonry",
            "inherit",
        ] {
            assert!(parse_grid_template(v).is_err(), "{v:?} should be rejected");
        }
    }

    // ----------------------------------------------------------------------- grid

    #[test]
    fn grid_shorthand_forms() {
        // Form 1: a plain grid-template.
        let g = parse_grid("none").unwrap();
        assert_eq!(g.template, GridTemplate::none());
        assert_eq!(g.auto_flow, GridAutoFlow::Row);
        assert!(g.auto_rows.is_empty());
        assert!(g.auto_columns.is_empty());

        let g = parse_grid("1fr / auto").unwrap();
        assert_eq!(g.template.rows.tracks(), vec![TrackSize::Fraction(1.0)]);
        assert_eq!(g.template.columns.tracks(), vec![TrackSize::Auto]);

        // Form 2: <grid-template-rows> / [auto-flow && dense?] <grid-auto-columns>?
        let g = parse_grid("100px / auto-flow 1fr").unwrap();
        assert_eq!(
            g.template.rows.tracks(),
            vec![TrackSize::Length(100.0, LengthUnit::Px)]
        );
        assert_eq!(g.auto_flow, GridAutoFlow::Row);
        assert_eq!(g.auto_columns.tracks(), vec![TrackSize::Fraction(1.0)]);
        assert!(g.auto_rows.is_empty());

        let g = parse_grid("100px / auto-flow dense 1fr").unwrap();
        assert_eq!(g.auto_flow, GridAutoFlow::RowDense);
        assert_eq!(g.auto_columns.tracks(), vec![TrackSize::Fraction(1.0)]);

        // The auto-columns part is optional.
        let g = parse_grid("1fr / auto-flow").unwrap();
        assert!(g.auto_columns.is_empty());
        assert_eq!(g.auto_flow, GridAutoFlow::Row);

        // Form 3: [auto-flow && dense?] <grid-auto-rows>? / <grid-template-columns>
        let g = parse_grid("auto-flow / 1fr").unwrap();
        assert_eq!(g.auto_flow, GridAutoFlow::Row);
        assert!(g.auto_rows.is_empty());
        assert_eq!(g.template.columns.tracks(), vec![TrackSize::Fraction(1.0)]);

        let g = parse_grid("auto-flow dense 1fr / auto").unwrap();
        assert_eq!(g.auto_flow, GridAutoFlow::RowDense);
        assert_eq!(g.auto_rows.tracks(), vec![TrackSize::Fraction(1.0)]);
        assert_eq!(g.template.columns.tracks(), vec![TrackSize::Auto]);

        // The areas form is reachable through the shorthand too.
        let g = parse_grid("\"a b\" 1fr / auto").unwrap();
        assert_eq!(g.template.areas.to_row_strings(), vec!["a b".to_string()]);
    }

    #[test]
    fn grid_shorthand_rejects_invalid_values() {
        for v in ["", "auto", "auto-flow", "1fr / auto-flow / auto", "10px"] {
            assert!(parse_grid(v).is_err(), "{v:?} should be rejected");
        }
    }

    // ------------------------------------------------------------- grid-auto-flow

    #[test]
    fn auto_flow_parses_and_round_trips() {
        for v in ["row", "column", "dense", "row dense", "column dense"] {
            let f = parse_grid_auto_flow(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_grid_auto_flow(&f.to_css()).unwrap(), f, "{v:?}");
        }
    }

    #[test]
    fn auto_flow_typed_shapes() {
        assert_eq!(parse_grid_auto_flow("row").unwrap(), GridAutoFlow::Row);
        assert_eq!(
            parse_grid_auto_flow("column").unwrap(),
            GridAutoFlow::Column
        );
        // `dense` alone means `row dense` (css-grid-1 §7.1).
        assert_eq!(
            parse_grid_auto_flow("dense").unwrap(),
            GridAutoFlow::RowDense
        );
        assert_eq!(
            parse_grid_auto_flow("row dense").unwrap(),
            GridAutoFlow::RowDense
        );
        assert_eq!(
            parse_grid_auto_flow("column dense").unwrap(),
            GridAutoFlow::ColumnDense
        );
        // Keyword order does not matter (`auto-flow && dense?`).
        assert_eq!(
            parse_grid_auto_flow("dense column").unwrap(),
            GridAutoFlow::ColumnDense
        );
        assert_eq!(GridAutoFlow::default(), GridAutoFlow::Row);
    }

    #[test]
    fn auto_flow_rejects_invalid_values() {
        for v in [
            "",
            "10px",
            "row column",
            "dense dense",
            "row dense dense",
            "auto",
            "inherit",
        ] {
            assert!(parse_grid_auto_flow(v).is_err(), "{v:?} should be rejected");
        }
    }

    // ----------------------------------------------------------------------- gap

    #[test]
    fn gap_parses_and_round_trips() {
        for v in ["normal", "10px", "10%", "10px 20%", "calc(1px + 2px)"] {
            let g = parse_gap(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_gap(&g.to_css()).unwrap(), g, "{v:?}");
        }
    }

    #[test]
    fn gap_typed_shapes() {
        assert_eq!(
            parse_gap("normal").unwrap(),
            Gap {
                row: GapValue::Normal,
                column: GapValue::Normal
            }
        );
        let g = parse_gap("10px").unwrap();
        assert_eq!(g.row, g.column);
        assert_eq!(
            g.row,
            GapValue::LengthPercentage(GridLength::Length(10.0, LengthUnit::Px))
        );
        // One value sets both gutters; two set row then column.
        let g = parse_gap("10px 20%").unwrap();
        assert_eq!(
            g.row,
            GapValue::LengthPercentage(GridLength::Length(10.0, LengthUnit::Px))
        );
        assert_eq!(
            g.column,
            GapValue::LengthPercentage(GridLength::Percentage(20.0))
        );
        assert_eq!(g.to_css(), "10px 20%");
        assert_eq!(parse_gap("10px").unwrap().to_css(), "10px");
        assert_eq!(parse_gap("normal").unwrap().to_css(), "normal");
    }

    #[test]
    fn gap_rejects_invalid_values() {
        for v in ["", "10", "10px 20px 30px", "normal 10px", "1fr", "inherit"] {
            assert!(parse_gap(v).is_err(), "{v:?} should be rejected");
        }
    }

    #[test]
    fn gap_longhand_parses_and_round_trips() {
        for v in ["normal", "10px", "10%", "0", "calc(100% - 5px)"] {
            let g = parse_gap_longhand(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_gap_longhand(&g.to_css()).unwrap(), g, "{v:?}");
        }
        assert_eq!(parse_gap_longhand("normal").unwrap(), GapValue::Normal);
        // A bare number is not a length.
        for v in ["", "10", "1fr", "inherit"] {
            assert!(parse_gap_longhand(v).is_err(), "{v:?} should be rejected");
        }
    }

    // ---------------------------------------------------------- box alignment

    #[test]
    fn content_alignment_parses_and_round_trips() {
        for v in [
            "normal",
            "center",
            "start",
            "end",
            "flex-start",
            "flex-end",
            "space-between",
            "space-around",
            "space-evenly",
            "stretch",
            "left",
            "right",
            "baseline",
            "first baseline",
            "last baseline",
            "safe center",
            "unsafe center",
            "safe start",
        ] {
            let a = parse_align_content(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_align_content(&a.to_css()).unwrap(), a, "{v:?}");
            let j = parse_justify_content(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_justify_content(&j.to_css()).unwrap(), j, "{v:?}");
        }
    }

    #[test]
    fn content_alignment_typed_shapes() {
        let a = parse_align_content("safe center").unwrap();
        assert_eq!(a.overflow, Some(Overflow::Safe));
        assert_eq!(a.position, ContentPosition::Center);
        assert_eq!(a.to_css(), "safe center");
        let a = parse_align_content("unsafe end").unwrap();
        assert_eq!(a.overflow, Some(Overflow::Unsafe));
        assert_eq!(a.to_css(), "unsafe end");
        let a = parse_align_content("first baseline").unwrap();
        assert_eq!(
            a.position,
            ContentPosition::Baseline {
                first: true,
                last: false
            }
        );
        assert_eq!(a.to_css(), "first baseline");
        assert_eq!(a.overflow, None);
        assert_eq!(
            parse_align_content("last baseline").unwrap().position,
            ContentPosition::Baseline {
                first: false,
                last: true
            }
        );
        // The initial value is `normal`.
        assert_eq!(
            ContentAlignment::default().position,
            ContentPosition::Normal
        );
        assert_eq!(ContentAlignment::default().to_css(), "normal");
    }

    #[test]
    fn content_alignment_rejects_invalid_values() {
        for v in [
            "",
            "10px",
            "legacy",
            "safe legacy",
            // The overflow modifier only prefixes <content-position>.
            "safe space-between",
            "safe baseline",
            "safe stretch",
            "safe",
            "center center",
            "inherit",
        ] {
            assert!(parse_align_content(v).is_err(), "{v:?} should be rejected");
            assert!(
                parse_justify_content(v).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    #[test]
    fn items_alignment_parses_and_round_trips() {
        for v in [
            "normal",
            "stretch",
            "center",
            "start",
            "end",
            "flex-start",
            "flex-end",
            "self-start",
            "self-end",
            "baseline",
            "first baseline",
            "last baseline",
            "safe center",
            "unsafe center",
        ] {
            let a = parse_align_items(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_align_items(&a.to_css()).unwrap(), a, "{v:?}");
        }
        // `left` / `right` / `legacy` are justify-items only.
        for v in ["left", "right", "legacy"] {
            let j = parse_justify_items(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_justify_items(&j.to_css()).unwrap(), j, "{v:?}");
        }
    }

    #[test]
    fn items_alignment_typed_shapes() {
        assert_eq!(
            parse_justify_items("legacy").unwrap(),
            SelfAlignment {
                overflow: None,
                position: SelfPosition::Legacy
            }
        );
        assert_eq!(
            parse_justify_items("safe center").unwrap().overflow,
            Some(Overflow::Safe)
        );
        assert_eq!(
            parse_justify_items("left").unwrap().position,
            SelfPosition::Left
        );
        assert_eq!(
            parse_justify_items("right").unwrap().position,
            SelfPosition::Right
        );
        assert_eq!(
            parse_align_items("first baseline").unwrap().position,
            SelfPosition::Baseline {
                first: true,
                last: false
            }
        );
        assert_eq!(
            parse_align_items("self-start").unwrap().position,
            SelfPosition::SelfStart
        );
        // The initial value of both properties is `normal`.
        assert_eq!(SelfAlignment::default().position, SelfPosition::Normal);
        assert_eq!(SelfAlignment::default().to_css(), "normal");
    }

    #[test]
    fn items_alignment_rejects_invalid_values() {
        for v in [
            "",
            "10px",
            "auto",
            "anchor-center",
            "safe legacy",
            "safe stretch",
            "safe baseline",
            "inherit",
        ] {
            assert!(
                parse_align_items(v).is_err(),
                "align-items {v:?} should be rejected"
            );
        }
        for v in [
            "",
            "10px",
            "auto",
            "anchor-center",
            "safe legacy",
            "legacy center",
            "inherit",
        ] {
            assert!(
                parse_justify_items(v).is_err(),
                "justify-items {v:?} should be rejected"
            );
        }
    }

    #[test]
    fn self_alignment_parses_and_round_trips() {
        for v in [
            "auto",
            "normal",
            "stretch",
            "center",
            "start",
            "end",
            "flex-start",
            "flex-end",
            "self-start",
            "self-end",
            "baseline",
            "first baseline",
            "last baseline",
            "anchor-center",
            "safe center",
            "unsafe center",
        ] {
            let a = parse_align_self(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_align_self(&a.to_css()).unwrap(), a, "{v:?}");
        }
        // `left` / `right` are justify-self only.
        for v in ["left", "right"] {
            let j = parse_justify_self(v).unwrap_or_else(|e| panic!("{v:?}: {e}"));
            assert_eq!(parse_justify_self(&j.to_css()).unwrap(), j, "{v:?}");
        }
    }

    #[test]
    fn self_alignment_typed_shapes() {
        assert_eq!(
            parse_align_self("auto").unwrap().position,
            SelfPosition::Auto
        );
        assert_eq!(
            parse_align_self("anchor-center").unwrap().position,
            SelfPosition::AnchorCenter
        );
        assert_eq!(
            parse_justify_self("left").unwrap().position,
            SelfPosition::Left
        );
        assert_eq!(
            parse_justify_self("safe center").unwrap().overflow,
            Some(Overflow::Safe)
        );
        assert_eq!(
            parse_align_self("stretch").unwrap().position,
            SelfPosition::Stretch
        );
    }

    #[test]
    fn self_alignment_rejects_invalid_values() {
        for v in [
            "",
            "10px",
            "legacy",
            "safe legacy",
            "safe stretch",
            "inherit",
        ] {
            assert!(
                parse_align_self(v).is_err(),
                "align-self {v:?} should be rejected"
            );
            assert!(
                parse_justify_self(v).is_err(),
                "justify-self {v:?} should be rejected"
            );
        }
    }

    #[test]
    fn place_shorthands_parse_and_round_trip() {
        let content = |v: &str| parse_place_content(v);
        let content_css = |(a, j): &(ContentAlignment, ContentAlignment)| {
            if a == j {
                a.to_css()
            } else {
                format!("{} {}", a.to_css(), j.to_css())
            }
        };
        for v in [
            "center",
            "normal",
            "space-between",
            "safe center",
            "center start",
            "safe center start",
            "first baseline last baseline",
        ] {
            rt(content, content_css, v);
        }
        let items = |v: &str| parse_place_items(v);
        let items_css = |(a, j): &(SelfAlignment, SelfAlignment)| {
            if a == j {
                a.to_css()
            } else {
                format!("{} {}", a.to_css(), j.to_css())
            }
        };
        for v in [
            "center",
            "normal",
            "stretch",
            "safe center",
            "center start",
            "center legacy",
            "first baseline last baseline",
        ] {
            rt(items, items_css, v);
        }
        let self_ = |v: &str| parse_place_self(v);
        let self_css = |(a, j): &(SelfAlignment, SelfAlignment)| {
            if a == j {
                a.to_css()
            } else {
                format!("{} {}", a.to_css(), j.to_css())
            }
        };
        for v in [
            "auto",
            "center",
            "stretch",
            "safe center",
            "center start",
            "center left",
            "anchor-center center",
        ] {
            rt(self_, self_css, v);
        }
    }

    #[test]
    fn place_shorthands_omitted_second_value_copies_the_first() {
        let (a, j) = parse_place_content("safe center").unwrap();
        assert_eq!(a, j);
        assert_eq!(a.to_css(), "safe center");
        let (a, j) = parse_place_items("center").unwrap();
        assert_eq!(a, j);
        let (a, j) = parse_place_self("auto").unwrap();
        assert_eq!(a, j);
        // Two values: align first, justify second.
        let (a, j) = parse_place_items("center start").unwrap();
        assert_eq!(a.position, SelfPosition::Center);
        assert_eq!(j.position, SelfPosition::Start);
        // `legacy` is legal in the justify slot but not the align slot.
        let (a, j) = parse_place_items("center legacy").unwrap();
        assert_eq!(a.position, SelfPosition::Center);
        assert_eq!(j.position, SelfPosition::Legacy);
    }

    #[test]
    fn place_shorthands_reject_invalid_values() {
        for v in [
            "",
            "10px",
            "legacy",
            "safe legacy",
            "legacy center",
            "center 10px",
            "center start end",
            "inherit",
        ] {
            assert!(
                parse_place_content(v).is_err(),
                "place-content {v:?} should be rejected"
            );
            assert!(
                parse_place_items(v).is_err(),
                "place-items {v:?} should be rejected"
            );
            assert!(
                parse_place_self(v).is_err(),
                "place-self {v:?} should be rejected"
            );
        }
    }

    // ------------------------------------------------------- GridStyle container

    #[test]
    fn grid_style_applies_every_container_property() {
        let mut s = GridStyle::new();
        s.set("grid-template-columns", "repeat(2, 1fr)").unwrap();
        s.set("grid-template-rows", "[a] 100px").unwrap();
        s.set("grid-template-areas", "\"a b\"").unwrap();
        s.set("grid-auto-columns", "minmax(100px, 1fr)").unwrap();
        s.set("grid-auto-rows", "10px").unwrap();
        s.set("grid-auto-flow", "column dense").unwrap();
        s.set("gap", "10px 20%").unwrap();
        s.set("justify-content", "safe center").unwrap();
        s.set("align-content", "space-between").unwrap();
        s.set("justify-items", "legacy").unwrap();
        s.set("align-items", "stretch").unwrap();
        assert_eq!(
            s.template_columns.tracks(),
            vec![TrackSize::Fraction(1.0), TrackSize::Fraction(1.0)]
        );
        assert_eq!(
            s.template_rows.tracks(),
            vec![TrackSize::Length(100.0, LengthUnit::Px)]
        );
        assert_eq!(s.template_areas.to_row_strings(), vec!["a b".to_string()]);
        assert_eq!(s.auto_flow, GridAutoFlow::ColumnDense);
        assert_eq!(s.auto_columns.tracks().len(), 1);
        assert_eq!(s.row_gap.to_css(), "10px");
        assert_eq!(s.column_gap.to_css(), "20%");
        assert_eq!(s.justify_content.to_css(), "safe center");
        assert_eq!(s.align_content.to_css(), "space-between");
        assert_eq!(s.justify_items.position, SelfPosition::Legacy);
        assert_eq!(s.align_items.position, SelfPosition::Stretch);
    }

    #[test]
    fn grid_style_accepts_the_shorthands_and_aliases() {
        let mut s = GridStyle::new();
        s.set("grid-template", "\"a b\" 1fr / auto").unwrap();
        assert_eq!(s.template_areas.to_row_strings(), vec!["a b".to_string()]);
        assert_eq!(s.template_columns.tracks(), vec![TrackSize::Auto]);
        assert_eq!(s.template_rows.tracks(), vec![TrackSize::Fraction(1.0)]);

        let mut s = GridStyle::new();
        s.set("grid", "auto-flow dense 1fr / auto").unwrap();
        assert_eq!(s.auto_flow, GridAutoFlow::RowDense);
        assert_eq!(s.auto_rows.tracks(), vec![TrackSize::Fraction(1.0)]);

        // The legacy `grid-gap` aliases still resolve.
        let mut s = GridStyle::new();
        s.set("grid-gap", "5px").unwrap();
        s.set("grid-row-gap", "1px").unwrap();
        s.set("grid-column-gap", "2px").unwrap();
        assert_eq!(s.row_gap.to_css(), "1px");
        assert_eq!(s.column_gap.to_css(), "2px");
    }

    #[test]
    fn grid_style_rejects_unknown_and_item_level_properties() {
        let mut s = GridStyle::new();
        assert!(s.set("color", "red").is_err());
        assert!(s.set("grid-column", "1 / 2").is_err());
        assert!(s.set("grid-area", "1").is_err());
        assert!(s.set("grid-template-columns", "masonry").is_err());
        assert!(s.set("grid-auto-flow", "10px").is_err());
        // A rejected declaration leaves the previous value untouched.
        s.set("grid-auto-flow", "column").unwrap();
        assert!(s.set("grid-auto-flow", "10px").is_err());
        assert_eq!(s.auto_flow, GridAutoFlow::Column);
    }

    #[test]
    fn grid_style_defaults_are_the_css_initial_values() {
        let s = GridStyle::new();
        assert_eq!(s.template_columns, GridTemplateAxis::None);
        assert_eq!(s.template_rows, GridTemplateAxis::None);
        assert!(s.template_areas.is_none());
        assert!(s.auto_columns.is_empty());
        assert!(s.auto_rows.is_empty());
        assert_eq!(s.auto_flow, GridAutoFlow::Row);
        assert_eq!(s.row_gap, GapValue::Normal);
        assert_eq!(s.column_gap, GapValue::Normal);
        assert_eq!(s.justify_content.to_css(), "normal");
        assert_eq!(s.align_content.to_css(), "normal");
        assert_eq!(s.justify_items.to_css(), "normal");
        assert_eq!(s.align_items.to_css(), "normal");
    }

    // --------------------------------------------------------- property dispatch

    /// The Chrome 131 `CSS.supports` answers for every grid / alignment
    /// property, transcribed from `chrome_parity.rs`. Routing
    /// `value_matches_property` through this table must not move any of them.
    const PARITY: &[(&str, &str, bool)] = &[
        // grid-template-columns / -rows
        ("grid-template-columns", "none", true),
        ("grid-template-columns", "1fr 1fr", true),
        ("grid-template-columns", "repeat(2, 1fr)", true),
        ("grid-template-columns", "subgrid", true),
        ("grid-template-columns", "masonry", false),
        ("grid-template-columns", "[line] 1fr", true),
        ("grid-template-columns", "minmax(0, 1fr)", true),
        ("grid-template-columns", "1fr", true),
        ("grid-template-columns", "10px", true),
        ("grid-template-columns", "auto", true),
        ("grid-template-rows", "none", true),
        ("grid-template-rows", "subgrid", true),
        ("grid-template-rows", "1fr", true),
        ("grid-template-rows", "min-content", true),
        ("grid-template-rows", "[a] 1fr [b]", true),
        // grid-template
        ("grid-template", "none", true),
        ("grid-template", "\"a b\" 1fr / auto", true),
        ("grid-template", "1fr / auto", true),
        ("grid-template", "\"a\" \"b\"", true),
        ("grid-template", "auto", false),
        // grid
        ("grid", "none", true),
        ("grid", "1fr / auto", true),
        ("grid", "auto-flow / 1fr", true),
        ("grid", "auto-flow dense 1fr / auto", true),
        ("grid", "1fr / auto-flow", true),
        // grid-area
        ("grid-area", "1", true),
        ("grid-area", "1 / 2", true),
        ("grid-area", "1 / 2 / 3 / 4", true),
        ("grid-area", "a", true),
        ("grid-area", "span 2", true),
        ("grid-area", "auto", true),
        ("grid-area", "1 / span 2 / 3", true),
        // grid-template-areas
        ("grid-template-areas", "\"a b\"", true),
        // grid-auto-flow
        ("grid-auto-flow", "row", true),
        ("grid-auto-flow", "column dense", true),
        ("grid-auto-flow", "row dense", true),
        ("grid-auto-flow", "dense", true),
        ("grid-auto-flow", "10px", false),
        // gap
        ("gap", "10px", true),
        ("gap", "normal", true),
        ("gap", "10%", true),
        ("gap", "10px 20%", true),
        ("column-gap", "normal", true),
        ("column-gap", "10px", true),
        ("column-gap", "10%", true),
        ("column-gap", "10", false),
        // place-items
        ("place-items", "center", true),
        ("place-items", "center start", true),
        ("place-items", "safe center", true),
        ("place-items", "legacy", false),
        ("place-items", "safe legacy", false),
        ("place-items", "legacy center", false),
        // justify-items
        ("justify-items", "center", true),
        ("justify-items", "legacy", true),
        ("justify-items", "safe legacy", false),
        ("justify-items", "safe center", true),
        ("justify-items", "unsafe center", true),
        ("justify-items", "baseline", true),
        ("justify-items", "first baseline", true),
        ("justify-items", "stretch", true),
        ("justify-items", "left", true),
        ("justify-items", "right", true),
        ("justify-items", "10px", false),
        // align-items
        ("align-items", "center", true),
        ("align-items", "baseline", true),
        ("align-items", "safe center", true),
        ("align-items", "first baseline", true),
        ("align-items", "stretch", true),
        ("align-items", "legacy", false),
        ("align-items", "10px", false),
        // place-content
        ("place-content", "center", true),
        ("place-content", "space-between", true),
        ("place-content", "safe center", true),
        ("place-content", "legacy", false),
        ("place-content", "10px", false),
        // justify-content
        ("justify-content", "space-between", true),
        ("justify-content", "left", true),
        ("justify-content", "right", true),
        ("justify-content", "safe center", true),
        ("justify-content", "center", true),
        ("justify-content", "legacy", false),
        ("justify-content", "10px", false),
        // align-content
        ("align-content", "center", true),
        ("align-content", "space-between", true),
        ("align-content", "baseline", true),
        ("align-content", "safe center", true),
        ("align-content", "10px", false),
        // place-self
        ("place-self", "center", true),
        ("place-self", "auto", true),
        ("place-self", "safe center", true),
        ("place-self", "legacy", false),
        ("place-self", "10px", false),
        // justify-self
        ("justify-self", "auto", true),
        ("justify-self", "center", true),
        ("justify-self", "anchor-center", true),
        ("justify-self", "safe center", true),
        ("justify-self", "stretch", true),
        ("justify-self", "left", true),
        ("justify-self", "right", true),
        ("justify-self", "legacy", false),
        ("justify-self", "10px", false),
        // align-self
        ("align-self", "auto", true),
        ("align-self", "center", true),
        ("align-self", "anchor-center", true),
        ("align-self", "safe center", true),
        ("align-self", "stretch", true),
        ("align-self", "10px", false),
    ];

    #[test]
    fn chrome_131_parity_table_is_satisfied() {
        let mut failures: Vec<String> = Vec::new();
        for (property, value, expected) in PARITY {
            let got = grid_property_matches(property, value)
                .unwrap_or_else(|| panic!("{property} is not dispatched"));
            if got != *expected {
                failures.push(format!("{property}: {value:?} → {got}, want {expected}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} parity mismatches:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn dispatch_ignores_non_grid_properties() {
        for property in ["color", "width", "display", "margin", "font-size", ""] {
            assert_eq!(grid_property_matches(property, "red"), None);
        }
        // CSS-wide keywords are handled upstream of the property arms, so the
        // typed parsers may reject them outright.
        for property in ["grid-template-columns", "grid-area", "gap", "align-items"] {
            assert_eq!(grid_property_matches(property, "inherit"), Some(false));
        }
    }
}
