use crate::node::NodeId;

#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub anchor_node: Option<NodeId>,
    pub anchor_offset: usize,
    pub focus_node: Option<NodeId>,
    pub focus_offset: usize,
    pub is_collapsed: bool,
    pub range_count: usize,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn collapse(&mut self, node: NodeId, offset: usize) {
        self.anchor_node = Some(node);
        self.anchor_offset = offset;
        self.focus_node = Some(node);
        self.focus_offset = offset;
        self.is_collapsed = true;
        self.range_count = 0;
    }

    pub fn extend(&mut self, node: NodeId, offset: usize) {
        self.focus_node = Some(node);
        self.focus_offset = offset;
        self.is_collapsed = self.anchor_node == self.focus_node && self.anchor_offset == self.focus_offset;
    }

    pub fn get_range_at(&self, _index: usize) -> Option<crate::ranges::Range> {
        None
    }

    pub fn add_range(&mut self, _range: &crate::ranges::Range) {
        self.range_count += 1;
    }

    pub fn remove_all_ranges(&mut self) {
        self.range_count = 0;
        self.is_collapsed = true;
    }
}