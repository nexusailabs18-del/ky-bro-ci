use crate::box_tree::BoxNodeId;
use crate::geom::Rect;
use smallvec::SmallVec;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct DirtyTracker {
    pub dirty_nodes: HashSet<BoxNodeId>,
    pub dirty_regions: Vec<DirtyRegion>,
    pub invalidation_reasons: Vec<InvalidationReason>,
    pub generation: u64,
}

impl DirtyTracker {
    pub fn new() -> Self {
        Self {
            dirty_nodes: HashSet::new(),
            dirty_regions: Vec::new(),
            invalidation_reasons: Vec::new(),
            generation: 0,
        }
    }

    pub fn mark_dirty(&mut self, node: BoxNodeId, reason: InvalidationReason) {
        self.dirty_nodes.insert(node);
        self.invalidation_reasons.push(reason);
        self.generation += 1;
    }

    pub fn mark_subtree_dirty(&mut self, node: BoxNodeId, reason: InvalidationReason) {
        self.dirty_nodes.insert(node);
        self.invalidation_reasons.push(reason);
        self.generation += 1;
    }

    pub fn mark_region_dirty(&mut self, region: DirtyRegion) {
        self.dirty_regions.push(region);
        self.generation += 1;
    }

    pub fn is_dirty(&self, node: BoxNodeId) -> bool {
        self.dirty_nodes.contains(&node)
    }

    pub fn is_any_dirty(&self) -> bool {
        !self.dirty_nodes.is_empty() || !self.dirty_regions.is_empty()
    }

    pub fn clear(&mut self) {
        self.dirty_nodes.clear();
        self.dirty_regions.clear();
        self.invalidation_reasons.clear();
    }

    pub fn take_dirty_nodes(&mut self) -> Vec<BoxNodeId> {
        self.dirty_nodes.drain().collect()
    }

    pub fn take_dirty_regions(&mut self) -> Vec<DirtyRegion> {
        std::mem::take(&mut self.dirty_regions)
    }

    pub fn take_invalidation_reasons(&mut self) -> Vec<InvalidationReason> {
        std::mem::take(&mut self.invalidation_reasons)
    }

    pub fn merge(&mut self, other: DirtyTracker) {
        self.dirty_nodes.extend(other.dirty_nodes);
        self.dirty_regions.extend(other.dirty_regions);
        self.invalidation_reasons.extend(other.invalidation_reasons);
        self.generation = self.generation.max(other.generation) + 1;
    }
}

impl Default for DirtyTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct DirtyRegion {
    pub rect: Rect,
    pub reason: InvalidationReason,
    pub priority: DirtyPriority,
}

impl DirtyRegion {
    pub fn new(rect: Rect, reason: InvalidationReason) -> Self {
        Self {
            rect,
            reason,
            priority: DirtyPriority::Normal,
        }
    }

    pub fn with_priority(mut self, priority: DirtyPriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn union(&self, other: &DirtyRegion) -> DirtyRegion {
        DirtyRegion {
            rect: self.rect.union(&other.rect),
            reason: self.reason.clone(),
            priority: self.priority.max(other.priority),
        }
    }

    pub fn intersects(&self, other: &DirtyRegion) -> bool {
        self.rect.intersects(&other.rect)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DirtyPriority {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InvalidationReason {
    StyleChanged { property: String },
    LayoutChanged,
    ContentChanged,
    SizeChanged,
    PositionChanged,
    TransformChanged,
    OpacityChanged,
    VisibilityChanged,
    ZIndexChanged,
    ScrollChanged,
    AnimationFrame,
    ViewportResize,
    FontLoad,
    ImageLoad,
    Custom(String),
}

impl InvalidationReason {
    pub fn priority(&self) -> DirtyPriority {
        match self {
            InvalidationReason::AnimationFrame => DirtyPriority::High,
            InvalidationReason::ViewportResize => DirtyPriority::Critical,
            InvalidationReason::TransformChanged => DirtyPriority::High,
            InvalidationReason::OpacityChanged => DirtyPriority::Normal,
            InvalidationReason::StyleChanged { .. } => DirtyPriority::Normal,
            InvalidationReason::LayoutChanged => DirtyPriority::High,
            InvalidationReason::ContentChanged => DirtyPriority::Normal,
            InvalidationReason::SizeChanged => DirtyPriority::High,
            InvalidationReason::PositionChanged => DirtyPriority::High,
            InvalidationReason::VisibilityChanged => DirtyPriority::Normal,
            InvalidationReason::ZIndexChanged => DirtyPriority::Normal,
            InvalidationReason::ScrollChanged => DirtyPriority::Normal,
            InvalidationReason::FontLoad => DirtyPriority::Normal,
            InvalidationReason::ImageLoad => DirtyPriority::Normal,
            InvalidationReason::Custom(_) => DirtyPriority::Normal,
        }
    }
}

pub struct InvalidationProcessor {
    tracker: DirtyTracker,
    layout_tree: Option<crate::box_tree::BoxTree>,
}

impl InvalidationProcessor {
    pub fn new() -> Self {
        Self {
            tracker: DirtyTracker::new(),
            layout_tree: None,
        }
    }

    pub fn set_layout_tree(&mut self, tree: crate::box_tree::BoxTree) {
        self.layout_tree = Some(tree);
    }

    pub fn process_invalidations(&mut self) -> Vec<BoxNodeId> {
        let mut to_layout = Vec::new();
        
        for node in self.tracker.take_dirty_nodes() {
            to_layout.push(node);
            self.propagate_to_children(node, &mut to_layout);
        }
        
        for region in self.tracker.take_dirty_regions() {
            if let Some(tree) = &self.layout_tree {
                let nodes = tree.nodes_in_rect(region.rect);
                to_layout.extend(nodes);
            }
        }
        
        to_layout.sort();
        to_layout.dedup();
        to_layout
    }

    fn propagate_to_children(&self, node: BoxNodeId, result: &mut Vec<BoxNodeId>) {
        if let Some(tree) = &self.layout_tree {
            if tree.get(node).is_some() {
                for child in tree.child_ids(node) {
                    result.push(child);
                    self.propagate_to_children(child, result);
                }
            }
        }
    }

    pub fn tracker(&self) -> &DirtyTracker {
        &self.tracker
    }

    pub fn tracker_mut(&mut self) -> &mut DirtyTracker {
        &mut self.tracker
    }
}

impl Default for InvalidationProcessor {
    fn default() -> Self {
        Self::new()
    }
}

pub struct DirtyRectAccumulator {
    rects: Vec<Rect>,
}

impl DirtyRectAccumulator {
    pub fn new() -> Self {
        Self { rects: Vec::new() }
    }

    pub fn add(&mut self, rect: Rect) {
        self.rects.push(rect);
    }

    pub fn add_region(&mut self, region: &DirtyRegion) {
        self.rects.push(region.rect);
    }

    pub fn merge_overlapping(&mut self) {
        if self.rects.len() <= 1 {
            return;
        }
        
        self.rects.sort_by(|a, b| a.origin.x.partial_cmp(&b.origin.x).unwrap().then(a.origin.y.partial_cmp(&b.origin.y).unwrap()));
        
        let mut merged = Vec::new();
        let mut current = self.rects[0];
        
        for rect in &self.rects[1..] {
            if current.intersects(rect) || current.touches(rect) {
                current = current.union(rect);
            } else {
                merged.push(current);
                current = *rect;
            }
        }
        
        merged.push(current);
        self.rects = merged;
    }

    pub fn take(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.rects)
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }
}

impl Default for DirtyRectAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

trait RectExt {
    fn touches(&self, other: &Rect) -> bool;
}

impl RectExt for Rect {
    fn touches(&self, other: &Rect) -> bool {
        self.origin.x + self.width() >= other.origin.x &&
        other.origin.x + other.width() >= self.origin.x &&
        self.origin.y + self.height() >= other.origin.y &&
        other.origin.y + other.height() >= self.origin.y
    }
}