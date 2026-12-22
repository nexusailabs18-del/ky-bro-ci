use crate::document::Document;
use crate::node::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundaryPoint {
    pub node: NodeId,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct Range {
    pub start: BoundaryPoint,
    pub end: BoundaryPoint,
    pub collapsed: bool,
}

impl Range {
    pub fn new(doc: &Document) -> Self {
        let root = doc.document_element().unwrap_or(NodeId(0));
        Self {
            start: BoundaryPoint { node: root, offset: 0 },
            end: BoundaryPoint { node: root, offset: 0 },
            collapsed: true,
        }
    }

    pub fn set_start(&mut self, node: NodeId, offset: usize) {
        self.start = BoundaryPoint { node, offset };
        self.collapsed = self.start == self.end;
    }

    pub fn set_end(&mut self, node: NodeId, offset: usize) {
        self.end = BoundaryPoint { node, offset };
        self.collapsed = self.start == self.end;
    }

    pub fn clone_contents(&self, doc: &Document) -> Vec<NodeId> {
        let mut result = Vec::new();
        if self.collapsed { return result; }
        self.collect_contents(doc, self.start.node, &mut result);
        result
    }

    fn collect_contents(&self, doc: &Document, node: NodeId, out: &mut Vec<NodeId>) {
        // KYVELIX-W82A: iterative pre-order walk — the recursive version
        // overflowed the host stack on deeply nested documents.
        let mut stack = vec![node];
        while let Some(cur) = stack.pop() {
            if doc.node(cur).is_some() {
                if cur == self.start.node && cur == self.end.node {
                    // Same node, text content
                } else {
                    out.push(cur);
                }
                if let Some(children) = doc.children(cur) {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
    }

    pub fn get_client_rects(&self, _doc: &Document) -> Vec<Rect> {
        // Placeholder - layout engine will provide real implementation
        Vec::new()
    }

    pub fn get_bounding_client_rect(&self, _doc: &Document) -> Rect {
        Rect::default()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }
}