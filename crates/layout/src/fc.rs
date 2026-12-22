//! W403A: flex and grid formatting contexts for the Document-based layout
//! pass.
//!
//! Before this module, `layout_with_viewport` mapped `display: flex` / `grid`
//! (and the `inline-*` forms) onto the ordinary block formatting context: the
//! children stacked full-width in the block direction. The standalone
//! `flex.rs` / `grid.rs` engines operate on the *draft* `box_tree::BoxTree`
//! (synthetic nodes, no DOM / cascade link) and are only reachable from their
//! goldens; they never ran on the geometry bridge's path. This module is the
//! single flex/grid implementation for the real pass: `layout_node` calls it
//! for a flex/grid container, and every child is laid out through the same
//! `layout_node` (with an explicit `ForcedSize`), so flex/grid items share the
//! block inline/positioned code exactly like ordinary boxes.
//!
//! Scope (deliberate, matches the fixtures and the W395A finding):
//! * `flex-direction: row | row-reverse | column | column-reverse`,
//!   `justify-content`, `align-items` / `align-self`, `gap` / `row-gap` /
//!   `column-gap`, `flex` / `flex-grow` / `flex-shrink` / `flex-basis`,
//!   percentage sizes, padding and margins.
//! * `grid-template-columns` / `grid-template-rows` with `px`, `%`, `fr`,
//!   `auto`, `minmax()`, `repeat(<n>)` and `repeat(auto-fill|auto-fit, …)`,
//!   `gap`, row-major auto placement, `align-items: stretch` sizing.
//! * Horizontal `ltr` flow only. Any other writing mode / direction returns
//!   `None` and the caller keeps the pre-W403A block fallback (no behaviour
//!   change); this is reported as a risk rather than silently mis-placing.
//!
//! Not modelled (pre-existing limits, see the report): flex-wrap lines,
//! order, explicit grid placement (`grid-column`/`grid-row`), named lines /
//! areas, `grid-auto-flow: column`, and intrinsic `min/max-content` sizing
//! beyond the simple max-content scan below.

use super::*;
use crate::writing_mode::WritingModeKind;
use smallvec::SmallVec;
use std::borrow::Cow;

/// Result of a formatting-context child pass, in the container's content box.
pub(crate) struct FcOutput {
    /// Content block size the container used.
    pub block: f32,
    /// Content inline size, for shrink-to-fit `inline-flex` / `inline-grid`.
    pub inline: f32,
}

/// True for the `display` values this module dispatches.
pub(crate) fn is_flex_or_grid(display: &str) -> bool {
    matches!(
        display,
        "flex" | "inline-flex" | "grid" | "inline-grid"
    )
}

fn is_horizontal_ltr(wm: WritingMode) -> bool {
    wm.kind() == WritingModeKind::HorizontalTb && wm.inline_flows_forward() && wm.block_flows_forward()
}

/// Resolve a `<length-percentage>` against an optional percentage base.
/// Only the units the M2 pass accepts elsewhere are resolved (px, bare
/// numbers, em/rem at the fixed 16px cell size); everything else is ignored.
fn resolve_len(raw: &str, base: Option<f32>) -> Option<f32> {
    let v = raw.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("auto") || v.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Some(p) = v.strip_suffix('%') {
        let p: f32 = p.trim().parse().ok()?;
        return base.map(|b| b * p / 100.0);
    }
    if let Some(x) = v.strip_suffix("px") {
        return x.trim().parse().ok();
    }
    if let Some(x) = v.strip_suffix("em").or_else(|| v.strip_suffix("rem")) {
        return x.trim().parse::<f32>().ok().map(|n| n * 16.0);
    }
    v.parse::<f32>().ok()
}

/// Longhand first, then expand one of the shorthands that may carry it.
/// W472A: borrow the longhand value (`Cow::Borrowed`) instead of allocating a
/// `String` per property lookup; only the shorthand-expansion path owns.
fn prop<'a>(style: &'a ComputedStyle, name: &str, shorthands: &[&str]) -> Option<Cow<'a, str>> {
    if let Some(v) = style.get(name) {
        return Some(Cow::Borrowed(v));
    }
    for sh in shorthands {
        let Some(raw) = style.get(sh) else { continue };
        let Some(decls) = css::shorthand::expand(sh, raw, false) else { continue };
        if let Some(d) = decls.into_iter().find(|d| d.property == name) {
            return Some(Cow::Owned(d.value));
        }
    }
    None
}

fn gap_for(style: &ComputedStyle, inline_axis: bool) -> f32 {
    let name = if inline_axis { "column-gap" } else { "row-gap" };
    let alias = if inline_axis { "grid-column-gap" } else { "grid-row-gap" };
    prop(style, name, &["gap", "grid-gap", alias])
        .and_then(|v| resolve_len(&v, None))
        .unwrap_or(0.0)
}

fn declared_main(style: &ComputedStyle, main_inline: bool, wm: WritingMode) -> Option<&str> {
    if main_inline {
        declared_inline_size(style, wm)
    } else {
        declared_block_size(style, wm)
    }
}

fn declared_cross(style: &ComputedStyle, main_inline: bool, wm: WritingMode) -> Option<&str> {
    if main_inline {
        declared_block_size(style, wm)
    } else {
        declared_inline_size(style, wm)
    }
}

/// Recursive max-content inline extent. Leaf text contributes its unwrapped
/// width; a container contributes the widest of its children plus its padding.
/// Percentages are not resolvable without the containing block, so they
/// contribute zero (the item is still sized by its base/declared value).
fn intrinsic_inline(doc: &Document, styles: &[ComputedStyle], id: NodeId) -> f32 {
    let Some(node) = doc.node(id) else { return 0.0 };
    if node.is_text() {
        let text = node.data.as_text().map(|t| t.trim()).unwrap_or("");
        return text.chars().count() as f32 * CELL_WIDTH;
    }
    if !node.is_element() {
        return 0.0;
    }
    let style = style_for(styles, id);
    if style.display() == "none" {
        return 0.0;
    }
    let wm = WritingMode::horizontal_tb();
    if let Some(v) = declared_inline_size(style, wm) {
        if let Some(w) = resolve_len(v, None) {
            return w;
        }
    }
    let mut widest = 0.0f32;
    for &child in doc.children(id).unwrap_or(&[]) {
        widest = widest.max(intrinsic_inline(doc, styles, child));
    }
    widest
}

/// Measure an item's natural content block size at `width` by laying the
/// subtree out in a scratch box tree through the same `layout_node`. The
/// scratch tree is thrown away; only the item's padding-box height is read.
fn measured_height(
    doc: &Document,
    styles: &[ComputedStyle],
    metrics: &TextMetrics,
    id: NodeId,
    width: f32,
    wm: WritingMode,
) -> f32 {
    let width = width.max(0.0);
    let mut scratch = BoxTree::new();
    scratch.boxes.push(LayoutBox {
        node: None,
        rect: Rect { x: 0.0, y: 0.0, width, height: 0.0 },
        display: Display::Block,
        parent: None,
        children: SmallVec::new(),
        meta: BoxMeta::default(),
    });
    // W472A: leave `node_to_box` empty (push_box skips the map) and read the
    // item's box directly — `layout_node` pushes the item's own box first.
    let frame = FlowFrame::new(wm, 0.0, 0.0, width);
    let mut pending = Vec::new();
    let mut cursor = 0.0;
    layout_node(
        doc,
        styles,
        metrics,
        &mut scratch,
        &mut pending,
        id,
        0,
        &frame,
        &mut cursor,
        None,
        None,
        ForcedSize { inline: Some(width), block: None },
    );
    let Some(b) = scratch.boxes.get(1) else { return 0.0 };
    if b.node != Some(id) {
        return 0.0;
    }
    let style = style_for(styles, id);
    let pad = parse_edges(style, "padding", wm, EdgeDecls::of(style));
    (b.rect.height - pad.block_sum(wm)).max(0.0)
}

#[derive(Clone, Copy)]
struct Item {
    node: NodeId,
    is_text: bool,
    grow: f32,
    shrink: f32,
    base: f32,
    main: f32,
    cross: f32,
    natural_cross: f32,
    cross_auto: bool,
    margin_main: f32,
    margin_cross: f32,
    pad_main: f32,
    pad_cross: f32,
}

impl Item {
    fn outer_main(&self) -> f32 {
        self.main + self.pad_main + self.margin_main
    }
    fn outer_cross(&self) -> f32 {
        self.cross + self.pad_cross + self.margin_cross
    }
}

/// Collect the in-flow children of a flex/grid container. Element children
/// with `position: absolute | fixed` are returned separately: they are out of
/// flow and are queued at the container's content start (their static
/// position) instead of participating in the formatting context.
#[allow(clippy::too_many_arguments)]
fn collect_items(
    doc: &Document,
    styles: &[ComputedStyle],
    metrics: &TextMetrics,
    container: NodeId,
    wm: WritingMode,
    main_inline: bool,
    content_inline: f32,
    container_main: Option<f32>,
    container_cross: Option<f32>,
    out_of_flow: &mut Vec<NodeId>,
) -> Vec<Item> {
    let mut items = Vec::new();
    let children = doc.children(container).unwrap_or(&[]);
    for &child in children {
        let Some(node) = doc.node(child) else { continue };
        if node.is_text() {
            let text = node.data.as_text().map(|t| t.trim()).unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let width = text.chars().count() as f32 * CELL_WIDTH;
            let natural = measured_height(doc, styles, metrics, child, width, wm);
            items.push(Item {
                node: child,
                is_text: true,
                grow: 0.0,
                shrink: 0.0,
                base: width,
                main: width,
                cross: natural,
                natural_cross: natural,
                cross_auto: true,
                margin_main: 0.0,
                margin_cross: 0.0,
                pad_main: 0.0,
                pad_cross: 0.0,
            });
            continue;
        }
        if !node.is_element() {
            continue;
        }
        let style = style_for(styles, child);
        if style.display() == "none" {
            continue;
        }
        let pos = Position::from_computed(style.get("position").unwrap_or("static"));
        if matches!(pos, Position::Absolute | Position::Fixed) {
            out_of_flow.push(child);
            continue;
        }
        let decls = EdgeDecls::of(style);
        let padding = parse_edges(style, "padding", wm, decls);
        let margin = parse_edges(style, "margin", wm, decls);
        let (pad_main, pad_cross, margin_main, margin_cross) = if main_inline {
            (
                padding.inline_sum(wm),
                padding.block_sum(wm),
                margin.inline_sum(wm),
                margin.block_sum(wm),
            )
        } else {
            (
                padding.block_sum(wm),
                padding.inline_sum(wm),
                margin.block_sum(wm),
                margin.inline_sum(wm),
            )
        };

        let grow = prop(style, "flex-grow", &["flex"])
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(0.0)
            .max(0.0);
        let shrink = prop(style, "flex-shrink", &["flex"])
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(1.0)
            .max(0.0);
        let basis_raw = prop(style, "flex-basis", &["flex"]);
        let basis = basis_raw
            .as_deref()
            .filter(|v| !v.trim().eq_ignore_ascii_case("auto") && !v.trim().eq_ignore_ascii_case("content"))
            .and_then(|v| resolve_len(v, container_main));

        // The declared size on the main / cross axes, with percentages
        // resolved against the container's content box (the pre-W403A block
        // pass deliberately leaves in-flow percentages alone; flex/grid item
        // sizing is where they become numeric).
        let declared = declared_main(style, main_inline, wm).and_then(|v| resolve_len(v, container_main));
        let cross_declared =
            declared_cross(style, main_inline, wm).and_then(|v| resolve_len(v, container_cross));

        let (base, cross, natural_cross, cross_auto) = if main_inline {
            let base = basis.or(declared).unwrap_or_else(|| intrinsic_inline(doc, styles, child));
            let natural = cross_declared
                .unwrap_or_else(|| measured_height(doc, styles, metrics, child, base, wm));
            (base, natural, natural, cross_declared.is_none())
        } else {
            // Column: the cross axis is inline, so resolve the item width
            // first and measure its natural block size at that width.
            let cross = cross_declared.unwrap_or_else(|| intrinsic_inline(doc, styles, child));
            let measure_w = if cross_declared.is_some() {
                cross
            } else {
                (content_inline - margin_cross - pad_cross).max(0.0)
            };
            let natural = measured_height(doc, styles, metrics, child, measure_w, wm);
            let base = basis.or(declared).unwrap_or(natural);
            (base, cross, natural, cross_declared.is_none())
        };

        items.push(Item {
            node: child,
            is_text: false,
            grow,
            shrink,
            base: base.max(0.0),
            main: base.max(0.0),
            cross,
            natural_cross,
            cross_auto,
            margin_main,
            margin_cross,
            pad_main,
            pad_cross,
        });
    }
    items
}

/// Resolve the flexible lengths (css-flexbox-1 §9.7) in place. `total` is the
/// container content main size, if definite.
fn resolve_main_sizes(items: &mut [Item], gap: f32, total: Option<f32>) {
    let n = items.len();
    if n == 0 {
        return;
    }
    let gaps = gap * (n.saturating_sub(1)) as f32;
    let bases: f32 = items.iter().map(|i| i.base + i.pad_main + i.margin_main).sum();
    let Some(total) = total else {
        for it in items.iter_mut() {
            it.main = it.base;
        }
        return;
    };
    let free = total - gaps - bases;
    if free > 0.0 {
        let grow_sum: f32 = items.iter().map(|i| i.grow).sum();
        if grow_sum > 0.0 {
            for it in items.iter_mut() {
                it.main = it.base + free * it.grow / grow_sum;
            }
            return;
        }
    } else if free < 0.0 {
        let shrink_sum: f32 = items.iter().map(|i| i.shrink * i.base).sum();
        if shrink_sum > 0.0 {
            for it in items.iter_mut() {
                let w = it.shrink * it.base;
                it.main = (it.base + free * w / shrink_sum).max(0.0);
            }
            return;
        }
    }
    for it in items.iter_mut() {
        it.main = it.base;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Justify {
    Start,
    End,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

fn justify_of(raw: Option<&str>) -> Justify {
    match raw.map(|s| s.trim()) {
        Some("flex-end") | Some("end") | Some("right") => Justify::End,
        Some("center") => Justify::Center,
        Some("space-between") => Justify::SpaceBetween,
        Some("space-around") => Justify::SpaceAround,
        Some("space-evenly") => Justify::SpaceEvenly,
        _ => Justify::Start,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Start,
    End,
    Center,
    Stretch,
}

fn align_of(raw: Option<&str>, default: Align) -> Align {
    match raw.map(|s| s.trim()) {
        Some("flex-start") | Some("start") | Some("left") | Some("baseline") => Align::Start,
        Some("flex-end") | Some("end") | Some("right") => Align::End,
        Some("center") => Align::Center,
        Some("stretch") | Some("normal") => Align::Stretch,
        None => default,
        _ => default,
    }
}

/// Main-axis start offset and the additional gap for the distribution mode.
fn justify_layout(justify: Justify, total: f32, used: f32, gaps: f32, n: usize) -> (f32, f32) {
    let free = (total - used - gaps).max(0.0);
    let nf = n as f32;
    match justify {
        Justify::Start => (0.0, 0.0),
        Justify::End => (free, 0.0),
        Justify::Center => (free / 2.0, 0.0),
        Justify::SpaceBetween => {
            if n > 1 {
                (0.0, free / (nf - 1.0))
            } else {
                (0.0, 0.0)
            }
        }
        Justify::SpaceAround => {
            if n > 0 {
                (free / (2.0 * nf), free / nf)
            } else {
                (0.0, 0.0)
            }
        }
        Justify::SpaceEvenly => {
            if n > 0 {
                (free / (nf + 1.0), free / (nf + 1.0))
            } else {
                (0.0, 0.0)
            }
        }
    }
}

/// Lay out one flex/grid item at the given content-box flow offsets.
#[allow(clippy::too_many_arguments)]
fn place_item<'a>(
    doc: &Document,
    styles: &'a [ComputedStyle],
    metrics: &TextMetrics,
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'a>>,
    container_box: u32,
    frame: &FlowFrame,
    wm: WritingMode,
    item: Item,
    main_inline: bool,
    main_offset: f32,
    cross_offset: f32,
    item_inline: f32,
    item_block: f32,
    cb_box: Option<u32>,
    scrollport: Option<u32>,
) {
    let item_frame = if main_inline {
        FlowFrame::new(
            wm,
            frame.inline_edge(main_offset),
            frame.block_start,
            item_inline.max(0.0),
        )
    } else {
        FlowFrame::new(
            wm,
            frame.inline_edge(cross_offset),
            frame.block_start,
            item_inline.max(0.0),
        )
    };
    let mut cursor = if main_inline { cross_offset } else { main_offset };
    let forced = ForcedSize {
        inline: Some(item_inline.max(0.0)),
        block: Some(item_block.max(0.0)),
    };
    let _ = layout_node(
        doc,
        styles,
        metrics,
        tree,
        pending,
        item.node,
        container_box,
        &item_frame,
        &mut cursor,
        cb_box,
        scrollport,
        forced,
    );
}

/// Lay out the children of a flex container. Returns `None` for an
/// unsupported writing mode / direction, so the caller can keep the
/// pre-W403A block flow (no silent mis-placement).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_flex<'a>(
    doc: &Document,
    styles: &'a [ComputedStyle],
    metrics: &TextMetrics,
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'a>>,
    container: NodeId,
    container_box: u32,
    frame: &FlowFrame,
    wm: WritingMode,
    style: &ComputedStyle,
    content_inline: f32,
    declared_block: Option<f32>,
    cb_box: Option<u32>,
    scrollport: Option<u32>,
) -> Option<FcOutput> {
    if !is_horizontal_ltr(wm) {
        return None;
    }
    let direction_raw = prop(style, "flex-direction", &["flex-flow"]);
    let direction = direction_raw.as_deref().map(str::trim).unwrap_or("row");
    let main_inline = direction.eq_ignore_ascii_case("row") || direction.eq_ignore_ascii_case("row-reverse");
    let reverse = direction.eq_ignore_ascii_case("row-reverse") || direction.eq_ignore_ascii_case("column-reverse");
    let container_main = if main_inline { Some(content_inline) } else { declared_block };
    let container_cross = if main_inline { declared_block } else { Some(content_inline) };

    let mut out_of_flow = Vec::new();
    let mut items = collect_items(
        doc,
        styles,
        metrics,
        container,
        wm,
        main_inline,
        content_inline,
        container_main,
        container_cross,
        &mut out_of_flow,
    );
    let gap = gap_for(style, main_inline);
    resolve_main_sizes(&mut items, gap, container_main);

    let n = items.len();
    let gaps = gap * (n.saturating_sub(1)) as f32;
    let used_main: f32 = items.iter().map(|i| i.outer_main()).sum();

    let (line_cross, content_block) = if main_inline {
        let natural_line = items
            .iter()
            .map(|i| i.outer_cross())
            .fold(0.0f32, f32::max);
        let line = declared_block.unwrap_or(natural_line);
        (line, line)
    } else {
        let main_size = declared_block.unwrap_or(used_main + gaps);
        (content_inline, main_size)
    };

    let justify = justify_of(prop(style, "justify-content", &[]).as_deref());
    let align = align_of(prop(style, "align-items", &[]).as_deref(), Align::Stretch);
    let (start, extra_gap) = if let Some(total) = container_main {
        justify_layout(justify, total, used_main, gaps, n)
    } else {
        (0.0, 0.0)
    };

    // Final cross sizes: stretch only applies to an auto cross size.
    if main_inline {
        for it in items.iter_mut() {
            let item_align = align;
            let outer_avail = (line_cross - it.margin_cross - it.pad_cross).max(0.0);
            it.cross = if item_align == Align::Stretch && it.cross_auto {
                outer_avail
            } else {
                it.natural_cross
            };
        }
    } else {
        for it in items.iter_mut() {
            if it.cross_auto {
                it.cross = (content_inline - it.margin_cross - it.pad_cross).max(0.0);
            }
        }
    }

    // Place the in-flow items in document order (reverse directions walk from
    // the main-end edge, css-flexbox-1 §5.1).
    let mut main_pos = start;
    let mut cross_values: Vec<(f32, f32)> = Vec::with_capacity(n); // (main_offset, cross_offset)
    for it in items.iter() {
        let outer_main = it.outer_main();
        let outer_cross = it.outer_cross();
        let cross_offset = if main_inline {
            match align {
                Align::End => (line_cross - outer_cross).max(0.0),
                Align::Center => ((line_cross - outer_cross) / 2.0).max(0.0),
                Align::Stretch | Align::Start => 0.0,
            }
        } else {
            match align {
                Align::End => (content_inline - outer_cross).max(0.0),
                Align::Center => ((content_inline - outer_cross) / 2.0).max(0.0),
                Align::Stretch | Align::Start => 0.0,
            }
        };
        cross_values.push((main_pos, cross_offset));
        main_pos += outer_main + gap + extra_gap;
    }
    if reverse {
        // Reverse the main-axis order without moving the cross positions.
        let used = main_pos;
        for i in 0..n {
            cross_values[i].0 = used - cross_values[i].0 - items[i].outer_main();
        }
    }

    for (it, (main_offset, cross_offset)) in items.iter().zip(cross_values.iter()) {
        let (item_inline, item_block) = if main_inline {
            (it.main, it.cross)
        } else {
            (it.cross, it.main)
        };
        place_item(
            doc,
            styles,
            metrics,
            tree,
            pending,
            container_box,
            frame,
            wm,
            *it,
            main_inline,
            *main_offset,
            *cross_offset,
            item_inline,
            item_block,
            cb_box,
            scrollport,
        );
    }

    // Absolutely positioned children: static position is the content-box start
    // (css-flexbox-1 §4.1). They queue themselves for phase 2.
    for child in out_of_flow {
        let mut cursor = 0.0;
        let _ = layout_node(
            doc,
            styles,
            metrics,
            tree,
            pending,
            child,
            container_box,
            frame,
            &mut cursor,
            cb_box,
            scrollport,
            ForcedSize::NONE,
        );
    }

    let inline = if main_inline {
        used_main + gaps
    } else {
        items
            .iter()
            .map(|i| i.outer_cross())
            .fold(0.0f32, f32::max)
    };
    Some(FcOutput { block: content_block, inline })
}

// ---------------------------------------------------------------------------
// Grid
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Track {
    base: f32,
    fr: f32,
    auto: bool,
}

fn grid_length_px(l: &css::grid::GridLength, available: f32) -> Option<f32> {
    match l {
        css::grid::GridLength::Length(v, unit) => match unit {
            css::grid::LengthUnit::Px => Some(*v),
            css::grid::LengthUnit::Em | css::grid::LengthUnit::Rem => Some(v * 16.0),
            _ => None,
        },
        css::grid::GridLength::Percentage(p) => Some(available * p / 100.0),
        css::grid::GridLength::Calc(_) => None,
    }
}

fn track_from_size(t: &css::grid::TrackSize, available: f32) -> Track {
    use css::grid::TrackSize as T;
    match t {
        T::Length(v, unit) => {
            let base = match unit {
                css::grid::LengthUnit::Px => *v,
                css::grid::LengthUnit::Em | css::grid::LengthUnit::Rem => v * 16.0,
                _ => 0.0,
            };
            Track { base, fr: 0.0, auto: false }
        }
        T::Percentage(p) => Track { base: available * p / 100.0, fr: 0.0, auto: false },
        T::Auto | T::MinContent | T::MaxContent | T::Calc(_) => {
            Track { base: 0.0, fr: 0.0, auto: true }
        }
        T::Fraction(f) => Track { base: 0.0, fr: *f, auto: false },
        T::FitContent(l) => Track {
            base: grid_length_px(l, available).unwrap_or(0.0),
            fr: 0.0,
            auto: true,
        },
        T::MinMax(min, max) => {
            let mut tr = track_from_size(min, available);
            match &**max {
                T::Fraction(f) => tr.fr = *f,
                T::Auto | T::MinContent | T::MaxContent => tr.auto = true,
                other => {
                    if let Some(v) = grid_length_px(
                        &match other {
                            T::Length(v, u) => css::grid::GridLength::Length(*v, *u),
                            T::Percentage(p) => css::grid::GridLength::Percentage(*p),
                            T::FitContent(l) => l.clone(),
                            _ => css::grid::GridLength::Length(0.0, css::grid::LengthUnit::Px),
                        },
                        available,
                    ) {
                        tr.base = tr.base.max(v);
                    }
                }
            }
            tr
        }
    }
}

fn inner_min_size(items: &[css::grid::TrackItem], available: f32) -> f32 {
    let mut total = 0.0;
    for item in items {
        match item {
            css::grid::TrackItem::Track(t) => total += track_from_size(t, available).base.max(0.0),
            css::grid::TrackItem::LineNames(_) => {}
            css::grid::TrackItem::Repeat(_, _) => {}
        }
    }
    total
}

fn track_specs(value: Option<&str>, available: f32, gap: f32) -> Vec<Track> {
    let Some(raw) = value else {
        return vec![Track { base: 0.0, fr: 0.0, auto: true }];
    };
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
        return vec![Track { base: 0.0, fr: 0.0, auto: true }];
    }
    let Ok(list) = css::grid::parse_track_list(raw, true) else {
        return vec![Track { base: 0.0, fr: 0.0, auto: true }];
    };
    let mut out = Vec::new();
    for item in &list.items {
        match item {
            css::grid::TrackItem::Track(t) => out.push(track_from_size(t, available)),
            css::grid::TrackItem::LineNames(_) => {}
            css::grid::TrackItem::Repeat(count, inner) => {
                let n = match count {
                    css::grid::RepeatCount::Count(n) => *n as usize,
                    css::grid::RepeatCount::AutoFill | css::grid::RepeatCount::AutoFit => {
                        let inner_tracks = inner
                            .iter()
                            .filter(|i| matches!(i, css::grid::TrackItem::Track(_)))
                            .count()
                            .max(1);
                        let inner_size = inner_min_size(inner, available)
                            + gap * (inner_tracks.saturating_sub(1)) as f32;
                        if inner_size <= 0.0 {
                            1
                        } else {
                            (((available + gap) / (inner_size + gap)).floor() as usize).max(1)
                        }
                    }
                };
                for _ in 0..n {
                    for sub in inner {
                        if let css::grid::TrackItem::Track(t) = sub {
                            out.push(track_from_size(t, available));
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        out.push(Track { base: 0.0, fr: 0.0, auto: true });
    }
    out
}

/// Resolve the used track sizes: auto tracks take their max-content size,
/// fixed tracks keep their base, and the remaining space is split by `fr`.
fn resolve_tracks(specs: &mut [Track], intrinsic: &[f32], available: Option<f32>, gap: f32) -> Vec<f32> {
    for (i, spec) in specs.iter_mut().enumerate() {
        if spec.auto {
            let content = intrinsic.get(i).copied().unwrap_or(0.0);
            spec.base = spec.base.max(content);
        }
    }
    let n = specs.len();
    let gaps = gap * (n.saturating_sub(1)) as f32;
    if let Some(available) = available {
        let base_sum: f32 = specs.iter().map(|t| t.base).sum();
        let fr_sum: f32 = specs.iter().map(|t| t.fr).sum();
        if fr_sum > 0.0 {
            let leftover = (available - gaps - base_sum).max(0.0);
            for t in specs.iter_mut() {
                if t.fr > 0.0 {
                    t.base += leftover * t.fr / fr_sum;
                }
            }
        }
    }
    specs.iter().map(|t| t.base.max(0.0)).collect()
}

/// Rows: auto rows take the tallest item in the row; fixed rows keep their
/// template size; `fr` rows absorb the leftover of a definite container.
fn resolve_rows(
    specs: &mut [Track],
    intrinsic: &[f32],
    available: Option<f32>,
    gap: f32,
) -> Vec<f32> {
    resolve_tracks(specs, intrinsic, available, gap)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_grid<'a>(
    doc: &Document,
    styles: &'a [ComputedStyle],
    metrics: &TextMetrics,
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'a>>,
    container: NodeId,
    container_box: u32,
    frame: &FlowFrame,
    wm: WritingMode,
    style: &ComputedStyle,
    content_inline: f32,
    declared_block: Option<f32>,
    cb_box: Option<u32>,
    scrollport: Option<u32>,
) -> Option<FcOutput> {
    if !is_horizontal_ltr(wm) {
        return None;
    }
    let col_gap = gap_for(style, true);
    let row_gap = gap_for(style, false);

    let mut out_of_flow = Vec::new();
    let mut items = collect_items(
        doc,
        styles,
        metrics,
        container,
        wm,
        true,
        content_inline,
        None,
        declared_block,
        &mut out_of_flow,
    );
    if items.is_empty() && out_of_flow.is_empty() {
        return Some(FcOutput {
            block: declared_block.unwrap_or(0.0),
            inline: content_inline,
        });
    }

    let col_value = prop(style, "grid-template-columns", &["grid-template"]);
    let row_value = prop(style, "grid-template-rows", &["grid-template"]);
    let mut col_specs = track_specs(col_value.as_deref(), content_inline, col_gap);
    let m = col_specs.len().max(1);

    // Column auto sizes need the max-content extent of each item.
    let mut col_intrinsic = vec![0.0f32; m];
    for (i, it) in items.iter().enumerate() {
        let col = i % m;
        col_intrinsic[col] = col_intrinsic[col].max(intrinsic_inline(doc, styles, it.node)
            + it.pad_main.max(0.0)
            + it.margin_main.max(0.0));
    }
    let col_sizes = resolve_tracks(&mut col_specs, &col_intrinsic, Some(content_inline), col_gap);

    let rows_needed = ((items.len() + m - 1) / m).max(1);
    let mut row_specs = track_specs(row_value.as_deref(), declared_block.unwrap_or(0.0), row_gap);
    while row_specs.len() < rows_needed {
        row_specs.push(Track { base: 0.0, fr: 0.0, auto: true });
    }

    // Row intrinsic heights: measure every item at its column width.
    let mut row_intrinsic = vec![0.0f32; row_specs.len()];
    for (i, it) in items.iter().enumerate() {
        let row = (i / m).min(row_specs.len().saturating_sub(1));
        let col = i % m;
        let area_w = col_sizes.get(col).copied().unwrap_or(0.0);
        let content_w = (area_w - it.pad_main - it.margin_main).max(0.0);
        let h = if it.is_text {
            measured_height(doc, styles, metrics, it.node, content_w.max(it.base), wm)
        } else {
            measured_height(doc, styles, metrics, it.node, content_w, wm)
        };
        row_intrinsic[row] = row_intrinsic[row].max(h + it.pad_cross + it.margin_cross);
    }
    let row_available = declared_block;
    let row_sizes = resolve_rows(&mut row_specs, &row_intrinsic, row_available, row_gap);

    let mut col_starts = Vec::with_capacity(col_sizes.len());
    let mut x = 0.0;
    for (i, w) in col_sizes.iter().enumerate() {
        col_starts.push(x);
        x += w;
        if i + 1 < col_sizes.len() {
            x += col_gap;
        }
    }
    let mut row_starts = Vec::with_capacity(row_sizes.len());
    let mut y = 0.0;
    for (i, h) in row_sizes.iter().enumerate() {
        row_starts.push(y);
        y += h;
        if i + 1 < row_sizes.len() {
            y += row_gap;
        }
    }

    let align = align_of(prop(style, "align-items", &[]).as_deref(), Align::Stretch);

    for (i, it) in items.iter_mut().enumerate() {
        let row = (i / m).min(row_sizes.len().saturating_sub(1));
        let col = i % m;
        let area_w = col_sizes[col];
        let area_h = row_sizes[row];
        let x_off = col_starts[col];
        let y_off = row_starts[row];

        // Inline size: a declared width wins (percentage against the grid
        // area); otherwise stretch fills the area's content box.
        let declared_w = if it.is_text {
            None
        } else {
            declared_inline_size(style_for(styles, it.node), wm)
                .and_then(|v| resolve_len(v, Some(area_w)))
        };
        let stretch_w = (area_w - it.pad_main - it.margin_main).max(0.0);
        let content_inline_item = match declared_w {
            Some(w) => w,
            None if align == Align::Stretch => stretch_w,
            None => intrinsic_inline(doc, styles, it.node),
        };
        // Block size: declared height wins; otherwise stretch (or natural).
        let declared_h = if it.is_text {
            None
        } else {
            declared_block_size(style_for(styles, it.node), wm)
                .and_then(|v| resolve_len(v, Some(area_h)))
        };
        let content_block_item = match declared_h {
            Some(h) => h,
            None if align == Align::Stretch => (area_h - it.pad_cross - it.margin_cross).max(0.0),
            None => measured_height(
                doc,
                styles,
                metrics,
                it.node,
                content_inline_item,
                wm,
            ),
        };

        place_item(
            doc,
            styles,
            metrics,
            tree,
            pending,
            container_box,
            frame,
            wm,
            *it,
            true,
            x_off,
            y_off,
            content_inline_item,
            content_block_item,
            cb_box,
            scrollport,
        );
    }

    for child in out_of_flow {
        let mut cursor = 0.0;
        let _ = layout_node(
            doc,
            styles,
            metrics,
            tree,
            pending,
            child,
            container_box,
            frame,
            &mut cursor,
            cb_box,
            scrollport,
            ForcedSize::NONE,
        );
    }

    let content_block = declared_block.unwrap_or_else(|| {
        if row_sizes.is_empty() {
            0.0
        } else {
            let gaps = row_gap * (row_sizes.len() - 1) as f32;
            row_sizes.iter().sum::<f32>() + gaps
        }
    });
    Some(FcOutput { block: content_block, inline: content_inline })
}// x
