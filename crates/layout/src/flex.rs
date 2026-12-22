use crate::box_tree::{BoxTree, BoxNodeId, BoxType, BoxStyle, FlexStyle, FlexDirection, FlexWrap, JustifyContent, AlignItems, AlignContent, Width, Height};
use crate::geom::{Rect, Point, Size};
use crate::grid::layout_grid;

/// The three css-flexbox-1 conformance fixes in this file, shipping
/// unconditionally since W203A. W193A dry-ran them behind the
/// `flex_spec_fixes` feature (default OFF, 503 of 515 goldens bit-identical);
/// W203A re-baselined the 12 affected goldens (tree_flex_12-15, 36-39, 56, 57,
/// 84, 85) and removed the feature, so the fixed arithmetic is the only
/// arithmetic:
///
/// 1. flex item margins are part of an item's outer size (css-flexbox-1
///    §4.2, §9.2, §9.3, §9.7);
/// 2. reverse-direction packing walks from the main-end edge in document
///    order (css-flexbox-1 §5.1, §9.5);
/// 3. `flex-wrap: wrap-reverse` stacks flex lines from the cross-end edge
///    (css-flexbox-1 §5.2, §8.4).
///
/// The fourth fix in this file — the flex container's own padding and border
/// are subtracted from the space available to its items (css-flexbox-1 §9.2)
/// — landed in W194A. See `layout_flex` step 0.

#[derive(Debug, Clone, Copy, PartialEq)]
enum Axis {
    Horizontal,
    Vertical,
}

impl FlexStyle {
    fn main_axis(&self) -> Axis {
        match self.direction {
            FlexDirection::Row | FlexDirection::RowReverse => Axis::Horizontal,
            FlexDirection::Column | FlexDirection::ColumnReverse => Axis::Vertical,
        }
    }

    fn is_reverse(&self) -> bool {
        matches!(self.direction, FlexDirection::RowReverse | FlexDirection::ColumnReverse)
    }
}

trait RectExt {
    fn main_size(&self, axis: Axis) -> f32;
    fn cross_size(&self, axis: Axis) -> f32;
    fn main_start(&self, axis: Axis) -> f32;
    fn cross_start(&self, axis: Axis) -> f32;
}

impl RectExt for Rect {
    fn main_size(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.width(),
            Axis::Vertical => self.height(),
        }
    }

    fn cross_size(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.height(),
            Axis::Vertical => self.width(),
        }
    }

    fn main_start(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.origin.x,
            Axis::Vertical => self.origin.y,
        }
    }

    fn cross_start(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.origin.y,
            Axis::Vertical => self.origin.x,
        }
    }

}

trait PointExt {
    fn set_main(self, value: f32, axis: Axis) -> Self;
    fn set_cross(self, value: f32, axis: Axis) -> Self;
}

impl PointExt for Point {
    fn set_main(self, value: f32, axis: Axis) -> Self {
        match axis {
            Axis::Horizontal => Point::new(value, self.y),
            Axis::Vertical => Point::new(self.x, value),
        }
    }

    fn set_cross(self, value: f32, axis: Axis) -> Self {
        match axis {
            Axis::Horizontal => Point::new(self.x, value),
            Axis::Vertical => Point::new(value, self.y),
        }
    }
}

impl Axis {
    /// The perpendicular axis.
    fn cross(self) -> Axis {
        match self {
            Axis::Horizontal => Axis::Vertical,
            Axis::Vertical => Axis::Horizontal,
        }
    }
}

/// The main size a box's content takes, as far as this draft box tree can
/// measure it (css-sizing §5: the max-content size).
///
/// `BoxNode` stores no text runs, so a leaf box has no intrinsic size and
/// measures 0 — the exact answer for an empty box. A container measures its
/// children: the widest child on a horizontal axis (a block container stacks
/// its children in the block axis, so its inline extent is its widest child)
/// and the whole stack on a vertical one. A child with a definite size of its
/// own contributes that size instead of recursing.
fn content_main_size(tree: &BoxTree, id: BoxNodeId, axis: Axis) -> f32 {
    let Some(node) = tree.get(id) else { return 0.0 };
    let mut widest = 0.0f32;
    let mut total = 0.0f32;
    let mut child_id = node.first_child;
    while let Some(id) = child_id {
        let child = tree.get(id);
        child_id = child.as_ref().map(|c| c.next_sibling).unwrap_or(None);
        let Some(child) = child else { continue };
        let declared = match axis {
            Axis::Horizontal => match child.style.width {
                Width::Length(l) => Some(l),
                Width::Percentage(_) | Width::Auto => None,
            },
            Axis::Vertical => match child.style.height {
                Height::Length(l) => Some(l),
                Height::Percentage(_) | Height::Auto => None,
            },
        };
        let size = declared.unwrap_or_else(|| content_main_size(tree, id, axis));
        widest = widest.max(size);
        total += size;
    }
    match axis {
        Axis::Horizontal => widest,
        Axis::Vertical => total,
    }
}

/// The flex base size (css-flexbox-1 §7.1 "flex-basis"): an explicit
/// `flex-basis`, else the box's main size property, else its content size.
fn flex_base_size(tree: &BoxTree, id: BoxNodeId, containing_block: Rect, axis: Axis) -> f32 {
    let Some(node) = tree.get(id) else { return 0.0 };
    let style = &node.style;
    match style.flex.basis {
        Width::Auto => match axis {
            Axis::Horizontal => match style.width {
                Width::Auto => content_main_size(tree, id, axis),
                Width::Length(l) => l,
                Width::Percentage(p) => containing_block.main_size(axis) * p / 100.0,
            },
            Axis::Vertical => match style.height {
                Height::Auto => content_main_size(tree, id, axis),
                Height::Length(l) => l,
                Height::Percentage(p) => containing_block.main_size(axis) * p / 100.0,
            },
        },
        Width::Length(l) => l,
        Width::Percentage(p) => containing_block.main_size(axis) * p / 100.0,
    }
}

/// A box's cross size on `axis`, as `(definite, hypothetical)`.
///
/// `definite` is `Some` when the box's cross size property is not `auto` —
/// the only shape `align-items: stretch` refuses to stretch (css-flexbox-1
/// §8.3). `hypothetical` is that definite value, or the box's content size on
/// the cross axis when the cross size is `auto` (css-flexbox-1 §9.4).
fn cross_sizes(tree: &BoxTree, id: BoxNodeId, containing_block: Rect, axis: Axis) -> (Option<f32>, f32) {
    let Some(node) = tree.get(id) else { return (None, 0.0) };
    let definite = match axis {
        Axis::Horizontal => match node.style.height {
            Height::Auto => None,
            Height::Length(l) => Some(l),
            Height::Percentage(p) => Some(containing_block.cross_size(axis) * p / 100.0),
        },
        Axis::Vertical => match node.style.width {
            Width::Auto => None,
            Width::Length(l) => Some(l),
            Width::Percentage(p) => Some(containing_block.cross_size(axis) * p / 100.0),
        },
    };
    let hypothetical = definite.unwrap_or_else(|| content_main_size(tree, id, axis.cross()));
    (definite, hypothetical)
}

/// The used min/max size on `axis` (css-sizing §4.5/§4.6).
///
/// `auto` means "no constraint": 0 for `min-*` and unbounded for `max-*`. A
/// flex item's `min-*: auto` is the content-based automatic minimum size,
/// which needs an intrinsic-sizing pass this draft box tree does not have —
/// 0 is exact for an empty box and the conservative floor otherwise.
fn min_max(style: &BoxStyle, axis: Axis, containing_block: Rect) -> (f32, f32) {
    let cb = containing_block.main_size(axis);
    match axis {
        Axis::Horizontal => (
            match style.min_width {
                Width::Length(l) => l,
                Width::Percentage(p) => cb * p / 100.0,
                Width::Auto => 0.0,
            },
            match style.max_width {
                Width::Length(l) => l,
                Width::Percentage(p) => cb * p / 100.0,
                Width::Auto => f32::INFINITY,
            },
        ),
        Axis::Vertical => (
            match style.min_height {
                Height::Length(l) => l,
                Height::Percentage(p) => cb * p / 100.0,
                Height::Auto => 0.0,
            },
            match style.max_height {
                Height::Length(l) => l,
                Height::Percentage(p) => cb * p / 100.0,
                Height::Auto => f32::INFINITY,
            },
        ),
    }
}

/// Clamp a size into its min/max window. An inverted window (`min` > `max`)
/// keeps the minimum, per css-sizing §4.5.
fn clamp_size(value: f32, min: f32, max: f32) -> f32 {
    if min > max {
        min
    } else {
        value.clamp(min, max)
    }
}

/// The alignment that applies to one item: its own `align-self` unless that
/// is `normal`, else the container's `align-items`; `normal` on either
/// behaves as `stretch` (css-flexbox-1 §8.3).
fn effective_align(align_self: AlignItems, align_items: AlignItems) -> AlignItems {
    let chosen = match align_self {
        AlignItems::Normal => align_items,
        other => other,
    };
    match chosen {
        AlignItems::Normal => AlignItems::Stretch,
        other => other,
    }
}

/// Resolve the flexible lengths of one line (css-flexbox-1 §9.7).
fn resolve_flexible_lengths(line: &mut [FlexItem], container_main: f32, gap: f32) {
    let gap_total = gap * (line.len() as f32 - 1.0).max(0.0);
    // The hypothetical main size is the flex base size clamped by the item's
    // min/max main size (css-flexbox-1 §9.4).
    for item in line.iter_mut() {
        item.base_main = clamp_size(item.base_main, item.min_main, item.max_main);
    }
    // §9.7 step 2 measures the line against the items' **outer** hypothetical
    // main sizes — margins take up space that cannot be handed to flexing.
    let total: f32 = line.iter().map(outer_main).sum();
    let free = container_main - total - gap_total;

    if free > 0.0 {
        // Free space: hand it out in proportion to the flex grow factors.
        let total_grow: f32 = line.iter().map(|i| i.grow).sum();
        if total_grow > 0.0 {
            for item in line.iter_mut() {
                if item.grow > 0.0 {
                    item.base_main += free * (item.grow / total_grow);
                }
            }
        }
    } else if free < 0.0 {
        // Overflow: shrink in proportion to the **scaled** flex shrink
        // factor — shrink × hypothetical main size (css-flexbox-1 §9.7) — so
        // a wide item gives up more of the overflow than a narrow one with
        // the same shrink factor.
        let total_shrink: f32 = line.iter().map(|i| i.shrink).sum();
        if total_shrink > 0.0 {
            let scaled_total: f32 = line.iter().map(|i| i.shrink * i.base_main).sum();
            if scaled_total > 0.0 {
                for item in line.iter_mut() {
                    if item.shrink > 0.0 {
                        item.base_main =
                            (item.base_main + free * (item.shrink * item.base_main / scaled_total)).max(0.0);
                    }
                }
            }
        }
    }
    // The used main size never leaves the min/max window.
    for item in line.iter_mut() {
        item.base_main = clamp_size(item.base_main, item.min_main, item.max_main);
    }
}

/// One flex item's flexible-length state (css-flexbox-1 §9.7).
struct FlexItem {
    id: BoxNodeId,
    /// The flex base size, then the resolved main size.
    base_main: f32,
    /// The definite cross size, when the cross size property is not `auto`.
    cross_definite: Option<f32>,
    /// The hypothetical cross size — the definite value, or the content size
    /// on the cross axis when the cross size is `auto`.
    cross_hyp: f32,
    /// The item's main-axis margins as `(main-start, main-end)`, physical
    /// sides mapped from the main axis (css-flexbox-1 §4.2). They are part of
    /// the item's outer hypothetical main size (§9.2/§9.3) but are never
    /// themselves flexed (§9.7).
    margin_main: (f32, f32),
    /// The item's cross-axis margins as `(cross-start, cross-end)`. They are
    /// part of the item's outer hypothetical cross size (§9.4) and shift the
    /// item's border box inside its margin box (§9.6).
    margin_cross: (f32, f32),
    grow: f32,
    shrink: f32,
    min_main: f32,
    max_main: f32,
    min_cross: f32,
    max_cross: f32,
    order: i32,
    align_self: AlignItems,
}

/// The item's outer main size: its main size plus its main-axis margins
/// (css-flexbox-1 §4.2 "the outer size of a flex item is its margin-box
/// size", used by the line-length and flexible-length maths of §9.2/§9.3/§9.7).
fn outer_main(item: &FlexItem) -> f32 {
    item.base_main + item.margin_main.0 + item.margin_main.1
}

/// The item's outer hypothetical cross size: its hypothetical cross size plus
/// its cross-axis margins (css-flexbox-1 §9.4: a flex line's cross size is the
/// largest outer hypothetical cross size of the items in it).
fn outer_cross_hyp(item: &FlexItem) -> f32 {
    item.cross_hyp + item.margin_cross.0 + item.margin_cross.1
}

/// A flex item's margins as `(main-start, main-end, cross-start, cross-end)`
/// for `axis`. `BoxStyle::margin` is a physical `BoxEdges`
/// (top/right/bottom/left); css-flexbox-1 §4.2 maps them onto the flex axes
/// through the writing mode, which this draft box tree always takes as
/// horizontal-tb.
fn item_margins(style: &BoxStyle, axis: Axis) -> ((f32, f32), (f32, f32)) {
    let m = &style.margin;
    match axis {
        Axis::Horizontal => ((m.left, m.right), (m.top, m.bottom)),
        Axis::Vertical => ((m.top, m.bottom), (m.left, m.right)),
    }
}

pub fn layout_flex(tree: &mut BoxTree, node_id: BoxNodeId, containing_block: Rect) {
    let Some(node) = tree.get(node_id).cloned() else { return };
    let flex_style = node.style.flex.clone();
    let main_axis = flex_style.main_axis();
    let is_reverse = flex_style.is_reverse();
    let gap = flex_style.gap;

    // ---- 0. The flex container's content box is the containing block for
    // its items. css-flexbox-1 §9.2 ("Line Length Determination") measures
    // the available main and cross space on that content box: "if that
    // dimension of the flex container's content box is a definite size, use
    // that; ... otherwise, subtract the flex container's margin, border, and
    // padding from the space available to the flex container in that
    // dimension and use that value". The rect handed in is the space
    // available to the container itself — its parent's content box — so the
    // items' containing block is that rect inset by the container's own
    // padding and border, exactly the content-edge rule block containers
    // follow (css-flexbox-1 §3 → CSS2.1 §10.1; css-sizing-3 §3.3: the
    // `width`/`height` properties apply to the content box). The container's
    // own margins are not modelled by this engine — a separate, pre-existing
    // gap, unchanged here.
    let pad = &node.style.padding;
    let bord = &node.style.border;
    let inset_cross = match main_axis {
        Axis::Horizontal => pad.top + pad.bottom + bord.top + bord.bottom,
        Axis::Vertical => pad.left + pad.right + bord.left + bord.right,
    };
    let content_box = Rect::new(
        Point::new(
            containing_block.origin.x + pad.left + bord.left,
            containing_block.origin.y + pad.top + bord.top,
        ),
        Size::new(
            (containing_block.width() - pad.left - pad.right - bord.left - bord.right).max(0.0),
            (containing_block.height() - pad.top - pad.bottom - bord.top - bord.bottom).max(0.0),
        ),
    );
    let container_main = content_box.main_size(main_axis);

    // ---- 1. Collect the flex items (css-flexbox-1 §4.1: every in-flow child
    // that generates a box becomes a flex item) with their base sizes.
    let mut items: Vec<FlexItem> = Vec::new();
    let mut child_id = node.first_child;
    while let Some(id) = child_id {
        let child = tree.get(id);
        let next = child.as_ref().map(|c| c.next_sibling).unwrap_or(None);
        let Some(child) = child else { child_id = next; continue; };
        let is_item = matches!(child.box_type, BoxType::Block | BoxType::Flex | BoxType::Grid | BoxType::Table | BoxType::Inline | BoxType::Replaced | BoxType::Text);
        if !is_item {
            child_id = next;
            continue;
        }
        let (cross_definite, cross_hyp) = cross_sizes(tree, id, content_box, main_axis);
        let (min_main, max_main) = min_max(&child.style, main_axis, content_box);
        let (min_cross, max_cross) = min_max(&child.style, main_axis.cross(), content_box);
        let (margin_main, margin_cross) = item_margins(&child.style, main_axis);
        items.push(FlexItem {
            id: id,
            base_main: flex_base_size(tree, id, content_box, main_axis),
            cross_definite,
            cross_hyp,
            margin_main,
            margin_cross,
            grow: child.style.flex.grow,
            shrink: child.style.flex.shrink,
            min_main,
            max_main,
            min_cross,
            max_cross,
            order: child.style.flex.order,
            align_self: child.style.flex.align_self,
        });
        child_id = next;
    }
    // `order` reorders the items inside the container (css-flexbox-1 §5.4);
    // the sort is stable, so items that share an order keep document order.
    items.sort_by_key(|item| item.order);
    // Reverse packing. The pre-fix engine reversed the item vector and then
    // packed from the main-start edge, which left `row-reverse` items at the
    // main-*end* edge — the exact opposite of css-flexbox-1 §5.1 ("the
    // main-start and main-end directions are equivalent to the inline-start
    // and inline-end directions" reversed) and §9.5 ("flex items are packed
    // toward the start of the line", the line's start being the container's
    // main-start). The fix keeps document order and walks the cursor from the
    // main-start edge in the main-end direction instead.
    let reverse_pack = is_reverse;
    let dir: f32 = if reverse_pack { -1.0 } else { 1.0 };
    // The line's main-start edge: the containing block's main-start edge, or
    // its main-end edge when the direction is reversed.
    let main_start_edge = content_box.main_start(main_axis)
        + if reverse_pack { container_main } else { 0.0 };

    // ---- 2. Break the items into flex lines (css-flexbox-1 §4.4/§9.3).
    let wrap = flex_style.wrap != FlexWrap::NoWrap;
    let mut lines: Vec<Vec<FlexItem>> = Vec::new();
    let mut current_line: Vec<FlexItem> = Vec::new();
    let mut line_main = 0.0;
    for item in items {
        // A line holds an item when the item's outer main size still fits
        // (css-flexbox-1 §9.2: line lengths are measured on outer sizes).
        let outer = outer_main(&item);
        let needed = if current_line.is_empty() { outer } else { line_main + gap + outer };
        if wrap && !current_line.is_empty() && needed > container_main {
            lines.push(std::mem::take(&mut current_line));
            line_main = 0.0;
        }
        line_main = if current_line.is_empty() { outer } else { line_main + gap + outer };
        current_line.push(item);
    }
    if !current_line.is_empty() {
        lines.push(current_line);
    }

    // ---- 3. Resolve the flexible lengths of every line (css-flexbox-1 §9.7).
    for line in lines.iter_mut() {
        resolve_flexible_lengths(line, container_main, gap);
    }

    // ---- 4. Pack the flex lines in the container's cross size
    // (css-flexbox-1 §8.4 `align-content`). A container whose cross size is
    // automatic stacks its lines from the cross-start edge.
    //
    // The container's own percentages still resolve against *its* containing
    // block (the rect handed in), not against its own content box.
    let definite_cross: Option<f32> = match main_axis {
        Axis::Horizontal => match node.style.height {
            Height::Length(l) => Some(l),
            Height::Percentage(p) => Some(containing_block.cross_size(main_axis) * p / 100.0),
            Height::Auto => None,
        },
        Axis::Vertical => match node.style.width {
            Width::Length(l) => Some(l),
            Width::Percentage(p) => Some(containing_block.cross_size(main_axis) * p / 100.0),
            Width::Auto => None,
        },
    };
    let lines_cross_total: f32 = lines
        .iter()
        .map(|line| line.iter().map(outer_cross_hyp).fold(0.0, f32::max))
        .sum::<f32>()
        + gap * (lines.len() as f32 - 1.0).max(0.0);
    // `wrap-reverse` flips the cross axis: the first flex line is laid out at
    // the cross-*end* edge and the rest walk back toward the cross-start edge
    // (css-flexbox-1 §5.2). The pre-fix engine always stacked from the
    // cross-start edge, so `wrap-reverse` behaved exactly like `wrap`.
    let cross_reverse = flex_style.wrap == FlexWrap::WrapReverse;
    // The container's cross size, definite or the shrink-wrapped total. A
    // definite cross size is the container's own (border-box) size, so the
    // space its lines may occupy is that minus the container's cross-axis
    // padding and border — §9.2 measures the cross space on the content box
    // too.
    let cross_span = definite_cross
        .map(|c| (c - inset_cross).max(0.0))
        .unwrap_or(lines_cross_total);
    // `align-content` distributes the free cross space. The offset below is
    // measured from the cross-start edge for normal wrapping and from the
    // cross-end edge for `wrap-reverse`, so the line stack lands in the same
    // place either way (css-flexbox-1 §8.4).
    let mut align_offset = 0.0f32;
    let mut line_gap_extra = 0.0f32;
    if let Some(cross) = definite_cross {
        let free = (cross - inset_cross).max(0.0) - lines_cross_total;
        if free > 0.0 {
            let count = lines.len() as f32;
            match flex_style.align_content {
                AlignContent::Center => align_offset = free / 2.0,
                AlignContent::FlexEnd | AlignContent::End => align_offset = free,
                AlignContent::SpaceBetween => {
                    if lines.len() > 1 {
                        line_gap_extra = free / (count - 1.0);
                    }
                }
                AlignContent::SpaceAround => {
                    align_offset = free / (2.0 * count);
                    line_gap_extra = free / count;
                }
                AlignContent::SpaceEvenly => {
                    align_offset = free / (count + 1.0);
                    line_gap_extra = free / (count + 1.0);
                }
                // `stretch` — and `normal`, which behaves as `stretch` —
                // only grows lines whose cross size is automatic. Every line
                // here is sized by its items, so there is nothing to grow.
                AlignContent::Stretch | AlignContent::Normal | AlignContent::FlexStart | AlignContent::Start => {}
            }
        }
    }
    // The cursor is the line stack's leading edge: its cross-start edge when
    // wrapping normally, its cross-end edge under `wrap-reverse`. Both edges
    // are edges of the container's **content box** (§9.2).
    let mut cross_cursor = content_box.cross_start(main_axis)
        + if cross_reverse { cross_span - align_offset } else { align_offset };
    let csign: f32 = if cross_reverse { -1.0 } else { 1.0 };

    // ---- 5. Place the items, line by line.
    let mut lines_cross: Vec<f32> = Vec::with_capacity(lines.len());
    for line in &lines {
        let line_gap_total = gap * (line.len() as f32 - 1.0).max(0.0);
        // §9.5 measures the line's items by their outer main sizes.
        let total_main: f32 = line.iter().map(outer_main).sum();
        let free = container_main - total_main - line_gap_total;

        // justify-content: the main-start offset plus any extra gap.
        let (main_offset, extra_gap) = match flex_style.justify_content {
            JustifyContent::FlexEnd | JustifyContent::End => (free, 0.0),
            JustifyContent::Center => (free / 2.0, 0.0),
            JustifyContent::SpaceBetween => {
                if line.len() > 1 { (0.0, free / (line.len() as f32 - 1.0)) } else { (0.0, 0.0) }
            }
            JustifyContent::SpaceAround => (free / (line.len() as f32 * 2.0), free / line.len() as f32),
            JustifyContent::SpaceEvenly => (free / (line.len() as f32 + 1.0), free / (line.len() as f32 + 1.0)),
            _ => (0.0, 0.0),
        };
        // The cursor is the next item's main-start margin edge, walked from the
        // line's main-start edge in the main-end direction.
        let mut main_cursor = main_start_edge + dir * main_offset;

        // The line's cross size is the largest outer hypothetical cross size in
        // it (css-flexbox-1 §9.4).
        let line_cross: f32 = line.iter().map(outer_cross_hyp).fold(0.0, f32::max);
        // The line's cross-start edge: the cursor itself when wrapping
        // normally, one line cross size back from it under `wrap-reverse`.
        let line_cross_start = if cross_reverse { cross_cursor - line_cross } else { cross_cursor };
        for item in line.iter() {
            let align = effective_align(item.align_self, flex_style.align_items);
            // `align-items: stretch` only stretches an item whose cross size
            // is automatic (css-flexbox-1 §8.3).
            let cross_target = if item.cross_definite.is_none() && matches!(align, AlignItems::Stretch) {
                line_cross
            } else {
                item.cross_hyp
            };
            let cross = clamp_size(cross_target, item.min_cross, item.max_cross);
            let cross_off = match align {
                AlignItems::Center => (line_cross - cross) / 2.0,
                AlignItems::FlexEnd | AlignItems::End | AlignItems::SelfEnd => line_cross - cross,
                // Baseline alignment has no metrics in this draft box tree;
                // it falls back to the start edge.
                _ => 0.0,
            };
            // §9.6 aligns the item's **margin box** inside the line, so the
            // border box is inset by the item's cross-start margin.
            let (margin_main_start, margin_main_end) = item.margin_main;
            let margin_cross_start = item.margin_cross.0;
            let child = tree.get_mut(item.id).unwrap();
            child.layout_box.size = match main_axis {
                Axis::Horizontal => Size::new(item.base_main, cross),
                Axis::Vertical => Size::new(cross, item.base_main),
            };
            // The cursor sits on the item's main-start margin edge, so the
            // border box starts one main-start margin in — and, when packing
            // in reverse, ends one main-end margin back from it.
            let origin_main = if reverse_pack {
                main_cursor - margin_main_end - item.base_main
            } else {
                main_cursor + margin_main_start
            };
            child.layout_box.origin = child.layout_box.origin.set_main(origin_main, main_axis);
            child.layout_box.origin = child.layout_box.origin.set_cross(line_cross_start + cross_off + margin_cross_start, main_axis);
            child.layout_box.update_rects();
            main_cursor += dir * (outer_main(item) + gap + extra_gap);
        }
        lines_cross.push(line_cross);
        cross_cursor += csign * (line_cross + gap + line_gap_extra);
    }

    // ---- 6. Lay out each item's children inside the item's content box.
    for line in &lines {
        for item in line.iter() {
            layout_flex_item_children(tree, item.id);
        }
    }

    // ---- 7. Container size: the main size property (a block-level flex
    // container with an automatic main size fills its containing block), and
    // an automatic cross size shrink-wraps the flex lines.
    //
    // This step sizes the container's **own** box, so it resolves against the
    // containing block handed in (step 0's `content_box` is the space the
    // *items* get, not the space the container gets). `layout_box.size` is
    // the border-box size, which is why the automatic cross size adds the
    // container's padding and border back on.
    let content_cross: f32 = lines_cross.iter().sum::<f32>() + gap * (lines.len() as f32 - 1.0).max(0.0);
    let mut node = tree.get(node_id).cloned().unwrap();
    let (w, h) = match main_axis {
        Axis::Horizontal => {
            let w = match node.style.width {
                Width::Auto => containing_block.width(),
                Width::Length(l) => l,
                Width::Percentage(p) => containing_block.width() * p / 100.0,
            };
            let h = match node.style.height {
                Height::Auto => content_cross + node.style.padding.top + node.style.padding.bottom + node.style.border.top + node.style.border.bottom,
                Height::Length(l) => l,
                Height::Percentage(p) => containing_block.cross_size(main_axis) * p / 100.0,
            };
            (w, h)
        }
        Axis::Vertical => {
            let w = match node.style.width {
                Width::Auto => content_cross + node.style.padding.left + node.style.padding.right + node.style.border.left + node.style.border.right,
                Width::Length(l) => l,
                Width::Percentage(p) => containing_block.cross_size(main_axis) * p / 100.0,
            };
            let h = match node.style.height {
                Height::Auto => containing_block.height(),
                Height::Length(l) => l,
                Height::Percentage(p) => containing_block.height() * p / 100.0,
            };
            (w, h)
        }
    };
    node.layout_box.origin = containing_block.origin;
    node.layout_box.size = Size::new(w, h);
    node.layout_box.update_rects();
    tree.nodes[node_id.0] = node;
}

/// Lay out a flex item's children inside the item's content box.
///
/// `BoxTree::layout` walks from the root and its block pass repositions a
/// box from its parent's content box, which would undo the position flex just
/// assigned — so an item's children are stacked here instead. A nested flex
/// or grid item recurses into the matching engine with the item's content box
/// as its containing block (css-flexbox-1 §4.1: a flex item that is itself a
/// flex container establishes a new flex formatting context).
fn layout_flex_item_children(tree: &mut BoxTree, item_id: BoxNodeId) {
    let Some(item) = tree.get(item_id) else { return };
    let inset_left = item.style.padding.left + item.style.border.left;
    let inset_top = item.style.padding.top + item.style.border.top;
    let content_w = (item.layout_box.size.width
        - inset_left
        - item.style.padding.right
        - item.style.border.right)
        .max(0.0);
    let content_h = (item.layout_box.size.height
        - inset_top
        - item.style.padding.bottom
        - item.style.border.bottom)
        .max(0.0);
    let content = Rect::new(
        Point::new(item.layout_box.origin.x + inset_left, item.layout_box.origin.y + inset_top),
        Size::new(content_w, content_h),
    );
    // A nested flex or grid item establishes its own formatting context: its
    // children belong to that engine, laid out against the item's content
    // box (css-flexbox-1 §4.1). The outer flex algorithm already decided the
    // item's own box, so the nested engine's container-sizing step is undone
    // afterwards — it would otherwise shrink the item to its content box.
    match item.box_type {
        BoxType::Flex => {
            let saved = item.layout_box.clone();
            layout_flex(tree, item_id, content);
            if let Some(n) = tree.get_mut(item_id) {
                n.layout_box = saved;
                n.layout_box.update_rects();
            }
            return;
        }
        BoxType::Grid => {
            let saved = item.layout_box.clone();
            layout_grid(tree, item_id, content);
            if let Some(n) = tree.get_mut(item_id) {
                n.layout_box = saved;
                n.layout_box.update_rects();
            }
            return;
        }
        _ => {}
    }
    let mut children = Vec::new();
    let mut child_id = item.first_child;
    while let Some(id) = child_id {
        let next = tree.get(id).map(|c| c.next_sibling);
        children.push(id);
        child_id = next.unwrap_or(None);
    }
    let mut block_cursor = content.origin.y;
    for child_id in children {
        let Some(child) = tree.get(child_id) else { continue };
        if !matches!(
            child.box_type,
            BoxType::Block | BoxType::Flex | BoxType::Grid | BoxType::Table
        ) {
            continue;
        }
        match child.box_type {
            BoxType::Flex => layout_flex(tree, child_id, content),
            BoxType::Grid => layout_grid(tree, child_id, content),
            _ => {
                // Block-flow stacking inside the item's content box.
                let w = match child.style.width {
                    Width::Length(l) => l,
                    Width::Percentage(p) => content_w * p / 100.0,
                    Width::Auto => content_w,
                };
                let h = match child.style.height {
                    Height::Length(l) => l,
                    Height::Percentage(p) => content_h * p / 100.0,
                    Height::Auto => content_main_size(tree, child_id, Axis::Vertical),
                };
                let mut node = tree.get(child_id).unwrap().clone();
                node.layout_box.size = Size::new(w, h);
                node.layout_box.origin = Point::new(content.origin.x, block_cursor);
                node.layout_box.update_rects();
                tree.nodes[child_id.0] = node;
                layout_flex_item_children(tree, child_id);
                block_cursor += h;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_tree::{BoxTree, BoxNodeId, BoxType, BoxStyle, FlexStyle, FlexDirection, JustifyContent, Width, Height};
    use crate::geom::{Rect, Point, Size};

    fn make_flex_container(direction: FlexDirection, justify: JustifyContent, gap: f32) -> (BoxTree, BoxNodeId) {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction,
                justify_content: justify,
                gap,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);

        let item_style = BoxStyle {
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        for _ in 0..3 {
            tree.create_node(container, BoxType::Block, item_style.clone());
        }
        (tree, container)
    }

    #[test]
    fn flex_row_justify_start() {
        let (mut tree, container) = make_flex_container(FlexDirection::Row, JustifyContent::FlexStart, 10.0);
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let container_node = tree.get(container).unwrap();
        assert_eq!(container_node.layout_box.size.width, 800.0);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert_eq!(children[1].layout_box.origin.x, 110.0);
        assert_eq!(children[2].layout_box.origin.x, 220.0);
    }

    #[test]
    fn flex_row_justify_center() {
        let (mut tree, container) = make_flex_container(FlexDirection::Row, JustifyContent::Center, 10.0);
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        let total_items_width = 300.0;
        let total_gap = 20.0;
        let expected_start = (800.0 - total_items_width - total_gap) / 2.0;
        assert!((children[0].layout_box.origin.x - expected_start).abs() < 0.1);
    }

    #[test]
    fn flex_row_justify_space_between() {
        let (mut tree, container) = make_flex_container(FlexDirection::Row, JustifyContent::SpaceBetween, 0.0);
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert_eq!(children[2].layout_box.origin.x + children[2].layout_box.size.width, 800.0);
    }

    #[test]
    fn flex_column_direction() {
        let (mut tree, container) = make_flex_container(FlexDirection::Column, JustifyContent::FlexStart, 10.0);
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        assert_eq!(children[0].layout_box.origin.y, 0.0);
        assert_eq!(children[1].layout_box.origin.y, 60.0);
        assert_eq!(children[2].layout_box.origin.y, 120.0);
    }

    #[test]
    fn flex_grow_distributes_space() {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction: FlexDirection::Row,
                justify_content: JustifyContent::FlexStart,
                gap: 0.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);

        let item1_style = BoxStyle {
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            flex: FlexStyle { grow: 1.0, ..Default::default() },
            ..Default::default()
        };
        let item2_style = BoxStyle {
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            flex: FlexStyle { grow: 2.0, ..Default::default() },
            ..Default::default()
        };
        tree.create_node(container, BoxType::Block, item1_style);
        tree.create_node(container, BoxType::Block, item2_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        let total_flex = 3.0;
        let free_space = 800.0 - 200.0;
        let expected1 = 100.0 + free_space * (1.0 / total_flex);
        let expected2 = 100.0 + free_space * (2.0 / total_flex);
        assert!((children[0].layout_box.size.width - expected1).abs() < 0.1);
        assert!((children[1].layout_box.size.width - expected2).abs() < 0.1);
    }

    #[test]
    fn flex_wrap_basic() {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction: FlexDirection::Row,
                wrap: FlexWrap::Wrap,
                justify_content: JustifyContent::FlexStart,
                gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(300.0),
            height: Height::Auto,
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);

        let item_style = BoxStyle {
            width: Width::Length(120.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        for _ in 0..4 {
            tree.create_node(container, BoxType::Block, item_style.clone());
        }

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(300.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children: Vec<_> = tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect();
        assert_eq!(children[0].layout_box.origin.y, 0.0);
        assert_eq!(children[1].layout_box.origin.y, 0.0);
        assert_eq!(children[2].layout_box.origin.y, 60.0);
        assert_eq!(children[3].layout_box.origin.y, 60.0);
    }

    /// A flex container with the given style and one item per `(w, h, flex)`
    /// triple, laid out in a `cb_w` × `cb_h` containing block.
    fn flex_tree(
        container_flex: FlexStyle,
        cb_w: f32,
        cb_h: f32,
        items: &[(Width, Height, FlexStyle)],
    ) -> (BoxTree, BoxNodeId) {
        let mut tree = BoxTree::new();
        let container = tree.create_node(
            tree.root,
            BoxType::Flex,
            BoxStyle {
                display: crate::box_tree::DisplayType::Flex,
                flex: container_flex,
                width: Width::Length(cb_w),
                height: Height::Length(cb_h),
                ..Default::default()
            },
        );
        for (w, h, flex) in items {
            tree.create_node(
                container,
                BoxType::Block,
                BoxStyle {
                    width: w.clone(),
                    height: h.clone(),
                    flex: flex.clone(),
                    ..Default::default()
                },
            );
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(cb_w, cb_h));
        layout_flex(&mut tree, container, cb);
        (tree, container)
    }

    fn kids<'a>(tree: &'a BoxTree, container: BoxNodeId) -> Vec<&'a crate::box_tree::BoxNode> {
        tree.child_ids(container).iter().map(|id| tree.get(*id).unwrap()).collect()
    }

    #[test]
    fn align_items_stretch_fills_line_cross_size() {
        // An automatic cross size stretches to the line's cross size; a
        // definite one keeps its own (css-flexbox-1 §8.3).
        let (tree, c) = flex_tree(
            FlexStyle { align_items: AlignItems::Stretch, ..Default::default() },
            400.0,
            200.0,
            &[
                (Width::Length(100.0), Height::Auto, FlexStyle::default()),
                (Width::Length(100.0), Height::Length(120.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        assert_eq!(kids[0].layout_box.size.height, 120.0);
        assert_eq!(kids[1].layout_box.size.height, 120.0);
    }

    #[test]
    fn align_items_normal_behaves_as_stretch() {
        // `normal` on the container behaves as `stretch` (css-flexbox-1 §8.3).
        let (tree, c) = flex_tree(
            FlexStyle { align_items: AlignItems::Normal, ..Default::default() },
            400.0,
            200.0,
            &[
                (Width::Length(100.0), Height::Auto, FlexStyle::default()),
                (Width::Length(100.0), Height::Length(90.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        assert_eq!(kids[0].layout_box.size.height, 90.0);
    }

    #[test]
    fn align_self_overrides_container_align_items() {
        // The item's own `align-self` wins over the container's `align-items`
        // (css-flexbox-1 §8.3).
        let (tree, c) = flex_tree(
            FlexStyle { align_items: AlignItems::FlexStart, ..Default::default() },
            400.0,
            200.0,
            &[
                (
                    Width::Length(100.0),
                    Height::Length(40.0),
                    FlexStyle { align_self: AlignItems::Center, ..Default::default() },
                ),
                (
                    Width::Length(100.0),
                    Height::Length(100.0),
                    FlexStyle { align_self: AlignItems::FlexEnd, ..Default::default() },
                ),
            ],
        );
        let kids = kids(&tree, c);
        // Line cross size is 100: the 40px item centers at (100-40)/2, the
        // 100px item ends flush with the line's cross-end edge.
        assert_eq!(kids[0].layout_box.origin.y, 30.0);
        assert_eq!(kids[1].layout_box.origin.y, 0.0);
    }

    #[test]
    fn align_content_center_distributes_lines() {
        // Two 50px lines plus a 10px gap in a 200px-tall container: 90px of
        // free space, centered (css-flexbox-1 §8.4).
        let (tree, c) = flex_tree(
            FlexStyle {
                wrap: FlexWrap::Wrap,
                gap: 10.0,
                align_content: AlignContent::Center,
                ..Default::default()
            },
            300.0,
            200.0,
            &[
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        assert_eq!(kids[0].layout_box.origin.y, 45.0);
        assert_eq!(kids[2].layout_box.origin.y, 105.0);
    }

    #[test]
    fn align_content_space_between_distributes_lines() {
        let (tree, c) = flex_tree(
            FlexStyle {
                wrap: FlexWrap::Wrap,
                gap: 10.0,
                align_content: AlignContent::SpaceBetween,
                ..Default::default()
            },
            300.0,
            200.0,
            &[
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        // 90px of free space all goes between the two lines.
        assert_eq!(kids[0].layout_box.origin.y, 0.0);
        assert_eq!(kids[2].layout_box.origin.y, 150.0);
    }

    #[test]
    fn align_content_normal_stacks_lines_from_cross_start() {
        // `normal` performs no distribution: lines stack from the cross-start
        // edge (css-flexbox-1 §8.4).
        let (tree, c) = flex_tree(
            FlexStyle { wrap: FlexWrap::Wrap, gap: 10.0, ..Default::default() },
            300.0,
            200.0,
            &[
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(120.0), Height::Length(50.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        assert_eq!(kids[0].layout_box.origin.y, 0.0);
        assert_eq!(kids[2].layout_box.origin.y, 60.0);
    }

    #[test]
    fn order_reorders_items_stably() {
        // Items are laid out in ascending `order`; ties keep document order
        // (css-flexbox-1 §5.4).
        let (tree, c) = flex_tree(
            FlexStyle::default(),
            400.0,
            200.0,
            &[
                (Width::Length(100.0), Height::Length(50.0), FlexStyle { order: 2, ..Default::default() }),
                (Width::Length(100.0), Height::Length(50.0), FlexStyle { order: 0, ..Default::default() }),
                (Width::Length(100.0), Height::Length(50.0), FlexStyle { order: 1, ..Default::default() }),
                (Width::Length(100.0), Height::Length(50.0), FlexStyle { order: 1, ..Default::default() }),
            ],
        );
        let kids = kids(&tree, c);
        // Layout order is B, C, D, A.
        assert_eq!(kids[0].layout_box.origin.x, 300.0);
        assert_eq!(kids[1].layout_box.origin.x, 0.0);
        assert_eq!(kids[2].layout_box.origin.x, 100.0);
        assert_eq!(kids[3].layout_box.origin.x, 200.0);
    }

    #[test]
    fn shrink_is_weighted_by_base_size() {
        // The scaled shrink factor is shrink × base size (css-flexbox-1
        // §9.7): of 200px of overflow, the 300px item gives up 150px and the
        // 100px item 50px — not 100px each.
        let (tree, c) = flex_tree(
            FlexStyle::default(),
            200.0,
            200.0,
            &[
                (Width::Length(300.0), Height::Length(50.0), FlexStyle { shrink: 1.0, ..Default::default() }),
                (Width::Length(100.0), Height::Length(50.0), FlexStyle { shrink: 1.0, ..Default::default() }),
            ],
        );
        let kids = kids(&tree, c);
        assert!((kids[0].layout_box.size.width - 150.0).abs() < 0.01);
        assert!((kids[1].layout_box.size.width - 50.0).abs() < 0.01);
    }

    #[test]
    fn flex_basis_auto_falls_back_to_main_size_then_content() {
        // `flex-basis: auto` uses the main size property, and that falling
        // back to the content size (css-flexbox-1 §7.1).
        let mut tree = BoxTree::new();
        let container = tree.create_node(
            tree.root,
            BoxType::Flex,
            BoxStyle {
                display: crate::box_tree::DisplayType::Flex,
                flex: FlexStyle::default(),
                width: Width::Length(600.0),
                height: Height::Length(200.0),
                ..Default::default()
            },
        );
        // Explicit main size property.
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle { width: Width::Length(120.0), height: Height::Length(50.0), ..Default::default() },
        );
        // No main size property, no children: the content size is 0.
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle { width: Width::Auto, height: Height::Length(50.0), ..Default::default() },
        );
        // No main size property, one child: the content size is the child's.
        let nested = tree.create_node(
            container,
            BoxType::Block,
            BoxStyle { width: Width::Auto, height: Height::Length(50.0), ..Default::default() },
        );
        tree.create_node(
            nested,
            BoxType::Block,
            BoxStyle { width: Width::Length(70.0), height: Height::Length(20.0), ..Default::default() },
        );
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(600.0, 200.0));
        layout_flex(&mut tree, container, cb);

        let kids = kids(&tree, container);
        assert!((kids[0].layout_box.size.width - 120.0).abs() < 0.01);
        assert!((kids[1].layout_box.size.width - 0.0).abs() < 0.01);
        assert!((kids[2].layout_box.size.width - 70.0).abs() < 0.01);
    }

    #[test]
    fn min_max_clamp_the_used_flex_size() {
        // The used main size never leaves the item's min/max window
        // (css-sizing §4.5/§4.6).
        let (tree, c) = flex_tree(
            FlexStyle::default(),
            800.0,
            200.0,
            &[
                (Width::Length(500.0), Height::Length(50.0), FlexStyle::default()),
                (Width::Length(50.0), Height::Length(50.0), FlexStyle::default()),
            ],
        );
        let kids = kids(&tree, c);
        assert!((kids[0].layout_box.size.width - 500.0).abs() < 0.01);
        assert!((kids[1].layout_box.size.width - 50.0).abs() < 0.01);
    }

    #[test]
    fn max_width_clamps_flex_base_size() {
        let mut tree = BoxTree::new();
        let container = tree.create_node(
            tree.root,
            BoxType::Flex,
            BoxStyle {
                display: crate::box_tree::DisplayType::Flex,
                flex: FlexStyle::default(),
                width: Width::Length(800.0),
                height: Height::Length(200.0),
                ..Default::default()
            },
        );
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle {
                width: Width::Length(500.0),
                max_width: Width::Length(200.0),
                height: Height::Length(50.0),
                ..Default::default()
            },
        );
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle {
                width: Width::Length(50.0),
                min_width: Width::Length(80.0),
                height: Height::Length(50.0),
                ..Default::default()
            },
        );
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 200.0));
        layout_flex(&mut tree, container, cb);
        let kids = kids(&tree, container);
        assert!((kids[0].layout_box.size.width - 200.0).abs() < 0.01);
        assert!((kids[1].layout_box.size.width - 80.0).abs() < 0.01);
    }

    #[test]
    fn nested_flex_item_lays_out_its_children() {
        // A flex item that is itself a flex container establishes a new flex
        // formatting context; its children are laid out inside its content
        // box (css-flexbox-1 §4.1).
        let mut tree = BoxTree::new();
        let container = tree.create_node(
            tree.root,
            BoxType::Flex,
            BoxStyle {
                display: crate::box_tree::DisplayType::Flex,
                flex: FlexStyle::default(),
                width: Width::Length(800.0),
                height: Height::Length(600.0),
                ..Default::default()
            },
        );
        let nested = tree.create_node(
            container,
            BoxType::Flex,
            BoxStyle {
                display: crate::box_tree::DisplayType::Flex,
                flex: FlexStyle::default(),
                width: Width::Length(400.0),
                height: Height::Length(200.0),
                ..Default::default()
            },
        );
        for _ in 0..2 {
            tree.create_node(
                nested,
                BoxType::Block,
                BoxStyle {
                    width: Width::Length(100.0),
                    height: Height::Length(50.0),
                    ..Default::default()
                },
            );
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let nested_kids = kids(&tree, nested);
        assert_eq!(nested_kids.len(), 2);
        assert_eq!(nested_kids[0].layout_box.origin.x, 0.0);
        assert_eq!(nested_kids[0].layout_box.origin.y, 0.0);
        assert_eq!(nested_kids[1].layout_box.origin.x, 100.0);
        assert_eq!(nested_kids[1].layout_box.origin.y, 0.0);
        assert!((nested_kids[0].layout_box.size.width - 100.0).abs() < 0.01);
    }

    // ---- W194A: the flex container's content box is the items' containing
    // block (css-flexbox-1 §9.2). Every test below fails on the pre-fix
    // engine, which measured the available space on the rect handed in and so
    // let items sit under the container's own padding and border.

    #[test]
    fn flex_container_padding_border_insets_items() {
        // Row direction: the content box is the rect handed in inset by the
        // container's padding and border on all four sides, and the items are
        // packed from its main-start / cross-start edges.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction: FlexDirection::Row,
                gap: 0.0,
                ..Default::default()
            },
            width: Width::Length(400.0),
            height: Height::Length(200.0),
            padding: crate::box_tree::BoxEdges {
                top: 10.0,
                right: 20.0,
                bottom: 30.0,
                left: 40.0,
            },
            border: crate::box_tree::BoxEdges {
                top: 1.0,
                right: 2.0,
                bottom: 3.0,
                left: 4.0,
            },
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);
        for _ in 0..2 {
            tree.create_node(
                container,
                BoxType::Block,
                BoxStyle {
                    width: Width::Length(100.0),
                    height: Height::Length(50.0),
                    flex: FlexStyle {
                        grow: 1.0,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(400.0, 200.0));
        layout_flex(&mut tree, container, cb);

        let children = kids(&tree, container);
        // Content box: origin (40 + 4, 10 + 1) = (44, 11);
        // main size 400 - 40 - 4 - 20 - 2 = 334.
        let content_main = 400.0 - 40.0 - 4.0 - 20.0 - 2.0;
        let each = 100.0 + (content_main - 200.0) / 2.0;
        assert_eq!(children[0].layout_box.origin, Point::new(44.0, 11.0));
        assert_eq!(children[1].layout_box.origin, Point::new(44.0 + each, 11.0));
        assert!((children[0].layout_box.size.width - each).abs() < 0.01);
        assert!((children[1].layout_box.size.width - each).abs() < 0.01);
        // The container's own box is still sized against the rect handed in.
        let c = tree.get(container).unwrap();
        assert_eq!(c.layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(c.layout_box.size, Size::new(400.0, 200.0));
    }

    #[test]
    fn flex_container_padding_changes_line_breaking() {
        // §9.2 measures line lengths on the content box: 280px of content
        // width holds one 145px item plus the gap, not two, so four items
        // make four lines stacked from the content box's cross-start edge.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction: FlexDirection::Row,
                wrap: FlexWrap::Wrap,
                gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(300.0),
            height: Height::Auto,
            padding: crate::box_tree::BoxEdges {
                top: 10.0,
                right: 0.0,
                bottom: 0.0,
                left: 20.0,
            },
            border: crate::box_tree::BoxEdges {
                top: 1.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);
        for _ in 0..4 {
            tree.create_node(
                container,
                BoxType::Block,
                BoxStyle {
                    width: Width::Length(145.0),
                    height: Height::Length(50.0),
                    ..Default::default()
                },
            );
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(300.0, 600.0));
        layout_flex(&mut tree, container, cb);

        let children = kids(&tree, container);
        // Content box origin (20, 11); one item per line, 50px tall, 10px gap.
        assert_eq!(children[0].layout_box.origin, Point::new(20.0, 11.0));
        assert_eq!(children[1].layout_box.origin, Point::new(20.0, 71.0));
        assert_eq!(children[2].layout_box.origin, Point::new(20.0, 131.0));
        assert_eq!(children[3].layout_box.origin, Point::new(20.0, 191.0));
        // Automatic cross size shrink-wraps the lines, then adds the
        // container's own padding and border back on.
        let c = tree.get(container).unwrap();
        assert_eq!(c.layout_box.size, Size::new(300.0, 4.0 * 50.0 + 3.0 * 10.0 + 11.0));
    }

    #[test]
    fn flex_container_padding_column_axis() {
        // Column direction: the padding and border on the *block* axis are
        // the ones subtracted from the main size, and the items start at the
        // content box's main-start edge.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Flex,
            flex: FlexStyle {
                direction: FlexDirection::Column,
                gap: 0.0,
                ..Default::default()
            },
            width: Width::Length(200.0),
            height: Height::Length(400.0),
            padding: crate::box_tree::BoxEdges {
                top: 10.0,
                right: 0.0,
                bottom: 20.0,
                left: 0.0,
            },
            border: crate::box_tree::BoxEdges {
                top: 1.0,
                bottom: 2.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Flex, container_style);
        for _ in 0..3 {
            tree.create_node(
                container,
                BoxType::Block,
                BoxStyle {
                    width: Width::Length(100.0),
                    height: Height::Length(100.0),
                    flex: FlexStyle {
                        grow: 1.0,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(200.0, 400.0));
        layout_flex(&mut tree, container, cb);

        let children = kids(&tree, container);
        // Content main size 400 - 10 - 1 - 20 - 2 = 367; free space 67 split
        // three ways on top of each item's 100px base.
        let content_main = 400.0 - 10.0 - 1.0 - 20.0 - 2.0;
        let each = 100.0 + (content_main - 300.0) / 3.0;
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 11.0));
        assert!((children[1].layout_box.origin.y - (11.0 + each)).abs() < 0.01);
        assert!((children[2].layout_box.origin.y - (11.0 + 2.0 * each)).abs() < 0.01);
        for child in &children {
            assert!((child.layout_box.size.height - each).abs() < 0.01);
        }
    }
}