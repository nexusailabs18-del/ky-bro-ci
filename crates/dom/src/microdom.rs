use crate::node::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicroNode {
    pub tag: u16,
    pub parent: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub attr_offset: u32,
    pub attr_count: u16,
    pub text_offset: u32,
    pub text_len: u32,
}

impl MicroNode {
    pub const fn new() -> Self {
        Self {
            tag: 0,
            parent: None,
            first_child: None,
            next_sibling: None,
            attr_offset: 0,
            attr_count: 0,
            text_offset: 0,
            text_len: 0,
        }
    }
}

pub struct MicroArena {
    pub nodes: Vec<MicroNode>,
    pub attrs: Vec<(u16, u32)>,
    pub text: Vec<u8>,
}

impl MicroArena {
    pub fn new() -> Self {
        Self { nodes: Vec::new(), attrs: Vec::new(), text: Vec::new() }
    }

    pub fn allocate(&mut self, node: MicroNode) -> NodeId {
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        NodeId(id)
    }
}

impl Default for MicroArena {
    fn default() -> Self {
        Self::new()
    }
}