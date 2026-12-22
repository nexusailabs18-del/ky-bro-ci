use crate::box_tree::{BoxTree, BoxNodeId, BoxType, BoxStyle};
use crate::geom::{Rect, Point, Size};
use crate::text::{TextLayout, FontMetrics};
use smallvec::SmallVec;

pub trait FormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size);
    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect);
}

pub struct BlockFormattingContext;

impl BlockFormattingContext {
    pub fn new() -> Self {
        Self
    }

    pub fn layout_block(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let style = &node.style;
            
            let width = match style.width {
                crate::box_tree::Width::Auto => containing_block.width - style.margin.left - style.margin.right - style.padding.left - style.padding.right - style.border.left - style.border.right,
                crate::box_tree::Width::Length(l) => l,
                crate::box_tree::Width::Percentage(p) => containing_block.width * p / 100.0,
            };
            
            let height = match style.height {
                crate::box_tree::Height::Auto => 0.0,
                crate::box_tree::Height::Length(l) => l,
                crate::box_tree::Height::Percentage(p) => containing_block.height * p / 100.0,
            };
            
            node.layout_box.origin = Point::new(
                containing_block.x + style.margin.left + style.border.left + style.padding.left,
                containing_block.y + style.margin.top + style.border.top + style.padding.top,
            );
            node.layout_box.size = Size::new(width, height);
            node.layout_box.update_rects();
            
            let mut y = node.layout_box.content_rect.y;
            for &child_id in &node.children {
                let child = tree.get(child_id).cloned();
                if let Some(child) = child {
                    if matches!(child.box_type, BoxType::Block | BoxType::Flex | BoxType::Grid | BoxType::Table) {
                        let child_cb = Rect::new(
                            node.layout_box.content_rect.x,
                            y,
                            node.layout_box.content_rect.width,
                            f32::INFINITY,
                        );
                        self.layout_block(tree, child_id, child_cb);
                        let child_node = tree.get(child_id).unwrap();
                        y += child_node.layout_box.margin_rect.height();
                    }
                }
            }
            
            if matches!(style.height, crate::box_tree::Height::Auto) {
                node.layout_box.size.height = y - node.layout_box.origin.y + style.padding.bottom + style.border.bottom + style.margin.bottom;
                node.layout_box.update_rects();
            }
            
            tree.nodes[node.id.0] = node.clone();
        }
    }
}

impl FormattingContext for BlockFormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size) {
        let containing_block = Rect::new(0.0, 0.0, viewport.width, viewport.height);
        self.layout_block(tree, root, containing_block);
    }

    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        self.layout_block(tree, node, containing_block);
    }
}

impl Default for BlockFormattingContext {
    fn default() -> Self {
        Self::new()
    }
}

pub struct InlineFormattingContext;

impl InlineFormattingContext {
    pub fn new() -> Self {
        Self
    }

    pub fn layout_inline(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect, font_metrics: &FontMetrics) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let mut x = containing_block.x;
            let mut y = containing_block.y;
            let mut line_height = 0.0;
            let mut max_ascent = 0.0;
            let mut max_descent = 0.0;
            
            for &child_id in &node.children {
                let child = tree.get(child_id).cloned();
                if let Some(child) = child {
                    match child.box_type {
                        BoxType::Text => {
                            let text_layout = TextLayout::new(&child.style.font, font_metrics);
                            let width = text_layout.measure(&child.style.font);
                            if x + width > containing_block.x + containing_block.width {
                                x = containing_block.x;
                                y += line_height;
                                line_height = 0.0;
                                max_ascent = 0.0;
                                max_descent = 0.0;
                            }
                            max_ascent = max_ascent.max(text_layout.ascent);
                            max_descent = max_descent.max(text_layout.descent);
                            line_height = line_height.max(max_ascent + max_descent);
                            x += width;
                        }
                        BoxType::Inline => {
                            self.layout_inline(tree, child_id, Rect::new(x, y, containing_block.width - (x - containing_block.x), containing_block.height), font_metrics);
                            let child_node = tree.get(child_id).unwrap();
                            x += child_node.layout_box.margin_rect.width();
                        }
                        _ => {}
                    }
                }
            }
            
            node.layout_box.origin = Point::new(containing_block.x, containing_block.y);
            node.layout_box.size = Size::new(x - containing_block.x, y + line_height - containing_block.y);
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }
}

impl FormattingContext for InlineFormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size) {
        let font_metrics = FontMetrics::default();
        let containing_block = Rect::new(0.0, 0.0, viewport.width, viewport.height);
        self.layout_inline(tree, root, containing_block, &font_metrics);
    }

    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let font_metrics = FontMetrics::default();
        self.layout_inline(tree, node, containing_block, &font_metrics);
    }
}

impl Default for InlineFormattingContext {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FlexFormattingContext;

impl FlexFormattingContext {
    pub fn new() -> Self {
        Self
    }

    pub fn layout_flex(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let flex_style = &node.style.flex;
            let main_axis = match flex_style.direction {
                crate::box_tree::FlexDirection::Row | crate::box_tree::FlexDirection::RowReverse => Axis::Horizontal,
                crate::box_tree::FlexDirection::Column | crate::box_tree::FlexDirection::ColumnReverse => Axis::Vertical,
            };
            
            let mut main_size = 0.0;
            let mut cross_size = 0.0;
            let mut flex_items = Vec::new();
            
            for &child_id in &node.children {
                let child = tree.get(child_id).cloned();
                if let Some(child) = child {
                    let child_cb = Rect::new(
                        containing_block.x,
                        containing_block.y,
                        containing_block.width,
                        containing_block.height,
                    );
                    self.layout_flex_item(tree, child_id, child_cb, main_axis);
                    let child_node = tree.get(child_id).unwrap();
                    flex_items.push(child_id);
                    main_size += child_node.layout_box.margin_rect.main_size(main_axis);
                    cross_size = cross_size.max(child_node.layout_box.margin_rect.cross_size(main_axis));
                }
            }
            
            let available_space = containing_block.main_size(main_axis) - main_size;
            let gap = flex_style.gap;
            let item_count = flex_items.len() as f32;
            let total_gap = gap * (item_count - 1.0).max(0.0);
            let free_space = available_space - total_gap;
            
            let mut current_main = containing_block.main_start(main_axis);
            match flex_style.justify_content {
                crate::box_tree::JustifyContent::FlexStart => {}
                crate::box_tree::JustifyContent::FlexEnd => current_main += free_space,
                crate::box_tree::JustifyContent::Center => current_main += free_space / 2.0,
                crate::box_tree::JustifyContent::SpaceBetween => {
                    if item_count > 1.0 {
                        current_main += free_space / (item_count - 1.0);
                    }
                }
                crate::box_tree::JustifyContent::SpaceAround => {
                    current_main += free_space / (item_count * 2.0);
                }
                crate::box_tree::JustifyContent::SpaceEvenly => {
                    current_main += free_space / (item_count + 1.0);
                }
                _ => {}
            }
            
            for &child_id in &flex_items {
                let child = tree.get_mut(child_id).unwrap();
                child.layout_box.origin = child.layout_box.origin.set_main(current_main, main_axis);
                child.layout_box.origin = child.layout_box.origin.set_cross(
                    containing_block.cross_start(main_axis) + (containing_block.cross_size(main_axis) - child.layout_box.margin_rect.cross_size(main_axis)) / 2.0,
                    main_axis,
                );
                current_main += child.layout_box.margin_rect.main_size(main_axis) + gap;
            }
            
            node.layout_box.origin = containing_block.origin();
            node.layout_box.size = Size::new(
                containing_block.width,
                cross_size + node.style.padding.top + node.style.padding.bottom + node.style.border.top + node.style.border.bottom,
            );
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }

    fn layout_flex_item(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect, main_axis: Axis) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let style = &node.style;
            let flex_basis = match style.flex.basis {
                crate::box_tree::Width::Auto => 0.0,
                crate::box_tree::Width::Length(l) => l,
                crate::box_tree::Width::Percentage(p) => containing_block.main_size(main_axis) * p / 100.0,
            };
            
            let main_size = flex_basis.max(0.0);
            let cross_size = match style.height {
                crate::box_tree::Height::Auto => 0.0,
                crate::box_tree::Height::Length(l) => l,
                crate::box_tree::Height::Percentage(p) => containing_block.cross_size(main_axis) * p / 100.0,
            };
            
            node.layout_box.size = Size::new(
                if main_axis == Axis::Horizontal { main_size } else { cross_size },
                if main_axis == Axis::Vertical { main_size } else { cross_size },
            );
            node.layout_box.origin = containing_block.origin();
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }
}

impl FormattingContext for FlexFormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size) {
        let containing_block = Rect::new(0.0, 0.0, viewport.width, viewport.height);
        self.layout_flex(tree, root, containing_block);
    }

    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        self.layout_flex(tree, node, containing_block);
    }
}

impl Default for FlexFormattingContext {
    fn default() -> Self {
        Self::new()
    }
}

pub struct GridFormattingContext;

impl GridFormattingContext {
    pub fn new() -> Self {
        Self
    }

    pub fn layout_grid(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let grid_style = &node.style.grid;
            
            let mut column_sizes = Vec::new();
            let mut row_sizes = Vec::new();
            
            for track in &grid_style.template_columns {
                column_sizes.push(self.resolve_track_size(track, containing_block.width));
            }
            for track in &grid_style.template_rows {
                row_sizes.push(self.resolve_track_size(track, containing_block.height));
            }
            
            let mut x = containing_block.x;
            for &col_width in &column_sizes {
                let mut y = containing_block.y;
                for &row_height in &row_sizes {
                    let cell_rect = Rect::new(x, y, col_width, row_height);
                    y += row_height + grid_style.row_gap;
                }
                x += col_width + grid_style.column_gap;
            }
            
            node.layout_box.origin = containing_block.origin();
            node.layout_box.size = Size::new(
                column_sizes.iter().sum::<f32>() + grid_style.column_gap * (column_sizes.len() - 1).max(0) as f32,
                row_sizes.iter().sum::<f32>() + grid_style.row_gap * (row_sizes.len() - 1).max(0) as f32,
            );
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }

    fn resolve_track_size(&self, track: &crate::box_tree::TrackSize, available: f32) -> f32 {
        match track {
            crate::box_tree::TrackSize::Auto => 0.0,
            crate::box_tree::TrackSize::MinContent => 0.0,
            crate::box_tree::TrackSize::MaxContent => 0.0,
            crate::box_tree::TrackSize::FitContent(l) => *l,
            crate::box_tree::TrackSize::Length(l) => *l,
            crate::box_tree::TrackSize::Percentage(p) => available * p / 100.0,
            crate::box_tree::TrackSize::Fraction(f) => available * f,
            crate::box_tree::TrackSize::MinMax(min, max) => {
                let min_size = self.resolve_track_size(min, available);
                let max_size = self.resolve_track_size(max, available);
                min_size.max(max_size)
            }
        }
    }
}

impl FormattingContext for GridFormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size) {
        let containing_block = Rect::new(0.0, 0.0, viewport.width, viewport.height);
        self.layout_grid(tree, root, containing_block);
    }

    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        self.layout_grid(tree, node, containing_block);
    }
}

impl Default for GridFormattingContext {
    fn default() -> Self {
        Self::new()
    }
}

pub struct TableFormattingContext;

impl TableFormattingContext {
    pub fn new() -> Self {
        Self
    }

    pub fn layout_table(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let mut col_widths = Vec::new();
            let mut row_heights = Vec::new();
            
            for &child_id in &node.children {
                let child = tree.get(child_id).cloned();
                if let Some(child) = child {
                    if child.box_type == BoxType::TableRow {
                        self.layout_table_row(tree, child_id, containing_block, &mut col_widths, &mut row_heights);
                    }
                }
            }
            
            let total_width: f32 = col_widths.iter().sum();
            let total_height: f32 = row_heights.iter().sum();
            
            node.layout_box.origin = containing_block.origin();
            node.layout_box.size = Size::new(total_width, total_height);
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }

    fn layout_table_row(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect, col_widths: &mut Vec<f32>, row_heights: &mut Vec<f32>) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            let mut x = containing_block.x;
            let mut max_height = 0.0;
            
            for (i, &child_id) in node.children.iter().enumerate() {
                let child = tree.get(child_id).cloned();
                if let Some(child) = child {
                    if child.box_type == BoxType::TableCell {
                        let width = if i < col_widths.len() { col_widths[i] } else { 0.0 };
                        let cell_rect = Rect::new(x, containing_block.y, width, containing_block.height);
                        self.layout_table_cell(tree, child_id, cell_rect);
                        let child_node = tree.get(child_id).unwrap();
                        if i >= col_widths.len() {
                            col_widths.push(child_node.layout_box.margin_rect.width());
                        } else {
                            col_widths[i] = col_widths[i].max(child_node.layout_box.margin_rect.width());
                        }
                        max_height = max_height.max(child_node.layout_box.margin_rect.height());
                        x += child_node.layout_box.margin_rect.width();
                    }
                }
            }
            
            row_heights.push(max_height);
            node.layout_box.origin = containing_block.origin();
            node.layout_box.size = Size::new(x - containing_block.x, max_height);
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node;
        }
    }

    fn layout_table_cell(&self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        let node_ref = tree.get(node).cloned();
        if let Some(mut node) = node_ref {
            node.layout_box.origin = containing_block.origin();
            node.layout_box.size = containing_block.size();
            node.layout_box.update_rects();
            tree.nodes[node.id.0] = node.clone();
        }
    }
}

impl FormattingContext for TableFormattingContext {
    fn layout(&mut self, tree: &mut BoxTree, root: BoxNodeId, viewport: Size) {
        let containing_block = Rect::new(0.0, 0.0, viewport.width, viewport.height);
        self.layout_table(tree, root, containing_block);
    }

    fn layout_node(&mut self, tree: &mut BoxTree, node: BoxNodeId, containing_block: Rect) {
        self.layout_table(tree, node, containing_block);
    }
}

impl Default for TableFormattingContext {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Axis {
    Horizontal,
    Vertical,
}

trait RectExt {
    fn main_size(&self, axis: Axis) -> f32;
    fn cross_size(&self, axis: Axis) -> f32;
    fn main_start(&self, axis: Axis) -> f32;
    fn cross_start(&self, axis: Axis) -> f32;
    fn origin(&self) -> Point;
    fn size(&self) -> Size;
    fn width(&self) -> f32;
    fn height(&self) -> f32;
}

impl RectExt for Rect {
    fn main_size(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.width,
            Axis::Vertical => self.height,
        }
    }

    fn cross_size(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.height,
            Axis::Vertical => self.width,
        }
    }

    fn main_start(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.x,
            Axis::Vertical => self.y,
        }
    }

    fn cross_start(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.y,
            Axis::Vertical => self.x,
        }
    }

    fn origin(&self) -> Point {
        Point::new(self.x, self.y)
    }

    fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    fn width(&self) -> f32 {
        self.width
    }

    fn height(&self) -> f32 {
        self.height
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

trait BoxLayoutBoxExt {
    fn main_size(&self, axis: Axis) -> f32;
    fn cross_size(&self, axis: Axis) -> f32;
}

impl BoxLayoutBoxExt for crate::box_tree::BoxLayoutBox {
    fn main_size(&self, axis: Axis) -> f32 {
        self.margin_rect.main_size(axis)
    }

    fn cross_size(&self, axis: Axis) -> f32 {
        self.margin_rect.cross_size(axis)
    }
}