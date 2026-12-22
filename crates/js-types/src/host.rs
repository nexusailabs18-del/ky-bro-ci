//! HostEnvironment — the future JX-IR bridge seam (stub).
//!
//! A JX-IR backend drives the DOM through this trait instead of binding to
//! engine-native DOM types. Every node reference is a 32-bit index (`u32`,
//! mirroring the SoA `NodeId = u32` arena in the `dom` crate); the host
//! backing those indices is opaque to the IR. All types here are
//! engine-agnostic: no QuickJS/V8/Node types may appear in this interface
//! (readme.md §5.0).
//!
//! STATUS: interface stub only. JS execution stays on QuickJS through the
//! existing `JsEngine`/`WebApiRegistry` seam; nothing in the runtime path
//! consumes this trait yet. `MockHostEnvironment` proves the surface is
//! implementable and doubles as the test harness for future JX-IR work.

use serde_json::Value;

/// Kind and payload summary of a host node, by 32-bit index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    Element { tag: String },
    Text { data: String },
    Comment { data: String },
    Doctype { name: String },
    Fragment,
}

/// Host operation errors (mirrors the DOM crate's error shapes, kept
/// engine-agnostic and local to the seam).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomError {
    #[error("node not found")]
    NotFound,
    #[error("hierarchy request error")]
    HierarchyRequest,
    #[error("invalid state")]
    InvalidState,
    #[error("script error: {0}")]
    ScriptError(String),
}

/// The host surface a JX-IR backend programs against. Indices are 32-bit
/// node handles (the SoA `NodeId = u32` arena index); `u32::MAX` is never
/// a valid node.
pub trait HostEnvironment {
    /// Describe the node at `idx`.
    fn node_at(&self, idx: u32) -> NodeKind;

    /// Create an element node; returns its index.
    fn create_element(&mut self, tag: &str) -> u32;
    /// Create a text node; returns its index.
    fn create_text(&mut self, data: &str) -> u32;

    /// Append `child` under `parent` (fetch spec "adopt + append" semantics:
    /// the child must be detached).
    fn append_child(&mut self, parent: u32, child: u32) -> Result<(), DomError>;
    /// Remove `child` from `parent`.
    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), DomError>;

    /// Structural traversal (hot SoA columns behind the scenes).
    fn parent(&self, idx: u32) -> Option<u32>;
    fn first_child(&self, idx: u32) -> Option<u32>;
    fn next_sibling(&self, idx: u32) -> Option<u32>;

    /// Text content of a node ("" for non-text nodes).
    fn text_content(&self, idx: u32) -> &str;
    /// Replace a node's text content.
    fn set_text_content(&mut self, idx: u32, data: &str) -> Result<(), DomError>;

    /// Element attribute access (cold side table behind the scenes).
    fn get_attribute(&self, idx: u32, name: &str) -> Option<&str>;
    fn set_attribute(&mut self, idx: u32, name: &str, value: &str) -> Result<(), DomError>;

    /// Style invalidation version of a node (SoA `style_version` column).
    fn style_version(&self, idx: u32) -> u32;

    /// Evaluate a script in the host's JS environment. The result is a
    /// JSON-serializable value so no engine-native type crosses the seam.
    fn evaluate_script(&mut self, code: &str) -> Result<Value, DomError>;
}

/// In-memory fake DOM backing the 32-bit indices — proves the trait is
/// implementable and gives JX-IR work a test harness. `evaluate_script`
/// understands a tiny op protocol (`"textContent:<idx>"`, `"echo:<msg>"`)
/// instead of running a real engine; everything else is a real fake-DOM.
#[derive(Debug, Default)]
pub struct MockHostEnvironment {
    nodes: Vec<MockNode>,
    free: Vec<u32>,
    last_script: Option<String>,
}

#[derive(Debug)]
struct MockNode {
    kind: MockKind,
    parent: Option<u32>,
    first_child: Option<u32>,
    next_sibling: Option<u32>,
    attrs: Vec<(String, String)>,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockKind {
    Element,
    Text,
    Comment,
}

impl MockNode {
    fn new(kind: MockKind) -> Self {
        Self {
            kind,
            parent: None,
            first_child: None,
            next_sibling: None,
            attrs: Vec::new(),
            text: String::new(),
        }
    }
}

impl MockHostEnvironment {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last script handed to `evaluate_script` (test observability).
    pub fn last_script(&self) -> Option<&str> {
        self.last_script.as_deref()
    }

    /// Create a comment node; returns its index. (Inherent method — the
    /// trait surface stays minimal; JX-IR comment handling would extend
    /// `HostEnvironment` when it lands.)
    pub fn create_comment(&mut self, data: &str) -> u32 {
        let mut n = MockNode::new(MockKind::Comment);
        n.text = data.to_string();
        self.alloc(n)
    }

    /// Release a node index back to the pool (test-only; the trait itself
    /// keeps nodes alive, matching the DOM crate's no-GC behavior).
    pub fn free_node(&mut self, idx: u32) {
        if idx as usize >= self.nodes.len() {
            return;
        }
        self.free.push(idx);
    }

    fn live(&self, idx: u32) -> Option<&MockNode> {
        if self.free.contains(&idx) {
            return None;
        }
        self.nodes.get(idx as usize)
    }

    fn live_mut(&mut self, idx: u32) -> Option<&mut MockNode> {
        if self.free.contains(&idx) {
            return None;
        }
        self.nodes.get_mut(idx as usize)
    }

    fn alloc(&mut self, node: MockNode) -> u32 {
        match self.free.pop() {
            Some(i) => {
                self.nodes[i as usize] = node;
                i
            }
            None => {
                self.nodes.push(node);
                (self.nodes.len() - 1) as u32
            }
        }
    }
}

impl HostEnvironment for MockHostEnvironment {
    fn node_at(&self, idx: u32) -> NodeKind {
        match self.live(idx) {
            None => NodeKind::Fragment, // out-of-range/vacant: inert placeholder
            Some(n) => match n.kind {
                MockKind::Element => NodeKind::Element { tag: n.text.clone() },
                MockKind::Text => NodeKind::Text { data: n.text.clone() },
                MockKind::Comment => NodeKind::Comment { data: n.text.clone() },
            },
        }
    }

    fn create_element(&mut self, tag: &str) -> u32 {
        let mut n = MockNode::new(MockKind::Element);
        n.text = tag.to_string();
        self.alloc(n)
    }

    fn create_text(&mut self, data: &str) -> u32 {
        let mut n = MockNode::new(MockKind::Text);
        n.text = data.to_string();
        self.alloc(n)
    }

    fn append_child(&mut self, parent: u32, child: u32) -> Result<(), DomError> {
        let (p_kind, p_first) = {
            let p = self.live(parent).ok_or(DomError::NotFound)?;
            (p.kind, p.first_child)
        };
        if self.live(child).is_none() {
            return Err(DomError::NotFound);
        }
        if self.live(child).map(|c| c.parent.is_some()).unwrap_or(false) {
            return Err(DomError::HierarchyRequest);
        }
        if p_kind == MockKind::Text {
            return Err(DomError::HierarchyRequest);
        }
        self.live_mut(child).unwrap().parent = Some(parent);
        match p_first {
            None => self.live_mut(parent).unwrap().first_child = Some(child),
            Some(first) => {
                let mut tail = first;
                while let Some(next) = self.live(tail).and_then(|n| n.next_sibling) {
                    tail = next;
                }
                self.live_mut(tail).unwrap().next_sibling = Some(child);
            }
        }
        Ok(())
    }

    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), DomError> {
        let (child_parent, child_next) = {
            let c = self.live(child).ok_or(DomError::NotFound)?;
            (c.parent, c.next_sibling)
        };
        if child_parent != Some(parent) {
            return Err(DomError::NotFound);
        }
        let first = self.live(parent).ok_or(DomError::NotFound)?.first_child;
        if first == Some(child) {
            self.live_mut(parent).unwrap().first_child = child_next;
        } else {
            let mut cur = first;
            while let Some(c) = cur {
                let next = self.live(c).and_then(|n| n.next_sibling);
                if next == Some(child) {
                    self.live_mut(c).unwrap().next_sibling = child_next;
                    break;
                }
                cur = next;
            }
        }
        let child_node = self.live_mut(child).unwrap();
        child_node.parent = None;
        child_node.next_sibling = None;
        Ok(())
    }

    fn parent(&self, idx: u32) -> Option<u32> {
        self.live(idx).and_then(|n| n.parent)
    }

    fn first_child(&self, idx: u32) -> Option<u32> {
        self.live(idx).and_then(|n| n.first_child)
    }

    fn next_sibling(&self, idx: u32) -> Option<u32> {
        self.live(idx).and_then(|n| n.next_sibling)
    }

    fn text_content(&self, idx: u32) -> &str {
        self.live(idx).map(|n| n.text.as_str()).unwrap_or("")
    }

    fn set_text_content(&mut self, idx: u32, data: &str) -> Result<(), DomError> {
        let n = self.live_mut(idx).ok_or(DomError::NotFound)?;
        n.text = data.to_string();
        Ok(())
    }

    fn get_attribute(&self, idx: u32, name: &str) -> Option<&str> {
        self.live(idx)?
            .attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn set_attribute(&mut self, idx: u32, name: &str, value: &str) -> Result<(), DomError> {
        let n = self.live_mut(idx).ok_or(DomError::NotFound)?;
        match n.attrs.iter_mut().find(|(k, _)| k == name) {
            Some(pair) => pair.1 = value.to_string(),
            None => n.attrs.push((name.to_string(), value.to_string())),
        }
        Ok(())
    }

    fn style_version(&self, _idx: u32) -> u32 {
        0
    }

    fn evaluate_script(&mut self, code: &str) -> Result<Value, DomError> {
        self.last_script = Some(code.to_string());
        if let Some(arg) = code.strip_prefix("textContent:") {
            let idx: u32 = arg
                .parse()
                .map_err(|_| DomError::ScriptError("bad index".to_string()))?;
            if self.live(idx).is_none() {
                return Err(DomError::NotFound);
            }
            return Ok(Value::String(self.text_content(idx).to_string()));
        }
        if let Some(msg) = code.strip_prefix("echo:") {
            return Ok(Value::String(msg.to_string()));
        }
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_drives_script_shaped_dom_sequence() {
        let mut env = MockHostEnvironment::new();
        let div = env.create_element("div");
        let text = env.create_text("hello");
        let span = env.create_element("span");

        // Index round-trips: the u32 handles resolve back to the same nodes.
        assert_eq!(env.node_at(div), NodeKind::Element { tag: "div".into() });
        assert_eq!(env.node_at(text), NodeKind::Text { data: "hello".into() });
        assert_eq!(env.node_at(span), NodeKind::Element { tag: "span".into() });

        env.append_child(div, text).unwrap();
        env.append_child(div, span).unwrap();
        assert_eq!(env.parent(text), Some(div));
        assert_eq!(env.parent(span), Some(div));
        assert_eq!(env.first_child(div), Some(text));
        assert_eq!(env.next_sibling(text), Some(span));
        assert_eq!(env.next_sibling(span), None);

        env.set_text_content(span, "world").unwrap();
        assert_eq!(env.text_content(span), "world");
        assert_eq!(env.text_content(text), "hello");
    }

    #[test]
    fn mock_attributes_and_errors() {
        let mut env = MockHostEnvironment::new();
        let el = env.create_element("a");
        env.set_attribute(el, "href", "https://example.com").unwrap();
        assert_eq!(env.get_attribute(el, "href"), Some("https://example.com"));
        env.set_attribute(el, "href", "https://example.org").unwrap();
        assert_eq!(env.get_attribute(el, "href"), Some("https://example.org"));
        assert_eq!(env.get_attribute(el, "id"), None);

        // Hierarchy: a child with a parent cannot be re-appended.
        let p1 = env.create_element("p");
        let p2 = env.create_element("p");
        env.append_child(p1, el).unwrap();
        assert_eq!(
            env.append_child(p2, el),
            Err(DomError::HierarchyRequest)
        );
        // Remove then re-append elsewhere.
        env.remove_child(p1, el).unwrap();
        env.append_child(p2, el).unwrap();
        assert_eq!(env.parent(el), Some(p2));

        // Unknown indices are NotFound, not panics.
        assert_eq!(env.append_child(u32::MAX, el), Err(DomError::NotFound));
        assert_eq!(env.set_text_content(9999, "x"), Err(DomError::NotFound));
        assert_eq!(env.text_content(9999), "");
    }

    #[test]
    fn mock_index_reuse_round_trip() {
        let mut env = MockHostEnvironment::new();
        let a = env.create_element("a");
        let b = env.create_text("b");
        assert_eq!((a, b), (0, 1));
        env.free_node(a);
        // The freed index is recycled for the next allocation.
        let c = env.create_element("c");
        assert_eq!(c, a);
        assert_eq!(env.node_at(c), NodeKind::Element { tag: "c".into() });
        // The untouched node is unaffected.
        assert_eq!(env.node_at(b), NodeKind::Text { data: "b".into() });
    }

    #[test]
    fn mock_evaluate_script_protocol() {
        let mut env = MockHostEnvironment::new();
        let t = env.create_text("payload");
        let out = env.evaluate_script("textContent:0").unwrap();
        assert_eq!(out, Value::String("payload".to_string()));
        // The script read the SAME index the DOM ops handed out.
        assert_eq!(env.text_content(t), "payload");
        assert_eq!(env.evaluate_script("echo:hi").unwrap(), Value::String("hi".into()));
        assert_eq!(env.evaluate_script("anything").unwrap(), Value::Null);
        assert_eq!(env.last_script(), Some("anything"));
        assert_eq!(env.evaluate_script("textContent:77"), Err(DomError::NotFound));
    }

    #[test]
    fn trait_is_object_safe_and_drivable() {
        // The future JX-IR backend will hold a `dyn HostEnvironment`; prove
        // the trait is object-safe and behaves identically behind the dyn.
        let mut mock = MockHostEnvironment::new();
        let env: &mut dyn HostEnvironment = &mut mock;
        let ul = env.create_element("ul");
        let li = env.create_element("li");
        env.append_child(ul, li).unwrap();
        env.set_attribute(li, "class", "item").unwrap();
        assert_eq!(env.node_at(ul), NodeKind::Element { tag: "ul".into() });
        assert_eq!(env.parent(li), Some(ul));
        assert_eq!(env.get_attribute(li, "class"), Some("item"));
        assert_eq!(env.style_version(li), 0);
        assert_eq!(
            env.evaluate_script("echo:ok").unwrap(),
            Value::String("ok".into())
        );
    }
}
