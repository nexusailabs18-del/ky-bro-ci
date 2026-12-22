use crate::geom::{Rect, Point, Size, Transform};
use crate::box_tree::{BoxNodeId, BoxLayoutBox};
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct RenderCache {
    pub layers: HashMap<LayerId, CachedLayer>,
    pub display_lists: HashMap<BoxNodeId, DisplayList>,
    pub paint_order: Vec<LayerId>,
    pub dirty_layers: Vec<LayerId>,
    pub generation: u64,
}

impl RenderCache {
    pub fn new() -> Self {
        Self {
            layers: HashMap::new(),
            display_lists: HashMap::new(),
            paint_order: Vec::new(),
            dirty_layers: Vec::new(),
            generation: 0,
        }
    }

    pub fn get_layer(&self, id: LayerId) -> Option<&CachedLayer> {
        self.layers.get(&id)
    }

    pub fn get_layer_mut(&mut self, id: LayerId) -> Option<&mut CachedLayer> {
        self.layers.get_mut(&id)
    }

    pub fn create_layer(&mut self, id: LayerId, bounds: Rect) -> &mut CachedLayer {
        let layer = CachedLayer::new(id, bounds);
        self.layers.insert(id, layer);
        self.paint_order.push(id);
        self.dirty_layers.push(id);
        self.generation += 1;
        self.layers.get_mut(&id).unwrap()
    }

    pub fn remove_layer(&mut self, id: LayerId) {
        self.layers.remove(&id);
        self.paint_order.retain(|&l| l != id);
        self.dirty_layers.retain(|&l| l != id);
        self.generation += 1;
    }

    pub fn mark_dirty(&mut self, id: LayerId) {
        if self.layers.contains_key(&id) && !self.dirty_layers.contains(&id) {
            self.dirty_layers.push(id);
            self.generation += 1;
        }
    }

    pub fn mark_subtree_dirty(&mut self, root: BoxNodeId, tree: &crate::box_tree::BoxTree) {
        let mut stack = vec![root];
        while let Some(node_id) = stack.pop() {
            if let Some(node) = tree.get(node_id) {
                if let Some(layer_id) = node.style.layer_id {
                    self.mark_dirty(layer_id);
                }
                stack.extend(tree.child_ids(node_id));
            }
        }
    }

    pub fn get_display_list(&self, node: BoxNodeId) -> Option<&DisplayList> {
        self.display_lists.get(&node)
    }

    pub fn set_display_list(&mut self, node: BoxNodeId, list: DisplayList) {
        self.display_lists.insert(node, list);
        self.generation += 1;
    }

    pub fn take_dirty_layers(&mut self) -> Vec<LayerId> {
        std::mem::take(&mut self.dirty_layers)
    }

    pub fn rebuild_paint_order(&mut self, tree: &crate::box_tree::BoxTree) {
        self.paint_order.clear();
        self.collect_paint_order(tree.root, tree);
    }

    fn collect_paint_order(&mut self, node_id: BoxNodeId, tree: &crate::box_tree::BoxTree) {
        if let Some(node) = tree.get(node_id) {
            if let Some(layer_id) = node.style.layer_id {
                if self.layers.contains_key(&layer_id) {
                    self.paint_order.push(layer_id);
                }
            }
            for child_id in tree.child_ids(node_id) {
                self.collect_paint_order(child_id, tree);
            }
        }
    }

    pub fn clear(&mut self) {
        self.layers.clear();
        self.display_lists.clear();
        self.paint_order.clear();
        self.dirty_layers.clear();
        self.generation = 0;
    }
}

impl Default for RenderCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerId(pub u64);

impl LayerId {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        Self(COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for LayerId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct CachedLayer {
    pub id: LayerId,
    pub bounds: Rect,
    pub transform: Transform,
    pub opacity: f32,
    pub commands: Vec<PaintCommand>,
    pub children: Vec<LayerId>,
    pub parent: Option<LayerId>,
    pub clip_rect: Option<Rect>,
    pub filters: Vec<Filter>,
    pub blend_mode: BlendMode,
    pub visible: bool,
    pub generation: u64,
}

impl CachedLayer {
    pub fn new(id: LayerId, bounds: Rect) -> Self {
        Self {
            id,
            bounds,
            transform: Transform::identity(),
            opacity: 1.0,
            commands: Vec::new(),
            children: Vec::new(),
            parent: None,
            clip_rect: None,
            filters: Vec::new(),
            blend_mode: BlendMode::Normal,
            visible: true,
            generation: 0,
        }
    }

    pub fn add_command(&mut self, command: PaintCommand) {
        self.commands.push(command);
        self.generation += 1;
    }

    pub fn set_transform(&mut self, transform: Transform) {
        self.transform = transform;
        self.generation += 1;
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(0.0, 1.0);
        self.generation += 1;
    }

    pub fn set_clip(&mut self, clip: Option<Rect>) {
        self.clip_rect = clip;
        self.generation += 1;
    }

    pub fn add_filter(&mut self, filter: Filter) {
        self.filters.push(filter);
        self.generation += 1;
    }

    pub fn set_blend_mode(&mut self, mode: BlendMode) {
        self.blend_mode = mode;
        self.generation += 1;
    }

    pub fn add_child(&mut self, child: LayerId) {
        self.children.push(child);
        self.generation += 1;
    }

    pub fn remove_child(&mut self, child: LayerId) {
        self.children.retain(|&c| c != child);
        self.generation += 1;
    }

    pub fn clear_commands(&mut self) {
        self.commands.clear();
        self.generation += 1;
    }
}

#[derive(Debug, Clone)]
pub enum PaintCommand {
    DrawRect { rect: Rect, color: crate::box_tree::Color },
    DrawRoundedRect { rect: Rect, radii: [f32; 4], color: crate::box_tree::Color },
    DrawText { text: String, position: Point, font: crate::text::FontStyle, color: crate::box_tree::Color },
    DrawImage { image_id: ImageId, src_rect: Rect, dst_rect: Rect },
    DrawPath { path: Path, fill: Option<crate::box_tree::Color>, stroke: Option<Stroke> },
    Save,
    Restore,
    Transform(Transform),
    ClipRect(Rect),
    ClipRoundedRect { rect: Rect, radii: [f32; 4] },
    SetOpacity(f32),
    SetBlendMode(BlendMode),
    SetFilter(Filter),
}

#[derive(Debug, Clone)]
pub struct DisplayList {
    pub commands: Vec<PaintCommand>,
    pub bounds: Rect,
    pub generation: u64,
}

impl DisplayList {
    pub fn new(bounds: Rect) -> Self {
        Self {
            commands: Vec::new(),
            bounds,
            generation: 0,
        }
    }

    pub fn add_command(&mut self, command: PaintCommand) {
        self.commands.push(command);
        self.generation += 1;
    }

    pub fn clear(&mut self) {
        self.commands.clear();
        self.generation += 1;
    }

    pub fn extend(&mut self, other: DisplayList) {
        self.commands.extend(other.commands);
        self.bounds = self.bounds.union(&other.bounds);
        self.generation += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl Default for BlendMode {
    fn default() -> Self {
        BlendMode::Normal
    }
}

#[derive(Debug, Clone)]
pub enum Filter {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    HueRotate(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
    DropShadow { offset: Point, blur: f32, color: crate::box_tree::Color },
    Custom(String),
}

#[derive(Debug, Clone)]
pub struct Stroke {
    pub width: f32,
    pub color: crate::box_tree::Color,
    pub dash_array: Vec<f32>,
    pub dash_offset: f32,
    pub line_cap: LineCap,
    pub line_join: LineJoin,
    pub miter_limit: f32,
}

impl Default for Stroke {
    fn default() -> Self {
        Self {
            width: 1.0,
            color: crate::box_tree::Color::black(),
            dash_array: Vec::new(),
            dash_offset: 0.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Debug, Clone)]
pub struct Path {
    pub verbs: Vec<PathVerb>,
    pub points: Vec<Point>,
}

impl Path {
    pub fn new() -> Self {
        Self { verbs: Vec::new(), points: Vec::new() }
    }

    pub fn move_to(&mut self, point: Point) {
        self.verbs.push(PathVerb::MoveTo);
        self.points.push(point);
    }

    pub fn line_to(&mut self, point: Point) {
        self.verbs.push(PathVerb::LineTo);
        self.points.push(point);
    }

    pub fn quad_to(&mut self, ctrl: Point, end: Point) {
        self.verbs.push(PathVerb::QuadTo);
        self.points.push(ctrl);
        self.points.push(end);
    }

    pub fn cubic_to(&mut self, ctrl1: Point, ctrl2: Point, end: Point) {
        self.verbs.push(PathVerb::CubicTo);
        self.points.push(ctrl1);
        self.points.push(ctrl2);
        self.points.push(end);
    }

    pub fn close(&mut self) {
        self.verbs.push(PathVerb::Close);
    }

    pub fn rect(&mut self, rect: Rect) {
        self.move_to(Point::new(rect.origin.x, rect.origin.y));
        self.line_to(Point::new(rect.origin.x + rect.width(), rect.origin.y));
        self.line_to(Point::new(rect.origin.x + rect.width(), rect.origin.y + rect.height()));
        self.line_to(Point::new(rect.origin.x, rect.origin.y + rect.height()));
        self.close();
    }

    pub fn round_rect(&mut self, rect: Rect, radii: [f32; 4]) {
        let [tl, tr, br, bl] = radii;
        self.move_to(Point::new(rect.origin.x + tl, rect.origin.y));
        self.line_to(Point::new(rect.origin.x + rect.width() - tr, rect.origin.y));
        if tr > 0.0 {
            self.quad_to(Point::new(rect.origin.x + rect.width(), rect.origin.y), Point::new(rect.origin.x + rect.width(), rect.origin.y + tr));
        }
        self.line_to(Point::new(rect.origin.x + rect.width(), rect.origin.y + rect.height() - br));
        if br > 0.0 {
            self.quad_to(Point::new(rect.origin.x + rect.width(), rect.origin.y + rect.height()), Point::new(rect.origin.x + rect.width() - br, rect.origin.y + rect.height()));
        }
        self.line_to(Point::new(rect.origin.x + bl, rect.origin.y + rect.height()));
        if bl > 0.0 {
            self.quad_to(Point::new(rect.origin.x, rect.origin.y + rect.height()), Point::new(rect.origin.x, rect.origin.y + rect.height() - bl));
        }
        self.line_to(Point::new(rect.origin.x, rect.origin.y + tl));
        if tl > 0.0 {
            self.quad_to(Point::new(rect.origin.x, rect.origin.y), Point::new(rect.origin.x + tl, rect.origin.y));
        }
        self.close();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathVerb {
    MoveTo,
    LineTo,
    QuadTo,
    CubicTo,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageId(pub u64);

impl ImageId {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        Self(COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for ImageId {
    fn default() -> Self {
        Self::new()
    }
}