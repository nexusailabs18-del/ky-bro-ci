use crate::inline_str::InlineStr;
use crate::name_str::NameStr;
use smallvec::SmallVec;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone)]
pub enum NodeData {
    Element(ElementData),
    /// KYVELIX-W471A: text/comment payloads use the compact 24-byte
    /// `InlineStr` (inline <=16 bytes) so short text nodes no longer
    /// allocate on the heap; long text keeps the exact Vec buffer.
    Text(InlineStr),
    Comment(InlineStr),
    Doctype { name: String, public_id: String, system_id: String },
    DocumentFragment,
    /// A processing instruction (`<?target data?>`). The HTML parser emits
    /// these as BOGUS COMMENTS per the spec, so they only appear in trees
    /// built programmatically (`createProcessingInstruction`) or parsed as
    /// XML; `target` is the PI target and `data` its content.
    ProcessingInstruction { target: String, data: String },
}

#[derive(Debug)]
pub struct ElementData {
    /// KYVELIX-W447A/W471A: compact 16-byte name string (inline <=8 bytes,
    /// static table for known names, document-interned Arc for the rest) so
    /// tag names no longer allocate per element while keeping the string API
    /// (`Deref<Target=str>`, comparisons, Display).
    pub tag_name: NameStr,
    /// KYVELIX-W440A: inline capacity 2 — covers 100% of TABLE/SCRIPT
    /// elements and >91% of HN/1MB elements without a heap spill; shrinks
    /// the Node/ElementData payload by 96 B/node versus the W435A inline-4
    /// layout. Elements with >2 attrs spill to one exact-size heap buffer
    /// (the parser pre-reserves the exact attr count; no reallocs).
    pub attrs: SmallVec<[Attr; 2]>,
    /// KYVELIX-W471A: 16-byte interned name (Option<NameStr> is 16 B via the
    /// NonZeroU64 niche) instead of Option<String> (24 B).
    pub namespace: Option<NameStr>,
    /// KYVELIX-W410A/W440A: cached inline-visibility flags. Bit 63 is the
    /// valid bit; low bits are the `FLAG_*` set from visibility.rs. Every
    /// attr mutation / style bump stores 0 (invalid), so no separate
    /// `attr_epoch` field is needed (saves 8 B per Node payload). Atomic so
    /// `DomStore::inline_visibility(&self, …)` can populate it through a
    /// shared reference while keeping `Document: Sync`.
    pub(crate) inline_vis_cache: AtomicU64,
}

impl Clone for ElementData {
    fn clone(&self) -> Self {
        Self {
            tag_name: self.tag_name.duplicate(),
            attrs: self.attrs.clone(),
            namespace: self.namespace.clone(),
            inline_vis_cache: AtomicU64::new(self.inline_vis_cache.load(Ordering::Relaxed)),
        }
    }
}

/// KYVELIX-W447A/W471A: attribute name uses the compact 16-byte `NameStr`
/// (inline <=8 bytes, static/interned otherwise); value uses the 24-byte
/// `InlineStr` (inline <=16 bytes, interned Arc for long repeated values).
/// `Attr` shrinks from 48 to 40 bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Attr {
    pub name: NameStr,
    pub value: InlineStr,
}

impl Clone for Attr {
    fn clone(&self) -> Self {
        Self { name: self.name.duplicate(), value: self.value.duplicate() }
    }
}

impl NodeData {
    pub fn as_element(&self) -> Option<&ElementData> {
        match self {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    pub fn as_element_mut(&mut self) -> Option<&mut ElementData> {
        match self {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            NodeData::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_text_mut(&mut self) -> Option<&mut InlineStr> {
        match self {
            NodeData::Text(s) => Some(s),
            _ => None,
        }
    }

    /// The `(target, data)` pair of a processing instruction.
    pub fn as_processing_instruction(&self) -> Option<(&str, &str)> {
        match self {
            NodeData::ProcessingInstruction { target, data } => Some((target.as_str(), data.as_str())),
            _ => None,
        }
    }
}