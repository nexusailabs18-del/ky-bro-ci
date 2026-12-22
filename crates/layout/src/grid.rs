use crate::box_tree::{
    BoxNodeId, BoxTree, GridAutoFlow, GridLine, GridStyle, Height, TrackSize, Width,
};
use crate::geom::{Point, Rect, Size};
use std::collections::HashMap;

/// Resolve one `<track-size>` to a used size in px.
///
/// `minmax()` collapses to its growth limit; the flexible case
/// (`minmax(…, <flex>)`) is distributed by [`resolve_axis_tracks`], the only
/// place that knows how much space is left once every base size is paid for.
/// `auto` / `min-content` / `max-content` need content measurement, which this
/// engine does not have — they resolve to 0 (see the M7 grid gap list).
fn resolve_track_size(track: &TrackSize, available: f32) -> f32 {
    match track {
        TrackSize::Auto => 0.0,
        TrackSize::MinContent => 0.0,
        TrackSize::MaxContent => 0.0,
        TrackSize::FitContent(l) => *l,
        TrackSize::Length(l) => *l,
        TrackSize::Percentage(p) => available * p / 100.0,
        TrackSize::Fraction(f) => available * f,
        TrackSize::MinMax(min, max) => {
            let min_size = resolve_track_size(min, available);
            let max_size = resolve_track_size(max, available);
            min_size.max(max_size)
        }
    }
}

/// True when the track grows with the leftover space — a bare `<flex>` or a
/// `minmax(…, <flex>)` (css-grid-1 §12.7).
fn is_flexible(track: &TrackSize) -> bool {
    match track {
        TrackSize::Fraction(_) => true,
        TrackSize::MinMax(_, max) => matches!(**max, TrackSize::Fraction(_)),
        _ => false,
    }
}

/// The `<flex>` factor of a flexible track (0 for every other track).
fn flex_factor(track: &TrackSize) -> f32 {
    match track {
        TrackSize::Fraction(f) => *f,
        TrackSize::MinMax(_, max) => match **max {
            TrackSize::Fraction(f) => f,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

/// The base size of a track: the `minmax()` minimum, 0 for a bare `<flex>`,
/// the resolved size for everything else (css-grid-1 §12.4/§12.7).
fn base_size(track: &TrackSize, available: f32) -> f32 {
    match track {
        TrackSize::Fraction(_) => 0.0,
        TrackSize::MinMax(min, _) => resolve_track_size(min, available),
        _ => resolve_track_size(track, available),
    }
}

/// Size one axis of the explicit grid: every track's base size is resolved
/// first, then the remaining space is split between the flexible ones in
/// proportion to their `<flex>` factor (css-grid-1 §12.7 "Find the Size of
/// an fr").
fn resolve_axis_tracks(tracks: &[TrackSize], gap: f32, available: f32) -> Vec<f32> {
    let gap_total = gap * tracks.len().saturating_sub(1) as f32;
    let bases: f32 = tracks.iter().map(|t| base_size(t, available)).sum();
    let total_fr: f32 = tracks.iter().map(flex_factor).sum();
    let free = (available - bases - gap_total).max(0.0);

    tracks
        .iter()
        .map(|track| {
            let base = base_size(track, available);
            if !is_flexible(track) {
                return base;
            }
            let share = if total_fr > 0.0 {
                free * flex_factor(track) / total_fr
            } else {
                0.0
            };
            base + share
        })
        .collect()
}

fn resolve_grid_tracks(grid_style: &GridStyle, containing_block: Rect) -> (Vec<f32>, Vec<f32>) {
    let column_sizes = resolve_axis_tracks(
        &grid_style.template_columns,
        grid_style.column_gap,
        containing_block.width(),
    );
    let row_sizes = resolve_axis_tracks(
        &grid_style.template_rows,
        grid_style.row_gap,
        containing_block.height(),
    );
    (column_sizes, row_sizes)
}

/// Normalize a css-grid-1 §8.3 line number to a 0-based track index.
///
/// `1` is the first line of the explicit grid; negative numbers count from the
/// end (`-1` is the last line). The result is clamped into `0..=track_count` —
/// an *end* line may legitimately sit one past the last track.
fn normalize_line(line: i32, track_count: usize) -> usize {
    let idx = if line > 0 {
        line as isize - 1
    } else if line < 0 {
        track_count as isize + line as isize
    } else {
        0
    };
    idx.clamp(0, track_count as isize) as usize
}

/// How many tracks one axis of a placement covers.
///
/// A `span <n>` on either side wins; two definite lines span everything
/// between them; anything else is a single track (css-grid-1 §8.3).
fn axis_span(start: &GridLine, end: &GridLine, track_count: usize) -> usize {
    if let Some(n) = start.span().or_else(|| end.span()) {
        return (n as usize).max(1).min(track_count.max(1));
    }
    match (start.line(), end.line()) {
        (Some(s), Some(e)) => {
            let (s, e) = (
                normalize_line(s, track_count),
                normalize_line(e, track_count),
            );
            e.saturating_sub(s).max(1)
        }
        _ => 1,
    }
}

/// Resolve one axis of a placement to `(start, span)`.
///
/// `start` is `None` when the axis carries no definite line and therefore has
/// to be positioned by the auto-placement algorithm. When only the *end* side
/// is definite (`span <n> / <line>`) the start is counted backwards from it.
fn resolve_axis(start: &GridLine, end: &GridLine, track_count: usize) -> (Option<usize>, usize) {
    let span = axis_span(start, end, track_count);
    match (start.line(), end.line()) {
        (Some(s), _) => (Some(normalize_line(s, track_count)), span),
        (None, Some(e)) => {
            let e = normalize_line(e, track_count);
            (Some(e.saturating_sub(span)), span)
        }
        (None, None) => (None, span),
    }
}

/// The named areas of the explicit grid (`grid-template-areas`), indexed by
/// name. Each entry is the half-open `[row_start, row_end) × [col_start,
/// col_end)` block of tracks the name covers (css-grid-1 §7.1).
type NamedAreas = HashMap<String, (usize, usize, usize, usize)>;

fn named_areas(grid_style: &GridStyle) -> NamedAreas {
    let mut areas: NamedAreas = HashMap::new();
    for (row, line) in grid_style.template_areas.iter().enumerate() {
        for (col, name) in line.split_whitespace().enumerate() {
            // `.` is the null-cell token; it never names an area.
            if name == "." {
                continue;
            }
            let area = areas
                .entry(name.to_string())
                .or_insert((row, row + 1, col, col + 1));
            area.1 = area.1.max(row + 1);
            area.3 = area.3.max(col + 1);
        }
    }
    areas
}

/// The named lines of one axis of the explicit grid: `lines[i]` are the
/// `<custom-ident>`s attached *before* track `i`, the final entry holds the
/// trailing names (css-grid-1 §7.2.2). Backed by
/// [`GridStyle::column_line_names`] / [`GridStyle::row_line_names`], which
/// [`crate::grid_map::grid_style`] fills from a css track list.
type NamedLines = [Vec<String>];

/// The named lines of one axis, normalized to `tracks.len() + 1` entries, so
/// a hand-built `GridStyle` with a short (or absent) list still resolves
/// sanely instead of mis-indexing.
fn axis_line_names(grid_style: &GridStyle, row_axis: bool, tracks: usize) -> Vec<Vec<String>> {
    let src = if row_axis {
        &grid_style.row_line_names
    } else {
        &grid_style.column_line_names
    };
    let mut out = src.clone();
    out.resize(tracks + 1, Vec::new());
    out
}

/// The 1-based line numbers carrying `name`, in grid order.
fn lines_named(lines: &NamedLines, name: &str) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, names)| names.iter().any(|n| n == name))
        .map(|(i, _)| i + 1)
        .collect()
}

/// The `n`th of `named` — 1-based, negative counting back from the end — or
/// `None` when `n` runs past the lines that carry the name (`0` is not a
/// valid line either). The caller degrades that case to `auto`: this engine
/// does not synthesize the implicit lines css-grid-1 §8.1 assumes exist.
fn nth_named_line(named: &[usize], n: i32) -> Option<usize> {
    let len = named.len() as isize;
    let idx = if n > 0 {
        n as isize - 1
    } else if n < 0 {
        len + n as isize
    } else {
        return None;
    };
    if idx < 0 || idx >= len {
        return None;
    }
    Some(named[idx as usize])
}

/// Resolve one `<grid-line>` against the named areas and the named lines of
/// the explicit grid.
///
/// A `<custom-ident>` that names an area resolves to that area's edges; one
/// that names no area must match a line of the track list, where a bare name
/// is the *first* line carrying it (css-grid-1 §8.3: `grid-column-start: C`
/// on the spec's A/B/C grid is line 3) and `LineNamed(n, name)` counts only
/// the lines carrying `name` (`B 2` is line 5 there). A name that matches
/// nothing falls back to `auto` (css-grid-1 §8.1: "if a name is given as a
/// `<custom-ident>`, only lines with that name are counted" — the implicit
/// lines the spec assumes are the M7 grid gap here). Named lines come back as
/// 1-based line numbers so the rest of the placement code only ever deals
/// with numbers and spans.
fn resolve_named(
    line: &GridLine,
    areas: &NamedAreas,
    lines: &NamedLines,
    row_axis: bool,
    is_start: bool,
) -> GridLine {
    let Some(name) = line.name() else {
        return line.clone();
    };
    // A `<custom-ident>` that names an area resolves to that area's edges.
    // (Area names are not line names — css-grid-1 §7.3.2 only implicitly
    // names their `<name>-start` / `<name>-end` lines, which this engine
    // does not synthesize yet.)
    if let Some(&(row_start, row_end, col_start, col_end)) = areas.get(name) {
        let track = if row_axis {
            if is_start {
                row_start
            } else {
                row_end
            }
        } else if is_start {
            col_start
        } else {
            col_end
        };
        let n = track as i32 + 1;
        return match line.span() {
            Some(span) => GridLine::LineSpan(n, span),
            None => GridLine::Line(n),
        };
    }
    // Otherwise the name must match a line of the track list.
    let named = lines_named(lines, name);
    let resolved = match line {
        GridLine::LineNamed(n, _) => nth_named_line(&named, *n),
        _ => named.first().copied(),
    };
    match resolved {
        Some(n) => match line.span() {
            Some(span) => GridLine::LineSpan(n as i32, span),
            None => GridLine::Line(n as i32),
        },
        // No line carries the name: a span keeps its span (css-grid-1 §8.1
        // counts the implicit lines for `span <n> <ident>`), everything else
        // degrades to `auto`.
        None => match line.span() {
            Some(span) => GridLine::Span(span),
            None => GridLine::Auto,
        },
    }
}

/// True when every cell of the half-open `rows × cols` block is inside the
/// grid matrix and still unoccupied. Out-of-bounds counts as occupied, so a
/// placement never silently escapes the explicit grid.
fn area_is_free(
    grid: &[Vec<Option<BoxNodeId>>],
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
) -> bool {
    for row in row_start..row_end {
        for col in col_start..col_end {
            match grid.get(row).and_then(|r| r.get(col)) {
                Some(cell) if cell.is_none() => {}
                _ => return false,
            }
        }
    }
    true
}

/// The auto-placement cursor after an item was placed at `(row, col)`: the end
/// of its grid area in the flow direction, wrapping to the next row/column
/// when the axis overflows (css-grid-1 §8.5).
fn advance_cursor(
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
    rows: usize,
    cols: usize,
    row_major: bool,
) -> (usize, usize) {
    if row_major {
        let col = col + col_span;
        if col >= cols {
            (row + 1, 0)
        } else {
            (row, col)
        }
    } else {
        let row = row + row_span;
        if row >= rows {
            (0, col + 1)
        } else {
            (row, col)
        }
    }
}

/// Find the top-left corner of a free `row_span × col_span` area for an item
/// that is not definitely placed on both axes (css-grid-1 §8.5).
///
/// The scan walks the grid in flow order starting at the auto-placement
/// cursor — or at the origin for `dense` packing. An axis that *is* definite is
/// pinned and only the other one moves. When no free area is left inside the
/// explicit grid the position is clamped into the last tracks: the engine does
/// not grow the implicit grid yet (see the M7 grid gap list).
#[allow(clippy::too_many_arguments)]
fn auto_place(
    grid: &[Vec<Option<BoxNodeId>>],
    rows: usize,
    cols: usize,
    row_span: usize,
    col_span: usize,
    row_pin: Option<usize>,
    col_pin: Option<usize>,
    row_major: bool,
    dense: bool,
    cursor_row: usize,
    cursor_col: usize,
) -> (usize, usize) {
    if rows == 0 || cols == 0 {
        return (0, 0);
    }
    let (cursor_row, cursor_col) = if dense {
        (0, 0)
    } else {
        (cursor_row.min(rows - 1), cursor_col.min(cols - 1))
    };
    let start_row = row_pin.unwrap_or(cursor_row);
    let start_col = col_pin.unwrap_or(cursor_col);

    let fits = |row: usize, col: usize| {
        let row_end = (row + row_span).min(rows);
        let col_end = (col + col_span).min(cols);
        row_end > row && col_end > col && area_is_free(grid, row, row_end, col, col_end)
    };

    match (row_pin, col_pin) {
        // Both axes free: walk the grid in flow order from the cursor.
        (None, None) => {
            if row_major {
                for row in start_row..rows {
                    let from = if row == start_row { start_col } else { 0 };
                    for col in from..cols {
                        if fits(row, col) {
                            return (row, col);
                        }
                    }
                }
            } else {
                for col in start_col..cols {
                    let from = if col == start_col { start_row } else { 0 };
                    for row in from..rows {
                        if fits(row, col) {
                            return (row, col);
                        }
                    }
                }
            }
        }
        // Row pinned: only the column moves, from the cursor's column.
        (Some(row), _) => {
            for col in start_col..cols {
                if fits(row, col) {
                    return (row, col);
                }
            }
        }
        // Column pinned: only the row moves, from the cursor's row.
        (_, Some(col)) => {
            for row in start_row..rows {
                if fits(row, col) {
                    return (row, col);
                }
            }
        }
    }

    let row = row_pin
        .unwrap_or_else(|| rows.saturating_sub(row_span))
        .min(rows - 1);
    let col = col_pin
        .unwrap_or_else(|| cols.saturating_sub(col_span))
        .min(cols - 1);
    (row, col)
}

fn place_grid_items(
    tree: &mut BoxTree,
    node_id: BoxNodeId,
    column_sizes: &[f32],
    row_sizes: &[f32],
    grid_style: &GridStyle,
    containing_block: Rect,
) {
    let node = tree.get(node_id).cloned();
    let Some(node) = node else {
        return;
    };

    let cols = column_sizes.len();
    let rows = row_sizes.len();
    if cols == 0 || rows == 0 {
        // No explicit tracks to place against — the engine does not synthesize
        // implicit tracks yet, so there is nothing to do.
        return;
    }

    let areas = named_areas(grid_style);
    let column_lines = axis_line_names(grid_style, false, cols);
    let row_lines = axis_line_names(grid_style, true, rows);
    let row_major = !matches!(
        grid_style.auto_flow,
        GridAutoFlow::Column | GridAutoFlow::ColumnDense
    );
    let dense = matches!(
        grid_style.auto_flow,
        GridAutoFlow::Dense | GridAutoFlow::RowDense | GridAutoFlow::ColumnDense
    );

    let mut grid: Vec<Vec<Option<BoxNodeId>>> = vec![vec![None; cols]; rows];
    let mut cursor = (0usize, 0usize);
    // (child, row_start, row_end, col_start, col_end) — grid lines, end exclusive.
    let mut placements: Vec<(BoxNodeId, usize, usize, usize, usize)> = Vec::new();

    let mut child_id = node.first_child;
    while let Some(id) = child_id {
        let child = tree.get(id).cloned();
        let next = child.as_ref().map(|c| c.next_sibling).unwrap_or(None);
        let Some(child) = child else { child_id = next; continue; };

        let col_start = resolve_named(&child.style.grid_column_start, &areas, &column_lines, false, true);
        let col_end = resolve_named(&child.style.grid_column_end, &areas, &column_lines, false, false);
        let row_start = resolve_named(&child.style.grid_row_start, &areas, &row_lines, true, true);
        let row_end = resolve_named(&child.style.grid_row_end, &areas, &row_lines, true, false);

        let (row_pin, row_span) = resolve_axis(&row_start, &row_end, rows);
        let (col_pin, col_span) = resolve_axis(&col_start, &col_end, cols);

        let (row, col) = match (row_pin, col_pin) {
            // Definite on both axes: place exactly where it was asked for.
            (Some(row), Some(col)) => (row, col),
            _ => auto_place(
                &grid, rows, cols, row_span, col_span, row_pin, col_pin, row_major, dense,
                cursor.0, cursor.1,
            ),
        };

        let row_end = (row + row_span).min(rows);
        let col_end = (col + col_span).min(cols);
        for r in row..row_end {
            for c in col..col_end {
                grid[r][c] = Some(id);
            }
        }
        placements.push((id, row, row_end, col, col_end));
        cursor = advance_cursor(row, col, row_span, col_span, rows, cols, row_major);
        child_id = next;
    }

    // Track offsets: origin of each track line.
    let mut col_offsets = Vec::with_capacity(column_sizes.len() + 1);
    let mut x = containing_block.origin.x;
    for &w in column_sizes.iter() {
        col_offsets.push(x);
        x += w + grid_style.column_gap;
    }
    col_offsets.push(x - grid_style.column_gap);
    let mut row_offsets = Vec::with_capacity(row_sizes.len() + 1);
    let mut y = containing_block.origin.y;
    for &h in row_sizes.iter() {
        row_offsets.push(y);
        y += h + grid_style.row_gap;
    }
    row_offsets.push(y - grid_style.row_gap);

    for (child_id, row_start, row_end, col_start, col_end) in placements {
        let child = tree.get_mut(child_id).unwrap();
        let w: f32 = column_sizes[col_start..col_end].iter().sum::<f32>()
            + grid_style.column_gap * (col_end - col_start - 1) as f32;
        let h: f32 = row_sizes[row_start..row_end].iter().sum::<f32>()
            + grid_style.row_gap * (row_end - row_start - 1) as f32;
        child.layout_box.origin = Point::new(col_offsets[col_start], row_offsets[row_start]);
        child.layout_box.size = Size::new(w, h);
        child.layout_box.update_rects();
    }
}

pub fn layout_grid(tree: &mut BoxTree, node_id: BoxNodeId, containing_block: Rect) {
    let node = tree.get(node_id).cloned();
    let Some(mut node) = node else {
        return;
    };

    // ---- 0. The grid container's content box is the space its tracks and
    // items get. css-grid-1 §7.2.1 ("available grid space"): "If the grid
    // container's size is definite, then use the size of its content box",
    // and §10.5 aligns the tracks "within the content box" — the same
    // content-edge rule block containers follow (css-sizing-3 §3.3: the
    // `width`/`height` properties apply to the content box). The rect handed
    // in is the space available to the container itself — its parent's
    // content box — so the tracks' space is that rect inset by the
    // container's own padding and border. The container's own margins are not
    // modelled by this engine — a separate, pre-existing gap.
    let pad = &node.style.padding;
    let bord = &node.style.border;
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

    let grid_style = node.style.grid.clone();
    let (column_sizes, row_sizes) = resolve_grid_tracks(&grid_style, content_box);

    place_grid_items(
        tree,
        node_id,
        &column_sizes,
        &row_sizes,
        &grid_style,
        content_box,
    );

    let total_width: f32 = column_sizes.iter().sum::<f32>()
        + grid_style.column_gap * (column_sizes.len().saturating_sub(1) as f32);
    let total_height: f32 = row_sizes.iter().sum::<f32>()
        + grid_style.row_gap * (row_sizes.len().saturating_sub(1) as f32);

    // The container's **own** box is sized against the containing block handed
    // in (step 0's `content_box` is the space the *tracks* get, not the space
    // the container gets). `layout_box.size` is the border-box size, which is
    // why the automatic sizes add the container's padding and border back on.
    let content_width = match node.style.width {
        Width::Auto => {
            total_width
                + node.style.padding.left
                + node.style.padding.right
                + node.style.border.left
                + node.style.border.right
        }
        Width::Length(l) => l,
        Width::Percentage(p) => containing_block.width() * p / 100.0,
    };
    let content_height = match node.style.height {
        Height::Auto => {
            total_height
                + node.style.padding.top
                + node.style.padding.bottom
                + node.style.border.top
                + node.style.border.bottom
        }
        Height::Length(l) => l,
        Height::Percentage(p) => containing_block.height() * p / 100.0,
    };

    node.layout_box.origin = containing_block.origin;
    node.layout_box.size = Size::new(content_width, content_height);
    node.layout_box.update_rects();
    tree.nodes[node_id.0] = node;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_tree::{
        BoxNodeId, BoxStyle, BoxTree, BoxType, GridLine, GridStyle, Height, TrackSize, Width,
    };
    use crate::geom::{Point, Rect, Size};

    fn make_grid_container(columns: Vec<TrackSize>, rows: Vec<TrackSize>) -> (BoxTree, BoxNodeId) {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: columns,
                template_rows: rows,
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);

        let item_style = BoxStyle {
            width: Width::Auto,
            height: Height::Auto,
            ..Default::default()
        };
        for _ in 0..4 {
            tree.create_node(container, BoxType::Block, item_style.clone());
        }
        (tree, container)
    }

    #[test]
    fn grid_fixed_tracks() {
        let (mut tree, container) = make_grid_container(
            vec![TrackSize::Length(200.0), TrackSize::Length(200.0)],
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
        );
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_grid(&mut tree, container, cb);

        let children: Vec<_> = tree
            .child_ids(container)
            .iter()
            .map(|id| tree.get(*id).unwrap())
            .collect();
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[0].layout_box.size, Size::new(200.0, 100.0));
        assert_eq!(children[1].layout_box.origin, Point::new(210.0, 0.0));
        assert_eq!(children[2].layout_box.origin, Point::new(0.0, 110.0));
        assert_eq!(children[3].layout_box.origin, Point::new(210.0, 110.0));
    }

    #[test]
    fn grid_fr_tracks() {
        let (mut tree, container) = make_grid_container(
            vec![TrackSize::Fraction(1.0), TrackSize::Fraction(2.0)],
            vec![TrackSize::Fraction(1.0)],
        );
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_grid(&mut tree, container, cb);

        let children: Vec<_> = tree
            .child_ids(container)
            .iter()
            .map(|id| tree.get(*id).unwrap())
            .collect();
        assert!((children[0].layout_box.size.width - 263.33).abs() < 1.0);
        assert!((children[1].layout_box.size.width - 526.66).abs() < 1.0);
    }

    #[test]
    fn grid_auto_placement_row() {
        let (mut tree, container) = make_grid_container(
            vec![TrackSize::Length(150.0), TrackSize::Length(150.0)],
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
        );
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_grid(&mut tree, container, cb);

        let children: Vec<_> = tree
            .child_ids(container)
            .iter()
            .map(|id| tree.get(*id).unwrap())
            .collect();
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[1].layout_box.origin, Point::new(160.0, 0.0));
        assert_eq!(children[2].layout_box.origin, Point::new(0.0, 110.0));
        assert_eq!(children[3].layout_box.origin, Point::new(160.0, 110.0));
    }

    #[test]
    fn grid_span_columns() {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                ],
                template_rows: vec![TrackSize::Length(100.0)],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);

        let item1_style = BoxStyle {
            width: Width::Auto,
            height: Height::Auto,
            // `grid-column: 1 / 3` — tracks 0..2 (1-based grid lines).
            grid_column_start: GridLine::Line(1),
            grid_column_end: GridLine::Line(3),
            ..Default::default()
        };
        let item2_style = BoxStyle {
            width: Width::Auto,
            height: Height::Auto,
            grid_column_start: GridLine::Line(3),
            grid_column_end: GridLine::Line(4),
            ..Default::default()
        };
        tree.create_node(container, BoxType::Block, item1_style);
        tree.create_node(container, BoxType::Block, item2_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_grid(&mut tree, container, cb);

        let children: Vec<_> = tree
            .child_ids(container)
            .iter()
            .map(|id| tree.get(*id).unwrap())
            .collect();
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert!((children[0].layout_box.size.width - 210.0).abs() < 1.0);
        assert_eq!(children[1].layout_box.origin.x, 220.0);
    }

    /// A grid container with one child per entry of `items` (each item keeps
    /// its own placement), laid out inside an 800×600 containing block.
    fn grid_with(
        columns: Vec<TrackSize>,
        rows: Vec<TrackSize>,
        items: Vec<BoxStyle>,
    ) -> (BoxTree, BoxNodeId) {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: columns,
                template_rows: rows,
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        for style in items {
            tree.create_node(container, BoxType::Block, style);
        }
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        (tree, container)
    }

    fn children_of(tree: &BoxTree, container: BoxNodeId) -> Vec<crate::box_tree::BoxNode> {
        tree.child_ids(container)
            .iter()
            .map(|id| tree.get(*id).unwrap().clone())
            .collect()
    }

    fn auto_item() -> BoxStyle {
        BoxStyle {
            width: Width::Auto,
            height: Height::Auto,
            ..Default::default()
        }
    }

    #[test]
    fn grid_negative_lines_count_from_the_end() {
        // `grid-column: -3 / -1` on a 3-track grid → tracks 0..2.
        let (tree, container) = grid_with(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![TrackSize::Length(100.0)],
            vec![BoxStyle {
                grid_column_start: GridLine::Line(-3),
                grid_column_end: GridLine::Line(-1),
                ..auto_item()
            }],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert!((children[0].layout_box.size.width - 210.0).abs() < 1.0);
    }

    #[test]
    fn grid_span_keyword_places_from_the_cursor() {
        // `grid-column: span 2` then two auto items on a 4-track grid.
        let (tree, container) = grid_with(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![TrackSize::Length(100.0)],
            vec![
                BoxStyle {
                    grid_column_start: GridLine::Span(2),
                    ..auto_item()
                },
                auto_item(),
                auto_item(),
            ],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert!((children[0].layout_box.size.width - 210.0).abs() < 1.0);
        // The cursor advances past the span, so the auto items take tracks 2 and 3.
        assert_eq!(children[1].layout_box.origin.x, 220.0);
        assert_eq!(children[2].layout_box.origin.x, 330.0);
    }

    #[test]
    fn grid_auto_placement_skips_occupied_tracks() {
        // A definite item spanning tracks 0..2 must not be overlapped by the
        // auto-placed items that follow it.
        let (tree, container) = grid_with(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
            vec![
                BoxStyle {
                    grid_column_start: GridLine::Line(1),
                    grid_column_end: GridLine::Line(3),
                    ..auto_item()
                },
                auto_item(),
                auto_item(),
                auto_item(),
            ],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[1].layout_box.origin, Point::new(220.0, 0.0));
        assert_eq!(children[2].layout_box.origin, Point::new(0.0, 110.0));
        assert_eq!(children[3].layout_box.origin, Point::new(110.0, 110.0));
    }

    #[test]
    fn grid_dense_packing_backfills_holes() {
        // One definite item in the middle column: sparse packing leaves the
        // hole at track 0 for the *last* item, `dense` fills it first.
        let definite = BoxStyle {
            grid_column_start: GridLine::Line(2),
            grid_column_end: GridLine::Line(3),
            ..auto_item()
        };

        let (tree, container) = grid_with(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
            vec![definite.clone(), auto_item(), auto_item(), auto_item()],
        );
        let sparse = children_of(&tree, container);
        assert_eq!(sparse[0].layout_box.origin, Point::new(110.0, 0.0));
        assert_eq!(sparse[1].layout_box.origin, Point::new(220.0, 0.0));
        assert_eq!(sparse[2].layout_box.origin, Point::new(0.0, 110.0));

        // Same tree, `dense` flow: the hole at track 0 is filled first.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                ],
                template_rows: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                auto_flow: crate::box_tree::GridAutoFlow::RowDense,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        for style in [definite, auto_item(), auto_item(), auto_item()] {
            tree.create_node(container, BoxType::Block, style);
        }
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        let dense = children_of(&tree, container);
        assert_eq!(dense[0].layout_box.origin, Point::new(110.0, 0.0));
        assert_eq!(dense[1].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(dense[2].layout_box.origin, Point::new(220.0, 0.0));
        assert_eq!(dense[3].layout_box.origin, Point::new(0.0, 110.0));
    }

    #[test]
    fn grid_minmax_flexible_track_keeps_its_base_size() {
        // `minmax(100px, 1fr) 1fr` in an 800px container with a 10px gap:
        // base 100px, then the remaining 690px split 345/345.
        let (tree, container) = grid_with(
            vec![
                TrackSize::MinMax(
                    Box::new(TrackSize::Length(100.0)),
                    Box::new(TrackSize::Fraction(1.0)),
                ),
                TrackSize::Fraction(1.0),
            ],
            vec![TrackSize::Length(100.0)],
            vec![auto_item(), auto_item()],
        );
        let children = children_of(&tree, container);
        assert!((children[0].layout_box.size.width - 445.0).abs() < 1.0);
        assert!((children[1].layout_box.size.width - 345.0).abs() < 1.0);
        assert_eq!(children[1].layout_box.origin.x, 455.0);
    }

    #[test]
    fn grid_named_area_placement() {
        // `grid-template-areas: "a a b" "c c b"` + `grid-area: a` / `b`.
        let area = |name: &str| BoxStyle {
            grid_column_start: GridLine::Named(name.to_string()),
            grid_column_end: GridLine::Named(name.to_string()),
            grid_row_start: GridLine::Named(name.to_string()),
            grid_row_end: GridLine::Named(name.to_string()),
            ..auto_item()
        };
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                ],
                template_rows: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                template_areas: vec!["a a b".to_string(), "c c b".to_string()],
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        tree.create_node(container, BoxType::Block, area("a"));
        tree.create_node(container, BoxType::Block, area("b"));
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        let children = children_of(&tree, container);
        // `a` covers row 0, columns 0..2.
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[0].layout_box.size, Size::new(210.0, 100.0));
        // `b` covers rows 0..2, column 2.
        assert_eq!(children[1].layout_box.origin, Point::new(220.0, 0.0));
        assert_eq!(children[1].layout_box.size, Size::new(100.0, 210.0));
    }

    #[test]
    fn grid_unknown_name_falls_back_to_auto() {
        // A `<custom-ident>` no area carries is treated as `auto`
        // (css-grid-1 §8.1), so the item is auto-placed at the cursor.
        let (tree, container) = grid_with(
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
            vec![TrackSize::Length(100.0)],
            vec![
                BoxStyle {
                    grid_column_start: GridLine::Named("nope".to_string()),
                    ..auto_item()
                },
                auto_item(),
            ],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[1].layout_box.origin, Point::new(110.0, 0.0));
    }

    #[test]
    fn grid_no_tracks_does_not_panic() {
        // An empty explicit grid has nothing to place against; the container
        // still gets laid out instead of panicking on an empty track matrix.
        let (tree, container) = grid_with(Vec::new(), Vec::new(), vec![auto_item()]);
        let node = tree.get(container).unwrap();
        assert_eq!(node.layout_box.origin, Point::new(0.0, 0.0));
    }

    /// A grid container whose columns carry per-line `<custom-ident>` names
    /// (rows stay unnamed), laid out inside an 800×600 containing block.
    /// `column_names[i]` are the names attached before column track `i`.
    fn grid_with_column_names(
        columns: Vec<TrackSize>,
        column_names: Vec<Vec<String>>,
        items: Vec<BoxStyle>,
    ) -> (BoxTree, BoxNodeId) {
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: columns,
                template_rows: vec![TrackSize::Length(100.0)],
                column_line_names: column_names,
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        for style in items {
            tree.create_node(container, BoxType::Block, style);
        }
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        (tree, container)
    }

    fn name(name: &str) -> Vec<String> {
        vec![name.to_string()]
    }

    #[test]
    fn grid_named_line_from_track_list() {
        // `grid-template-columns: [a] 100px 100px [a] 100px` — lines 1 and 3
        // carry the name `a`. A bare `a` is the *first* such line (css-grid-1
        // §8.3), so `grid-column: a / a` collapses to one track (§8.3.1).
        let (tree, container) = grid_with_column_names(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![name("a"), Vec::new(), name("a"), Vec::new()],
            vec![BoxStyle {
                grid_column_start: GridLine::Named("a".to_string()),
                grid_column_end: GridLine::Named("a".to_string()),
                ..auto_item()
            }],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert!((children[0].layout_box.size.width - 100.0).abs() < 1.0);
    }

    #[test]
    fn grid_line_named_counts_only_matching_lines() {
        // `grid-column-start: a 2` is the *second* line named `a` — line 3 on
        // the spec's A/B/C example grid (css-grid-1 §8.3), here track 2.
        let (tree, container) = grid_with_column_names(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![name("a"), Vec::new(), name("a"), Vec::new()],
            vec![BoxStyle {
                grid_column_start: GridLine::LineNamed(2, "a".to_string()),
                grid_column_end: GridLine::Line(4),
                ..auto_item()
            }],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 220.0);
        assert!((children[0].layout_box.size.width - 100.0).abs() < 1.0);
    }

    #[test]
    fn grid_line_named_negative_counts_from_the_end() {
        // `a -1` is the last line named `a` (line 3 here → track 2).
        let (tree, container) = grid_with_column_names(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![name("a"), Vec::new(), name("a"), Vec::new()],
            vec![BoxStyle {
                grid_column_start: GridLine::LineNamed(-1, "a".to_string()),
                grid_column_end: GridLine::Line(4),
                ..auto_item()
            }],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 220.0);
    }

    #[test]
    fn grid_named_line_from_row_track_list() {
        // The same resolution on the row axis: `[r] 100px [r] 100px` puts
        // `grid-row-start: r` on the first row line.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![TrackSize::Length(100.0)],
                template_rows: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                row_line_names: vec![name("r"), Vec::new(), name("r")],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle {
                grid_row_start: GridLine::Named("r".to_string()),
                grid_row_end: GridLine::LineNamed(-1, "r".to_string()),
                ..auto_item()
            },
        );
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        let children = children_of(&tree, container);
        // First `r` line to the last one: both rows.
        assert_eq!(children[0].layout_box.origin.y, 0.0);
        assert!((children[0].layout_box.size.height - 210.0).abs() < 1.0);
    }

    #[test]
    fn grid_line_named_unknown_name_falls_back_to_auto() {
        // A `<custom-ident>` no line carries is treated as `auto`
        // (css-grid-1 §8.1), so the item is auto-placed at the cursor.
        let (tree, container) = grid_with_column_names(
            vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
            vec![name("a"), Vec::new(), Vec::new()],
            vec![
                BoxStyle {
                    grid_column_start: GridLine::LineNamed(2, "nope".to_string()),
                    ..auto_item()
                },
                auto_item(),
            ],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert_eq!(children[1].layout_box.origin.x, 110.0);
    }

    #[test]
    fn grid_span_named_unknown_name_keeps_its_span() {
        // `span 2 nope` counts the implicit lines css-grid-1 §8.1 assumes
        // exist, so the span survives a name no line carries.
        let (tree, container) = grid_with_column_names(
            vec![
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
                TrackSize::Length(100.0),
            ],
            vec![name("a"), Vec::new(), Vec::new(), Vec::new()],
            vec![BoxStyle {
                grid_column_start: GridLine::SpanNamed(2, "nope".to_string()),
                ..auto_item()
            }],
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin.x, 0.0);
        assert!((children[0].layout_box.size.width - 210.0).abs() < 1.0);
    }

    #[test]
    fn grid_named_area_and_named_line_coexist() {
        // An area name resolves through the areas index, a track-list line
        // name through the line index — they never shadow each other.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                ],
                template_rows: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                template_areas: vec!["a a b".to_string(), "c c b".to_string()],
                column_line_names: vec![name("x"), Vec::new(), Vec::new(), Vec::new()],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        let area = |n: &str| BoxStyle {
            grid_column_start: GridLine::Named(n.to_string()),
            grid_column_end: GridLine::Named(n.to_string()),
            grid_row_start: GridLine::Named(n.to_string()),
            grid_row_end: GridLine::Named(n.to_string()),
            ..auto_item()
        };
        tree.create_node(container, BoxType::Block, area("a"));
        // `x` names line 1, so the item lands in the first column track.
        tree.create_node(
            container,
            BoxType::Block,
            BoxStyle {
                grid_column_start: GridLine::Named("x".to_string()),
                grid_column_end: GridLine::Line(2),
                ..auto_item()
            },
        );
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        let children = children_of(&tree, container);
        assert_eq!(children[0].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[0].layout_box.size, Size::new(210.0, 100.0));
        assert_eq!(children[1].layout_box.origin.x, 0.0);
        assert!((children[1].layout_box.size.width - 100.0).abs() < 1.0);
    }

    #[test]
    fn grid_dense_flow_variant_places_like_row_dense() {
        // `GridAutoFlow::Dense` is the spelling the css bridge produces for
        // `grid-auto-flow: dense` / `row dense` (see `grid_map::auto_flow`);
        // it must place exactly like `RowDense`.
        let definite = BoxStyle {
            grid_column_start: GridLine::Line(2),
            grid_column_end: GridLine::Line(3),
            ..auto_item()
        };
        let items = vec![definite.clone(), auto_item(), auto_item(), auto_item()];
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                    TrackSize::Length(100.0),
                ],
                template_rows: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                auto_flow: crate::box_tree::GridAutoFlow::Dense,
                ..Default::default()
            },
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Grid, container_style);
        for style in items {
            tree.create_node(container, BoxType::Block, style);
        }
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0)),
        );
        let children = children_of(&tree, container);
        // Same expectations as `grid_dense_packing_backfills_holes`.
        assert_eq!(children[0].layout_box.origin, Point::new(110.0, 0.0));
        assert_eq!(children[1].layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(children[2].layout_box.origin, Point::new(220.0, 0.0));
        assert_eq!(children[3].layout_box.origin, Point::new(0.0, 110.0));
    }

    #[test]
    fn grid_container_padding_insets_items() {
        // W194A: css-grid-1 §7.2.1 sizes the tracks on the grid container's
        // **content box** and §10.5 aligns them within it, so the container's
        // own padding and border are subtracted from the rect handed in and
        // the items are placed from the content box's origin. The pre-fix
        // engine placed them at the rect's origin, under the padding.
        let mut tree = BoxTree::new();
        let root = tree.root;
        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Grid,
            grid: GridStyle {
                template_columns: vec![TrackSize::Length(100.0), TrackSize::Length(100.0)],
                template_rows: vec![TrackSize::Length(50.0)],
                gap: 10.0,
                column_gap: 10.0,
                row_gap: 10.0,
                ..Default::default()
            },
            width: Width::Length(300.0),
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
        let container = tree.create_node(root, BoxType::Grid, container_style);
        for _ in 0..2 {
            tree.create_node(
                container,
                BoxType::Block,
                BoxStyle {
                    width: Width::Auto,
                    height: Height::Auto,
                    ..Default::default()
                },
            );
        }
        layout_grid(
            &mut tree,
            container,
            Rect::new(Point::new(0.0, 0.0), Size::new(300.0, 200.0)),
        );

        let children = children_of(&tree, container);
        // Content box origin (40 + 4, 10 + 1) = (44, 11); tracks stay 100px
        // wide with the 10px column gap between them.
        assert_eq!(children[0].layout_box.origin, Point::new(44.0, 11.0));
        assert_eq!(children[1].layout_box.origin, Point::new(154.0, 11.0));
        assert_eq!(children[0].layout_box.size, Size::new(100.0, 50.0));
        // The container's own box is still sized against the rect handed in.
        let c = tree.get(container).unwrap();
        assert_eq!(c.layout_box.origin, Point::new(0.0, 0.0));
        assert_eq!(c.layout_box.size, Size::new(300.0, 200.0));
    }
}
