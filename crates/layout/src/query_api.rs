use crate::box_tree::{BoxTree, BoxNodeId, BoxLayoutBox};
use crate::geom::{Rect, Point, Size};
use smallvec::SmallVec;

#[derive(Debug, Clone)]
pub struct LayoutQuery {
    pub tree: BoxTree,
}

impl LayoutQuery {
    pub fn new(tree: BoxTree) -> Self {
        Self { tree }
    }

    pub fn get_layout_node(&self, node_id: BoxNodeId) -> Option<LayoutNode> {
        self.tree.get(node_id).map(|node| LayoutNode::from_box_node(node, self.tree))
    }

    pub fn get_computed_layout(&self, node_id: BoxNodeId) -> Option<ComputedLayout> {
        self.tree.get(node_id).map(|node| ComputedLayout::from_box_node(node))
    }

    pub fn get_layout_metrics(&self, node_id: BoxNodeId) -> Option<LayoutMetrics> {
        self.tree.get(node_id).map(|node| LayoutMetrics::from_box_node(node))
    }

    pub fn query_selector(&self, _selector: &str) -> Vec<BoxNodeId> {
        Vec::new()
    }

    pub fn query_selector_all(&self, _selector: &str) -> Vec<BoxNodeId> {
        Vec::new()
    }

    pub fn element_from_point(&self, point: Point) -> Option<BoxNodeId> {
        self.hit_test(self.tree.root, point)
    }

    fn hit_test(&self, node_id: BoxNodeId, point: Point) -> Option<BoxNodeId> {
        let node = self.tree.get(node_id)?;
        if node.layout_box.margin_rect.contains(point) {
            let mut ids: Vec<BoxNodeId> = self.tree.child_ids(node_id);
            ids.reverse();
            for &child_id in &ids {
                if let Some(hit) = self.hit_test(child_id, point) {
                    return Some(hit);
                }
            }
            Some(node_id)
        } else {
            None
        }
    }

    pub fn nodes_in_rect(&self, rect: Rect) -> Vec<BoxNodeId> {
        let mut result = Vec::new();
        self.collect_nodes_in_rect(self.tree.root, rect, &mut result);
        result
    }

    fn collect_nodes_in_rect(&self, node_id: BoxNodeId, rect: Rect, result: &mut Vec<BoxNodeId>) {
        if let Some(node) = self.tree.get(node_id) {
            if node.layout_box.margin_rect.intersects(&rect) {
                result.push(node_id);
                for child_id in self.tree.child_ids(node_id) {
                    self.collect_nodes_in_rect(child_id, rect, result);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct LayoutNode {
    pub id: BoxNodeId,
    pub box_type: crate::box_tree::BoxType,
    pub layout_box: BoxLayoutBox,
    pub style: crate::box_tree::BoxStyle,
    pub children: Vec<BoxNodeId>,
    pub parent: Option<BoxNodeId>,
}

impl LayoutNode {
    fn from_box_node(node: &crate::box_tree::BoxNode, tree: &BoxTree) -> Self {
        Self {
            id: node.id,
            box_type: node.box_type,
            layout_box: node.layout_box.clone(),
            style: node.style.clone(),
            children: tree.child_ids(node.id),
            parent: if node.parent.0 == usize::MAX { None } else { Some(node.parent) },
        }
    }

    pub fn content_rect(&self) -> Rect {
        self.layout_box.content_rect
    }

    pub fn padding_rect(&self) -> Rect {
        self.layout_box.padding_rect
    }

    pub fn border_rect(&self) -> Rect {
        self.layout_box.border_rect
    }

    pub fn margin_rect(&self) -> Rect {
        self.layout_box.margin_rect
    }

    pub fn offset_left(&self) -> f32 {
        self.layout_box.border_rect.x - self.parent_layout_box().map(|p| p.border_rect.x).unwrap_or(0.0)
    }

    pub fn offset_top(&self) -> f32 {
        self.layout_box.border_rect.y - self.parent_layout_box().map(|p| p.border_rect.y).unwrap_or(0.0)
    }

    pub fn offset_width(&self) -> f32 {
        self.layout_box.border_rect.width
    }

    pub fn offset_height(&self) -> f32 {
        self.layout_box.border_rect.height
    }

    pub fn client_left(&self) -> f32 {
        self.layout_box.border.left
    }

    pub fn client_top(&self) -> f32 {
        self.layout_box.border.top
    }

    pub fn client_width(&self) -> f32 {
        self.layout_box.padding_rect.width
    }

    pub fn client_height(&self) -> f32 {
        self.layout_box.padding_rect.height
    }

    pub fn scroll_left(&self) -> f32 {
        0.0
    }

    pub fn scroll_top(&self) -> f32 {
        0.0
    }

    pub fn scroll_width(&self) -> f32 {
        self.layout_box.content_rect.width
    }

    pub fn scroll_height(&self) -> f32 {
        self.layout_box.content_rect.height
    }

    fn parent_layout_box(&self) -> Option<&BoxLayoutBox> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ComputedLayout {
    pub node_id: BoxNodeId,
    pub box_type: crate::box_tree::BoxType,
    pub position: Point,
    pub size: Size,
    pub margin: crate::box_tree::BoxEdges,
    pub padding: crate::box_tree::BoxEdges,
    pub border: crate::box_tree::BoxEdges,
    pub content_rect: Rect,
    pub padding_rect: Rect,
    pub border_rect: Rect,
    pub margin_rect: Rect,
    pub transform: Option<crate::geom::Transform>,
    pub opacity: f32,
    pub z_index: i32,
    pub visibility: Visibility,
    pub overflow: crate::box_tree::Overflow,
}

impl ComputedLayout {
    fn from_box_node(node: &crate::box_tree::BoxNode) -> Self {
        Self {
            node_id: node.id,
            box_type: node.box_type,
            position: node.layout_box.origin,
            size: node.layout_box.size,
            margin: node.layout_box.margin,
            padding: node.layout_box.padding,
            border: node.layout_box.border,
            content_rect: node.layout_box.content_rect,
            padding_rect: node.layout_box.padding_rect,
            border_rect: node.layout_box.border_rect,
            margin_rect: node.layout_box.margin_rect,
            transform: node.style.transform.clone(),
            opacity: node.style.opacity,
            z_index: node.style.z_index,
            visibility: Visibility::Visible,
            overflow: node.style.overflow,
        }
    }

    pub fn get_property(&self, property: LayoutProperty) -> LayoutValue {
        match property {
            LayoutProperty::Left => LayoutValue::Length(self.position.x),
            LayoutProperty::Top => LayoutValue::Length(self.position.y),
            LayoutProperty::Width => LayoutValue::Length(self.size.width),
            LayoutProperty::Height => LayoutValue::Length(self.size.height),
            LayoutProperty::MarginLeft => LayoutValue::Length(self.margin.left),
            LayoutProperty::MarginRight => LayoutValue::Length(self.margin.right),
            LayoutProperty::MarginTop => LayoutValue::Length(self.margin.top),
            LayoutProperty::MarginBottom => LayoutValue::Length(self.margin.bottom),
            LayoutProperty::PaddingLeft => LayoutValue::Length(self.padding.left),
            LayoutProperty::PaddingRight => LayoutValue::Length(self.padding.right),
            LayoutProperty::PaddingTop => LayoutValue::Length(self.padding.top),
            LayoutProperty::PaddingBottom => LayoutValue::Length(self.padding.bottom),
            LayoutProperty::BorderLeft => LayoutValue::Length(self.border.left),
            LayoutProperty::BorderRight => LayoutValue::Length(self.border.right),
            LayoutProperty::BorderTop => LayoutValue::Length(self.border.top),
            LayoutProperty::BorderBottom => LayoutValue::Length(self.border.bottom),
            LayoutProperty::Transform => LayoutValue::Transform(self.transform.clone()),
            LayoutProperty::Opacity => LayoutValue::Number(self.opacity),
            LayoutProperty::ZIndex => LayoutValue::Integer(self.z_index),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LayoutProperty {
    Left,
    Top,
    Width,
    Height,
    MarginLeft,
    MarginRight,
    MarginTop,
    MarginBottom,
    PaddingLeft,
    PaddingRight,
    PaddingTop,
    PaddingBottom,
    BorderLeft,
    BorderRight,
    BorderTop,
    BorderBottom,
    Transform,
    Opacity,
    ZIndex,
}

#[derive(Debug, Clone)]
pub enum LayoutValue {
    Length(f32),
    Number(f32),
    Integer(i32),
    Transform(Option<crate::geom::Transform>),
    String(String),
    Color(crate::box_tree::Color),
}

#[derive(Debug, Clone)]
pub struct LayoutMetrics {
    pub node_id: BoxNodeId,
    pub layout_box: BoxLayoutBox,
    pub first_paint_time: Option<f64>,
    pub layout_count: u32,
    pub paint_count: u32,
    pub dirty_count: u32,
}

impl LayoutMetrics {
    fn from_box_node(node: &crate::box_tree::BoxNode) -> Self {
        Self {
            node_id: node.id,
            layout_box: node.layout_box.clone(),
            first_paint_time: None,
            layout_count: 0,
            paint_count: 0,
            dirty_count: 0,
        }
    }

    pub fn layout_time(&self) -> f64 {
        0.0
    }

    pub fn paint_time(&self) -> f64 {
        0.0
    }

    pub fn memory_usage(&self) -> usize {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Visibility {
    Visible,
    Hidden,
    Collapse,
}

impl Default for Visibility {
    fn default() -> Self {
        Visibility::Visible
    }
}