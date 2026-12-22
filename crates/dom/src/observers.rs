use crate::node::NodeId;

#[derive(Debug, Clone)]
pub struct IntersectionObserver {
    pub root: Option<NodeId>,
    pub root_margin: String,
    pub thresholds: Vec<f64>,
    pub targets: Vec<NodeId>,
    pub entries: Vec<IntersectionObserverEntry>,
}

#[derive(Debug, Clone)]
pub struct IntersectionObserverEntry {
    pub target: NodeId,
    pub intersection_ratio: f64,
    pub intersection_rect: crate::ranges::Rect,
    pub bounding_client_rect: crate::ranges::Rect,
    pub root_bounds: Option<crate::ranges::Rect>,
    pub is_intersecting: bool,
    pub time: f64,
}

impl IntersectionObserver {
    pub fn new(root: Option<NodeId>, root_margin: &str, thresholds: Vec<f64>) -> Self {
        Self {
            root,
            root_margin: root_margin.to_string(),
            thresholds,
            targets: Vec::new(),
            entries: Vec::new(),
        }
    }

    pub fn observe(&mut self, target: NodeId) {
        if !self.targets.contains(&target) {
            self.targets.push(target);
        }
    }

    pub fn unobserve(&mut self, target: NodeId) {
        self.targets.retain(|&t| t != target);
    }

    pub fn disconnect(&mut self) {
        self.targets.clear();
    }

    pub fn take_records(&mut self) -> Vec<IntersectionObserverEntry> {
        std::mem::take(&mut self.entries)
    }
}

#[derive(Debug, Clone)]
pub struct ResizeObserver {
    pub targets: Vec<NodeId>,
    pub entries: Vec<ResizeObserverEntry>,
}

#[derive(Debug, Clone)]
pub struct ResizeObserverEntry {
    pub target: NodeId,
    pub content_rect: crate::ranges::Rect,
    pub border_box_size: Vec<crate::ranges::Rect>,
    pub content_box_size: Vec<crate::ranges::Rect>,
    pub device_pixel_content_box_size: Vec<crate::ranges::Rect>,
}

impl ResizeObserver {
    pub fn new() -> Self {
        Self { targets: Vec::new(), entries: Vec::new() }
    }

    pub fn observe(&mut self, target: NodeId) {
        if !self.targets.contains(&target) {
            self.targets.push(target);
        }
    }

    pub fn unobserve(&mut self, target: NodeId) {
        self.targets.retain(|&t| t != target);
    }

    pub fn disconnect(&mut self) {
        self.targets.clear();
    }

    pub fn take_records(&mut self) -> Vec<ResizeObserverEntry> {
        std::mem::take(&mut self.entries)
    }
}