use crate::box_tree::{BoxTree, BoxNodeId, BoxStyle, Width, Height, Clear};
use crate::geom::{Rect, Point, Size};

#[derive(Debug, Clone)]
pub struct Float {
    pub node_id: BoxNodeId,
    pub rect: Rect,
    pub is_left: bool,
}

#[derive(Debug, Default)]
pub struct FloatManager {
    left_floats: Vec<Float>,
    right_floats: Vec<Float>,
}

impl FloatManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_float(&mut self, float: Float) {
        if float.is_left {
            self.left_floats.push(float);
        } else {
            self.right_floats.push(float);
        }
    }

    pub fn clear(&mut self) {
        self.left_floats.clear();
        self.right_floats.clear();
    }

    fn find_clearance(&self, y: f32, _is_left: bool, clear: Clear) -> f32 {
        let mut clearance = y;
        let check_left = matches!(clear, Clear::Left | Clear::Both);
        let check_right = matches!(clear, Clear::Right | Clear::Both);
        if check_left {
            for float in &self.left_floats {
                clearance = clearance.max(float.rect.origin.y + float.rect.height());
            }
        }
        if check_right {
            for float in &self.right_floats {
                clearance = clearance.max(float.rect.origin.y + float.rect.height());
            }
        }
        clearance
    }

    fn get_float_constraints(&self, y: f32, line_height: f32, containing_width: f32) -> (f32, f32) {
        let mut left: f32 = 0.0;
        let mut right: f32 = containing_width;

        for float in &self.left_floats {
            if float.rect.origin.y < y + line_height && float.rect.origin.y + float.rect.height() > y {
                left = left.max(float.rect.origin.x + float.rect.width());
            }
        }

        for float in &self.right_floats {
            if float.rect.origin.y < y + line_height && float.rect.origin.y + float.rect.height() > y {
                right = right.min(float.rect.origin.x);
            }
        }

        (left, right)
    }
}

pub fn layout_floats(tree: &mut BoxTree, node_id: BoxNodeId, containing_block: Rect, floats: &mut FloatManager) {
    let node = tree.get(node_id).cloned();
    let Some(mut node) = node else { return; };

    let style = &node.style;

    if style.float_left || style.float_right {
        let width = resolve_width(style, containing_block.width());
        let height = resolve_height(style, containing_block.height());

        let x = if style.float_left {
            let mut x = containing_block.origin.x;
            for float in &floats.left_floats {
                if float.rect.origin.y < floats.left_floats.last().map(|f| f.rect.origin.y + f.rect.height()).unwrap_or(0.0) {
                    x = x.max(float.rect.origin.x + float.rect.width());
                }
            }
            x
        } else {
            let mut x = containing_block.origin.x + containing_block.width() - width;
            for float in &floats.right_floats {
                if float.rect.origin.y < floats.right_floats.last().map(|f| f.rect.origin.y + f.rect.height()).unwrap_or(0.0) {
                    x = x.min(float.rect.origin.x - width);
                }
            }
            x
        };

        let y = floats.find_clearance(containing_block.origin.y, style.float_left, style.clear);

        node.layout_box.origin = Point::new(x, y);
        node.layout_box.size = Size::new(width, height);
        node.layout_box.update_rects();

        floats.add_float(Float {
            node_id,
            rect: node.layout_box.margin_rect,
            is_left: style.float_left,
        });

        tree.nodes[node_id.0] = node;
        return;
    }

    let mut y = containing_block.origin.y;
    let mut child_id = node.first_child;
    while let Some(id) = child_id {
        let child = tree.get(id).cloned();
        let next = child.as_ref().map(|c| c.next_sibling).unwrap_or(None);
        if let Some(child) = child {
            if child.style.float_left || child.style.float_right {
                layout_floats(tree, id, containing_block, floats);
            } else {
                let child_cb = Rect::new(
                    containing_block.origin,
                    Size::new(containing_block.width(), containing_block.height() - (y - containing_block.origin.y)),
                );
                layout_block_child(tree, id, child_cb, floats);
                let child_node = tree.get(id).unwrap();
                y += child_node.layout_box.margin_rect.height();
            }
        }
        child_id = next;
    }

    node.layout_box.origin = containing_block.origin;
    node.layout_box.size = Size::new(
        containing_block.width(),
        (y - containing_block.origin.y).max(0.0),
    );
    node.layout_box.update_rects();
    tree.nodes[node_id.0] = node;
}

fn layout_block_child(tree: &mut BoxTree, node_id: BoxNodeId, containing_block: Rect, floats: &mut FloatManager) {
    let node = tree.get(node_id).cloned();
    let Some(mut node) = node else { return; };

    let style = &node.style;
    let width = resolve_width(style, containing_block.width());
    let height = resolve_height(style, containing_block.height());

    let mut y = containing_block.origin.y;
    y = floats.find_clearance(y, false, style.clear);

    let (left_constraint, right_constraint) = floats.get_float_constraints(y, height, containing_block.width());
    let available_width = (right_constraint - left_constraint).max(0.0);

    let x = containing_block.origin.x + left_constraint + style.margin.left;

    node.layout_box.origin = Point::new(x, y);
    node.layout_box.size = Size::new(width.min(available_width), height);
    node.layout_box.update_rects();

    tree.nodes[node_id.0] = node;
}

fn resolve_width(style: &BoxStyle, containing_width: f32) -> f32 {
    match style.width {
        Width::Auto => containing_width - style.margin.left - style.margin.right - style.padding.left - style.padding.right - style.border.left - style.border.right,
        Width::Length(l) => l,
        Width::Percentage(p) => containing_width * p / 100.0,
    }
}

fn resolve_height(style: &BoxStyle, containing_height: f32) -> f32 {
    match style.height {
        Height::Auto => 0.0,
        Height::Length(l) => l,
        Height::Percentage(p) => containing_height * p / 100.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_tree::{BoxTree, BoxType, BoxStyle, Width, Height};
    use crate::geom::{Rect, Point, Size};

    #[test]
    fn float_left_basic() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            width: Width::Length(800.0),
            height: Height::Auto,
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let float_style = BoxStyle {
            float_left: true,
            width: Width::Length(200.0),
            height: Height::Length(100.0),
            ..Default::default()
        };
        let float = tree.create_node(container, BoxType::Block, float_style);

        let content_style = BoxStyle {
            width: Width::Auto,
            height: Height::Length(50.0),
            ..Default::default()
        };
        let content = tree.create_node(container, BoxType::Block, content_style);

        let mut floats = FloatManager::new();
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_floats(&mut tree, container, cb, &mut floats);

        let float_node = tree.get(float).unwrap();
        assert_eq!(float_node.layout_box.origin, Point::new(0.0, 0.0));

        let content_node = tree.get(content).unwrap();
        assert_eq!(content_node.layout_box.origin.x, 200.0);
    }

    #[test]
    fn float_right_basic() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            width: Width::Length(800.0),
            height: Height::Auto,
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let float_style = BoxStyle {
            float_right: true,
            width: Width::Length(200.0),
            height: Height::Length(100.0),
            ..Default::default()
        };
        let float = tree.create_node(container, BoxType::Block, float_style);

        let content_style = BoxStyle {
            width: Width::Auto,
            height: Height::Length(50.0),
            ..Default::default()
        };
        let content = tree.create_node(container, BoxType::Block, content_style);

        let mut floats = FloatManager::new();
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_floats(&mut tree, container, cb, &mut floats);

        let float_node = tree.get(float).unwrap();
        assert_eq!(float_node.layout_box.origin.x, 600.0);

        let content_node = tree.get(content).unwrap();
        assert_eq!(content_node.layout_box.size.width, 600.0);
    }

    #[test]
    fn clear_left() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            width: Width::Length(800.0),
            height: Height::Auto,
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let float_style = BoxStyle {
            float_left: true,
            width: Width::Length(200.0),
            height: Height::Length(100.0),
            ..Default::default()
        };
        let float = tree.create_node(container, BoxType::Block, float_style);

        let content_style = BoxStyle {
            clear: Clear::Left,
            width: Width::Auto,
            height: Height::Length(50.0),
            ..Default::default()
        };
        let content = tree.create_node(container, BoxType::Block, content_style);

        let mut floats = FloatManager::new();
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_floats(&mut tree, container, cb, &mut floats);

        let _float_node = tree.get(float).unwrap();
        let content_node = tree.get(content).unwrap();
        assert_eq!(content_node.layout_box.origin.y, 100.0);
    }

    #[test]
    fn multiple_floats_stack() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            width: Width::Length(800.0),
            height: Height::Auto,
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let float1_style = BoxStyle {
            float_left: true,
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        let float1 = tree.create_node(container, BoxType::Block, float1_style);

        let float2_style = BoxStyle {
            float_left: true,
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        let float2 = tree.create_node(container, BoxType::Block, float2_style);

        let mut floats = FloatManager::new();
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_floats(&mut tree, container, cb, &mut floats);

        let float1_node = tree.get(float1).unwrap();
        let float2_node = tree.get(float2).unwrap();
        assert_eq!(float1_node.layout_box.origin.y, 0.0);
        // Both 100px floats fit side by side in the 800px container.
        assert_eq!(float2_node.layout_box.origin.y, 0.0);
        assert_eq!(float2_node.layout_box.origin.x, 100.0);
    }
}