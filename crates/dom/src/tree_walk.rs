use crate::document::Document;
use crate::node::NodeId;

pub struct NodeIter<'a> {
    doc: &'a Document,
    stack: Vec<NodeId>,
}

impl<'a> NodeIter<'a> {
    pub fn new(doc: &'a Document, root: NodeId) -> Self {
        Self { doc, stack: vec![root] }
    }
}

impl<'a> Iterator for NodeIter<'a> {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        let id = self.stack.pop()?;
        if let Some(children) = self.doc.children(id) {
            self.stack.extend(children.iter().copied().rev());
        }
        Some(id)
    }
}

pub struct TreeWalker<'a> {
    doc: &'a Document,
    current: NodeId,
    root: NodeId,
    _what_to_show: u32,
    _filter: Option<Box<dyn Fn(NodeId) -> bool + 'a>>,
}

impl<'a> TreeWalker<'a> {
    pub fn new(doc: &'a Document, root: NodeId) -> Self {
        Self { doc, current: root, root, _what_to_show: 0xFFFFFFFF, _filter: None }
    }

    pub fn parent_node(&mut self) -> Option<NodeId> {
        self.doc.parent(self.current).map(|p| { self.current = p; p })
    }

    pub fn first_child(&mut self) -> Option<NodeId> {
        self.doc.children(self.current)?.first().copied().map(|c| { self.current = c; c })
    }

    pub fn last_child(&mut self) -> Option<NodeId> {
        self.doc.children(self.current)?.last().copied().map(|c| { self.current = c; c })
    }

    pub fn next_sibling(&mut self) -> Option<NodeId> {
        self.doc.next_sibling(self.current).map(|s| { self.current = s; s })
    }

    pub fn previous_sibling(&mut self) -> Option<NodeId> {
        self.doc.prev_sibling(self.current).map(|s| { self.current = s; s })
    }

    pub fn next_node(&mut self) -> Option<NodeId> {
        if let Some(child) = self.first_child() { return Some(child); }
        let mut current = self.current;
        loop {
            if let Some(sibling) = self.doc.next_sibling(current) {
                self.current = sibling;
                return Some(sibling);
            }
            current = self.doc.parent(current)?;
            if current == self.root { return None; }
        }
    }
}