use crate::box_tree::{BoxTree, BoxNodeId, BoxType, BoxStyle, Position, Width, Height};
use crate::geom::{Rect, Point, Size};

pub fn layout_positioned(tree: &mut BoxTree, node_id: BoxNodeId, containing_block: Rect) {
    let node = tree.get(node_id).cloned();
    let Some(mut node) = node else { return; };

    let style = &node.style;
    let position = style.position;

    let cb = find_containing_block(tree, node_id, containing_block);

    let (x, y) = match position {
        Position::Static => (cb.origin.x, cb.origin.y),
        Position::Relative => {
            let offset_x = resolve_offset(style.left, cb.width());
            let offset_y = resolve_offset(style.top, cb.height());
            (cb.origin.x + offset_x, cb.origin.y + offset_y)
        }
        Position::Absolute | Position::Fixed => {
            let offset_x = resolve_offset(style.left, cb.width());
            let offset_y = resolve_offset(style.top, cb.height());
            let offset_right = resolve_offset(style.right, cb.width());
            let offset_bottom = resolve_offset(style.bottom, cb.height());

            let width = resolve_width(style, cb.width());
            let height = resolve_height(style, cb.height());

            let x = if style.left != Width::Auto && style.right != Width::Auto {
                cb.origin.x + offset_x
            } else if style.right != Width::Auto {
                cb.origin.x + cb.width() - width - offset_right
            } else {
                cb.origin.x + offset_x
            };

            let y = if style.top != Width::Auto && style.bottom != Width::Auto {
                cb.origin.y + offset_y
            } else if style.bottom != Width::Auto {
                cb.origin.y + cb.height() - height - offset_bottom
            } else {
                cb.origin.y + offset_y
            };

            (x, y)
        }
        Position::Sticky => {
            let offset_x = resolve_offset(style.left, cb.width());
            let offset_y = resolve_offset(style.top, cb.height());
            (cb.origin.x + offset_x, cb.origin.y + offset_y)
        }
    };

    let width = resolve_width(style, cb.width());
    let height = resolve_height(style, cb.height());

    node.layout_box.origin = Point::new(x, y);
    node.layout_box.size = Size::new(width, height);
    node.layout_box.update_rects();
    tree.nodes[node_id.0] = node;
}

fn find_containing_block(tree: &BoxTree, node_id: BoxNodeId, initial_cb: Rect) -> Rect {
    let mut current = tree.get(node_id).and_then(|n| {
        if n.parent.0 == usize::MAX {
            None
        } else {
            Some(n.parent)
        }
    });

    while let Some(parent_id) = current {
        let parent = tree.get(parent_id).unwrap();
        if matches!(parent.style.position, Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky) {
            return parent.layout_box.border_rect;
        }
        if matches!(parent.box_type, BoxType::Flex | BoxType::Grid | BoxType::Table) {
            return parent.layout_box.content_rect;
        }
        if parent.style.transform.is_some() || parent.style.filter.is_some() || parent.style.perspective.is_some() {
            return parent.layout_box.border_rect;
        }
        if parent.style.overflow != crate::box_tree::Overflow::Visible {
            return parent.layout_box.content_rect;
        }
        current = if parent.parent.0 == usize::MAX {
            None
        } else {
            Some(parent.parent)
        };
    }

    initial_cb
}

fn resolve_offset(width: Width, containing_size: f32) -> f32 {
    match width {
        Width::Auto => 0.0,
        Width::Length(l) => l,
        Width::Percentage(p) => containing_size * p / 100.0,
    }
}

fn resolve_width(style: &BoxStyle, containing_width: f32) -> f32 {
    match style.width {
        Width::Auto => {
            if style.left != Width::Auto && style.right != Width::Auto {
                containing_width - resolve_offset(style.left, containing_width) - resolve_offset(style.right, containing_width)
            } else {
                0.0
            }
        }
        Width::Length(l) => l,
        Width::Percentage(p) => containing_width * p / 100.0,
    }
}

fn resolve_height(style: &BoxStyle, containing_height: f32) -> f32 {
    match style.height {
        Height::Auto => {
            if style.top != Width::Auto && style.bottom != Width::Auto {
                containing_height - resolve_offset(style.top, containing_height) - resolve_offset(style.bottom, containing_height)
            } else {
                0.0
            }
        }
        Height::Length(l) => l,
        Height::Percentage(p) => containing_height * p / 100.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_tree::{BoxTree, BoxType, BoxStyle, Position, Width, Height};
    use crate::geom::{Rect, Point, Size};

    #[test]
    fn absolute_positioned_in_relative_container() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            position: Position::Relative,
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let child_style = BoxStyle {
            position: Position::Absolute,
            left: Width::Length(100.0),
            top: Width::Length(50.0),
            width: Width::Length(200.0),
            height: Height::Length(100.0),
            ..Default::default()
        };
        let child = tree.create_node(container, BoxType::Block, child_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_positioned(&mut tree, child, cb);

        let child_node = tree.get(child).unwrap();
        assert_eq!(child_node.layout_box.origin, Point::new(100.0, 50.0));
        assert_eq!(child_node.layout_box.size, Size::new(200.0, 100.0));
    }

    #[test]
    fn absolute_positioned_with_right_bottom() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            position: Position::Relative,
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let child_style = BoxStyle {
            position: Position::Absolute,
            right: Width::Length(50.0),
            bottom: Width::Length(30.0),
            width: Width::Length(200.0),
            height: Height::Length(100.0),
            ..Default::default()
        };
        let child = tree.create_node(container, BoxType::Block, child_style);

        // Lay out the container first (block layout would do this).
        {
            let c = tree.get_mut(container).unwrap();
            c.layout_box.size = Size::new(800.0, 600.0);
            c.layout_box.update_rects();
        }
        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_positioned(&mut tree, child, cb);

        let child_node = tree.get(child).unwrap();
        assert_eq!(child_node.layout_box.origin.x, 800.0 - 200.0 - 50.0);
        assert_eq!(child_node.layout_box.origin.y, 600.0 - 100.0 - 30.0);
    }

    #[test]
    fn fixed_positioned_uses_viewport() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            position: Position::Relative,
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let child_style = BoxStyle {
            position: Position::Fixed,
            left: Width::Length(10.0),
            top: Width::Length(10.0),
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        let child = tree.create_node(container, BoxType::Block, child_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_positioned(&mut tree, child, cb);

        let child_node = tree.get(child).unwrap();
        assert_eq!(child_node.layout_box.origin, Point::new(10.0, 10.0));
    }

    #[test]
    fn relative_positioned_offsets_from_normal() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            position: Position::Static,
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let child_style = BoxStyle {
            position: Position::Relative,
            left: Width::Length(20.0),
            top: Width::Length(10.0),
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        let child = tree.create_node(container, BoxType::Block, child_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_positioned(&mut tree, child, cb);

        let child_node = tree.get(child).unwrap();
        assert_eq!(child_node.layout_box.origin, Point::new(20.0, 10.0));
    }

    #[test]
    fn absolute_without_positioned_ancestor_uses_initial() {
        let mut tree = BoxTree::new();
        let root = tree.root;

        let container_style = BoxStyle {
            display: crate::box_tree::DisplayType::Block,
            position: Position::Static,
            width: Width::Length(800.0),
            height: Height::Length(600.0),
            ..Default::default()
        };
        let container = tree.create_node(root, BoxType::Block, container_style);

        let child_style = BoxStyle {
            position: Position::Absolute,
            left: Width::Length(50.0),
            top: Width::Length(50.0),
            width: Width::Length(100.0),
            height: Height::Length(50.0),
            ..Default::default()
        };
        let child = tree.create_node(container, BoxType::Block, child_style);

        let cb = Rect::new(Point::new(0.0, 0.0), Size::new(800.0, 600.0));
        layout_positioned(&mut tree, child, cb);

        let child_node = tree.get(child).unwrap();
        assert_eq!(child_node.layout_box.origin, Point::new(50.0, 50.0));
    }
}