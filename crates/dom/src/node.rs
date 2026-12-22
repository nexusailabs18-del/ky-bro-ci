use crate::arena::{ElementData, NodeData};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl From<u32> for NodeId {
    fn from(v: u32) -> Self {
        Self(v)
    }
}

impl From<NodeId> for u32 {
    fn from(v: NodeId) -> Self {
        v.0
    }
}

/// Node payload. Structural state (parent/children/siblings/flags) lives in
/// the SoA hot columns of `DomStore` (soa.rs); `Node` is the cold payload
/// side of the split, keyed by the same `NodeId = u32` index.
#[derive(Debug)]
pub struct Node {
    pub data: NodeData,
}

bitflags::bitflags! {
    pub struct NodeFlags: u32 {
        const CONNECTED = 1 << 0;
        const SHADOW_HOST = 1 << 1;
        const SLOT = 1 << 2;
        const TEMPLATE = 1 << 3;
        const CUSTOM_ELEMENT = 1 << 4;
        const FORM_ASSOCIATED = 1 << 5;
        const FOCUSABLE = 1 << 6;
        const EDITABLE = 1 << 7;
    }
}

impl Node {
    pub fn new(data: NodeData) -> Self {
        Self { data }
    }

    pub fn element(tag: &str) -> Self {
        // KYVELIX-W447A: lowercase straight into the inline string (no
        // intermediate String allocation for the common short tag names).
        Self::new(NodeData::Element(ElementData::from_tag_str_lower(tag)))
    }

    /// KYVELIX-W400A: take ownership of an already-built tag name (the
    /// tokenizer path) instead of allocating a second copy.
    pub fn element_owned(mut tag_name: String) -> Self {
        tag_name.make_ascii_lowercase();
        Self::new(NodeData::Element(ElementData::from_tag_name(tag_name)))
    }

    pub fn text(content: &str) -> Self {
        Self::new(NodeData::Text(crate::inline_str::InlineStr::from_str(content)))
    }

    pub fn text_owned(content: String) -> Self {
        Self::new(NodeData::Text(crate::inline_str::InlineStr::from_string(content)))
    }

    pub fn comment(content: &str) -> Self {
        Self::new(NodeData::Comment(crate::inline_str::InlineStr::from_str(content)))
    }

    pub fn comment_owned(content: String) -> Self {
        Self::new(NodeData::Comment(crate::inline_str::InlineStr::from_string(content)))
    }

    pub fn doctype(name: &str, public_id: &str, system_id: &str) -> Self {
        Self::doctype_owned(name.to_string(), public_id.to_string(), system_id.to_string())
    }

    pub fn doctype_owned(name: String, public_id: String, system_id: String) -> Self {
        Self::new(NodeData::Doctype { name, public_id, system_id })
    }

    /// A processing instruction node (`<?target data?>`).
    pub fn processing_instruction(target: &str, data: &str) -> Self {
        Self::processing_instruction_owned(target.to_string(), data.to_string())
    }

    pub fn processing_instruction_owned(target: String, data: String) -> Self {
        Self::new(NodeData::ProcessingInstruction { target, data })
    }

    pub fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element(_))
    }

    pub fn is_text(&self) -> bool {
        matches!(self.data, NodeData::Text(_))
    }

    pub fn is_comment(&self) -> bool {
        matches!(self.data, NodeData::Comment(_))
    }

    pub fn is_processing_instruction(&self) -> bool {
        matches!(self.data, NodeData::ProcessingInstruction { .. })
    }

    pub fn tag_name(&self) -> Option<&str> {
        self.data.as_element().map(|e| e.tag_name.as_str())
    }

    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.data.as_element()?.attrs.iter().find(|a| a.name == name).map(|a| a.value.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: &str) {
        if let Some(elem) = self.data.as_element_mut() {
            // KYVELIX-W393A: reuse the value buffer on updates.
            // KYVELIX-W410A: delegate so the attribute epoch + inline
            // visibility cache invalidate consistently.
            elem.set_attr(name, value);
        }
    }

    pub fn remove_attr(&mut self, name: &str) {
        if let Some(elem) = self.data.as_element_mut() {
            elem.remove_attr(name);
        }
    }

    /// KYVELIX-W460A: Document-routed variants (epoch bumped by caller).
    pub(crate) fn set_attr_no_global(&mut self, name: &str, value: &str) {
        if let Some(elem) = self.data.as_element_mut() {
            elem.set_attr_no_global(name, value);
        }
    }

    pub(crate) fn remove_attr_no_global(&mut self, name: &str) {
        if let Some(elem) = self.data.as_element_mut() {
            elem.remove_attr_no_global(name);
        }
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.get_attr(name).is_some()
    }

    pub fn id(&self) -> Option<&str> {
        self.get_attr("id")
    }

    pub fn class_list(&self) -> Vec<&str> {
        // KYVELIX-W400A: size the Vec to the exact token count instead of
        // letting `collect()` start at capacity 4 (64 B) for the common
        // single-class element.
        match self.get_attr("class") {
            Some(s) => {
                let n = s.split_whitespace().count();
                let mut out = Vec::with_capacity(n);
                out.extend(s.split_whitespace());
                out
            }
            None => Vec::new(),
        }
    }

    pub fn has_class(&self, class: &str) -> bool {
        // KYVELIX-W393A: token scan without allocating a Vec per selector
        // candidate (querySelector `.cls` over a document used to allocate
        // one Vec per element node).
        self.get_attr("class")
            .map(|s| s.split_whitespace().any(|c| c == class))
            .unwrap_or(false)
    }
}